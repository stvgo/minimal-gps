use crate::cache::TtlCache;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    f64::consts::PI,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Semaphore};
use tracing::warn;

const MAP_ZOOM: u32 = 15;
const MAP_GRID_SIZE: u32 = 1 << MAP_ZOOM; // 32_768
const MAXIMUM_WEB_MERCATOR_LAT: f64 = 85.051_128_78;
const MAXIMUM_FEATURES_PER_TILE: usize = 11_500;
const MAXIMUM_POINTS_PER_TILE: usize = 110_000;
const MAXIMUM_POINTS_PER_FEATURE: usize = 2_048;
const MAXIMUM_DOWNLOAD_TILES: u64 = 38_000;
const DISK_TILE_TTL_SECS: u64 = 30 * 86_400;
const MEMORY_TILE_TTL: Duration = Duration::from_secs(7 * 86_400);
const MEMORY_CITY_TTL: Duration = Duration::from_secs(3_600);

const EARTH_AXIS_M: f64 = 6_378_245.0;
const ECCENTRICITY_SQUARED: f64 = 0.006_693_421_622_965_943;

const DEFAULT_OVERPASS_URLS: [&str; 2] = [
    "https://overpass.private.coffee/api/interpreter",
    "https://overpass-api.de/api/interpreter",
];

#[derive(Debug, Clone)]
pub struct MapServiceError {
    pub status_code: u16,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl MapServiceError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            code: "INVALID_REQUEST",
            message: message.into(),
            retryable: false,
        }
    }

    fn busy(message: impl Into<String>) -> Self {
        Self {
            status_code: 429,
            code: "MAP_BUSY",
            message: message.into(),
            retryable: true,
        }
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self {
            status_code: 503,
            code: "MAP_UPSTREAM_UNAVAILABLE",
            message: message.into(),
            retryable: true,
        }
    }
}

pub struct MapTileManager {
    disk_dir: PathBuf,
    tile_cache: TtlCache<Arc<Value>>,
    city_cache: TtlCache<Value>,
    tile_locks: Mutex<HashMap<(u32, u32), Arc<Mutex<()>>>>,
    overpass_slots: Arc<Semaphore>,
    nominatim_slots: Arc<Semaphore>,
    overpass_override: Option<String>,
}

impl MapTileManager {
    pub fn new(disk_dir: PathBuf) -> Self {
        let overpass_override = std::env::var("MOTO_OVERPASS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            disk_dir,
            tile_cache: TtlCache::new(512),
            city_cache: TtlCache::new(256),
            tile_locks: Mutex::new(HashMap::new()),
            overpass_slots: Arc::new(Semaphore::new(3)),
            nominatim_slots: Arc::new(Semaphore::new(1)),
            overpass_override,
        }
    }

    pub fn disk_dir(&self) -> &Path {
        &self.disk_dir
    }

    pub async fn get_tile(
        &self,
        client: &reqwest::Client,
        z: i32,
        x: i32,
        y: i32,
    ) -> Result<Arc<Value>, MapServiceError> {
        let (x, y) = validate_tile_coords(z, x, y)?;
        let cache_key = format!("15:{x}:{y}");

        if let Some(cached) = self.tile_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let lock = {
            let mut locks = self.tile_locks.lock().await;
            if locks.len() > 2048 {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            locks
                .entry((x, y))
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _tile_guard = lock.lock().await;

        if let Some(cached) = self.tile_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let disk_path = self.disk_dir.join(format!("15-{x}-{y}.json"));
        let stale_fallback = match read_disk_tile(&disk_path).await {
            Some((doc, true)) => {
                let shared = Arc::new(doc);
                self.tile_cache
                    .insert(cache_key, shared.clone(), MEMORY_TILE_TTL)
                    .await;
                return Ok(shared);
            }
            Some((doc, false)) => Some(Arc::new(doc)),
            None => None,
        };

        match self.fetch_tile_from_overpass(client, x, y).await {
            Ok(doc) => {
                let shared = Arc::new(doc);
                self.tile_cache
                    .insert(cache_key, shared.clone(), MEMORY_TILE_TTL)
                    .await;
                let _ = write_disk_tile(&disk_path, &shared).await;
                Ok(shared)
            }
            Err(err) => {
                if let Some(stale) = stale_fallback {
                    warn!(
                        "Serving stale cached map tile 15/{}/{} after Overpass error: {}",
                        x, y, err.message
                    );
                    self.tile_cache
                        .insert(cache_key, stale.clone(), Duration::from_secs(300))
                        .await;
                    return Ok(stale);
                }
                Err(err)
            }
        }
    }

    async fn fetch_tile_from_overpass(
        &self,
        client: &reqwest::Client,
        x: u32,
        y: u32,
    ) -> Result<Value, MapServiceError> {
        let _permit = self
            .overpass_slots
            .acquire()
            .await
            .map_err(|_| MapServiceError::busy("map tile semaphore closed"))?;

        let bbox = tile_bounds_wgs84(x, y);
        let [west, south, east, north] = bbox;
        let query = format!(
            "[out:json][timeout:10];\
            (\
              way[\"highway\"~\"^(motorway|motorway_link|trunk|trunk_link|primary|primary_link|secondary|secondary_link|tertiary|tertiary_link|residential|living_street|service|unclassified|road|track)$\"]({south:.7},{west:.7},{north:.7},{east:.7});\
              way[\"building\"]({south:.7},{west:.7},{north:.7},{east:.7});\
            );\
            out geom;"
        );

        let urls: Vec<&str> = match &self.overpass_override {
            Some(url) => vec![url.as_str()],
            None => DEFAULT_OVERPASS_URLS.to_vec(),
        };

        let mut saw_rate_limit = false;
        let mut last_error = String::from("Overpass request failed");

        for url in urls {
            let res = client
                .post(url)
                .header(
                    reqwest::header::USER_AGENT,
                    "moto-gps-waveshare-gateway/0.2 (+https://github.com/stvgo/moto-gps-waveshare)",
                )
                .timeout(Duration::from_secs(12))
                .form(&[("data", query.as_str())])
                .send()
                .await;

            let resp = match res {
                Ok(r) => r,
                Err(e) => {
                    last_error = format!("{url}: {e}");
                    continue;
                }
            };

            let status = resp.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                saw_rate_limit = true;
                last_error = format!("{url}: HTTP 429");
                continue;
            }
            if !status.is_success() {
                last_error = format!("{url}: HTTP {status}");
                continue;
            }

            let payload: OverpassResponse = match resp.json().await {
                Ok(parsed) => parsed,
                Err(e) => {
                    last_error = format!("{url}: invalid JSON ({e})");
                    continue;
                }
            };

            let retrieved_at = current_utc_iso8601();
            return Ok(transform_overpass_elements(
                x,
                y,
                bbox,
                &retrieved_at,
                &payload.elements,
            ));
        }

        if saw_rate_limit {
            Err(MapServiceError::busy(format!(
                "map tile upstream rate-limited ({last_error})"
            )))
        } else {
            Err(MapServiceError::upstream(last_error))
        }
    }

    pub async fn search_cities(
        &self,
        client: &reqwest::Client,
        keywords: &str,
    ) -> Result<Value, MapServiceError> {
        let trimmed = keywords.trim();
        let len = trimmed.chars().count();
        if !(2..=80).contains(&len) {
            return Err(MapServiceError::invalid(
                "keywords must contain 2 to 80 characters",
            ));
        }

        let cache_key = format!("cities:{}", trimmed.to_lowercase());
        if let Some(cached) = self.city_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let _permit = self
            .nominatim_slots
            .acquire()
            .await
            .map_err(|_| MapServiceError::busy("city search semaphore closed"))?;

        if let Some(cached) = self.city_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let resp = client
            .get("https://nominatim.openstreetmap.org/search")
            .header(
                reqwest::header::USER_AGENT,
                "moto-gps-waveshare-gateway/0.2 (+https://github.com/stvgo/moto-gps-waveshare)",
            )
            .timeout(Duration::from_secs(8))
            .query(&[
                ("q", trimmed),
                ("format", "jsonv2"),
                ("addressdetails", "1"),
                ("limit", "15"),
                ("accept-language", "es"),
            ])
            .send()
            .await
            .map_err(|e| MapServiceError::upstream(format!("Nominatim request failed: {e}")))?;

        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(MapServiceError::busy("city search upstream rate-limited"));
        }
        if !resp.status().is_success() {
            return Err(MapServiceError::upstream(format!(
                "Nominatim HTTP {}",
                resp.status()
            )));
        }

        let raw_items: Vec<NominatimPlace> = resp
            .json()
            .await
            .map_err(|e| MapServiceError::upstream(format!("Invalid Nominatim JSON: {e}")))?;

        let result = json!({ "cities": parse_nominatim_cities(&raw_items) });
        self.city_cache
            .insert(cache_key, result.clone(), MEMORY_CITY_TTL)
            .await;
        Ok(result)
    }
}

pub fn validate_tile_coords(z: i32, x: i32, y: i32) -> Result<(u32, u32), MapServiceError> {
    if z != MAP_ZOOM as i32
        || !(0..MAP_GRID_SIZE as i32).contains(&x)
        || !(0..MAP_GRID_SIZE as i32).contains(&y)
    {
        return Err(MapServiceError::invalid(
            "map tiles require z=15 and x/y in 0..32767",
        ));
    }
    Ok((x as u32, y as u32))
}

pub fn tile_bounds_wgs84(x: u32, y: u32) -> [f64; 4] {
    let n = MAP_GRID_SIZE as f64;
    let west = (x as f64 / n) * 360.0 - 180.0;
    let east = ((x + 1) as f64 / n) * 360.0 - 180.0;
    let north = row_to_lat(y as f64, n);
    let south = row_to_lat((y + 1) as f64, n);
    [west, south, east, north]
}

fn row_to_lat(row: f64, grid_size: f64) -> f64 {
    (PI * (1.0 - 2.0 * row / grid_size))
        .sinh()
        .atan()
        .to_degrees()
}

pub fn lonlat_to_z15_tile(lon: f64, lat: f64) -> (u32, u32) {
    let n = MAP_GRID_SIZE as f64;
    let clamped_lat = lat.clamp(-MAXIMUM_WEB_MERCATOR_LAT, MAXIMUM_WEB_MERCATOR_LAT);
    let lat_rad = clamped_lat.to_radians();
    let x = (((lon + 180.0) / 360.0) * n)
        .floor()
        .clamp(0.0, (MAP_GRID_SIZE - 1) as f64) as u32;
    let y = (((1.0 - (lat_rad.tan().asinh()) / PI) / 2.0) * n)
        .floor()
        .clamp(0.0, (MAP_GRID_SIZE - 1) as f64) as u32;
    (x, y)
}

pub fn bounds_z15_tile_count(west: f64, south: f64, east: f64, north: f64) -> u64 {
    let (x1, y1) = lonlat_to_z15_tile(west, north);
    let (x2, y2) = lonlat_to_z15_tile(east, south);
    if x2 < x1 || y2 < y1 {
        return 0;
    }
    (x2 - x1 + 1) as u64 * (y2 - y1 + 1) as u64
}

pub fn wgs84_to_gcj02(lon: f64, lat: f64) -> (f64, f64) {
    if !(72.004..=137.8347).contains(&lon) || !(0.8293..=55.8271).contains(&lat) {
        return (lon, lat);
    }

    let d_lon_in = lon - 105.0;
    let d_lat_in = lat - 35.0;
    let mut d_lat = transform_gcj_lat(d_lon_in, d_lat_in);
    let mut d_lon = transform_gcj_lon(d_lon_in, d_lat_in);

    let rad_lat = (lat / 180.0) * PI;
    let mut magic = rad_lat.sin();
    magic = 1.0 - ECCENTRICITY_SQUARED * magic * magic;
    let sqrt_magic = magic.sqrt();
    d_lat = (d_lat * 180.0)
        / (((EARTH_AXIS_M * (1.0 - ECCENTRICITY_SQUARED)) / (magic * sqrt_magic)) * PI);
    d_lon = (d_lon * 180.0) / ((EARTH_AXIS_M / sqrt_magic) * rad_lat.cos() * PI);

    (lon + d_lon, lat + d_lat)
}

fn transform_gcj_lat(dx: f64, dy: f64) -> f64 {
    let mut ret = -100.0 + 2.0 * dx + 3.0 * dy + 0.2 * dy * dy + 0.1 * dx * dy + 0.2 * dx.abs().sqrt();
    ret += ((20.0 * (6.0 * dx * PI).sin() + 20.0 * (2.0 * dx * PI).sin()) * 2.0) / 3.0;
    ret += ((20.0 * (dy * PI).sin() + 40.0 * ((dy / 3.0) * PI).sin()) * 2.0) / 3.0;
    ret += ((160.0 * ((dy / 12.0) * PI).sin() + 320.0 * ((dy * PI) / 30.0).sin()) * 2.0) / 3.0;
    ret
}

fn transform_gcj_lon(dx: f64, dy: f64) -> f64 {
    let mut ret = 300.0 + dx + 2.0 * dy + 0.1 * dx * dx + 0.1 * dx * dy + 0.1 * dx.abs().sqrt();
    ret += ((20.0 * (6.0 * dx * PI).sin() + 20.0 * (2.0 * dx * PI).sin()) * 2.0) / 3.0;
    ret += ((20.0 * (dx * PI).sin() + 40.0 * ((dx / 3.0) * PI).sin()) * 2.0) / 3.0;
    ret += ((150.0 * ((dx / 12.0) * PI).sin() + 300.0 * ((dx / 30.0) * PI).sin()) * 2.0) / 3.0;
    ret
}

#[derive(Debug, Deserialize)]
struct OverpassResponse {
    #[serde(default)]
    elements: Vec<OverpassElement>,
}

#[derive(Debug, Deserialize)]
struct OverpassElement {
    #[serde(rename = "type", default)]
    element_type: String,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    geometry: Vec<OverpassNode>,
}

#[derive(Debug, Deserialize)]
struct OverpassNode {
    lat: f64,
    lon: f64,
}

#[derive(Debug, Serialize)]
struct MapRoadFeature {
    #[serde(skip_serializing_if = "Option::is_none")]
    osm_way_id: Option<i64>,
    #[serde(rename = "class")]
    road_class: &'static str,
    points_e6: Vec<[i32; 2]>,
}

#[derive(Debug, Serialize)]
struct MapBuildingFeature {
    #[serde(skip_serializing_if = "Option::is_none")]
    osm_way_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "class")]
    building_class: &'static str,
    points_e6: Vec<[i32; 2]>,
}

fn map_road_class(highway: &str) -> &'static str {
    if highway.starts_with("motorway") {
        "motorway"
    } else if highway.starts_with("primary") || highway.starts_with("trunk") {
        "primary"
    } else if highway.starts_with("secondary") || highway.starts_with("tertiary") {
        "secondary"
    } else if highway == "residential" || highway == "living_street" {
        "residential"
    } else if highway == "service" {
        "service"
    } else {
        "other"
    }
}

fn map_building_class(tags: &HashMap<String, String>) -> &'static str {
    let bldg = tags.get("building").map(String::as_str).unwrap_or("");
    let amenity = tags.get("amenity").map(String::as_str).unwrap_or("");
    if amenity == "parking" || bldg == "parking" || bldg == "garages" {
        return "parking";
    }
    if tags.contains_key("tourism")
        || tags.contains_key("historic")
        || matches!(
            bldg,
            "cathedral"
                | "church"
                | "civic"
                | "public"
                | "hospital"
                | "stadium"
                | "station"
                | "train_station"
                | "university"
                | "museum"
        )
    {
        return "landmark";
    }
    "generic"
}

fn project_geometry_e6(geometry: &[OverpassNode], is_polygon: bool) -> Vec<[i32; 2]> {
    let mut pts: Vec<[i32; 2]> = Vec::with_capacity(geometry.len().min(MAXIMUM_POINTS_PER_FEATURE));
    for node in geometry {
        if !node.lat.is_finite()
            || !node.lon.is_finite()
            || node.lat.abs() > 90.0
            || node.lon.abs() > 180.0
        {
            continue;
        }
        let (lon, lat) = wgs84_to_gcj02(node.lon, node.lat);
        let lat_e6 = (lat * 1_000_000.0)
            .round()
            .clamp(-90_000_000.0, 90_000_000.0) as i32;
        let lon_e6 = (lon * 1_000_000.0)
            .round()
            .clamp(-180_000_000.0, 180_000_000.0) as i32;
        let pt = [lat_e6, lon_e6];
        if pts.last() != Some(&pt) {
            pts.push(pt);
        }
    }
    if is_polygon {
        while pts.len() > 1 && pts.first() == pts.last() {
            pts.pop();
        }
    }
    if pts.len() > MAXIMUM_POINTS_PER_FEATURE {
        pts = downsample_preserving_ends(&pts, MAXIMUM_POINTS_PER_FEATURE);
        if is_polygon {
            while pts.len() > 1 && pts.first() == pts.last() {
                pts.pop();
            }
        }
    }
    pts
}

fn downsample_preserving_ends(pts: &[[i32; 2]], max_len: usize) -> Vec<[i32; 2]> {
    if pts.len() <= max_len || max_len < 3 {
        return pts.to_vec();
    }
    let last_idx = pts.len() - 1;
    let mut out = Vec::with_capacity(max_len);
    for slot in 0..max_len {
        let idx = slot * last_idx / (max_len - 1);
        let pt = pts[idx];
        if out.last() != Some(&pt) {
            out.push(pt);
        }
    }
    out
}

fn transform_overpass_elements(
    x: u32,
    y: u32,
    bbox_wgs84: [f64; 4],
    retrieved_at: &str,
    elements: &[OverpassElement],
) -> Value {
    let mut roads: Vec<MapRoadFeature> = Vec::new();
    let mut buildings: Vec<MapBuildingFeature> = Vec::new();
    let mut total_points: usize = 0;

    for el in elements {
        if el.element_type != "way" || el.geometry.is_empty() {
            continue;
        }
        if let Some(highway) = el.tags.get("highway") {
            let pts = project_geometry_e6(&el.geometry, false);
            if pts.len() < 2 {
                continue;
            }
            if roads.len() + buildings.len() >= MAXIMUM_FEATURES_PER_TILE
                || total_points + pts.len() > MAXIMUM_POINTS_PER_TILE
            {
                break;
            }
            total_points += pts.len();
            roads.push(MapRoadFeature {
                osm_way_id: el.id,
                road_class: map_road_class(highway),
                points_e6: pts,
            });
        }
    }

    for el in elements {
        if el.element_type != "way" || el.geometry.is_empty() || !el.tags.contains_key("building") {
            continue;
        }
        if el.tags.contains_key("highway") {
            continue;
        }
        let pts = project_geometry_e6(&el.geometry, true);
        if pts.len() < 3 || pts.first() == pts.last() {
            continue;
        }
        let distinct_count = pts.iter().collect::<HashSet<_>>().len();
        if distinct_count < 3 {
            continue;
        }
        if roads.len() + buildings.len() >= MAXIMUM_FEATURES_PER_TILE
            || total_points + pts.len() > MAXIMUM_POINTS_PER_TILE
        {
            break;
        }
        total_points += pts.len();
        let name = el
            .tags
            .get("name")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(120).collect::<String>());
        buildings.push(MapBuildingFeature {
            osm_way_id: el.id,
            name,
            building_class: map_building_class(&el.tags),
            points_e6: pts,
        });
    }

    json!({
        "schema_version": 1,
        "coordinate_system": "GCJ-02",
        "tile": { "z": MAP_ZOOM, "x": x, "y": y },
        "roads": roads,
        "buildings": buildings,
        "source": {
            "provider": "openstreetmap-overpass",
            "licence": "ODbL-1.0",
            "attribution_url": "https://www.openstreetmap.org/copyright",
            "retrieved_at": retrieved_at,
            "bbox_wgs84": bbox_wgs84,
        }
    })
}

#[derive(Debug, Deserialize)]
struct NominatimPlace {
    #[serde(default)]
    place_id: Option<u64>,
    #[serde(default)]
    osm_type: Option<String>,
    #[serde(default)]
    osm_id: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    class: Option<String>,
    #[serde(rename = "type", default)]
    place_type: Option<String>,
    #[serde(default)]
    boundingbox: Option<Vec<String>>,
    #[serde(default)]
    address: Option<HashMap<String, String>>,
}

#[derive(Debug, Serialize)]
struct MapCityDto {
    id: String,
    name: String,
    detail: String,
    bounds_wgs84: [f64; 4],
}

fn parse_nominatim_cities(items: &[NominatimPlace]) -> Vec<MapCityDto> {
    let mut out: Vec<MapCityDto> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for item in items {
        let Some(ref bbox_raw) = item.boundingbox else {
            continue;
        };
        if bbox_raw.len() != 4 {
            continue;
        }
        // Nominatim returns [south_lat, north_lat, west_lon, east_lon]
        let (Ok(mut s), Ok(mut n), Ok(mut w), Ok(mut e)) = (
            bbox_raw[0].parse::<f64>(),
            bbox_raw[1].parse::<f64>(),
            bbox_raw[2].parse::<f64>(),
            bbox_raw[3].parse::<f64>(),
        ) else {
            continue;
        };
        if !s.is_finite() || !n.is_finite() || !w.is_finite() || !e.is_finite() {
            continue;
        }
        s = s.clamp(-84.99, 84.99);
        n = n.clamp(-84.99, 84.99);
        w = w.clamp(-180.0, 180.0);
        e = e.clamp(-180.0, 180.0);
        if w >= e || s >= n {
            continue;
        }

        // Skip tiny building POIs or huge country boundaries that exceed mobile offline tile caps.
        let tile_count = bounds_z15_tile_count(w, s, e, n);
        if (e - w) < 0.004 || (n - s) < 0.004 || tile_count == 0 || tile_count > MAXIMUM_DOWNLOAD_TILES {
            continue;
        }

        let class_ok = matches!(
            item.class.as_deref(),
            Some("boundary" | "place" | "landuse") | None
        ) || matches!(
            item.place_type.as_deref(),
            Some("administrative" | "city" | "town" | "municipality" | "village" | "suburb" | "county")
        );
        if !class_ok {
            continue;
        }

        let id = match (&item.osm_type, item.osm_id, item.place_id) {
            (Some(t), Some(oid), _) => format!("{t}-{oid}"),
            (_, _, Some(pid)) => pid.to_string(),
            _ => continue,
        };
        if !seen.insert(id.clone()) {
            continue;
        }

        let name = item
            .name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| {
                item.display_name
                    .as_deref()
                    .and_then(|d| d.split(',').next())
                    .map(str::trim)
            })
            .unwrap_or("Ciudad")
            .chars()
            .take(80)
            .collect::<String>();

        let detail = build_city_detail(item);
        out.push(MapCityDto {
            id,
            name,
            detail,
            bounds_wgs84: [w, s, e, n],
        });
        if out.len() >= 20 {
            break;
        }
    }

    out
}

fn build_city_detail(item: &NominatimPlace) -> String {
    if let Some(ref addr) = item.address {
        let mut parts: Vec<&str> = Vec::new();
        for key in ["state", "region", "country"] {
            if let Some(val) = addr.get(key).map(String::as_str).map(str::trim) {
                if !val.is_empty() && !parts.contains(&val) {
                    parts.push(val);
                }
            }
        }
        if !parts.is_empty() {
            return parts.join(", ").chars().take(80).collect();
        }
    }
    item.display_name
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect()
}

async fn read_disk_tile(path: &Path) -> Option<(Value, bool)> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let age_ok = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .map(|age| age.as_secs() <= DISK_TILE_TTL_SECS)
        .unwrap_or(true);
    Some((val, age_ok))
}

async fn write_disk_tile(path: &Path, val: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let bytes = serde_json::to_vec(val).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Ok(());
    }
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, &bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

fn current_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_unix_secs_iso8601(secs)
}

fn format_unix_secs_iso8601(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let sod = epoch_secs % 86_400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    // Howard Hinnant civil-from-days conversion (proleptic Gregorian)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_validation_and_bounds_match_client_planner() {
        assert!(validate_tile_coords(15, 27044, 12792).is_ok());
        assert!(validate_tile_coords(14, 27044, 12792).is_err());
        assert!(validate_tile_coords(15, 32768, 0).is_err());
        assert!(validate_tile_coords(15, -1, 0).is_err());

        let [w, s, e, n] = tile_bounds_wgs84(27044, 12792);
        assert!(w < e && s < n);
        assert!((w - 117.114).abs() < 0.02);
        assert!((s - 36.668).abs() < 0.02);
    }

    #[test]
    fn wgs84_to_gcj02_keeps_colombia_exact_and_shifts_china() {
        let (co_lon, co_lat) = wgs84_to_gcj02(-74.0721, 4.7110);
        assert!((co_lon - (-74.0721)).abs() < 1e-12);
        assert!((co_lat - 4.7110).abs() < 1e-12);

        let (cn_lon, cn_lat) = wgs84_to_gcj02(117.1224, 36.6748);
        assert!((cn_lon - 117.1285292).abs() < 1e-6);
        assert!((cn_lat - 36.6752421).abs() < 1e-6);
    }

    #[test]
    fn overpass_transform_outputs_valid_open_ring_buildings_and_roads() {
        let elements = vec![
            OverpassElement {
                element_type: "way".into(),
                id: Some(101),
                tags: HashMap::from([("highway".into(), "primary".into())]),
                geometry: vec![
                    OverpassNode { lat: 4.680, lon: -74.050 },
                    OverpassNode { lat: 4.681, lon: -74.051 },
                ],
            },
            OverpassElement {
                element_type: "way".into(),
                id: Some(202),
                tags: HashMap::from([
                    ("building".into(), "yes".into()),
                    ("name".into(), "Centro".into()),
                ]),
                geometry: vec![
                    OverpassNode { lat: 4.6801, lon: -74.0501 },
                    OverpassNode { lat: 4.6801, lon: -74.0502 },
                    OverpassNode { lat: 4.6802, lon: -74.0502 },
                    OverpassNode { lat: 4.6801, lon: -74.0501 }, // closing vertex!
                ],
            },
        ];

        let doc = transform_overpass_elements(
            9643,
            15956,
            [-74.06, 4.67, -74.05, 4.68],
            "2026-11-28T19:48:00Z",
            &elements,
        );

        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["coordinate_system"], "GCJ-02");
        assert_eq!(doc["roads"][0]["class"], "primary");
        assert_eq!(doc["roads"][0]["points_e6"].as_array().unwrap().len(), 2);

        let b_pts = doc["buildings"][0]["points_e6"].as_array().unwrap();
        assert_eq!(b_pts.len(), 3);
        assert_ne!(b_pts.first(), b_pts.last());
        assert_eq!(doc["buildings"][0]["class"], "generic");
        assert_eq!(doc["buildings"][0]["name"], "Centro");
    }

    #[test]
    fn nominatim_city_parser_orders_bounds_and_caps_area() {
        let raw = vec![
            NominatimPlace {
                place_id: Some(1),
                osm_type: Some("relation".into()),
                osm_id: Some(12345),
                name: Some("Medellín".into()),
                display_name: Some("Medellín, Antioquia, Colombia".into()),
                class: Some("boundary".into()),
                place_type: Some("administrative".into()),
                boundingbox: Some(vec![
                    "6.16".into(),
                    "6.35".into(),
                    "-75.65".into(),
                    "-75.48".into(),
                ]),
                address: Some(HashMap::from([
                    ("state".into(), "Antioquia".into()),
                    ("country".into(), "Colombia".into()),
                ])),
            },
            NominatimPlace {
                place_id: Some(2),
                osm_type: Some("relation".into()),
                osm_id: Some(999),
                name: Some("Colombia".into()),
                display_name: Some("Colombia".into()),
                class: Some("boundary".into()),
                place_type: Some("administrative".into()),
                boundingbox: Some(vec![
                    "-4.2".into(),
                    "13.5".into(),
                    "-79.0".into(),
                    "-66.8".into(),
                ]),
                address: None,
            },
        ];

        let cities = parse_nominatim_cities(&raw);
        assert_eq!(cities.len(), 1);
        assert_eq!(cities[0].name, "Medellín");
        assert_eq!(cities[0].detail, "Antioquia, Colombia");
        assert_eq!(cities[0].bounds_wgs84, [-75.65, 6.16, -75.48, 6.35]);
    }

    #[test]
    fn iso8601_formats_epoch_accurately() {
        assert_eq!(format_unix_secs_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_secs_iso8601(1_764_355_200), "2025-11-28T18:40:00Z");
    }
}
