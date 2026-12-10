mod auth;
mod cache;
mod geo;
mod google_maps;
mod llm_advisor;
mod map_tiles;
mod mapbox_fallback;
mod models;
mod route_intelligence;
mod storage;

use auth::{
    auth_error_response, authenticate_user, optional_user_id, AuthService,
};
use axum::{
    body::Body,
    extract::{Path, Query, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use cache::{places_cache_key, routes_cache_key, TtlCache};
use geo::{
    fnv1a_64_hex, min_distance_to_polyline_m, point_distance_m, polyline_overlap_ratio,
};
use google_maps::GoogleMapsConfig;
use llm_advisor::LlmConfig;
use map_tiles::{MapServiceError, MapTileManager};
use models::{
    CreateFavoriteRequest, FavoriteEnvelope, FavoritesListResponse, PlaceItem, PlacesQuery,
    PlacesResponse, Point, RecordTripRequest, RouteBundle, RouteEnvelope, RouteOptionsEnvelope,
    RouteRequest, TrafficSegment, UpdateFavoriteRequest,
};
use route_intelligence::{
    colombia_hour_from_ms, current_epoch_ms, synthesize_learned_route_bundle, RouteMemoryStore,
};
use storage::{AppStorage, StorageError};
use std::{collections::HashMap, env, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) http_client: reqwest::Client,
    google_cfg: Option<GoogleMapsConfig>,
    mapbox_token: String,
    llm_cfg: Option<LlmConfig>,
    apk_path: PathBuf,
    places_cache: Arc<TtlCache<Vec<PlaceItem>>>,
    routes_cache: Arc<TtlCache<Vec<RouteBundle>>>,
    active_route_cache: Arc<TtlCache<RouteBundle>>,
    route_cache_ttl: Duration,
    traffic_refresh_ttl: Duration,
    memory: Arc<RouteMemoryStore>,
    map_tiles: Arc<MapTileManager>,
    pub(crate) storage: Arc<AppStorage>,
    pub(crate) auth: AuthService,
}

impl AppState {
    fn active_provider_name(&self) -> &'static str {
        if self.google_cfg.is_some() {
            "google-maps"
        } else if !self.mapbox_token.is_empty() {
            "mapbox"
        } else {
            "unconfigured"
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "moto_gps_backend=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let google_cfg = GoogleMapsConfig::from_env();
    let mapbox_token = env::var("MAPBOX_ACCESS_TOKEN").unwrap_or_default().trim().to_string();
    let llm_cfg = LlmConfig::from_env();

    if let Some(ref g) = google_cfg {
        info!(
            "Google Maps Platform active (mode={}, routing={}, traffic_on_polyline={}, tier={})",
            g.travel_mode,
            g.routing_preference,
            g.traffic_on_polyline,
            g.estimated_routes_tier()
        );
    } else if !mapbox_token.is_empty() {
        warn!("GOOGLE_MAPS_API_KEY not set; falling back to Mapbox/Photon");
    } else {
        warn!("Neither GOOGLE_MAPS_API_KEY nor MAPBOX_ACCESS_TOKEN is set");
    }

    if let Some(ref llm) = llm_cfg {
        info!("LLM semantic route advisor enabled ({})", llm.provider_name());
    } else {
        info!("LLM semantic route advisor disabled (deterministic corridor engine active)");
    }

    let data_dir = env::var("MOTO_DATA_DIR")
        .or_else(|_| env::var("RAILWAY_VOLUME_MOUNT_PATH"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    let database_url = env::var("DATABASE_URL").ok();
    let storage = Arc::new(
        AppStorage::open(database_url, data_dir.clone())
            .await
            .expect("failed to initialize persistent storage"),
    );
    let auth = AuthService::init(&storage)
        .await
        .expect("failed to initialize auth service");
    if auth.google.is_some() {
        info!("Google OAuth login enabled");
    } else {
        warn!("GOOGLE_OAUTH_CLIENT_ID / GOOGLE_OAUTH_CLIENT_SECRET not set; Google login disabled");
    }
    let memory = Arc::new(
        RouteMemoryStore::load_with_storage(data_dir.join("learned_routes.json"), storage.clone())
            .await,
    );
    let map_tiles = Arc::new(MapTileManager::new(data_dir.join("map-tiles")));

    let route_cache_ttl_secs: u64 = env::var("MOTO_ROUTE_CACHE_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let traffic_refresh_ttl_secs: u64 = env::var("MOTO_TRAFFIC_REFRESH_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);

    let apk_path = env::var("MOTO_APK_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("app-debug.apk"));

    let http_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(9))
        .build()
        .expect("failed to create reqwest client");

    let state = Arc::new(AppState {
        http_client,
        google_cfg,
        mapbox_token,
        llm_cfg,
        apk_path,
        places_cache: Arc::new(TtlCache::new(600)),
        routes_cache: Arc::new(TtlCache::new(400)),
        active_route_cache: Arc::new(TtlCache::new(500)),
        route_cache_ttl: Duration::from_secs(route_cache_ttl_secs),
        traffic_refresh_ttl: Duration::from_secs(traffic_refresh_ttl_secs),
        memory,
        map_tiles,
        storage,
        auth,
    });

    let app = build_router(state);

    let env_port: Option<u16> = env::var("PORT").ok().and_then(|p| p.parse().ok());
    let mut ports: Vec<u16> = Vec::new();
    if let Some(p) = env_port {
        ports.push(p);
    }
    for p in [8080, 8787] {
        if !ports.contains(&p) {
            ports.push(p);
        }
    }

    let mut handles = Vec::new();
    for port in ports {
        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let app_clone = app.clone();
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                info!("Minimal GPS Rust Backend running on http://{}", addr);
                handles.push(tokio::spawn(async move {
                    let _ = axum::serve(listener, app_clone).await;
                }));
            }
            Err(e) => {
                info!("Port {} skipped: {}", port, e);
            }
        }
    }

    if handles.is_empty() {
        panic!("Failed to bind to any HTTP port!");
    }

    std::future::pending::<()>().await;
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(root_handler))
        .route("/healthz", get(healthz))
        .route("/v1/auth/google/start", get(auth::google_auth_start))
        .route("/v1/auth/google/callback", get(auth::google_auth_callback))
        .route("/v1/auth/exchange", post(auth::exchange_auth_ticket))
        .route("/v1/auth/me", get(auth::get_auth_me))
        .route("/v1/auth/logout", post(auth::logout_auth))
        .route("/v1/favorites", get(list_favorites).post(create_favorite))
        .route("/v1/favorites/:id", patch(update_favorite).delete(delete_favorite))
        .route("/v1/places", get(search_places))
        .route("/v1/route-options", post(route_options))
        .route("/v1/routes", post(single_route))
        .route("/v1/trips/record", post(record_trip))
        .route("/v1/trips/learned", get(list_learned_trips))
        .route("/v1/map/tiles/:z/:x/:y", get(get_map_tile))
        .route("/v1/map/cities", get(search_map_cities))
        .route("/minimal-gps.apk", get(serve_apk))
        .route("/moto-gps.apk", get(serve_apk))
        .route("/app-debug.apk", get(serve_apk))
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn root_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let provider = state.active_provider_name();
    let (trips, cells) = state.memory.stats().await;
    let llm_label = state
        .llm_cfg
        .as_ref()
        .map(|l| l.provider_name())
        .unwrap_or("disabled");

    axum::response::Html(format!(
        r#"<!DOCTYPE html>
<html lang="es">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Minimal GPS Gateway</title>
    <style>
        body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; background: #0d1117; color: #c9d1d9; display: flex; justify-content: center; align-items: center; min-height: 100vh; margin: 0; }}
        .card {{ background: #161b22; border: 1px solid #30363d; border-radius: 12px; padding: 32px; max-width: 560px; width: 90%; box-shadow: 0 8px 24px rgba(0,0,0,0.5); text-align: center; }}
        h1 {{ color: #58a6ff; margin-top: 0; font-size: 26px; }}
        .badge {{ display: inline-block; padding: 6px 14px; border-radius: 20px; font-weight: 600; font-size: 14px; background: #238636; color: #fff; margin-bottom: 14px; }}
        p {{ color: #8b949e; line-height: 1.6; }}
        .endpoints {{ text-align: left; background: #0d1117; border-radius: 8px; padding: 14px 18px; margin: 20px 0; font-family: monospace; font-size: 13px; line-height: 1.7; }}
        .btn {{ display: inline-block; background: #238636; color: #fff; text-decoration: none; padding: 12px 24px; border-radius: 8px; font-weight: 600; transition: background 0.2s; margin-top: 10px; }}
        .btn:hover {{ background: #2ea043; }}
    </style>
</head>
<body>
    <div class="card">
        <h1>Minimal GPS Gateway</h1>
        <div class="badge">● Online ({provider} · LLM: {llm_label})</div>
        <p>Motor inteligente con Google Maps, caché de cuota gratuita, rutas aprendidas ({trips} recorridos, {cells} celdas) y optimización por tráfico + vías principales.</p>
        <div class="endpoints">
            <div><strong>GET</strong> /healthz - Estado, caché y memoria</div>
            <div><strong>GET</strong> /v1/auth/google/start - Login con Google OAuth</div>
            <div><strong>GET/POST</strong> /v1/favorites - Direcciones favoritas por usuario</div>
            <div><strong>GET</strong> /v1/places - Búsqueda con Google Places + caché</div>
            <div><strong>POST</strong> /v1/route-options - Rutas + atajos aprendidos</div>
            <div><strong>POST</strong> /v1/routes - Ruta activa / refresco protegido</div>
            <div><strong>POST</strong> /v1/trips/record - Guardar traza real del viaje</div>
            <div><strong>GET</strong> /v1/trips/learned - Ver rutas y atajos aprendidos</div>
            <div><strong>GET</strong> /v1/map/tiles/15/{{x}}/{{y}} - Bloques vectoriales OSM</div>
            <div><strong>GET</strong> /v1/map/cities - Búsqueda de ciudades offline</div>
            <div><strong>GET</strong> /minimal-gps.apk - Descarga del APK Android</div>
        </div>
        <a class="btn" href="/minimal-gps.apk">Descargar App Android (APK)</a>
    </div>
</body>
</html>"#
    ))
}

async fn healthz(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let provider = state.active_provider_name();
    let ready = provider != "unconfigured";
    let (pl_entries, pl_hits, pl_misses) = state.places_cache.stats().await;
    let (rt_entries, rt_hits, rt_misses) = state.routes_cache.stats().await;
    let (trips_count, corridor_cells) = state.memory.stats().await;
    let map_source = state.map_tiles.status().await;

    Json(serde_json::json!({
        "status": "ok",
        "ready_for_live_navigation": ready,
        "provider": provider,
        "engine": "rust-axum",
        "google_maps": state.google_cfg.as_ref().map(|g| serde_json::json!({
            "travel_mode": g.travel_mode,
            "routing_preference": g.routing_preference,
            "traffic_on_polyline": g.traffic_on_polyline,
            "estimated_routes_tier": g.estimated_routes_tier(),
            "region_code": g.region_code,
        })),
        "llm_advisor": state.llm_cfg.as_ref().map(|l| l.provider_name()).unwrap_or("disabled"),
        "cache": {
            "places": { "entries": pl_entries, "hits": pl_hits, "misses": pl_misses },
            "routes": { "entries": rt_entries, "hits": rt_hits, "misses": rt_misses },
            "route_ttl_secs": state.route_cache_ttl.as_secs(),
            "traffic_refresh_ttl_secs": state.traffic_refresh_ttl.as_secs(),
        },
        "learned_memory": {
            "trips": trips_count,
            "corridor_cells": corridor_cells,
        },
        "auth": {
            "google_oauth_enabled": state.auth.google.is_some(),
            "storage": state.storage.backend_name(),
        },
        "capabilities": {
            "route_planning": ready,
            "route_traffic": ready,
            "road_speed_limits": false,
            "traffic_light_countdown": false,
            "surrounding_map": true,
            "map_city_search": true,
            "learned_routes": true,
            "google_auth": state.auth.google.is_some(),
            "favorites": true
        },
        "map_source": map_source
    }))
}

async fn search_places(
    State(state): State<Arc<AppState>>,
    Query(params): Query<PlacesQuery>,
) -> impl IntoResponse {
    let keywords = params.keywords.as_deref().unwrap_or("").trim().to_string();
    if keywords.chars().count() < 2 {
        return Json(PlacesResponse {
            protocol_version: 1,
            query: keywords,
            places: vec![],
        });
    }

    let origin = params.origin_point();
    let region = params
        .region
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CO");

    let cache_key = places_cache_key(
        &keywords,
        origin.as_ref().map(|p| (p.longitude_deg, p.latitude_deg)),
        region,
    );

    if let Some(cached) = state.places_cache.get(&cache_key).await {
        return Json(PlacesResponse {
            protocol_version: 1,
            query: keywords,
            places: cached,
        });
    }

    let mut places = Vec::new();
    if let Some(ref gcfg) = state.google_cfg {
        match google_maps::search_places(
            &state.http_client,
            gcfg,
            &keywords,
            origin.as_ref(),
            params.region.as_deref(),
        )
        .await
        {
            Ok(res) => places = res,
            Err(err) => {
                warn!("Google Places failed ({}), trying fallback", err);
            }
        }
    }

    if places.is_empty() && (!state.mapbox_token.is_empty() || state.google_cfg.is_none()) {
        places = mapbox_fallback::search_places_photon_and_mapbox(
            &state.http_client,
            &state.mapbox_token,
            &keywords,
            origin.as_ref(),
        )
        .await;
    }

    if !places.is_empty() {
        state
            .places_cache
            .insert(cache_key, places.clone(), Duration::from_secs(86_400))
            .await;
    }

    Json(PlacesResponse {
        protocol_version: 1,
        query: keywords,
        places,
    })
}

fn route_error_response(
    status: StatusCode,
    request_id: u64,
    code: &str,
    message: &str,
    retryable: bool,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "protocol_version": 1,
            "request_id": request_id,
            "error": {
                "code": code,
                "message": message,
                "retryable": retryable,
            }
        })),
    )
        .into_response()
}

async fn route_options(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<RouteRequest>,
) -> Response {
    if !payload.origin.is_valid() || !payload.destination.is_valid() {
        return route_error_response(
            StatusCode::BAD_REQUEST,
            payload.request_id,
            "INVALID_REQUEST",
            "origin and destination must be valid coordinates",
            false,
        );
    }

    let user_id = optional_user_id(&state.auth, &headers);
    let routes = match compute_intelligent_routes(&state, &payload, user_id.as_deref()).await {
        Ok(routes) => routes,
        Err(e) => {
            error!("Route planning error: {}", e);
            return route_error_response(
                StatusCode::BAD_GATEWAY,
                payload.request_id,
                "ROUTE_UPSTREAM_UNAVAILABLE",
                "route calculation failed",
                true,
            );
        }
    };

    Json(RouteOptionsEnvelope {
        protocol_version: 1,
        request_id: payload.request_id,
        routes,
    })
    .into_response()
}

async fn single_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<RouteRequest>,
) -> Response {
    if !payload.origin.is_valid() || !payload.destination.is_valid() {
        return route_error_response(
            StatusCode::BAD_REQUEST,
            payload.request_id,
            "INVALID_REQUEST",
            "origin and destination must be valid coordinates",
            false,
        );
    }

    let user_id = optional_user_id(&state.auth, &headers);
    let is_reroute = payload.is_reroute.unwrap_or(false);

    // Protect free-tier quota during the 60s traffic refresh cycle:
    // SharedNavigationRuntime sends `previous_route_id` with `is_reroute=false`.
    if !is_reroute {
        if let Some(ref prev_id) = payload.previous_route_id {
            // If navigating a learned route, keep its exact baseline so traffic refresh stays aligned.
            let max_age = if prev_id.starts_with("learned-") {
                Duration::from_secs(7_200)
            } else {
                state.traffic_refresh_ttl
            };
            if let Some(cached) = state.active_route_cache.get_within_age(prev_id, Some(max_age)).await {
                return Json(RouteEnvelope {
                    protocol_version: 1,
                    request_id: payload.request_id,
                    route: cached,
                })
                .into_response();
            }
        }
    } else if let Some(ref prev_id) = payload.previous_route_id {
        // Passive learning: rider deviated off `previous_route_id` at `payload.origin`
        if let Some(prev_route) = state.active_route_cache.get(prev_id).await {
            state
                .memory
                .record_implicit_reroute(&payload.origin, &prev_route)
                .await;
        }
    }

    let routes = match compute_intelligent_routes(&state, &payload, user_id.as_deref()).await {
        Ok(routes) => routes,
        Err(e) => {
            error!("Single route planning error: {}", e);
            return route_error_response(
                StatusCode::BAD_GATEWAY,
                payload.request_id,
                "ROUTE_UPSTREAM_UNAVAILABLE",
                "route calculation failed",
                true,
            );
        }
    };

    let Some(primary) = routes.into_iter().next() else {
        return route_error_response(
            StatusCode::NOT_FOUND,
            payload.request_id,
            "NO_ROUTE_FOUND",
            "no route available",
            false,
        );
    };
    Json(RouteEnvelope {
        protocol_version: 1,
        request_id: payload.request_id,
        route: primary,
    })
    .into_response()
}

async fn compute_intelligent_routes(
    state: &AppState,
    req: &RouteRequest,
    user_id: Option<&str>,
) -> Result<Vec<RouteBundle>, String> {
    let provider_tag = state.active_provider_name();

    // 1. Base API routes (cached for fresh navigation; skip stale cache on active reroute)
    let is_reroute = req.is_reroute.unwrap_or(false);
    let base_key = routes_cache_key(
        req.origin.latitude_deg,
        req.origin.longitude_deg,
        req.destination.latitude_deg,
        req.destination.longitude_deg,
        provider_tag,
        "",
    );

    let mut last_provider_err: Option<String> = None;
    let cached_base = if !is_reroute {
        state.routes_cache.get(&base_key).await
    } else {
        None
    };
    let base_routes = if let Some(cached) = cached_base {
        cached
    } else {
        match fetch_provider_routes(state, &req.origin, &req.destination, &[]).await {
            Ok(fetched) => {
                if !fetched.is_empty() {
                    state
                        .routes_cache
                        .insert(base_key, fetched.clone(), state.route_cache_ttl)
                        .await;
                }
                fetched
            }
            Err(err) => {
                last_provider_err = Some(err);
                Vec::new()
            }
        }
    };

    // 2. Find similar learned trips & optional LLM semantic match
    let hour_co = colombia_hour_from_ms(current_epoch_ms());
    let (mut matched_shortcuts, candidate_summaries) = state
        .memory
        .find_matching_shortcuts(&req.origin, &req.destination, hour_co, user_id)
        .await;

    let llm_selected_ids = if let Some(ref llm_cfg) = state.llm_cfg {
        if !candidate_summaries.is_empty() {
            llm_advisor::select_similar_trips(
                &state.http_client,
                llm_cfg,
                req.origin.latitude_deg,
                req.origin.longitude_deg,
                req.destination.latitude_deg,
                req.destination.longitude_deg,
                req.destination_name.as_deref(),
                hour_co,
                &candidate_summaries,
            )
            .await
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if !llm_selected_ids.is_empty() {
        for m in &mut matched_shortcuts {
            if llm_selected_ids.contains(&m.trip.id) {
                m.similarity_score += 45.0;
            }
        }
        matched_shortcuts.sort_by(|a, b| {
            b.similarity_score
                .partial_cmp(&a.similarity_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    let mut all_candidates: Vec<(RouteBundle, bool)> =
        base_routes.into_iter().map(|r| (r, false)).collect();

    // 3. Inject top learned shortcut / preferred route if distinct from API routes
    if let Some(top_match) = matched_shortcuts.first() {
        let mut injected: Option<RouteBundle> = None;

        if !top_match.via_waypoints.is_empty() && state.google_cfg.is_some() {
            let via_sig = via_signature(&top_match.via_waypoints);
            let via_key = routes_cache_key(
                req.origin.latitude_deg,
                req.origin.longitude_deg,
                req.destination.latitude_deg,
                req.destination.longitude_deg,
                provider_tag,
                &via_sig,
            );
            let via_routes = if let Some(cached) = state.routes_cache.get(&via_key).await {
                Some(cached)
            } else if let Ok(fetched) = fetch_provider_routes(
                state,
                &req.origin,
                &req.destination,
                &top_match.via_waypoints,
            )
            .await
            {
                if !fetched.is_empty() {
                    state
                        .routes_cache
                        .insert(via_key, fetched.clone(), state.route_cache_ttl)
                        .await;
                }
                Some(fetched)
            } else {
                None
            };

            if let Some(mut list) = via_routes {
                if let Some(via_bundle) = list.drain(..).next() {
                    let overlap_with_api = all_candidates
                        .iter()
                        .map(|(b, _)| polyline_overlap_ratio(&b.polyline, &via_bundle.polyline, 45.0))
                        .fold(0.0_f64, f64::max);
                    if overlap_with_api < 0.85 {
                        injected = Some(via_bundle);
                    }
                }
            }
        }

        // Fallback to direct synthesized learned route when exact/deviated shortcut differs from API
        if injected.is_none() && (top_match.trip.deviated || all_candidates.is_empty()) {
            if let Some(synth) =
                synthesize_learned_route_bundle(top_match, &req.origin, &req.destination)
            {
                let overlap_with_api = all_candidates
                    .iter()
                    .map(|(b, _)| polyline_overlap_ratio(&b.polyline, &synth.polyline, 50.0))
                    .fold(0.0_f64, f64::max);
                if overlap_with_api < 0.82 || all_candidates.is_empty() {
                    injected = Some(synth);
                }
            }
        }

        if let Some(bundle) = injected {
            all_candidates.push((bundle, true));
        }
    }

    if all_candidates.is_empty() {
        return Err(last_provider_err.unwrap_or_else(|| "No candidate routes available".to_string()));
    }

    // 4. Rank with custom fastest-route algorithm (traffic + main roads + turn friction + learned graph)
    let ranked = state
        .memory
        .score_and_rank_routes(all_candidates, &llm_selected_ids)
        .await;

    let mut result = Vec::with_capacity(ranked.len());
    for scored in ranked {
        let anchored = anchor_route_to_origin(scored.bundle, &req.origin);
        info!(
            "Candidate {} -> dur={}s, cost={:.1}s (arterial_bonus=-{:.1}s, turns=+{:.1}s, traffic=+{:.1}s, learned=-{:.1}s, variant={})",
            anchored.route_id,
            anchored.total_duration_s,
            scored.effective_cost_s,
            scored.arterial_bonus_s,
            scored.turn_penalty_s,
            scored.traffic_penalty_s,
            scored.learned_credit_s,
            scored.is_learned_variant
        );
        state
            .active_route_cache
            .insert(
                anchored.route_id.clone(),
                anchored.clone(),
                Duration::from_secs(7_200),
            )
            .await;
        result.push(anchored);
    }
    Ok(result)
}

/// Bridge small origin-to-street snapping offsets (e.g. indoor/driveway parking
/// or preview cache jitter up to 250 m) so `NavCore` starts at `0 m` cross-track
/// instead of repeatedly declaring an off-route reroute while stationary.
fn anchor_route_to_origin(mut bundle: RouteBundle, origin: &Point) -> RouteBundle {
    if bundle.polyline.is_empty() || !origin.is_valid() {
        return bundle;
    }
    let min_dist = min_distance_to_polyline_m(origin, &bundle.polyline);
    if min_dist <= 12.0 {
        return bundle;
    }
    let start_gap = point_distance_m(origin, &bundle.polyline[0]);
    if start_gap > 250.0 {
        return bundle;
    }

    let gap_m = start_gap.round();
    bundle
        .polyline
        .insert(0, Point::new(origin.longitude_deg, origin.latitude_deg));
    bundle.total_distance_m += gap_m;
    for maneuver in &mut bundle.maneuvers {
        if !(maneuver.route_offset_m <= 1.0 && maneuver.maneuver_type == "continue") {
            maneuver.route_offset_m += gap_m;
        }
    }
    for seg in &mut bundle.traffic {
        seg.start_offset_m += gap_m;
        seg.end_offset_m += gap_m;
    }
    if gap_m > 0.0 && !bundle.traffic.is_empty() {
        bundle.traffic.insert(
            0,
            TrafficSegment {
                start_offset_m: 0.0,
                end_offset_m: gap_m,
                level: "free_flow".to_string(),
            },
        );
    }
    let anchor_tag = fnv1a_64_hex(&format!("{:.5},{:.5}", origin.latitude_deg, origin.longitude_deg));
    bundle.route_id = format!("{}-{}", bundle.route_id, &anchor_tag[..6]);
    bundle
}

async fn fetch_provider_routes(
    state: &AppState,
    origin: &Point,
    destination: &Point,
    via_waypoints: &[Point],
) -> Result<Vec<RouteBundle>, String> {
    if let Some(ref gcfg) = state.google_cfg {
        match google_maps::compute_routes(
            &state.http_client,
            gcfg,
            origin,
            destination,
            via_waypoints,
        )
        .await
        {
            Ok(routes) if !routes.is_empty() => return Ok(routes),
            Err(err) => {
                if !state.mapbox_token.is_empty() && via_waypoints.is_empty() {
                    warn!("Google Routes failed ({}), falling back to Mapbox", err);
                } else {
                    return Err(err);
                }
            }
            _ => {}
        }
    }

    if !state.mapbox_token.is_empty() && via_waypoints.is_empty() {
        return mapbox_fallback::fetch_mapbox_routes(
            &state.http_client,
            &state.mapbox_token,
            origin,
            destination,
        )
        .await;
    }

    Err("No active route provider configured".to_string())
}

fn via_signature(waypoints: &[Point]) -> String {
    let raw: String = waypoints
        .iter()
        .map(|p| format!("{:.4},{:.4}", p.latitude_deg, p.longitude_deg))
        .collect::<Vec<_>>()
        .join("|");
    fnv1a_64_hex(&raw)[..10].to_string()
}

async fn record_trip(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut payload): Json<RecordTripRequest>,
) -> Result<impl IntoResponse, StatusCode> {
    if !payload.origin.is_valid() || !payload.destination.is_valid() {
        return Err(StatusCode::BAD_REQUEST);
    }

    let user_id = optional_user_id(&state.auth, &headers);

    // If the mobile client only sent `recommended_route_id` without repeating the full
    // polyline over the network, hydrate `recommended_polyline` from `active_route_cache`!
    if payload.recommended_polyline.is_none() {
        if let Some(ref rec_id) = payload.recommended_route_id {
            if let Some(cached) = state.active_route_cache.get(rec_id).await {
                if payload.recommended_duration_s.is_none() {
                    payload.recommended_duration_s = Some(cached.total_duration_s);
                }
                payload.recommended_polyline = Some(cached.polyline);
            }
        }
    }

    let (response, stored_trip) = state
        .memory
        .record_trip(&payload, user_id.as_deref())
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    if let Some(llm_cfg) = state.llm_cfg.clone() {
        let client = state.http_client.clone();
        let memory = state.memory.clone();
        tokio::spawn(async move {
            if let Some(summary) = llm_advisor::summarize_recorded_trip(
                &client,
                &llm_cfg,
                &stored_trip.destination_name,
                stored_trip.hour_colombia,
                stored_trip.distance_m,
                stored_trip.actual_duration_s,
                stored_trip.recommended_duration_s,
                stored_trip.deviated,
                stored_trip.avg_speed_mps * 3.6,
            )
            .await
            {
                memory.update_trip_summary(&stored_trip.id, summary).await;
            }
        });
    }

    Ok(Json(response))
}

async fn list_learned_trips(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let user_id = optional_user_id(&state.auth, &headers);
    let trips = state.memory.trips_for_user(user_id.as_deref()).await;
    let (_, corridor_cells_count) = state.memory.stats().await;
    Json(serde_json::json!({
        "status": "ok",
        "trips_count": trips.len(),
        "corridor_cells_count": corridor_cells_count,
        "trips": trips,
    }))
}

fn storage_error_response(err: StorageError) -> Response {
    let status = match err {
        StorageError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        StorageError::NotFound(_) => StatusCode::NOT_FOUND,
        StorageError::LimitExceeded(_) => StatusCode::BAD_REQUEST,
        StorageError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    auth_error_response(status, err.code(), err.message())
}

async fn list_favorites(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let (user, _) = match authenticate_user(&state.auth, &state.storage, &headers).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    match state.storage.list_favorites(&user.id).await {
        Ok(favorites) => Json(FavoritesListResponse {
            protocol_version: 1,
            favorites,
        })
        .into_response(),
        Err(err) => storage_error_response(err),
    }
}

async fn create_favorite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateFavoriteRequest>,
) -> Response {
    let (user, _) = match authenticate_user(&state.auth, &state.storage, &headers).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    match state.storage.create_favorite(&user.id, payload).await {
        Ok((favorite, created)) => (
            if created { StatusCode::CREATED } else { StatusCode::OK },
            Json(FavoriteEnvelope {
                protocol_version: 1,
                favorite,
            }),
        )
            .into_response(),
        Err(err) => storage_error_response(err),
    }
}

async fn update_favorite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(payload): Json<UpdateFavoriteRequest>,
) -> Response {
    let (user, _) = match authenticate_user(&state.auth, &state.storage, &headers).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    match state.storage.update_favorite(&user.id, &id, payload).await {
        Ok(favorite) => Json(FavoriteEnvelope {
            protocol_version: 1,
            favorite,
        })
        .into_response(),
        Err(err) => storage_error_response(err),
    }
}

async fn delete_favorite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (user, _) = match authenticate_user(&state.auth, &state.storage, &headers).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    match state.storage.delete_favorite(&user.id, &id).await {
        Ok(()) => Json(serde_json::json!({
            "protocol_version": 1,
            "status": "ok"
        }))
        .into_response(),
        Err(err) => storage_error_response(err),
    }
}

async fn serve_apk(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = &state.apk_path;
    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap()
        }
    };

    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let stream = tokio_util::io::ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.android.package-archive"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"minimal-gps.apk\""),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&len.to_string()).unwrap(),
    );

    (StatusCode::OK, headers, body).into_response()
}

fn map_error_response(err: MapServiceError) -> Response {
    let status = StatusCode::from_u16(err.status_code).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let body = Json(serde_json::json!({
        "protocol_version": 1,
        "error": {
            "code": err.code,
            "message": err.message,
            "retryable": err.retryable,
        }
    }));
    if status == StatusCode::TOO_MANY_REQUESTS {
        ([(header::RETRY_AFTER, "5")], (status, body)).into_response()
    } else {
        (status, body).into_response()
    }
}

async fn get_map_tile(
    State(state): State<Arc<AppState>>,
    Path((z, x, y)): Path<(i32, i32, i32)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    if raw_query.is_some() {
        return map_error_response(MapServiceError {
            status_code: 400,
            code: "INVALID_REQUEST",
            message: "map tiles do not accept query parameters".into(),
            retryable: false,
        });
    }

    match state.map_tiles.get_tile(&state.http_client, z, x, y).await {
        Ok(tile_bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            tile_bytes,
        )
            .into_response(),
        Err(err) => map_error_response(err),
    }
}

async fn search_map_cities(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if params.keys().any(|k| k != "keywords") {
        return map_error_response(MapServiceError {
            status_code: 400,
            code: "INVALID_REQUEST",
            message: "city search accepts only keywords".into(),
            retryable: false,
        });
    }

    let keywords = params.get("keywords").map(String::as_str).unwrap_or("");
    match state.map_tiles.search_cities(&state.http_client, keywords).await {
        Ok(payload) => (StatusCode::OK, Json(payload)).into_response(),
        Err(err) => map_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::decode_encoded_polyline;
    use crate::models::{Maneuver, TrafficSegment, TrackPoint};
    use crate::route_intelligence::score_single_route;

    #[test]
    fn places_query_supports_flat_and_nested_origin() {
        let flat: PlacesQuery = serde_json::from_str(
            r#"{"keywords":"Calle 100","longitude_deg":-74.05,"latitude_deg":4.68}"#,
        )
        .unwrap();
        let pt = flat.origin_point().unwrap();
        assert!((pt.longitude_deg - (-74.05)).abs() < 1e-6);
        assert!((pt.latitude_deg - 4.68).abs() < 1e-6);

        let nested: PlacesQuery = serde_json::from_str(
            r#"{"keywords":"Unicentro","origin.longitude_deg":-75.57,"origin.latitude_deg":6.24}"#,
        )
        .unwrap();
        let pt2 = nested.origin_point().unwrap();
        assert!((pt2.longitude_deg - (-75.57)).abs() < 1e-6);
        assert!((pt2.latitude_deg - 6.24).abs() < 1e-6);
    }

    #[test]
    fn google_places_json_parses_colombian_address() {
        let json = serde_json::json!({
            "places": [{
                "id": "ChIJ123",
                "displayName": { "text": "Centro Comercial Andino" },
                "shortFormattedAddress": "Cra. 11 #82-71, Bogotá",
                "formattedAddress": "Cra. 11 #82-71, Chapinero, Bogotá, Cundinamarca, Colombia",
                "location": { "latitude": 4.6667, "longitude": -74.0528 },
                "addressComponents": [
                    { "longText": "Chapinero", "types": ["sublocality_level_1"] },
                    { "longText": "Bogotá", "types": ["locality"] }
                ]
            }]
        });
        let origin = Point::new(-74.0600, 4.6600);
        let parsed = google_maps::parse_places_response(&json, Some(&origin));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Centro Comercial Andino");
        assert_eq!(parsed[0].city, "Bogotá");
        assert_eq!(parsed[0].district, "Chapinero");
        assert_eq!(parsed[0].display_area, "Bogotá · Chapinero");
        assert!(parsed[0].distance_m.unwrap() > 500);
    }

    #[test]
    fn google_routes_json_parses_geojson_and_maneuvers() {
        let json = serde_json::json!({
            "routes": [{
                "distanceMeters": 3200,
                "duration": "480s",
                "staticDuration": "360s",
                "polyline": {
                    "geoJsonLinestring": {
                        "type": "LineString",
                        "coordinates": [
                            [-74.0600, 4.6600],
                            [-74.0550, 4.6650],
                            [-74.0500, 4.6700]
                        ]
                    }
                },
                "legs": [{
                    "steps": [
                        {
                            "distanceMeters": 1800,
                            "navigationInstruction": {
                                "maneuver": "STRAIGHT",
                                "instructions": "Continúa por Av. Carrera 15"
                            }
                        },
                        {
                            "distanceMeters": 1400,
                            "navigationInstruction": {
                                "maneuver": "TURN_RIGHT",
                                "instructions": "Gira a la derecha hacia Calle 85"
                            }
                        }
                    ]
                }]
            }]
        });

        let routes = google_maps::parse_routes_response(&json, "gm").unwrap();
        assert_eq!(routes.len(), 1);
        let r = &routes[0];
        assert_eq!(r.total_duration_s, 480);
        assert_eq!(r.total_distance_m, 3200.0);
        assert_eq!(r.polyline.len(), 3);
        assert_eq!(r.maneuvers.len(), 3); // 2 steps + synthetic arrive
        assert_eq!(r.maneuvers[0].road_name, "Av. Carrera 15");
        assert_eq!(r.maneuvers[0].maneuver_type, "continue");
        assert_eq!(r.maneuvers[0].route_offset_m, 0.0);
        assert_eq!(r.maneuvers[1].maneuver_type, "right");
        assert_eq!(r.maneuvers[1].road_name, "Calle 85");
        assert_eq!(r.maneuvers[1].route_offset_m, 1800.0);
        assert_eq!(r.maneuvers[2].maneuver_type, "arrive");
        assert_eq!(r.maneuvers[2].route_offset_m, 3200.0);
        // ratio = 480/360 = 1.33 -> slow
        assert_eq!(r.traffic[0].level, "slow");
    }

    #[test]
    fn google_routes_places_alternating_turns_at_step_start_locations() {
        // North 500m -> East 400m -> North 300m
        let p0 = (-74.0500, 4.6500);
        let p1 = (-74.0500, 4.6545);
        let p2 = (-74.0464, 4.6545);
        let p3 = (-74.0464, 4.6572);

        let json = serde_json::json!({
            "routes": [{
                "distanceMeters": 1200,
                "duration": "180s",
                "staticDuration": "180s",
                "polyline": {
                    "geoJsonLinestring": {
                        "type": "LineString",
                        "coordinates": [
                            [p0.0, p0.1],
                            [p1.0, p1.1],
                            [p2.0, p2.1],
                            [p3.0, p3.1]
                        ]
                    }
                },
                "legs": [{
                    "steps": [
                        {
                            "distanceMeters": 500,
                            "startLocation": { "latLng": { "latitude": p0.1, "longitude": p0.0 } },
                            "navigationInstruction": {
                                "maneuver": "DEPART",
                                "instructions": "Continúa al norte por Cra 15"
                            }
                        },
                        {
                            "distanceMeters": 400,
                            "startLocation": { "latLng": { "latitude": p1.1, "longitude": p1.0 } },
                            "navigationInstruction": {
                                "maneuver": "TURN_RIGHT",
                                "instructions": "Gira a la derecha hacia Calle 80"
                            }
                        },
                        {
                            "distanceMeters": 300,
                            "startLocation": { "latLng": { "latitude": p2.1, "longitude": p2.0 } },
                            "navigationInstruction": {
                                "maneuver": "TURN_LEFT",
                                "instructions": "Gira a la izquierda hacia Cra 11"
                            }
                        }
                    ]
                }]
            }]
        });

        let routes = google_maps::parse_routes_response(&json, "gm").unwrap();
        let r = &routes[0];
        assert_eq!(r.maneuvers.len(), 4);
        assert_eq!(r.maneuvers[0].maneuver_type, "continue");
        assert_eq!(r.maneuvers[0].route_offset_m, 0.0);
        assert_eq!(r.maneuvers[1].maneuver_type, "right");
        assert!((r.maneuvers[1].route_offset_m - 500.0).abs() <= 5.0);
        assert_eq!(r.maneuvers[2].maneuver_type, "left");
        assert!((r.maneuvers[2].route_offset_m - 900.0).abs() <= 5.0);
        assert_eq!(r.maneuvers[3].maneuver_type, "arrive");
        assert_eq!(r.maneuvers[3].route_offset_m, 1200.0);
    }

    #[test]
    fn mapbox_routes_places_maneuvers_at_step_start() {
        let json = serde_json::json!({
            "routes": [{
                "distance": 900.0,
                "duration": 120.0,
                "geometry": {
                    "coordinates": [[-74.05, 4.65], [-74.05, 4.655], [-74.045, 4.655]]
                },
                "legs": [{
                    "steps": [
                        {
                            "distance": 500.0,
                            "name": "Cra 15",
                            "maneuver": { "type": "depart", "modifier": "straight", "instruction": "Sigue" }
                        },
                        {
                            "distance": 400.0,
                            "name": "Calle 80",
                            "maneuver": { "type": "turn", "modifier": "left", "instruction": "Gira a la izquierda" }
                        },
                        {
                            "distance": 0.0,
                            "name": "Calle 80",
                            "maneuver": { "type": "arrive", "instruction": "Llegaste" }
                        }
                    ]
                }]
            }]
        });
        let routes = mapbox_fallback::parse_mapbox_routes(&json).unwrap();
        assert_eq!(routes.len(), 1);
        let m = &routes[0].maneuvers;
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].maneuver_type, "continue");
        assert_eq!(m[0].route_offset_m, 0.0);
        assert_eq!(m[1].maneuver_type, "left");
        assert_eq!(m[1].route_offset_m, 500.0);
        assert_eq!(m[2].maneuver_type, "arrive");
        assert_eq!(m[2].route_offset_m, 900.0);
    }

    #[test]
    fn encoded_polyline_decoder_works() {
        let pts = decode_encoded_polyline("_p~iF~ps|U_ulLnnqC_mqNvxq`@");
        assert_eq!(pts.len(), 3);
        assert!((pts[0].latitude_deg - 38.5).abs() < 1e-4);
        assert!((pts[0].longitude_deg - (-120.2)).abs() < 1e-4);
    }

    #[tokio::test]
    async fn route_memory_learns_shortcut_and_ranks_arterial_fastest() {
        let temp_path = std::env::temp_dir().join(format!(
            "moto_test_memory_{}.json",
            current_epoch_ms()
        ));
        let _ = std::fs::remove_file(&temp_path);
        let store = RouteMemoryStore::load_or_new(temp_path.clone());

        // Recommended route goes straight east; rider deviates north through a faster shortcut
        let rec_poly = vec![
            Point::new(-74.080, 4.650),
            Point::new(-74.070, 4.650),
            Point::new(-74.060, 4.650),
        ];
        let ridden_points = vec![
            TrackPoint { longitude_deg: -74.080, latitude_deg: 4.650, speed_mps: Some(12.0), timestamp_ms: Some(1_000) },
            TrackPoint { longitude_deg: -74.075, latitude_deg: 4.655, speed_mps: Some(14.0), timestamp_ms: Some(40_000) },
            TrackPoint { longitude_deg: -74.068, latitude_deg: 4.656, speed_mps: Some(14.5), timestamp_ms: Some(85_000) },
            TrackPoint { longitude_deg: -74.060, latitude_deg: 4.650, speed_mps: Some(13.0), timestamp_ms: Some(140_000) },
        ];

        let req = RecordTripRequest {
            trip_id: None,
            origin: Point::new(-74.080, 4.650),
            destination: Point::new(-74.060, 4.650),
            destination_name: Some("Oficina".to_string()),
            recommended_route_id: Some("gm-rec".to_string()),
            recommended_polyline: Some(rec_poly.clone()),
            recommended_duration_s: Some(360),
            actual_duration_s: 210,
            deviated: None,
            started_at_ms: Some(1_000),
            ended_at_ms: Some(211_000),
            points: ridden_points,
        };

        let (resp, _trip) = store.record_trip(&req, None).await.unwrap();
        assert!(resp.learned_shortcut_extracted);
        assert!(resp.corridor_cells_updated > 0);

        // Query a similar origin/destination slightly offset
        let (matches, _) = store
            .find_matching_shortcuts(
                &Point::new(-74.081, 4.6505),
                &Point::new(-74.059, 4.6502),
                colombia_hour_from_ms(211_000),
                None,
            )
            .await;
        assert!(!matches.is_empty());
        assert!(!matches[0].via_waypoints.is_empty());

        // Compare two routes with identical 300s base duration:
        // Route A: residential with 5 turns and slow traffic
        // Route B: main avenue with 1 turn, clear traffic, following the learned corridor
        let route_a = RouteBundle {
            schema_version: 1,
            route_id: "slow-res".to_string(),
            provider: "amap".to_string(),
            coordinate_system: "GCJ-02".to_string(),
            generated_at_ms: 0,
            total_distance_m: 2500.0,
            total_duration_s: 300,
            polyline: rec_poly,
            maneuvers: vec![
                Maneuver { id: 1, maneuver_type: "left".into(), route_offset_m: 300.0, road_name: "Calle 12".into(), instruction: "".into(), roundabout_exit: 0 },
                Maneuver { id: 2, maneuver_type: "sharp_right".into(), route_offset_m: 700.0, road_name: "Pasaje".into(), instruction: "".into(), roundabout_exit: 0 },
                Maneuver { id: 3, maneuver_type: "left".into(), route_offset_m: 1200.0, road_name: "Calle 14".into(), instruction: "".into(), roundabout_exit: 0 },
                Maneuver { id: 4, maneuver_type: "u_turn_left".into(), route_offset_m: 1800.0, road_name: "Calle 15".into(), instruction: "".into(), roundabout_exit: 0 },
            ],
            traffic: vec![TrafficSegment { start_offset_m: 0.0, end_offset_m: 2500.0, level: "congested".into() }],
        };
        let route_b = RouteBundle {
            schema_version: 1,
            route_id: "fast-art".to_string(),
            provider: "amap".to_string(),
            coordinate_system: "GCJ-02".to_string(),
            generated_at_ms: 0,
            total_distance_m: 2600.0,
            total_duration_s: 300,
            polyline: vec![
                Point::new(-74.080, 4.650),
                Point::new(-74.075, 4.655),
                Point::new(-74.068, 4.656),
                Point::new(-74.060, 4.650),
            ],
            maneuvers: vec![
                Maneuver { id: 1, maneuver_type: "continue".into(), route_offset_m: 2200.0, road_name: "Avenida Boyacá".into(), instruction: "".into(), roundabout_exit: 0 },
                Maneuver { id: 2, maneuver_type: "right".into(), route_offset_m: 2600.0, road_name: "Calle 85".into(), instruction: "".into(), roundabout_exit: 0 },
            ],
            traffic: vec![TrafficSegment { start_offset_m: 0.0, end_offset_m: 2600.0, level: "free_flow".into() }],
        };

        let snapshot = store.snapshot().await;
        let scored_a = score_single_route(&route_a, false, &snapshot.corridors, &[]);
        let scored_b = score_single_route(&route_b, true, &snapshot.corridors, &[]);
        assert!(scored_b.effective_cost_s < scored_a.effective_cost_s);

        // Also verify sub-corridor matching and synthesized learned route generation
        let (sub_matches, _) = store
            .find_matching_shortcuts(
                &Point::new(-74.0752, 4.6548),
                &Point::new(-74.0605, 4.6503),
                colombia_hour_from_ms(211_000),
                None,
            )
            .await;
        assert!(!sub_matches.is_empty());
        let synth = synthesize_learned_route_bundle(
            &sub_matches[0],
            &Point::new(-74.0752, 4.6548),
            &Point::new(-74.0605, 4.6503),
        )
        .unwrap();
        assert!(synth.route_id.starts_with("learned-"));
        assert!(synth.polyline.len() >= 2);
        assert_eq!(synth.maneuvers.last().unwrap().maneuver_type, "arrive");

        let _ = std::fs::remove_file(&temp_path);
    }

    #[tokio::test]
    async fn cache_respects_ttl_and_max_age() {
        let cache = TtlCache::new(16);
        cache
            .insert("k1".to_string(), "v1".to_string(), Duration::from_secs(60))
            .await;
        assert_eq!(cache.get("k1").await.as_deref(), Some("v1"));
        assert_eq!(
            cache
                .get_within_age("k1", Some(Duration::from_secs(30)))
                .await
                .as_deref(),
            Some("v1")
        );
        assert!(
            cache
                .get_within_age("k1", Some(Duration::from_nanos(1)))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn cache_evicts_least_recently_used_entry() {
        let cache = TtlCache::new(8);
        for i in 0..8 {
            cache
                .insert(format!("k{i}"), i, Duration::from_secs(60))
                .await;
        }
        // Touch k0 so it becomes MRU while k1 remains LRU.
        assert_eq!(cache.get("k0").await, Some(0));
        cache.insert("k8".to_string(), 8, Duration::from_secs(60)).await;
        assert_eq!(cache.get("k0").await, Some(0));
        assert_eq!(cache.get("k1").await, None);
        assert_eq!(cache.get("k8").await, Some(8));
    }

    #[tokio::test]
    async fn http_endpoints_record_and_serve_learned_routes() {
        let temp_dir = std::env::temp_dir().join(format!(
            "moto_http_test_{}",
            current_epoch_ms()
        ));
        let temp_path = temp_dir.join("learned.json");
        let tiles_dir = temp_dir.join("tiles");
        let _ = std::fs::remove_dir_all(&temp_dir);

        let storage = Arc::new(AppStorage::open(None, temp_dir.clone()).await.unwrap());
        let auth = AuthService::init(&storage).await.unwrap();
        let state = Arc::new(AppState {
            http_client: reqwest::Client::new(),
            google_cfg: None,
            mapbox_token: String::new(),
            llm_cfg: None,
            apk_path: PathBuf::from("nonexistent.apk"),
            places_cache: Arc::new(TtlCache::new(64)),
            routes_cache: Arc::new(TtlCache::new(64)),
            active_route_cache: Arc::new(TtlCache::new(64)),
            route_cache_ttl: Duration::from_secs(300),
            traffic_refresh_ttl: Duration::from_secs(300),
            memory: Arc::new(RouteMemoryStore::load_or_new(temp_path.clone())),
            map_tiles: Arc::new(MapTileManager::new(tiles_dir.clone())),
            storage,
            auth,
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let health: serde_json::Value = client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["capabilities"]["learned_routes"], true);
        assert_eq!(health["capabilities"]["surrounding_map"], true);
        assert_eq!(health["capabilities"]["map_city_search"], true);
        assert_eq!(health["map_source"]["enabled"], true);
        assert!(health["map_source"]["provider"].as_str().is_some());

        // Pre-seed a tile on disk and verify /v1/map/tiles/15/{x}/{y} serves & validates strictly
        std::fs::create_dir_all(&tiles_dir).unwrap();
        std::fs::write(
            tiles_dir.join("15-27044-12792.json"),
            r#"{"schema_version":1,"coordinate_system":"GCJ-02","tile":{"z":15,"x":27044,"y":12792},"roads":[],"buildings":[],"source":{"provider":"test","licence":"ODbL-1.0","attribution_url":"https://www.openstreetmap.org/copyright","retrieved_at":"2026-11-28T00:00:00Z"}}"#,
        )
        .unwrap();
        let tile_ok = client
            .get(format!("{base}/v1/map/tiles/15/27044/12792"))
            .send()
            .await
            .unwrap();
        assert_eq!(tile_ok.status(), StatusCode::OK);
        assert!(tile_ok
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("application/json"));
        let tile_bad_zoom = client
            .get(format!("{base}/v1/map/tiles/14/27044/12792"))
            .send()
            .await
            .unwrap();
        assert_eq!(tile_bad_zoom.status(), StatusCode::BAD_REQUEST);
        let tile_bad_query = client
            .get(format!("{base}/v1/map/tiles/15/27044/12792?url=evil"))
            .send()
            .await
            .unwrap();
        assert_eq!(tile_bad_query.status(), StatusCode::BAD_REQUEST);
        let city_bad_kw = client
            .get(format!("{base}/v1/map/cities?keywords=a"))
            .send()
            .await
            .unwrap();
        assert_eq!(city_bad_kw.status(), StatusCode::BAD_REQUEST);

        let trip_body = serde_json::json!({
            "origin": { "coordinate_system": "WGS84", "longitude_deg": -74.080, "latitude_deg": 4.650 },
            "destination": { "coordinate_system": "WGS84", "longitude_deg": -74.060, "latitude_deg": 4.650 },
            "destination_name": "Trabajo",
            "actual_duration_s": 240,
            "deviated": true,
            "points": [
                { "longitude_deg": -74.080, "latitude_deg": 4.650, "speed_mps": 11.0, "timestamp_ms": 1000 },
                { "longitude_deg": -74.075, "latitude_deg": 4.654, "speed_mps": 13.0, "timestamp_ms": 45000 },
                { "longitude_deg": -74.068, "latitude_deg": 4.655, "speed_mps": 14.0, "timestamp_ms": 95000 },
                { "longitude_deg": -74.060, "latitude_deg": 4.650, "speed_mps": 12.0, "timestamp_ms": 150000 }
            ]
        });
        let rec_resp = client
            .post(format!("{base}/v1/trips/record"))
            .json(&trip_body)
            .send()
            .await
            .unwrap();
        assert_eq!(rec_resp.status(), StatusCode::OK);
        let rec_json: serde_json::Value = rec_resp.json().await.unwrap();
        assert_eq!(rec_json["status"], "ok");

        let learned: serde_json::Value = client
            .get(format!("{base}/v1/trips/learned"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(learned["trips_count"], 1);

        // Even with no external route provider configured, /v1/route-options serves the learned route!
        let opts_body = serde_json::json!({
            "protocol_version": 1,
            "request_id": 42,
            "origin": { "coordinate_system": "WGS84", "longitude_deg": -74.0802, "latitude_deg": 4.6501 },
            "destination": { "coordinate_system": "WGS84", "longitude_deg": -74.0601, "latitude_deg": 4.6502 },
            "is_reroute": false
        });
        let opts_resp = client
            .post(format!("{base}/v1/route-options"))
            .json(&opts_body)
            .send()
            .await
            .unwrap();
        assert_eq!(opts_resp.status(), StatusCode::OK);
        let opts_json: serde_json::Value = opts_resp.json().await.unwrap();
        assert_eq!(opts_json["request_id"], 42);
        let route_id = opts_json["routes"][0]["route_id"].as_str().unwrap().to_string();
        assert!(route_id.starts_with("learned-"));

        // Traffic refresh request with previous_route_id hits active_route_cache (0 external API calls)
        let refresh_body = serde_json::json!({
            "protocol_version": 1,
            "request_id": 43,
            "origin": { "coordinate_system": "WGS84", "longitude_deg": -74.0802, "latitude_deg": 4.6501 },
            "destination": { "coordinate_system": "WGS84", "longitude_deg": -74.0601, "latitude_deg": 4.6502 },
            "is_reroute": false,
            "previous_route_id": route_id
        });
        let refresh_resp = client
            .post(format!("{base}/v1/routes"))
            .json(&refresh_body)
            .send()
            .await
            .unwrap();
        assert_eq!(refresh_resp.status(), StatusCode::OK);
        let refresh_json: serde_json::Value = refresh_resp.json().await.unwrap();
        assert_eq!(refresh_json["route"]["route_id"], route_id);

        // Invalid route request returns structured JSON failure envelope
        let bad_opts = client
            .post(format!("{base}/v1/route-options"))
            .json(&serde_json::json!({
                "protocol_version": 1,
                "request_id": 99,
                "origin": { "longitude_deg": 999.0, "latitude_deg": 4.65 },
                "destination": { "longitude_deg": -74.06, "latitude_deg": 4.65 }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_opts.status(), StatusCode::BAD_REQUEST);
        let bad_json: serde_json::Value = bad_opts.json().await.unwrap();
        assert_eq!(bad_json["error"]["code"], "INVALID_REQUEST");
        assert_eq!(bad_json["request_id"], 99);

        server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn origin_anchoring_eliminates_off_route_gap() {
        let road_start = Point::new(-74.0500, 4.6800);
        let road_end = Point::new(-74.0500, 4.6850);
        let parked_indoors = Point::new(-74.05045, 4.6800); // ~50m west of road centerline

        let bundle = RouteBundle {
            schema_version: 1,
            route_id: "gm-abc".to_string(),
            provider: "amap".to_string(),
            coordinate_system: "GCJ-02".to_string(),
            generated_at_ms: 1,
            total_distance_m: 556.0,
            total_duration_s: 60,
            polyline: vec![road_start, road_end],
            maneuvers: vec![
                Maneuver {
                    id: 1,
                    maneuver_type: "continue".to_string(),
                    route_offset_m: 0.0,
                    road_name: "Cra 15".to_string(),
                    instruction: "Continúa por Cra 15".to_string(),
                    roundabout_exit: 0,
                },
                Maneuver {
                    id: 2,
                    maneuver_type: "right".to_string(),
                    route_offset_m: 556.0,
                    road_name: "Calle 85".to_string(),
                    instruction: "Gira a la derecha".to_string(),
                    roundabout_exit: 0,
                },
            ],
            traffic: vec![TrafficSegment {
                start_offset_m: 0.0,
                end_offset_m: 556.0,
                level: "slow".to_string(),
            }],
        };

        let anchored = anchor_route_to_origin(bundle, &parked_indoors);
        assert!(min_distance_to_polyline_m(&parked_indoors, &anchored.polyline) < 1.0);
        assert_eq!(anchored.polyline.len(), 3);
        assert!(anchored.total_distance_m > 595.0);
        assert_eq!(anchored.maneuvers[0].route_offset_m, 0.0);
        assert!(anchored.maneuvers[1].route_offset_m > 595.0);
        assert_eq!(anchored.traffic.len(), 2);
        assert_eq!(anchored.traffic[0].start_offset_m, 0.0);
        assert!(anchored.route_id.starts_with("gm-abc-"));
    }

    #[tokio::test]
    async fn google_oauth_flow_favorites_crud_and_user_isolation() {
        use crate::auth::{s256_challenge, GoogleOAuthConfig, TokenSigner};

        let temp_dir = std::env::temp_dir().join(format!(
            "moto_auth_fav_test_{}",
            current_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        // Mock Google OAuth server (token + tokeninfo + userinfo)
        let mock_google = Router::new()
            .route(
                "/token",
                post(|axum::Form(form): axum::Form<HashMap<String, String>>| async move {
                    let code = form.get("code").map(String::as_str).unwrap_or("");
                    let id_token = match code {
                        "code-alice" => "idtok-alice",
                        "code-bob" => "idtok-bob",
                        _ => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({}))),
                    };
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": format!("acc-{code}"),
                            "id_token": id_token,
                        })),
                    )
                }),
            )
            .route(
                "/tokeninfo",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let tok = q.get("id_token").map(String::as_str).unwrap_or("");
                    match tok {
                        "idtok-alice" => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "sub": "google-sub-alice",
                                "aud": "test-client-id",
                                "email": "alice@gmail.com",
                                "email_verified": "true",
                                "name": "Alice Rider",
                                "picture": "https://example.com/alice.png"
                            })),
                        ),
                        "idtok-bob" => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "sub": "google-sub-bob",
                                "aud": "test-client-id",
                                "email": "bob@gmail.com",
                                "email_verified": true,
                                "name": "Bob Rider"
                            })),
                        ),
                        _ => (StatusCode::BAD_REQUEST, Json(serde_json::json!({}))),
                    }
                }),
            );
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_google).await;
        });

        let storage = Arc::new(AppStorage::open(None, temp_dir.clone()).await.unwrap());
        let secret = storage.get_or_init_auth_secret().await.unwrap();
        let auth = AuthService {
            google: Some(GoogleOAuthConfig {
                client_id: "test-client-id".to_string(),
                client_secret: "test-client-secret".to_string(),
                redirect_uri: Some("http://localhost/v1/auth/google/callback".to_string()),
                allowed_emails: Default::default(),
                auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
                token_endpoint: format!("http://{mock_addr}/token"),
                tokeninfo_endpoint: format!("http://{mock_addr}/tokeninfo"),
                userinfo_endpoint: format!("http://{mock_addr}/userinfo"),
            }),
            signer: TokenSigner::new(&secret),
            pending_states: Arc::new(TtlCache::new(32)),
            pending_tickets: Arc::new(TtlCache::new(32)),
        };

        let state = Arc::new(AppState {
            http_client: reqwest::Client::new(),
            google_cfg: None,
            mapbox_token: String::new(),
            llm_cfg: None,
            apk_path: PathBuf::from("nonexistent.apk"),
            places_cache: Arc::new(TtlCache::new(16)),
            routes_cache: Arc::new(TtlCache::new(16)),
            active_route_cache: Arc::new(TtlCache::new(16)),
            route_cache_ttl: Duration::from_secs(300),
            traffic_refresh_ttl: Duration::from_secs(300),
            memory: Arc::new(RouteMemoryStore::load_or_new(temp_dir.join("learned.json"))),
            map_tiles: Arc::new(MapTileManager::new(temp_dir.join("tiles"))),
            storage: storage.clone(),
            auth,
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let base = format!("http://{addr}");
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. Unauthenticated /v1/favorites must be rejected
        let unauth = no_redirect.get(format!("{base}/v1/favorites")).send().await.unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Helper to execute full OAuth PKCE start -> callback -> exchange
        async fn login_as(
            client: &reqwest::Client,
            base: &str,
            code: &str,
            verifier: &str,
            platform: &str,
        ) -> (String, String) {
            let challenge = s256_challenge(verifier);
            let start_resp = client
                .get(format!(
                    "{base}/v1/auth/google/start?app_redirect=motogps://auth/callback&code_challenge={challenge}&code_challenge_method=S256&platform={platform}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(start_resp.status(), StatusCode::TEMPORARY_REDIRECT);
            let loc = start_resp.headers().get(header::LOCATION).unwrap().to_str().unwrap();
            let parsed_google = url::Url::parse(loc).unwrap();
            let oauth_state = parsed_google
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .to_string();

            let cb_resp = client
                .get(format!(
                    "{base}/v1/auth/google/callback?state={oauth_state}&code={code}"
                ))
                .send()
                .await
                .unwrap();

            let ticket = if platform == "android" {
                assert_eq!(cb_resp.status(), StatusCode::OK);
                let html = cb_resp.text().await.unwrap();
                let marker = "motogps://auth/callback?ticket=";
                let start = html.find(marker).unwrap() + marker.len();
                let end = html[start..].find('"').unwrap() + start;
                html[start..end].to_string()
            } else {
                assert_eq!(cb_resp.status(), StatusCode::TEMPORARY_REDIRECT);
                let cb_loc = cb_resp.headers().get(header::LOCATION).unwrap().to_str().unwrap();
                cb_loc.split("ticket=").nth(1).unwrap().to_string()
            };

            let ex_resp = client
                .post(format!("{base}/v1/auth/exchange"))
                .json(&serde_json::json!({
                    "ticket": ticket,
                    "code_verifier": verifier,
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(ex_resp.status(), StatusCode::OK);
            let ex_json: serde_json::Value = ex_resp.json().await.unwrap();
            (
                ex_json["access_token"].as_str().unwrap().to_string(),
                ex_json["user"]["id"].as_str().unwrap().to_string(),
            )
        }

        let alice_verifier = "alice_pkce_verifier_string_with_sufficient_length_123456";
        let bob_verifier = "bob_pkce_verifier_string_with_sufficient_length_12345678";
        let (alice_token, alice_id) = login_as(&no_redirect, &base, "code-alice", alice_verifier, "ios").await;
        let (bob_token, bob_id) = login_as(&no_redirect, &base, "code-bob", bob_verifier, "android").await;
        assert_ne!(alice_id, bob_id);

        // 3. Verify /v1/auth/me returns Alice's profile
        let me_resp = no_redirect
            .get(format!("{base}/v1/auth/me"))
            .bearer_auth(&alice_token)
            .send()
            .await
            .unwrap();
        assert_eq!(me_resp.status(), StatusCode::OK);
        let me_json: serde_json::Value = me_resp.json().await.unwrap();
        assert_eq!(me_json["user"]["email"], "alice@gmail.com");

        // 4. Alice creates favorite, updates it, Bob cannot see or delete it
        let create_resp = no_redirect
            .post(format!("{base}/v1/favorites"))
            .bearer_auth(&alice_token)
            .json(&serde_json::json!({
                "label": "Casa",
                "icon": "home",
                "place_id": "ChIJHome1",
                "place_name": "Calle 85 # 11-20",
                "address": "Calle 85 # 11-20, Bogotá",
                "city": "Bogotá",
                "location": { "coordinate_system": "WGS84", "longitude_deg": -74.0528, "latitude_deg": 4.6667 }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created_json: serde_json::Value = create_resp.json().await.unwrap();
        let fav_id = created_json["favorite"]["id"].as_str().unwrap().to_string();

        // Bob's list must be empty; Bob deleting Alice's favorite must 404
        let bob_list: serde_json::Value = no_redirect
            .get(format!("{base}/v1/favorites"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bob_list["favorites"].as_array().unwrap().len(), 0);

        let bob_del = no_redirect
            .delete(format!("{base}/v1/favorites/{fav_id}"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .unwrap();
        assert_eq!(bob_del.status(), StatusCode::NOT_FOUND);

        // Alice updates label and reads back
        let patch_resp = no_redirect
            .patch(format!("{base}/v1/favorites/{fav_id}"))
            .bearer_auth(&alice_token)
            .json(&serde_json::json!({ "label": "Apartamento", "icon": "heart" }))
            .send()
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::OK);
        let patch_json: serde_json::Value = patch_resp.json().await.unwrap();
        assert_eq!(patch_json["favorite"]["label"], "Apartamento");
        assert_eq!(patch_json["favorite"]["icon"], "heart");

        // Re-login as Alice returns SAME user id and persists favorites even across reinstall
        let (alice_token_2, alice_id_2) =
            login_as(&no_redirect, &base, "code-alice", "alice_reinstalled_verifier_with_enough_length_9876", "ios").await;
        assert_eq!(alice_id, alice_id_2);
        let alice_list: serde_json::Value = no_redirect
            .get(format!("{base}/v1/favorites"))
            .bearer_auth(&alice_token_2)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(alice_list["favorites"].as_array().unwrap().len(), 1);
        assert_eq!(alice_list["favorites"][0]["label"], "Apartamento");

        // User-scoped learned trips: Alice records a trip, Bob doesn't see it
        let trip_body = serde_json::json!({
            "origin": { "coordinate_system": "WGS84", "longitude_deg": -74.080, "latitude_deg": 4.650 },
            "destination": { "coordinate_system": "WGS84", "longitude_deg": -74.060, "latitude_deg": 4.650 },
            "destination_name": "Casa Alice",
            "actual_duration_s": 240,
            "deviated": true,
            "points": [
                { "longitude_deg": -74.080, "latitude_deg": 4.650, "speed_mps": 11.0, "timestamp_ms": 1000 },
                { "longitude_deg": -74.075, "latitude_deg": 4.654, "speed_mps": 13.0, "timestamp_ms": 45000 },
                { "longitude_deg": -74.068, "latitude_deg": 4.655, "speed_mps": 14.0, "timestamp_ms": 95000 },
                { "longitude_deg": -74.060, "latitude_deg": 4.650, "speed_mps": 12.0, "timestamp_ms": 150000 }
            ]
        });
        assert_eq!(
            no_redirect
                .post(format!("{base}/v1/trips/record"))
                .bearer_auth(&alice_token_2)
                .json(&trip_body)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let alice_trips: serde_json::Value = no_redirect
            .get(format!("{base}/v1/trips/learned"))
            .bearer_auth(&alice_token_2)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(alice_trips["trips_count"], 1);
        let bob_trips: serde_json::Value = no_redirect
            .get(format!("{base}/v1/trips/learned"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bob_trips["trips_count"], 0);

        // Delete Alice's favorite
        assert_eq!(
            no_redirect
                .delete(format!("{base}/v1/favorites/{fav_id}"))
                .bearer_auth(&alice_token_2)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        server.abort();
        mock_server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn token_signer_and_storage_validation_guards() {
        use crate::auth::TokenSigner;

        let signer = TokenSigner::new(b"0123456789abcdef0123456789abcdef");
        let (tok, _) = signer.sign_user("usr_123").unwrap();
        assert_eq!(signer.verify(&tok).unwrap().sub, "usr_123");

        // Tamper last character
        let mut bad_tok = tok.clone();
        bad_tok.pop();
        bad_tok.push(if tok.ends_with('A') { 'B' } else { 'A' });
        assert!(signer.verify(&bad_tok).is_none());

        // Different key fails
        let other = TokenSigner::new(b"fedcba9876543210fedcba9876543210");
        assert!(other.verify(&tok).is_none());

        // Storage validation + idempotent place_id upsert
        let temp_dir = std::env::temp_dir().join(format!(
            "moto_storage_val_test_{}",
            current_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let storage = AppStorage::open(None, temp_dir.clone()).await.unwrap();
        let user = storage
            .upsert_google_user("sub_1", "Rider@Gmail.com", "Stiven", None)
            .await
            .unwrap();
        assert_eq!(user.email, "rider@gmail.com");

        let bad_label = storage
            .create_favorite(
                &user.id,
                CreateFavoriteRequest {
                    label: "   ".to_string(),
                    icon: None,
                    place_id: None,
                    place_name: "Lugar".to_string(),
                    address: None,
                    city: None,
                    district: None,
                    display_area: None,
                    location: Point::new(-74.05, 4.66),
                    sort_order: None,
                },
            )
            .await;
        assert!(matches!(bad_label, Err(StorageError::InvalidInput(_))));

        let (fav1, created1) = storage
            .create_favorite(
                &user.id,
                CreateFavoriteRequest {
                    label: "Casa".to_string(),
                    icon: Some("home".to_string()),
                    place_id: Some("place_home".to_string()),
                    place_name: "Calle 80".to_string(),
                    address: Some("Calle 80 #10".to_string()),
                    city: Some("Bogotá".to_string()),
                    district: None,
                    display_area: None,
                    location: Point::new(-74.05, 4.66),
                    sort_order: None,
                },
            )
            .await
            .unwrap();
        assert!(created1);

        // Upsert same place_id updates instead of duplicating
        let (fav2, created2) = storage
            .create_favorite(
                &user.id,
                CreateFavoriteRequest {
                    label: "Mi Casa".to_string(),
                    icon: Some("heart".to_string()),
                    place_id: Some("place_home".to_string()),
                    place_name: "Calle 80".to_string(),
                    address: None,
                    city: None,
                    district: None,
                    display_area: None,
                    location: Point::new(-74.05, 4.66),
                    sort_order: None,
                },
            )
            .await
            .unwrap();
        assert!(!created2);
        assert_eq!(fav1.id, fav2.id);
        assert_eq!(fav2.label, "Mi Casa");
        assert_eq!(storage.list_favorites(&user.id).await.unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
