use crate::{
    geo::{
        cumulative_distances_m, decode_encoded_polyline, distance_u32_m, fnv1a_64_hex,
        point_to_segment_projection_m, polyline_length_m,
    },
    models::{
        truncate_utf8_bytes, Maneuver, PlaceItem, Point, RouteBundle, TrafficSegment,
        MAX_BLE_INSTRUCTION_BYTES, MAX_BLE_ROAD_NAME_BYTES, MAX_BLE_ROUNDABOUT_EXIT,
    },
};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct GoogleMapsConfig {
    pub api_key: String,
    /// `DRIVE` uses Compute Routes Pro (5,000 free/mo).
    /// `TWO_WHEELER` uses Compute Routes Enterprise (1,000 free/mo), supported in Colombia.
    pub travel_mode: String,
    pub routing_preference: String,
    /// Enabling `TRAFFIC_ON_POLYLINE` bumps Routes API to Enterprise (1,000 free/mo).
    /// When false, live `duration` vs `staticDuration` ratio synthesizes route traffic in Pro tier.
    pub traffic_on_polyline: bool,
    pub region_code: String,
    pub language_code: String,
}

impl GoogleMapsConfig {
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("GOOGLE_MAPS_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        if api_key.is_empty() {
            return None;
        }
        let travel_mode = match std::env::var("GOOGLE_TRAVEL_MODE")
            .unwrap_or_else(|_| "DRIVE".to_string())
            .trim()
            .to_uppercase()
            .as_str()
        {
            "TWO_WHEELER" | "MOTO" => "TWO_WHEELER".to_string(),
            _ => "DRIVE".to_string(),
        };
        let routing_preference = std::env::var("GOOGLE_ROUTING_PREFERENCE")
            .unwrap_or_else(|_| "TRAFFIC_AWARE".to_string())
            .trim()
            .to_uppercase();
        let traffic_on_polyline = matches!(
            std::env::var("GOOGLE_TRAFFIC_ON_POLYLINE")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let region_code = std::env::var("GOOGLE_REGION_CODE")
            .unwrap_or_else(|_| "CO".to_string())
            .trim()
            .to_uppercase();
        let language_code = std::env::var("GOOGLE_LANGUAGE_CODE")
            .unwrap_or_else(|_| "es".to_string())
            .trim()
            .to_lowercase();

        Some(Self {
            api_key,
            travel_mode,
            routing_preference,
            traffic_on_polyline,
            region_code,
            language_code,
        })
    }

    pub fn estimated_routes_tier(&self) -> &'static str {
        if self.travel_mode == "TWO_WHEELER" || self.traffic_on_polyline {
            "enterprise (1,000 free/mo)"
        } else {
            "pro (5,000 free/mo)"
        }
    }
}

pub async fn search_places(
    client: &reqwest::Client,
    cfg: &GoogleMapsConfig,
    keywords: &str,
    origin: Option<&Point>,
    region_override: Option<&str>,
) -> Result<Vec<PlaceItem>, String> {
    let region = region_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.region_code);

    let mut body = json!({
        "textQuery": keywords,
        "languageCode": cfg.language_code,
        "regionCode": region,
        "maxResultCount": 10
    });

    if let Some(pt) = origin {
        body["locationBias"] = json!({
            "circle": {
                "center": {
                    "latitude": pt.latitude_deg,
                    "longitude": pt.longitude_deg
                },
                "radius": 35000.0
            }
        });
    }

    // Strictly request Pro-tier fields only (avoid Enterprise fields like phone/website/hours).
    let field_mask = "places.id,places.displayName,places.formattedAddress,places.shortFormattedAddress,places.location,places.addressComponents";

    let res = client
        .post("https://places.googleapis.com/v1/places:searchText")
        .header("X-Goog-Api-Key", &cfg.api_key)
        .header("X-Goog-FieldMask", field_mask)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Google Places request error: {e}"))?;

    let status = res.status();
    let payload: Value = res
        .json()
        .await
        .map_err(|e| format!("Google Places JSON error: {e}"))?;

    if !status.is_success() {
        let msg = payload
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("Google Places HTTP {status}: {msg}"));
    }

    Ok(parse_places_response(&payload, origin))
}

pub fn parse_places_response(payload: &Value, origin: Option<&Point>) -> Vec<PlaceItem> {
    let Some(places) = payload.get("places").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in places {
        let Some(loc) = item.get("location") else {
            continue;
        };
        let (Some(lat), Some(lon)) = (
            loc.get("latitude").and_then(|v| v.as_f64()),
            loc.get("longitude").and_then(|v| v.as_f64()),
        ) else {
            continue;
        };
        let pt = Point::new(lon, lat);
        if !pt.is_valid() {
            continue;
        }

        let name = item
            .get("displayName")
            .and_then(|d| d.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let short_addr = item
            .get("shortFormattedAddress")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let full_addr = item
            .get("formattedAddress")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let address = if !short_addr.is_empty() {
            short_addr.to_string()
        } else if !full_addr.is_empty() {
            full_addr.to_string()
        } else {
            name.clone()
        };

        let (city, district) = extract_city_and_district(item.get("addressComponents"));
        let display_area = match (city.is_empty(), district.is_empty()) {
            (false, false) => format!("{city} · {district}"),
            (false, true) => city.clone(),
            (true, false) => district.clone(),
            (true, true) => address.clone(),
        };

        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(&name)
            .chars()
            .take(64)
            .collect();

        let dist = origin.map(|o| distance_u32_m(o, &pt));
        out.push(PlaceItem {
            id,
            name: if name.is_empty() { address.clone() } else { name },
            address,
            city,
            district,
            display_area,
            location: pt,
            distance_m: dist,
        });
    }
    out
}

fn extract_city_and_district(components: Option<&Value>) -> (String, String) {
    let mut city = String::new();
    let mut admin2 = String::new();
    let mut admin1 = String::new();
    let mut district = String::new();

    if let Some(arr) = components.and_then(|v| v.as_array()) {
        for comp in arr {
            let text = comp
                .get("longText")
                .or_else(|| comp.get("shortText"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                continue;
            }
            let types: Vec<&str> = comp
                .get("types")
                .and_then(|t| t.as_array())
                .map(|t| t.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();

            if types.contains(&"locality") && city.is_empty() {
                city = text.to_string();
            } else if types.contains(&"administrative_area_level_2") && admin2.is_empty() {
                admin2 = text.to_string();
            } else if types.contains(&"administrative_area_level_1") && admin1.is_empty() {
                admin1 = text.to_string();
            } else if (types.contains(&"sublocality_level_1")
                || types.contains(&"sublocality")
                || types.contains(&"neighborhood"))
                && district.is_empty()
            {
                district = text.to_string();
            }
        }
    }

    let resolved_city = if !city.is_empty() {
        city
    } else if !admin2.is_empty() {
        admin2
    } else {
        admin1
    };
    (resolved_city, district)
}

pub async fn compute_routes(
    client: &reqwest::Client,
    cfg: &GoogleMapsConfig,
    origin: &Point,
    destination: &Point,
    via_waypoints: &[Point],
) -> Result<Vec<RouteBundle>, String> {
    match compute_routes_with_mode(client, cfg, origin, destination, via_waypoints, &cfg.travel_mode).await {
        Ok(routes) if !routes.is_empty() => Ok(routes),
        Err(err) if cfg.travel_mode == "TWO_WHEELER" && err.contains("HTTP 4") => {
            // Graceful fallback to DRIVE if TWO_WHEELER rejects a specific corridor/waypoint.
            tracing::warn!("Google TWO_WHEELER failed ({}), retrying with DRIVE", err);
            compute_routes_with_mode(client, cfg, origin, destination, via_waypoints, "DRIVE").await
        }
        other => other,
    }
}

async fn compute_routes_with_mode(
    client: &reqwest::Client,
    cfg: &GoogleMapsConfig,
    origin: &Point,
    destination: &Point,
    via_waypoints: &[Point],
    travel_mode: &str,
) -> Result<Vec<RouteBundle>, String> {
    let mut body = json!({
        "origin": {
            "location": {
                "latLng": {
                    "latitude": origin.latitude_deg,
                    "longitude": origin.longitude_deg
                }
            }
        },
        "destination": {
            "location": {
                "latLng": {
                    "latitude": destination.latitude_deg,
                    "longitude": destination.longitude_deg
                }
            }
        },
        "travelMode": travel_mode,
        "routingPreference": cfg.routing_preference,
        "computeAlternativeRoutes": via_waypoints.is_empty(),
        "polylineEncoding": "GEO_JSON_LINESTRING",
        "languageCode": cfg.language_code,
        "units": "METRIC"
    });

    if !via_waypoints.is_empty() {
        let intermediates: Vec<Value> = via_waypoints
            .iter()
            .take(4)
            .map(|pt| {
                json!({
                    "location": {
                        "latLng": {
                            "latitude": pt.latitude_deg,
                            "longitude": pt.longitude_deg
                        }
                    },
                    "via": true
                })
            })
            .collect();
        body["intermediates"] = Value::Array(intermediates);
    }

    let mut field_mask = String::from(
        "routes.duration,routes.staticDuration,routes.distanceMeters,routes.polyline.geoJsonLinestring,routes.legs.distanceMeters,routes.legs.duration,routes.legs.staticDuration,routes.legs.steps.distanceMeters,routes.legs.steps.staticDuration,routes.legs.steps.startLocation,routes.legs.steps.navigationInstruction",
    );
    if cfg.traffic_on_polyline {
        body["extraComputations"] = json!(["TRAFFIC_ON_POLYLINE"]);
        field_mask.push_str(",routes.travelAdvisory.speedReadingIntervals,routes.legs.travelAdvisory.speedReadingIntervals");
    }

    let res = client
        .post("https://routes.googleapis.com/directions/v2:computeRoutes")
        .header("X-Goog-Api-Key", &cfg.api_key)
        .header("X-Goog-FieldMask", &field_mask)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Google Routes request error: {e}"))?;

    let status = res.status();
    let payload: Value = res
        .json()
        .await
        .map_err(|e| format!("Google Routes JSON error: {e}"))?;

    if !status.is_success() {
        let msg = payload
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("Google Routes HTTP {status}: {msg}"));
    }

    let tag = if via_waypoints.is_empty() { "gm" } else { "gmvia" };
    parse_routes_response(&payload, tag)
}

pub fn parse_routes_response(payload: &Value, id_prefix: &str) -> Result<Vec<RouteBundle>, String> {
    let raw_routes = payload
        .get("routes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Google Routes returned no routes array".to_string())?;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut out = Vec::new();
    for route in raw_routes.iter().take(3) {
        let polyline = extract_google_polyline(route);
        if polyline.len() < 2 {
            continue;
        }

        let total_distance_m = route
            .get("distanceMeters")
            .and_then(|v| v.as_f64())
            .filter(|d| *d > 0.0)
            .unwrap_or_else(|| polyline_length_m(&polyline));

        let total_duration_s = parse_google_duration_s(route.get("duration")).unwrap_or(0);
        let static_duration_s = parse_google_duration_s(route.get("staticDuration"))
            .unwrap_or(total_duration_s);

        let cum_polyline = cumulative_distances_m(&polyline);
        let mut maneuvers = Vec::new();
        let mut maneuver_id: u32 = 1;
        let mut route_offset_m = 0.0;
        let mut prev_maneuver_offset_m = 0.0;
        let mut min_seg_idx = 0usize;

        if let Some(legs) = route.get("legs").and_then(|v| v.as_array()) {
            for leg in legs {
                if let Some(steps) = leg.get("steps").and_then(|v| v.as_array()) {
                    for step in steps {
                        let step_dist = step
                            .get("distanceMeters")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0)
                            .max(0.0);
                        let nav = step.get("navigationInstruction");
                        let raw_maneuver = nav
                            .and_then(|n| n.get("maneuver"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("STRAIGHT");
                        let raw_instructions = nav
                            .and_then(|n| n.get("instructions"))
                            .and_then(|i| i.as_str())
                            .unwrap_or("")
                            .trim();
                        let primary_line = raw_instructions
                            .lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .unwrap_or("");
                        let joined_instructions: String = raw_instructions
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        let instruction = if joined_instructions.len() <= MAX_BLE_INSTRUCTION_BYTES {
                            joined_instructions
                        } else {
                            truncate_utf8_bytes(primary_line, MAX_BLE_INSTRUCTION_BYTES)
                        };

                        let mapped = map_google_maneuver(raw_maneuver);
                        let road_name = extract_road_name(primary_line);
                        let roundabout_exit = if mapped == "roundabout" {
                            extract_roundabout_exit(raw_instructions).min(MAX_BLE_ROUNDABOUT_EXIT)
                        } else {
                            0
                        };

                        // Google Routes API attaches `navigationInstruction` to the START
                        // of each step (unlike AMap, which puts the turn at the end).
                        // Project `startLocation` onto the polyline when available so
                        // NavCore's distance-to-turn aligns directly with road geometry.
                        let mut maneuver_offset_m = route_offset_m;
                        if let Some(start_pt) = extract_step_start_point(step) {
                            if let Some((seg_idx, projected_offset)) = project_point_forward(
                                &start_pt,
                                &polyline,
                                &cum_polyline,
                                min_seg_idx,
                                route_offset_m,
                            ) {
                                min_seg_idx = seg_idx;
                                maneuver_offset_m = projected_offset;
                            }
                        }
                        maneuver_offset_m = maneuver_offset_m
                            .max(prev_maneuver_offset_m)
                            .min(total_distance_m);
                        prev_maneuver_offset_m = maneuver_offset_m;

                        maneuvers.push(Maneuver {
                            id: maneuver_id,
                            maneuver_type: mapped,
                            route_offset_m: maneuver_offset_m.round(),
                            road_name,
                            instruction,
                            roundabout_exit,
                        });
                        maneuver_id += 1;
                        route_offset_m += step_dist;
                    }
                }
            }
        }

        if maneuvers
            .last()
            .map(|m| m.maneuver_type != "arrive")
            .unwrap_or(true)
        {
            maneuvers.push(Maneuver {
                id: maneuver_id,
                maneuver_type: "arrive".to_string(),
                route_offset_m: total_distance_m.round(),
                road_name: String::new(),
                instruction: "Llegaste a tu destino".to_string(),
                roundabout_exit: 0,
            });
        }

        let traffic = build_traffic_segments(
            route,
            &polyline,
            total_distance_m,
            total_duration_s,
            static_duration_s,
        );

        let route_id = format!(
            "{}-{}",
            id_prefix,
            &polyline_signature(&polyline)[..12]
        );

        out.push(RouteBundle {
            schema_version: 1,
            route_id,
            provider: "amap".to_string(),
            coordinate_system: "GCJ-02".to_string(),
            generated_at_ms: now_ms,
            total_distance_m: total_distance_m.round(),
            total_duration_s,
            polyline,
            maneuvers,
            traffic,
        });
    }

    if out.is_empty() {
        return Err("Google Routes produced no valid polylines".to_string());
    }
    Ok(out)
}

fn extract_google_polyline(route: &Value) -> Vec<Point> {
    if let Some(coords) = route
        .get("polyline")
        .and_then(|p| p.get("geoJsonLinestring"))
        .and_then(|g| g.get("coordinates"))
        .and_then(|c| c.as_array())
    {
        let mut pts = Vec::with_capacity(coords.len());
        for pair in coords {
            if let (Some(lon), Some(lat)) = (
                pair.get(0).and_then(|v| v.as_f64()),
                pair.get(1).and_then(|v| v.as_f64()),
            ) {
                let pt = Point::new(lon, lat);
                if pt.is_valid() {
                    pts.push(pt);
                }
            }
        }
        if pts.len() >= 2 {
            return pts;
        }
    }

    if let Some(encoded) = route
        .get("polyline")
        .and_then(|p| p.get("encodedPolyline"))
        .and_then(|e| e.as_str())
    {
        return decode_encoded_polyline(encoded);
    }

    Vec::new()
}

fn extract_step_start_point(step: &Value) -> Option<Point> {
    let lat_lng = step.get("startLocation")?.get("latLng")?;
    let lat = lat_lng.get("latitude")?.as_f64()?;
    let lon = lat_lng.get("longitude")?.as_f64()?;
    let pt = Point::new(lon, lat);
    pt.is_valid().then_some(pt)
}

fn project_point_forward(
    target: &Point,
    polyline: &[Point],
    cum_polyline: &[f64],
    min_seg_idx: usize,
    expected_offset_m: f64,
) -> Option<(usize, f64)> {
    if polyline.len() < 2 || cum_polyline.len() != polyline.len() {
        return None;
    }
    let window_m = (expected_offset_m * 0.15).max(180.0);
    let mut best: Option<(usize, f64, f64)> = None;
    for seg_idx in min_seg_idx..(polyline.len() - 1) {
        let seg_start_m = cum_polyline[seg_idx];
        let seg_end_m = cum_polyline[seg_idx + 1];
        if seg_end_m + window_m < expected_offset_m {
            continue;
        }
        if seg_start_m > expected_offset_m + window_m && best.is_some() {
            break;
        }
        let (dist_m, frac) =
            point_to_segment_projection_m(target, &polyline[seg_idx], &polyline[seg_idx + 1]);
        if dist_m > 60.0 {
            continue;
        }
        let along_m = seg_start_m + (seg_end_m - seg_start_m) * frac;
        let is_better = match best {
            None => true,
            Some((_, best_dist, best_along)) => {
                dist_m + 2.0 < best_dist
                    || ((dist_m - best_dist).abs() <= 2.0
                        && (along_m - expected_offset_m).abs()
                            < (best_along - expected_offset_m).abs())
            }
        };
        if is_better {
            best = Some((seg_idx, dist_m, along_m));
        }
    }
    best.map(|(seg_idx, _, along_m)| (seg_idx, along_m))
}

pub fn polyline_signature(polyline: &[Point]) -> String {
    let mut sig = String::new();
    let step = (polyline.len() / 20).max(1);
    for (idx, pt) in polyline.iter().enumerate() {
        if idx == 0 || idx == polyline.len() - 1 || idx % step == 0 {
            sig.push_str(&format!("{:.5},{:.5};", pt.latitude_deg, pt.longitude_deg));
        }
    }
    fnv1a_64_hex(&sig)
}

fn parse_google_duration_s(val: Option<&Value>) -> Option<u32> {
    let s = val?.as_str()?.trim();
    let trimmed = s.strip_suffix('s').unwrap_or(s);
    trimmed.parse::<f64>().ok().map(|v| v.round().max(0.0) as u32)
}

pub fn map_google_maneuver(raw: &str) -> String {
    match raw {
        "TURN_SLIGHT_LEFT" | "FORK_LEFT" | "RAMP_LEFT" => "slight_left",
        "TURN_LEFT" => "left",
        "TURN_SHARP_LEFT" => "sharp_left",
        "UTURN_LEFT" => "u_turn_left",
        "TURN_SLIGHT_RIGHT" | "FORK_RIGHT" | "RAMP_RIGHT" => "slight_right",
        "TURN_RIGHT" => "right",
        "TURN_SHARP_RIGHT" => "sharp_right",
        "UTURN_RIGHT" => "u_turn_right",
        "ROUNDABOUT_LEFT" | "ROUNDABOUT_RIGHT" => "roundabout",
        "STRAIGHT" | "NAME_CHANGE" | "MERGE" | "DEPART" => "continue",
        "FERRY" | "FERRY_TRAIN" => "continue",
        _ => "continue",
    }
    .to_string()
}

fn find_case_insensitive_tail<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    let needle_lower: Vec<char> = needle.chars().flat_map(|c| c.to_lowercase()).collect();
    if needle_lower.is_empty() {
        return None;
    }
    for (byte_idx, _) in haystack.char_indices() {
        let mut rest_chars = haystack[byte_idx..].char_indices();
        let mut matched_end: Option<usize> = None;
        let mut ni = 0usize;
        while ni < needle_lower.len() {
            let Some((rel_idx, ch)) = rest_chars.next() else {
                break;
            };
            let mut ok = true;
            for lc in ch.to_lowercase() {
                if ni >= needle_lower.len() || needle_lower[ni] != lc {
                    ok = false;
                    break;
                }
                ni += 1;
            }
            if !ok {
                ni = 0;
                break;
            }
            matched_end = Some(byte_idx + rel_idx + ch.len_utf8());
        }
        if ni == needle_lower.len() {
            if let Some(end) = matched_end {
                return Some(&haystack[end..]);
            }
        }
    }
    None
}

pub fn extract_road_name(instruction: &str) -> String {
    let primary = instruction
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if primary.is_empty() {
        return String::new();
    }
    for sep in [
        " con dirección a ",
        " en dirección a ",
        " hacia ",
        " por ",
        " en ",
        " onto ",
        " toward ",
        " on ",
    ] {
        if let Some(raw_tail) = find_case_insensitive_tail(primary, sep) {
            let tail = raw_tail.trim();
            let trimmed = tail
                .split(['\n', ',', '('])
                .next()
                .unwrap_or(tail)
                .trim()
                .trim_end_matches('.');
            if !trimmed.is_empty() {
                return truncate_utf8_bytes(trimmed, MAX_BLE_ROAD_NAME_BYTES);
            }
        }
    }
    truncate_utf8_bytes(primary, MAX_BLE_ROAD_NAME_BYTES)
}

fn extract_roundabout_exit(instruction: &str) -> u32 {
    for (word, num) in [
        ("1.", 1),
        ("1.ª", 1),
        ("primera", 1),
        ("1st", 1),
        ("2.", 2),
        ("2.ª", 2),
        ("segunda", 2),
        ("2nd", 2),
        ("3.", 3),
        ("3.ª", 3),
        ("tercera", 3),
        ("3rd", 3),
        ("4.", 4),
        ("4.ª", 4),
        ("cuarta", 4),
        ("4th", 4),
        ("5.", 5),
        ("5.ª", 5),
        ("quinta", 5),
        ("5th", 5),
    ] {
        if instruction.to_lowercase().contains(word) {
            return num;
        }
    }
    0
}

fn build_traffic_segments(
    route: &Value,
    polyline: &[Point],
    total_distance_m: f64,
    duration_s: u32,
    static_duration_s: u32,
) -> Vec<TrafficSegment> {
    if let Some(intervals) = route
        .get("travelAdvisory")
        .and_then(|ta| ta.get("speedReadingIntervals"))
        .and_then(|s| s.as_array())
    {
        if !intervals.is_empty() && polyline.len() >= 2 {
            let cum = cumulative_distances_m(polyline);
            let geom_total = *cum.last().unwrap_or(&0.0);
            let scale = if geom_total > 1.0 && total_distance_m > 1.0 {
                total_distance_m / geom_total
            } else {
                1.0
            };

            let mut segs = Vec::with_capacity(intervals.len());
            for interval in intervals {
                let s_idx = interval
                    .get("startPolylinePointIndex")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let e_idx = interval
                    .get("endPolylinePointIndex")
                    .and_then(|v| v.as_u64())
                    .unwrap_or((polyline.len() - 1) as u64) as usize;
                let speed = interval
                    .get("speed")
                    .and_then(|v| v.as_str())
                    .unwrap_or("NORMAL");

                let s_off = cum.get(s_idx.min(cum.len() - 1)).copied().unwrap_or(0.0) * scale;
                let e_off = cum.get(e_idx.min(cum.len() - 1)).copied().unwrap_or(total_distance_m) * scale;
                if e_off > s_off {
                    segs.push(TrafficSegment {
                        start_offset_m: s_off.round(),
                        end_offset_m: e_off.round(),
                        level: match speed {
                            "SLOW" => "slow",
                            "TRAFFIC_JAM" => "congested",
                            _ => "free_flow",
                        }
                        .to_string(),
                    });
                }
            }
            if !segs.is_empty() {
                return segs;
            }
        }
    }

    // Pro-tier traffic inference from live duration vs free-flow staticDuration.
    let level = if static_duration_s > 0 && duration_s > 0 {
        let ratio = duration_s as f64 / static_duration_s as f64;
        if ratio <= 1.15 {
            "free_flow"
        } else if ratio <= 1.38 {
            "slow"
        } else if ratio <= 1.75 {
            "congested"
        } else {
            "severe"
        }
    } else {
        "free_flow"
    };

    vec![TrafficSegment {
        start_offset_m: 0.0,
        end_offset_m: total_distance_m.max(1.0).round(),
        level: level.to_string(),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MAX_BLE_INSTRUCTION_BYTES, MAX_BLE_ROAD_NAME_BYTES};
    use serde_json::json;

    #[test]
    fn parse_google_routes_enforces_ble_utf8_byte_limits_and_clean_road_names() {
        let long_instruction = "Gira a la derecha con dirección a Avenida Circunvalar José María Córdova / Carrera 43A\nPasa por Estación de Servicio Terpel a la derecha\nEl destino está a la izquierda";
        let payload = json!({
            "routes": [{
                "distanceMeters": 1200,
                "duration": "180s",
                "staticDuration": "150s",
                "polyline": {
                    "geoJsonLinestring": {
                        "coordinates": [
                            [-75.5700, 6.2100],
                            [-75.5650, 6.2150],
                            [-75.5600, 6.2200]
                        ]
                    }
                },
                "legs": [{
                    "steps": [{
                        "distanceMeters": 1200,
                        "startLocation": {
                            "latLng": { "latitude": 6.2100, "longitude": -75.5700 }
                        },
                        "navigationInstruction": {
                            "maneuver": "TURN_RIGHT",
                            "instructions": long_instruction
                        }
                    }]
                }]
            }]
        });

        let bundles = parse_routes_response(&payload, "test").unwrap();
        assert_eq!(bundles.len(), 1);
        let first = &bundles[0].maneuvers[0];
        assert!(
            first.road_name.len() <= MAX_BLE_ROAD_NAME_BYTES,
            "road_name byte length {} exceeded {}: {:?}",
            first.road_name.len(),
            MAX_BLE_ROAD_NAME_BYTES,
            first.road_name
        );
        assert!(
            first.instruction.len() <= MAX_BLE_INSTRUCTION_BYTES,
            "instruction byte length {} exceeded {}: {:?}",
            first.instruction.len(),
            MAX_BLE_INSTRUCTION_BYTES,
            first.instruction
        );
        assert!(
            !first.road_name.contains("Pasa por"),
            "road_name should use primary line only: {:?}",
            first.road_name
        );
        assert!(first.road_name.starts_with("Avenida Circunvalar"));
    }

    #[test]
    fn extract_road_name_handles_multibyte_case_folding_without_panicking() {
        // Turkish dotted capital 'İ' (2 bytes in UTF-8) expands to 3 bytes when lowercased.
        let extracted = extract_road_name("İSTANBUL continúa por Avenida Libertadores de América y Simón Bolívar");
        assert!(extracted.len() <= MAX_BLE_ROAD_NAME_BYTES);
        assert!(extracted.starts_with("Avenida Libertadores"));
    }
}
