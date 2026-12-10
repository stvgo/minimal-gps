use crate::{
    cache::quantize_coord,
    geo::{
        bearing_bucket, bearing_deg, cumulative_distances_m, fnv1a_64_hex,
        min_distance_to_polyline_m, point_distance_m, polyline_length_m, polyline_overlap_ratio,
        rdp_simplify,
    },
    llm_advisor::TripCandidateSummary,
    models::{
        truncate_utf8_bytes, Maneuver, Point, RecordTripRequest, RecordTripResponse, RouteBundle,
        TrafficSegment, MAX_BLE_INSTRUCTION_BYTES, MAX_BLE_ROAD_NAME_BYTES,
    },
    storage::AppStorage,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::RwLock;

const MAX_LEARNED_TRIPS: usize = 250;
const MAX_CORRIDOR_CELLS: usize = 8_000;
const CELL_GRID_DEG: f64 = 0.0012; // ~133 m

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LearnedTrip {
    pub id: String,
    pub origin: Point,
    pub destination: Point,
    pub destination_name: String,
    pub recorded_at_ms: u64,
    pub hour_colombia: u8,
    pub actual_duration_s: u32,
    pub recommended_duration_s: Option<u32>,
    pub distance_m: f64,
    pub avg_speed_mps: f64,
    pub deviated: bool,
    pub simplified_polyline: Vec<Point>,
    pub via_waypoints: Vec<Point>,
    pub corridor_summary: String,
    pub preference_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CorridorCell {
    pub avg_speed_mps: f64,
    pub sample_count: u32,
    pub preference_weight: f64,
    pub avoidance_count: u32,
    pub last_seen_ms: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct LearnedMemoryData {
    pub trips: Vec<LearnedTrip>,
    pub corridors: HashMap<String, CorridorCell>,
}

#[derive(Clone, Debug)]
pub struct MatchedLearnedShortcut {
    pub trip: LearnedTrip,
    pub via_waypoints: Vec<Point>,
    pub sub_polyline: Vec<Point>,
    pub similarity_score: f64,
    #[allow(dead_code)]
    pub origin_dist_m: u32,
    #[allow(dead_code)]
    pub dest_dist_m: u32,
    pub is_exact_trip_match: bool,
}

#[derive(Clone, Debug)]
pub struct ScoredRoute {
    pub bundle: RouteBundle,
    pub effective_cost_s: f64,
    pub arterial_bonus_s: f64,
    pub turn_penalty_s: f64,
    pub traffic_penalty_s: f64,
    pub learned_credit_s: f64,
    pub is_learned_variant: bool,
}

pub struct RouteMemoryStore {
    storage_path: PathBuf,
    db_storage: Option<Arc<AppStorage>>,
    data: RwLock<LearnedMemoryData>,
}

impl RouteMemoryStore {
    #[allow(dead_code)]
    pub fn load_or_new(storage_path: PathBuf) -> Self {
        let data = load_from_disk(&storage_path).unwrap_or_default();
        tracing::info!(
            "Loaded route memory from {}: {} trips, {} corridor cells",
            storage_path.display(),
            data.trips.len(),
            data.corridors.len()
        );
        Self {
            storage_path,
            db_storage: None,
            data: RwLock::new(data),
        }
    }

    pub async fn load_with_storage(storage_path: PathBuf, storage: Arc<AppStorage>) -> Self {
        let disk_data = load_from_disk(&storage_path);
        let db_data = if storage.is_postgres() {
            storage
                .load_kv("learned_routes_v1")
                .await
                .ok()
                .flatten()
                .and_then(|json| serde_json::from_str::<LearnedMemoryData>(&json).ok())
        } else {
            None
        };
        let data = match (db_data, disk_data) {
            (Some(db), Some(disk)) => {
                if db.trips.len() >= disk.trips.len() { db } else { disk }
            }
            (Some(db), None) => db,
            (None, Some(disk)) => disk,
            (None, None) => LearnedMemoryData::default(),
        };
        tracing::info!(
            "Loaded route memory ({}): {} trips, {} corridor cells",
            storage.backend_name(),
            data.trips.len(),
            data.corridors.len()
        );
        Self {
            storage_path,
            db_storage: if storage.is_postgres() { Some(storage) } else { None },
            data: RwLock::new(data),
        }
    }

    pub async fn stats(&self) -> (usize, usize) {
        let guard = self.data.read().await;
        (guard.trips.len(), guard.corridors.len())
    }

    #[allow(dead_code)]
    pub async fn snapshot(&self) -> LearnedMemoryData {
        self.data.read().await.clone()
    }

    pub async fn trips_for_user(&self, user_id: Option<&str>) -> Vec<LearnedTrip> {
        let guard = self.data.read().await;
        guard
            .trips
            .iter()
            .filter(|t| trip_visible_to_user(t.user_id.as_deref(), user_id))
            .cloned()
            .collect()
    }

    async fn persist_memory(&self, data: &LearnedMemoryData) {
        if let Err(e) = save_to_disk(&self.storage_path, data) {
            tracing::warn!("Could not persist learned routes to disk: {}", e);
        }
        if let Some(ref db) = self.db_storage {
            if let Ok(json) = serde_json::to_string(data) {
                if let Err(e) = db.save_kv("learned_routes_v1", &json).await {
                    tracing::warn!("Could not persist learned routes to DB: {}", e);
                }
            }
        }
    }

    pub async fn update_trip_summary(&self, trip_id: &str, summary: String) {
        let snapshot_to_save = {
            let mut guard = self.data.write().await;
            if let Some(trip) = guard.trips.iter_mut().find(|t| t.id == trip_id) {
                trip.corridor_summary = summary;
                Some(guard.clone())
            } else {
                None
            }
        };
        if let Some(data) = snapshot_to_save {
            self.persist_memory(&data).await;
        }
    }

    pub async fn record_trip(
        &self,
        req: &RecordTripRequest,
        user_id: Option<&str>,
    ) -> Result<(RecordTripResponse, LearnedTrip), String> {
        let mut raw_points: Vec<Point> = Vec::with_capacity(req.points.len());
        let mut seg_speeds: Vec<f64> = Vec::with_capacity(req.points.len());

        for (idx, tp) in req.points.iter().enumerate() {
            let pt = Point::new(tp.longitude_deg, tp.latitude_deg);
            if !pt.is_valid() {
                continue;
            }
            if let Some(prev) = raw_points.last() {
                let dist = point_distance_m(prev, &pt);
                if dist < 8.0 {
                    continue;
                }
                let speed = if let Some(s) = tp.speed_mps.filter(|s| s.is_finite() && *s >= 0.5 && *s <= 45.0) {
                    s as f64
                } else if let (Some(t_curr), Some(t_prev)) = (
                    tp.timestamp_ms,
                    req.points.get(idx.saturating_sub(1)).and_then(|p| p.timestamp_ms),
                ) {
                    let dt = (t_curr.saturating_sub(t_prev)) as f64 / 1000.0;
                    if dt > 0.2 {
                        (dist / dt).clamp(1.0, 45.0)
                    } else {
                        9.5
                    }
                } else {
                    9.5
                };
                seg_speeds.push(speed);
            }
            raw_points.push(pt);
        }

        if raw_points.len() < 3 {
            return Err("At least 3 valid GPS points (>= 8 m apart) are required".to_string());
        }

        let distance_m = polyline_length_m(&raw_points);
        if distance_m < 100.0 {
            return Err("Trip distance too short (< 100 m) to learn".to_string());
        }

        let actual_duration_s = req.actual_duration_s.max(1);
        let avg_speed_mps = (distance_m / actual_duration_s as f64).clamp(1.0, 42.0);
        let simplified = rdp_simplify(&raw_points, 15.0, 160);

        let rec_poly = req.recommended_polyline.as_deref().unwrap_or(&[]);
        let (computed_deviated, via_waypoints) =
            extract_shortcut_waypoints(&simplified, rec_poly);
        let deviated = req.deviated.unwrap_or(computed_deviated);

        let now_ms = req.ended_at_ms.unwrap_or_else(current_epoch_ms);
        let hour_colombia = colombia_hour_from_ms(now_ms);
        let dest_name = req
            .destination_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Destino guardado")
            .to_string();

        let trip_id = req.trip_id.clone().unwrap_or_else(|| {
            let sig = format!(
                "{:.4},{:.4}->{:.4},{:.4}#{}",
                req.origin.latitude_deg,
                req.origin.longitude_deg,
                req.destination.latitude_deg,
                req.destination.longitude_deg,
                now_ms
            );
            format!("trip-{}", &fnv1a_64_hex(&sig)[..12])
        });

        let summary = if deviated {
            format!(
                "Atajo propio hacia {} ({:.1} km, {} min)",
                dest_name,
                distance_m / 1000.0,
                (actual_duration_s + 30) / 60
            )
        } else {
            format!(
                "Ruta habitual hacia {} ({:.1} km, {} min)",
                dest_name,
                distance_m / 1000.0,
                (actual_duration_s + 30) / 60
            )
        };

        let mut guard = self.data.write().await;

        // 1. Update directional CorridorGraph cells along ridden trace
        let mut updated_cells = 0usize;
        for (idx, win) in raw_points.windows(2).enumerate() {
            let speed = seg_speeds.get(idx).copied().unwrap_or(avg_speed_mps);
            let is_off_rec = !rec_poly.is_empty()
                && min_distance_to_polyline_m(&win[1], rec_poly) > 35.0;
            let key = corridor_cell_key(&win[0], &win[1]);
            let bonus_pref = if is_off_rec { 2.0 } else { 1.0 };

            let cell = guard.corridors.entry(key).or_insert_with(|| CorridorCell {
                avg_speed_mps: speed,
                sample_count: 0,
                preference_weight: 0.0,
                avoidance_count: 0,
                last_seen_ms: now_ms,
            });
            let n = cell.sample_count as f64;
            cell.avg_speed_mps = (cell.avg_speed_mps * n + speed) / (n + 1.0);
            cell.sample_count = cell.sample_count.saturating_add(1);
            cell.preference_weight = (cell.preference_weight + bonus_pref).min(50.0);
            cell.last_seen_ms = now_ms;
            updated_cells += 1;
        }

        // 2. Penalize avoided segments from the recommended route where rider diverted
        if rec_poly.len() >= 2 {
            for win in rec_poly.windows(2) {
                let d0 = min_distance_to_polyline_m(&win[0], &simplified);
                let d1 = min_distance_to_polyline_m(&win[1], &simplified);
                if d0 > 45.0 && d1 > 45.0 {
                    let key = corridor_cell_key(&win[0], &win[1]);
                    let cell = guard.corridors.entry(key).or_insert_with(|| CorridorCell {
                        avg_speed_mps: 6.5,
                        sample_count: 0,
                        preference_weight: 0.0,
                        avoidance_count: 0,
                        last_seen_ms: now_ms,
                    });
                    cell.avoidance_count = cell.avoidance_count.saturating_add(1);
                    cell.last_seen_ms = now_ms;
                }
            }
        }

        prune_corridors_if_needed(&mut guard.corridors);

        // 3. Merge or insert LearnedTrip (scoped to user_id when present)
        let stored_trip = if let Some(existing) = guard.trips.iter_mut().find(|t| {
            t.user_id.as_deref() == user_id
                && point_distance_m(&t.origin, &req.origin) <= 220.0
                && point_distance_m(&t.destination, &req.destination) <= 220.0
                && polyline_overlap_ratio(&t.simplified_polyline, &simplified, 65.0) >= 0.65
        }) {
            let count = existing.preference_count as f64;
            existing.actual_duration_s = ((existing.actual_duration_s as f64 * count
                + actual_duration_s as f64)
                / (count + 1.0))
                .round() as u32;
            existing.avg_speed_mps =
                (existing.avg_speed_mps * count + avg_speed_mps) / (count + 1.0);
            existing.preference_count = existing.preference_count.saturating_add(1);
            existing.recorded_at_ms = now_ms;
            if deviated {
                existing.deviated = true;
                if !via_waypoints.is_empty() {
                    existing.via_waypoints = via_waypoints.clone();
                }
                existing.simplified_polyline = simplified;
            }
            if !dest_name.is_empty() && dest_name != "Destino guardado" {
                existing.destination_name = dest_name;
            }
            existing.clone()
        } else {
            let new_trip = LearnedTrip {
                id: trip_id.clone(),
                origin: req.origin.clone(),
                destination: req.destination.clone(),
                destination_name: dest_name,
                recorded_at_ms: now_ms,
                hour_colombia,
                actual_duration_s,
                recommended_duration_s: req.recommended_duration_s,
                distance_m,
                avg_speed_mps,
                deviated,
                simplified_polyline: simplified,
                via_waypoints: via_waypoints.clone(),
                corridor_summary: summary,
                preference_count: 1,
                user_id: user_id.map(str::to_string),
            };
            guard.trips.push(new_trip.clone());
            if guard.trips.len() > MAX_LEARNED_TRIPS {
                guard.trips.sort_by(|a, b| {
                    b.preference_count
                        .cmp(&a.preference_count)
                        .then_with(|| b.recorded_at_ms.cmp(&a.recorded_at_ms))
                });
                guard.trips.truncate(MAX_LEARNED_TRIPS);
            }
            new_trip
        };

        let snapshot_to_save = guard.clone();
        drop(guard);
        self.persist_memory(&snapshot_to_save).await;

        let resp = RecordTripResponse {
            status: "ok".to_string(),
            trip_id: stored_trip.id.clone(),
            learned_shortcut_extracted: !stored_trip.via_waypoints.is_empty(),
            corridor_cells_updated: updated_cells,
            message: format!(
                "Ruta aprendida ({} celdas de velocidad actualizadas)",
                updated_cells
            ),
        };
        Ok((resp, stored_trip))
    }

    /// Passive learning hook when existing mobile apps send `is_reroute: true`
    /// along with `previous_route_id`. Marks the abandoned portion of the previous route.
    pub async fn record_implicit_reroute(
        &self,
        rider_pos: &Point,
        previous_route: &RouteBundle,
    ) {
        if previous_route.polyline.len() < 2 {
            return;
        }
        let dist_off = min_distance_to_polyline_m(rider_pos, &previous_route.polyline);
        if dist_off < 30.0 {
            return;
        }

        // Locate closest vertex on previous route to mark nearby avoided segment
        let mut closest_idx = 0usize;
        let mut best_d = f64::INFINITY;
        for (i, pt) in previous_route.polyline.iter().enumerate() {
            let d = point_distance_m(rider_pos, pt);
            if d < best_d {
                best_d = d;
                closest_idx = i;
            }
        }

        let now_ms = current_epoch_ms();
        let snapshot_to_save = {
            let mut guard = self.data.write().await;
            let start = closest_idx;
            let end = (closest_idx + 4).min(previous_route.polyline.len() - 1);
            for i in start..end {
                let key = corridor_cell_key(
                    &previous_route.polyline[i],
                    &previous_route.polyline[i + 1],
                );
                let cell = guard.corridors.entry(key).or_insert_with(|| CorridorCell {
                    avg_speed_mps: 6.5,
                    sample_count: 0,
                    preference_weight: 0.0,
                    avoidance_count: 0,
                    last_seen_ms: now_ms,
                });
                cell.avoidance_count = cell.avoidance_count.saturating_add(1);
                cell.last_seen_ms = now_ms;
            }
            prune_corridors_if_needed(&mut guard.corridors);
            guard.clone()
        };
        self.persist_memory(&snapshot_to_save).await;
    }

    /// Find historical trips/shortcuts whose origin/destination OR traversed corridor
    /// matches a new route request `(origin, destination)`.
    pub async fn find_matching_shortcuts(
        &self,
        origin: &Point,
        destination: &Point,
        hour_colombia: u8,
        user_id: Option<&str>,
    ) -> (Vec<MatchedLearnedShortcut>, Vec<TripCandidateSummary>) {
        let guard = self.data.read().await;
        let mut matches = Vec::new();
        let mut summaries = Vec::new();

        for trip in &guard.trips {
            if trip.simplified_polyline.len() < 2
                || !trip_visible_to_user(trip.user_id.as_deref(), user_id)
            {
                continue;
            }

            let orig_dist = point_distance_m(origin, &trip.origin);
            let dest_dist = point_distance_m(destination, &trip.destination);

            let matched_sub_polyline;
            let matched_via;
            let mut score;
            let mut exact = false;

            if orig_dist <= 2_500.0 && dest_dist <= 2_500.0 {
                // Direct or nearby O->D match
                exact = orig_dist <= 250.0 && dest_dist <= 250.0;
                let prox_score = (1.0 - (orig_dist + dest_dist) / 5_000.0).clamp(0.0, 1.0);
                matched_via = trip.via_waypoints.clone();
                matched_sub_polyline = clip_polyline_to_endpoints(
                    &trip.simplified_polyline,
                    origin,
                    destination,
                );
                score = prox_score * 100.0;
            } else if let Some((io, id, d_o, d_d)) =
                find_corridor_submatch(&trip.simplified_polyline, origin, destination)
            {
                // Sub-corridor match: rider is starting/ending near an already-known fast corridor!
                let prox_score = (1.0 - (d_o + d_d) / 1_800.0).clamp(0.0, 1.0);
                let sub = trip.simplified_polyline[io..=id].to_vec();
                matched_via = sample_interior_anchors(&sub, 3);
                matched_sub_polyline = clip_polyline_to_endpoints(&sub, origin, destination);
                score = prox_score * 75.0;
            } else {
                continue;
            }

            // Time-of-day affinity (within +-2 hours)
            let hour_diff = (hour_colombia as i16 - trip.hour_colombia as i16).abs();
            let circular_diff = hour_diff.min(24 - hour_diff);
            if circular_diff <= 2 {
                score += 15.0;
            }

            // Reward shortcuts that were deliberately chosen or proven faster
            if trip.deviated {
                score += 18.0;
            }
            if let Some(rec_dur) = trip.recommended_duration_s {
                if rec_dur > trip.actual_duration_s {
                    let saved_ratio =
                        (rec_dur - trip.actual_duration_s) as f64 / rec_dur.max(1) as f64;
                    score += (saved_ratio * 40.0).min(25.0);
                }
            }
            score += ((trip.preference_count as f64).ln_1p() * 10.0).min(25.0);

            summaries.push(TripCandidateSummary {
                id: trip.id.clone(),
                destination_name: trip.destination_name.clone(),
                hour_colombia: trip.hour_colombia,
                actual_duration_s: trip.actual_duration_s,
                recommended_duration_s: trip.recommended_duration_s,
                deviated: trip.deviated,
                preference_count: trip.preference_count,
                corridor_summary: trip.corridor_summary.clone(),
                origin_dist_m: orig_dist.round() as u32,
                dest_dist_m: dest_dist.round() as u32,
            });

            matches.push(MatchedLearnedShortcut {
                trip: trip.clone(),
                via_waypoints: matched_via,
                sub_polyline: matched_sub_polyline,
                similarity_score: score,
                origin_dist_m: orig_dist.round() as u32,
                dest_dist_m: dest_dist.round() as u32,
                is_exact_trip_match: exact,
            });
        }

        matches.sort_by(|a, b| {
            b.similarity_score
                .partial_cmp(&a.similarity_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        matches.truncate(5);
        summaries.truncate(10);
        (matches, summaries)
    }

    /// Custom fastest-route scoring engine combining:
    /// 1. Traffic-aware duration
    /// 2. Main-road / arterial continuity bonus
    /// 3. Intersection / sharp-turn friction penalty
    /// 4. Learned rider corridor speeds, preferences & avoidances
    pub async fn score_and_rank_routes(
        &self,
        candidates: Vec<(RouteBundle, bool)>,
        llm_preferred_trip_ids: &[String],
    ) -> Vec<ScoredRoute> {
        let guard = self.data.read().await;
        let mut scored: Vec<ScoredRoute> = candidates
            .into_iter()
            .map(|(bundle, is_learned)| {
                score_single_route(&bundle, is_learned, &guard.corridors, llm_preferred_trip_ids)
            })
            .collect();

        scored.sort_by(|a, b| {
            a.effective_cost_s
                .partial_cmp(&b.effective_cost_s)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Deduplicate routes whose geometry overlaps >= 88% while keeping the best-scored one
        let mut deduped: Vec<ScoredRoute> = Vec::with_capacity(3);
        for item in scored {
            let duplicate = deduped.iter().any(|kept| {
                polyline_overlap_ratio(&kept.bundle.polyline, &item.bundle.polyline, 40.0) >= 0.88
            });
            if !duplicate {
                deduped.push(item);
            }
            if deduped.len() >= 3 {
                break;
            }
        }
        deduped
    }
}

pub fn score_single_route(
    bundle: &RouteBundle,
    is_learned: bool,
    corridors: &HashMap<String, CorridorCell>,
    _llm_preferred_ids: &[String],
) -> ScoredRoute {
    let base_s = (bundle.total_duration_s as f64).max(1.0);

    // 1. Turn friction penalty and arterial continuity across step spans
    let mut turn_penalty_s = 0.0;
    let mut arterial_dist_m = 0.0;

    for (idx, m) in bundle.maneuvers.iter().enumerate() {
        let next_offset = bundle
            .maneuvers
            .get(idx + 1)
            .map(|n| n.route_offset_m)
            .unwrap_or(bundle.total_distance_m);
        let step_len = (next_offset - m.route_offset_m).max(0.0);

        turn_penalty_s += match m.maneuver_type.as_str() {
            "u_turn_left" | "u_turn_right" => 22.0,
            "sharp_left" | "sharp_right" => 14.0,
            "left" => 11.0,
            "roundabout" => 9.0,
            "right" | "slight_left" | "slight_right" => 5.0,
            _ => 0.0,
        };

        let tier = road_hierarchy_weight(&m.road_name);
        if tier > 0.0 {
            let continuity_boost = if step_len >= 400.0 { 1.25 } else { 1.0 };
            arterial_dist_m += step_len * tier * continuity_boost;
        }
    }

    let total_dist = bundle.total_distance_m.max(1.0);
    let arterial_share = (arterial_dist_m / total_dist).clamp(0.0, 1.2);
    // Up to 9% effective travel-time bonus for flowing along main avenues with fewer stops
    let arterial_bonus_s = base_s * 0.075 * arterial_share;

    // 2. Traffic risk penalty (stop-and-go congestion compounds motorcycle delays)
    let mut slow_m = 0.0;
    let mut congested_m = 0.0;
    let mut severe_m = 0.0;
    for seg in &bundle.traffic {
        let len = (seg.end_offset_m - seg.start_offset_m).max(0.0);
        match seg.level.as_str() {
            "slow" => slow_m += len,
            "congested" => congested_m += len,
            "severe" => severe_m += len,
            _ => {}
        }
    }
    let traffic_penalty_s = base_s
        * ((slow_m / total_dist) * 0.06
            + (congested_m / total_dist) * 0.16
            + (severe_m / total_dist) * 0.28);

    // 3. Learned rider speed & preference credit from CorridorGraph
    let mut matched_segs = 0usize;
    let mut total_segs = 0usize;
    let mut speed_advantage_sum = 0.0;
    let mut pref_sum = 0.0;
    let mut avoid_sum = 0.0;

    if bundle.polyline.len() >= 2 && !corridors.is_empty() {
        let step = (bundle.polyline.len() / 40).max(1);
        let mut idx = 0usize;
        while idx + 1 < bundle.polyline.len() {
            let a = &bundle.polyline[idx];
            let b = &bundle.polyline[idx + 1];
            total_segs += 1;
            let key = corridor_cell_key(a, b);
            if let Some(cell) = corridors.get(&key) {
                matched_segs += 1;
                // Urban baseline ~ 9.5 m/s (~34 km/h)
                let speed_ratio = ((cell.avg_speed_mps - 9.5) / 9.5).clamp(-0.35, 0.50);
                speed_advantage_sum += speed_ratio;
                pref_sum += cell.preference_weight.min(10.0) / 10.0;
                avoid_sum += (cell.avoidance_count as f64).min(5.0) / 5.0;
            }
            idx += step;
        }
    }

    let mut learned_credit_s = 0.0;
    if total_segs > 0 && matched_segs > 0 {
        let coverage = matched_segs as f64 / total_segs as f64;
        let avg_speed_adv = speed_advantage_sum / matched_segs as f64;
        let avg_pref = pref_sum / matched_segs as f64;
        let avg_avoid = avoid_sum / matched_segs as f64;
        learned_credit_s = base_s
            * coverage
            * (avg_speed_adv * 0.14 + avg_pref * 0.08 - avg_avoid * 0.14);
    }
    if is_learned {
        learned_credit_s += base_s * 0.05;
    }
    learned_credit_s = learned_credit_s.clamp(-base_s * 0.18, base_s * 0.15);

    let effective_cost_s =
        (base_s + turn_penalty_s + traffic_penalty_s - arterial_bonus_s - learned_credit_s)
            .max(1.0);

    ScoredRoute {
        bundle: bundle.clone(),
        effective_cost_s,
        arterial_bonus_s,
        turn_penalty_s,
        traffic_penalty_s,
        learned_credit_s,
        is_learned_variant: is_learned,
    }
}

pub fn synthesize_learned_route_bundle(
    match_info: &MatchedLearnedShortcut,
    origin: &Point,
    destination: &Point,
) -> Option<RouteBundle> {
    if match_info.sub_polyline.len() < 2 {
        return None;
    }
    let polyline = match_info.sub_polyline.clone();
    let dist_m = polyline_length_m(&polyline).max(50.0);
    let est_duration_s = if match_info.is_exact_trip_match {
        match_info.trip.actual_duration_s
    } else {
        (dist_m / match_info.trip.avg_speed_mps.clamp(4.0, 28.0)).round() as u32
    };

    let mut maneuvers = Vec::new();
    let cum = cumulative_distances_m(&polyline);
    let mut maneuver_id: u32 = 1;

    for i in 1..(polyline.len() - 1) {
        let b1 = bearing_deg(&polyline[i - 1], &polyline[i]);
        let b2 = bearing_deg(&polyline[i], &polyline[i + 1]);
        let delta = signed_angle_diff(b1, b2);
        if delta.abs() < 28.0 {
            continue;
        }
        let m_type = if delta > 135.0 {
            "u_turn_right"
        } else if delta > 105.0 {
            "sharp_right"
        } else if delta > 45.0 {
            "right"
        } else if delta >= 28.0 {
            "slight_right"
        } else if delta < -135.0 {
            "u_turn_left"
        } else if delta < -105.0 {
            "sharp_left"
        } else if delta < -45.0 {
            "left"
        } else {
            "slight_left"
        };
        maneuvers.push(Maneuver {
            id: maneuver_id,
            maneuver_type: m_type.to_string(),
            route_offset_m: cum[i].round(),
            road_name: truncate_utf8_bytes(&match_info.trip.destination_name, MAX_BLE_ROAD_NAME_BYTES),
            instruction: truncate_utf8_bytes(
                &format!("Sigue tu ruta habitual hacia {}", match_info.trip.destination_name),
                MAX_BLE_INSTRUCTION_BYTES,
            ),
            roundabout_exit: 0,
        });
        maneuver_id += 1;
    }

    maneuvers.push(Maneuver {
        id: maneuver_id,
        maneuver_type: "arrive".to_string(),
        route_offset_m: dist_m.round(),
        road_name: truncate_utf8_bytes(&match_info.trip.destination_name, MAX_BLE_ROAD_NAME_BYTES),
        instruction: "Llegaste a tu destino".to_string(),
        roundabout_exit: 0,
    });

    let sig = format!(
        "{:.4},{:.4}->{:.4},{:.4}#{}",
        origin.latitude_deg,
        origin.longitude_deg,
        destination.latitude_deg,
        destination.longitude_deg,
        match_info.trip.id
    );
    let route_id = format!("learned-{}", &fnv1a_64_hex(&sig)[..12]);

    Some(RouteBundle {
        schema_version: 1,
        route_id,
        provider: "amap".to_string(),
        coordinate_system: "GCJ-02".to_string(),
        generated_at_ms: current_epoch_ms(),
        total_distance_m: dist_m.round(),
        total_duration_s: est_duration_s.max(10),
        polyline,
        maneuvers,
        traffic: vec![TrafficSegment {
            start_offset_m: 0.0,
            end_offset_m: dist_m.round(),
            level: "free_flow".to_string(),
        }],
    })
}

fn road_hierarchy_weight(road_name: &str) -> f64 {
    let lower = road_name.to_lowercase();
    if lower.is_empty() {
        return 0.0;
    }
    for major in [
        "autopista",
        "avenida",
        "av.",
        "av ",
        "nqs",
        "boyaca",
        "boyacá",
        "circunvalar",
        "troncal",
        "perimetral",
        "variante",
        "highway",
        "expressway",
        "vía ",
        "via ",
    ] {
        if lower.contains(major) {
            return 1.0;
        }
    }
    for secondary in ["carrera", "cra", "calle", "cl ", "transversal", "diagonal", "boulevard"] {
        if lower.contains(secondary) {
            return 0.4;
        }
    }
    0.0
}

fn corridor_cell_key(a: &Point, b: &Point) -> String {
    let mid_lat = (a.latitude_deg + b.latitude_deg) * 0.5;
    let mid_lon = (a.longitude_deg + b.longitude_deg) * 0.5;
    let bucket = bearing_bucket(bearing_deg(a, b));
    format!(
        "{}:{}:{}",
        quantize_coord(mid_lat, CELL_GRID_DEG),
        quantize_coord(mid_lon, CELL_GRID_DEG),
        bucket
    )
}

fn extract_shortcut_waypoints(
    ridden: &[Point],
    recommended: &[Point],
) -> (bool, Vec<Point>) {
    if recommended.len() >= 2 {
        let mut spans: Vec<Vec<Point>> = Vec::new();
        let mut current: Vec<Point> = Vec::new();

        for pt in ridden {
            if min_distance_to_polyline_m(pt, recommended) > 35.0 {
                current.push(pt.clone());
            } else if !current.is_empty() {
                if polyline_length_m(&current) >= 100.0 {
                    spans.push(current);
                }
                current = Vec::new();
            }
        }
        if !current.is_empty() && polyline_length_m(&current) >= 100.0 {
            spans.push(current);
        }

        if !spans.is_empty() {
            spans.sort_by(|a, b| {
                polyline_length_m(b)
                    .partial_cmp(&polyline_length_m(a))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let anchors = sample_evenly(&spans[0], 3);
            return (true, anchors);
        }
    }

    (false, sample_interior_anchors(ridden, 3))
}

fn sample_evenly(pts: &[Point], max_anchors: usize) -> Vec<Point> {
    if pts.is_empty() || max_anchors == 0 {
        return Vec::new();
    }
    if pts.len() <= max_anchors {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(max_anchors);
    for i in 0..max_anchors {
        let idx = (i * pts.len()) / max_anchors + (pts.len() / (max_anchors * 2));
        out.push(pts[idx.min(pts.len() - 1)].clone());
    }
    out
}

fn sample_interior_anchors(pts: &[Point], max_anchors: usize) -> Vec<Point> {
    if pts.len() < 3 || max_anchors == 0 {
        return Vec::new();
    }
    sample_evenly(&pts[1..(pts.len() - 1)], max_anchors)
}

fn find_corridor_submatch(
    poly: &[Point],
    origin: &Point,
    destination: &Point,
) -> Option<(usize, usize, f64, f64)> {
    let mut best_o = (0usize, f64::INFINITY);
    let mut best_d = (0usize, f64::INFINITY);
    for (idx, pt) in poly.iter().enumerate() {
        let do_m = point_distance_m(origin, pt);
        if do_m < best_o.1 {
            best_o = (idx, do_m);
        }
        let dd_m = point_distance_m(destination, pt);
        if dd_m < best_d.1 {
            best_d = (idx, dd_m);
        }
    }
    if best_o.1 <= 900.0 && best_d.1 <= 900.0 && best_o.0 + 1 < best_d.0 {
        Some((best_o.0, best_d.0, best_o.1, best_d.1))
    } else {
        None
    }
}

fn clip_polyline_to_endpoints(poly: &[Point], origin: &Point, destination: &Point) -> Vec<Point> {
    if poly.len() < 2 {
        return vec![origin.clone(), destination.clone()];
    }
    let mut out = Vec::with_capacity(poly.len() + 2);
    out.push(origin.clone());
    for pt in poly {
        if let Some(last) = out.last() {
            if point_distance_m(last, pt) >= 12.0 {
                out.push(pt.clone());
            }
        }
    }
    if let Some(last) = out.last() {
        if point_distance_m(last, destination) >= 12.0 {
            out.push(destination.clone());
        } else if out.len() > 1 {
            *out.last_mut().unwrap() = destination.clone();
        }
    }
    out
}

fn signed_angle_diff(from_deg: f64, to_deg: f64) -> f64 {
    let mut diff = (to_deg - from_deg) % 360.0;
    if diff > 180.0 {
        diff -= 360.0;
    } else if diff < -180.0 {
        diff += 360.0;
    }
    diff
}

pub fn colombia_hour_from_ms(epoch_ms: u64) -> u8 {
    let secs = (epoch_ms / 1000) as i64;
    let col_secs = secs - 5 * 3600;
    ((col_secs.rem_euclid(86_400)) / 3600) as u8
}

pub fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn prune_corridors_if_needed(corridors: &mut HashMap<String, CorridorCell>) {
    if corridors.len() <= MAX_CORRIDOR_CELLS {
        return;
    }
    let mut items: Vec<(String, u32, u64)> = corridors
        .iter()
        .map(|(k, v)| (k.clone(), v.sample_count + v.avoidance_count, v.last_seen_ms))
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    items.truncate(MAX_CORRIDOR_CELLS);
    let keep: std::collections::HashSet<String> = items.into_iter().map(|i| i.0).collect();
    corridors.retain(|k, _| keep.contains(k));
}

fn trip_visible_to_user(trip_owner: Option<&str>, caller_user_id: Option<&str>) -> bool {
    match (trip_owner, caller_user_id) {
        (Some(owner), Some(caller)) => owner == caller,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn load_from_disk(path: &Path) -> Option<LearnedMemoryData> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn save_to_disk(path: &Path, data: &LearnedMemoryData) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string(data).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}
