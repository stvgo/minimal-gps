use serde::{Deserialize, Serialize};

#[derive(Deserialize, Debug)]
pub struct PlacesQuery {
    pub keywords: Option<String>,
    pub longitude_deg: Option<f64>,
    pub latitude_deg: Option<f64>,
    #[serde(rename = "origin.longitude_deg")]
    pub origin_lon: Option<f64>,
    #[serde(rename = "origin.latitude_deg")]
    pub origin_lat: Option<f64>,
    pub region: Option<String>,
}

impl PlacesQuery {
    /// Resolve rider origin from either flat query params (`longitude_deg`/`latitude_deg`,
    /// sent by iOS and Android clients) or legacy `origin.*` params.
    pub fn origin_point(&self) -> Option<Point> {
        let (lon, lat) = match (self.longitude_deg, self.latitude_deg) {
            (Some(lon), Some(lat)) => (lon, lat),
            _ => match (self.origin_lon, self.origin_lat) {
                (Some(lon), Some(lat)) => (lon, lat),
                _ => return None,
            },
        };
        if !lon.is_finite()
            || !lat.is_finite()
            || !(-180.0..=180.0).contains(&lon)
            || !(-90.0..=90.0).contains(&lat)
        {
            return None;
        }
        Some(Point::new(lon, lat))
    }
}

#[derive(Deserialize, Debug)]
pub struct RouteRequest {
    #[allow(dead_code)]
    pub protocol_version: Option<u32>,
    pub request_id: u64,
    #[allow(dead_code)]
    pub route_mode: Option<String>,
    pub origin: Point,
    pub destination: Point,
    pub is_reroute: Option<bool>,
    pub previous_route_id: Option<String>,
    #[allow(dead_code)]
    pub destination_poi_id: Option<String>,
    pub destination_name: Option<String>,
}

pub fn default_coordinate_system() -> String {
    "WGS84".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Point {
    #[serde(default = "default_coordinate_system")]
    pub coordinate_system: String,
    pub longitude_deg: f64,
    pub latitude_deg: f64,
}

impl Point {
    pub fn new(longitude_deg: f64, latitude_deg: f64) -> Self {
        Self {
            coordinate_system: "WGS84".to_string(),
            longitude_deg,
            latitude_deg,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.longitude_deg.is_finite()
            && self.latitude_deg.is_finite()
            && (-180.0..=180.0).contains(&self.longitude_deg)
            && (-90.0..=90.0).contains(&self.latitude_deg)
    }
}

pub const MAX_BLE_ROAD_NAME_BYTES: usize = 63;
pub const MAX_BLE_INSTRUCTION_BYTES: usize = 95;
pub const MAX_BLE_ROUNDABOUT_EXIT: u32 = 32;

/// Truncate a UTF-8 string to at most `max_bytes` bytes on a valid character
/// boundary so mobile BLE v1 encoders never reject long provider strings with
/// `Error::StringTooLong`.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    let trimmed = input.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    trimmed[..end].trim_end().to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Maneuver {
    pub id: u32,
    #[serde(rename = "type")]
    pub maneuver_type: String,
    pub route_offset_m: f64,
    pub road_name: String,
    pub instruction: String,
    pub roundabout_exit: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TrafficSegment {
    pub start_offset_m: f64,
    pub end_offset_m: f64,
    pub level: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RouteBundle {
    pub schema_version: u32,
    pub route_id: String,
    pub provider: String,
    pub coordinate_system: String,
    pub generated_at_ms: u64,
    pub total_distance_m: f64,
    pub total_duration_s: u32,
    pub polyline: Vec<Point>,
    pub maneuvers: Vec<Maneuver>,
    pub traffic: Vec<TrafficSegment>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PlaceItem {
    pub id: String,
    pub name: String,
    pub address: String,
    pub city: String,
    pub district: String,
    pub display_area: String,
    pub location: Point,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<u32>,
}

#[derive(Serialize, Debug)]
pub struct PlacesResponse {
    pub protocol_version: u32,
    pub query: String,
    pub places: Vec<PlaceItem>,
}

#[derive(Serialize, Debug)]
pub struct RouteEnvelope {
    pub protocol_version: u32,
    pub request_id: u64,
    pub route: RouteBundle,
}

#[derive(Serialize, Debug)]
pub struct RouteOptionsEnvelope {
    pub protocol_version: u32,
    pub request_id: u64,
    pub routes: Vec<RouteBundle>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TrackPoint {
    pub longitude_deg: f64,
    pub latitude_deg: f64,
    #[serde(default)]
    pub speed_mps: Option<f32>,
    #[serde(default)]
    pub timestamp_ms: Option<u64>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct RecordTripRequest {
    pub trip_id: Option<String>,
    pub origin: Point,
    pub destination: Point,
    pub destination_name: Option<String>,
    pub recommended_route_id: Option<String>,
    pub recommended_polyline: Option<Vec<Point>>,
    pub recommended_duration_s: Option<u32>,
    pub actual_duration_s: u32,
    pub deviated: Option<bool>,
    #[allow(dead_code)]
    pub started_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
    pub points: Vec<TrackPoint>,
}

#[derive(Serialize, Debug)]
pub struct RecordTripResponse {
    pub status: String,
    pub trip_id: String,
    pub learned_shortcut_extracted: bool,
    pub corridor_cells_updated: usize,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UserProfile {
    pub id: String,
    pub email: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub created_at_ms: u64,
    pub last_login_at_ms: u64,
}

#[derive(Deserialize, Debug)]
pub struct AuthExchangeRequest {
    pub ticket: String,
    pub code_verifier: String,
}

#[derive(Serialize, Debug)]
pub struct AuthSessionResponse {
    pub protocol_version: u32,
    pub access_token: String,
    pub expires_at_ms: u64,
    pub user: UserProfile,
}

#[derive(Serialize, Debug)]
pub struct AuthMeResponse {
    pub protocol_version: u32,
    pub user: UserProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refreshed_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

pub fn default_favorite_icon() -> String {
    "star".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FavoriteAddress {
    pub id: String,
    pub label: String,
    #[serde(default = "default_favorite_icon")]
    pub icon: String,
    #[serde(default)]
    pub place_id: String,
    pub place_name: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub district: String,
    #[serde(default)]
    pub display_area: String,
    pub location: Point,
    #[serde(default)]
    pub sort_order: i32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Deserialize, Debug)]
pub struct CreateFavoriteRequest {
    pub label: String,
    pub icon: Option<String>,
    pub place_id: Option<String>,
    pub place_name: String,
    pub address: Option<String>,
    pub city: Option<String>,
    pub district: Option<String>,
    pub display_area: Option<String>,
    pub location: Point,
    pub sort_order: Option<i32>,
}

#[derive(Deserialize, Debug)]
pub struct UpdateFavoriteRequest {
    pub label: Option<String>,
    pub icon: Option<String>,
    pub sort_order: Option<i32>,
}

#[derive(Serialize, Debug)]
pub struct FavoritesListResponse {
    pub protocol_version: u32,
    pub favorites: Vec<FavoriteAddress>,
}

#[derive(Serialize, Debug)]
pub struct FavoriteEnvelope {
    pub protocol_version: u32,
    pub favorite: FavoriteAddress,
}
