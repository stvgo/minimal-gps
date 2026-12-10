use crate::{
    geo::{distance_u32_m, fnv1a_64_hex},
    models::{
        truncate_utf8_bytes, Maneuver, PlaceItem, Point, RouteBundle, TrafficSegment,
        MAX_BLE_INSTRUCTION_BYTES, MAX_BLE_ROAD_NAME_BYTES, MAX_BLE_ROUNDABOUT_EXIT,
    },
};
use serde_json::Value;

pub async fn search_places_photon_and_mapbox(
    client: &reqwest::Client,
    mapbox_token: &str,
    keywords: &str,
    origin: Option<&Point>,
) -> Vec<PlaceItem> {
    if let Some(places) = search_photon(client, keywords, origin).await {
        if !places.is_empty() {
            return places.into_iter().take(10).collect();
        }
    }
    if !mapbox_token.is_empty() {
        return search_mapbox(client, mapbox_token, keywords, origin)
            .await
            .unwrap_or_default();
    }
    Vec::new()
}

async fn search_photon(
    client: &reqwest::Client,
    keywords: &str,
    origin: Option<&Point>,
) -> Option<Vec<PlaceItem>> {
    let (lat, lon) = match origin {
        Some(p) => (p.latitude_deg.to_string(), p.longitude_deg.to_string()),
        None => ("4.711".to_string(), "-74.072".to_string()),
    };

    let url = format!(
        "https://photon.komoot.io/api/?q={}&lat={}&lon={}&limit=12",
        urlencoding::encode(keywords),
        lat,
        lon
    );

    let res = client
        .get(&url)
        .header("User-Agent", "MotoGPS/1.0")
        .send()
        .await
        .ok()?;

    if !res.status().is_success() {
        return None;
    }

    let json: Value = res.json().await.ok()?;
    let features = json.get("features")?.as_array()?;
    let mut results = Vec::new();

    for f in features {
        let props = f.get("properties")?;
        let country = props.get("country").and_then(|v| v.as_str()).unwrap_or("");
        let countrycode = props.get("countrycode").and_then(|v| v.as_str()).unwrap_or("");
        if !country.is_empty() && country != "Colombia" && countrycode != "CO" {
            continue;
        }

        let coords = f.get("geometry")?.get("coordinates")?.as_array()?;
        if coords.len() < 2 {
            continue;
        }
        let pt = Point::new(coords[0].as_f64()?, coords[1].as_f64()?);

        let name = props.get("name").and_then(|v| v.as_str()).unwrap_or(keywords);
        let city = props
            .get("city")
            .or_else(|| props.get("district"))
            .or_else(|| props.get("state"))
            .and_then(|v| v.as_str())
            .unwrap_or("Colombia");
        let street = props.get("street").and_then(|v| v.as_str()).unwrap_or("");
        let address = if !street.is_empty() {
            format!("{street}, {city}")
        } else {
            name.to_string()
        };

        let dist = origin.map(|o| distance_u32_m(o, &pt));
        results.push(PlaceItem {
            id: props
                .get("osm_id")
                .map(|v| v.to_string())
                .unwrap_or_else(|| name.to_string()),
            name: name.to_string(),
            address,
            city: city.to_string(),
            district: String::new(),
            display_area: city.to_string(),
            location: pt,
            distance_m: dist,
        });
    }

    Some(results)
}

async fn search_mapbox(
    client: &reqwest::Client,
    token: &str,
    keywords: &str,
    origin: Option<&Point>,
) -> Option<Vec<PlaceItem>> {
    let mut url = format!(
        "https://api.mapbox.com/geocoding/v5/mapbox.places/{}.json?access_token={}&country=co&limit=8",
        urlencoding::encode(keywords),
        token
    );
    if let Some(p) = origin {
        url.push_str(&format!("&proximity={},{}", p.longitude_deg, p.latitude_deg));
    }

    let res = client.get(&url).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }

    let json: Value = res.json().await.ok()?;
    let features = json.get("features")?.as_array()?;
    let mut results = Vec::new();

    for f in features {
        let center = f.get("center")?.as_array()?;
        if center.len() < 2 {
            continue;
        }
        let pt = Point::new(center[0].as_f64()?, center[1].as_f64()?);
        let name = f.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let place_name = f.get("place_name").and_then(|v| v.as_str()).unwrap_or("");
        let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("");

        let dist = origin.map(|o| distance_u32_m(o, &pt));
        results.push(PlaceItem {
            id: id.to_string(),
            name: name.to_string(),
            address: place_name.to_string(),
            city: "Colombia".to_string(),
            district: String::new(),
            display_area: place_name.to_string(),
            location: pt,
            distance_m: dist,
        });
    }

    Some(results)
}

pub async fn fetch_mapbox_routes(
    client: &reqwest::Client,
    token: &str,
    origin: &Point,
    dest: &Point,
) -> Result<Vec<RouteBundle>, String> {
    if token.is_empty() {
        return Err("MAPBOX_ACCESS_TOKEN not configured".to_string());
    }
    let url = format!(
        "https://api.mapbox.com/directions/v5/mapbox/driving-traffic/{},{};{},{}?access_token={}&geometries=geojson&steps=true&overview=full&alternatives=true&annotations=congestion",
        origin.longitude_deg, origin.latitude_deg, dest.longitude_deg, dest.latitude_deg, token
    );

    let res = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("Mapbox status: {}", res.status()));
    }

    let json: Value = res.json().await.map_err(|e| e.to_string())?;
    parse_mapbox_routes(&json)
}

pub fn parse_mapbox_routes(json: &Value) -> Result<Vec<RouteBundle>, String> {
    let raw_routes = json
        .get("routes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "No routes found".to_string())?;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut bundles = Vec::new();
    for r in raw_routes.iter().take(3) {
        let total_distance_m = r.get("distance").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let total_duration_s = r
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .round() as u32;

        let mut polyline = Vec::new();
        if let Some(coords) = r
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(|c| c.as_array())
        {
            for c in coords {
                if let (Some(lon), Some(lat)) = (
                    c.get(0).and_then(|v| v.as_f64()),
                    c.get(1).and_then(|v| v.as_f64()),
                ) {
                    polyline.push(Point::new(lon, lat));
                }
            }
        }
        if polyline.len() < 2 {
            continue;
        }

        let mut maneuvers = Vec::new();
        let mut traffic = Vec::new();
        let mut maneuver_id = 1;
        let mut route_offset_m: f64 = 0.0;

        if let Some(legs) = r.get("legs").and_then(|l| l.as_array()) {
            for leg in legs {
                if let Some(steps) = leg.get("steps").and_then(|s| s.as_array()) {
                    for step in steps {
                        let step_dist = step.get("distance").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let name = step.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let instruction = step
                            .get("maneuver")
                            .and_then(|m| m.get("instruction"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let man_type = step
                            .get("maneuver")
                            .and_then(|m| m.get("type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let man_modifier = step
                            .get("maneuver")
                            .and_then(|m| m.get("modifier"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let exit = step
                            .get("maneuver")
                            .and_then(|m| m.get("exit"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;

                        // Mapbox Directions attaches `step.maneuver` to the START of each step.
                        maneuvers.push(Maneuver {
                            id: maneuver_id,
                            maneuver_type: map_maneuver(man_type, man_modifier),
                            route_offset_m: route_offset_m.round(),
                            road_name: truncate_utf8_bytes(name, MAX_BLE_ROAD_NAME_BYTES),
                            instruction: truncate_utf8_bytes(instruction, MAX_BLE_INSTRUCTION_BYTES),
                            roundabout_exit: exit.min(MAX_BLE_ROUNDABOUT_EXIT),
                        });
                        maneuver_id += 1;
                        route_offset_m += step_dist;
                    }
                }

                if let Some(congestions) = leg
                    .get("annotation")
                    .and_then(|a| a.get("congestion"))
                    .and_then(|c| c.as_array())
                {
                    if !congestions.is_empty() {
                        let leg_distance = leg.get("distance").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let seg_dist = leg_distance / congestions.len() as f64;
                        let mut seg_start = 0.0;
                        for c in congestions {
                            let seg_end = seg_start + seg_dist;
                            traffic.push(TrafficSegment {
                                start_offset_m: seg_start.round(),
                                end_offset_m: seg_end.round(),
                                level: map_traffic(c.as_str().unwrap_or("")),
                            });
                            seg_start = seg_end;
                        }
                    }
                }
            }
        }

        let mut sig = String::new();
        let step = (polyline.len() / 16).max(1);
        for (i, pt) in polyline.iter().enumerate() {
            if i == 0 || i == polyline.len() - 1 || i % step == 0 {
                sig.push_str(&format!("{:.5},{:.5};", pt.latitude_deg, pt.longitude_deg));
            }
        }
        let route_id = format!("mapbox-{}", &fnv1a_64_hex(&sig)[..12]);

        bundles.push(RouteBundle {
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

    Ok(bundles)
}

fn map_maneuver(mtype: &str, modifier: &str) -> String {
    match mtype {
        "arrive" => "arrive".to_string(),
        "roundabout" | "rotary" => {
            if modifier == "exit" {
                "exit".to_string()
            } else {
                "roundabout".to_string()
            }
        }
        _ => {
            if modifier.contains("right") {
                if modifier.contains("sharp") {
                    "sharp_right".to_string()
                } else if modifier.contains("slight") {
                    "slight_right".to_string()
                } else if modifier.contains("uturn") {
                    "u_turn_right".to_string()
                } else {
                    "right".to_string()
                }
            } else if modifier.contains("left") {
                if modifier.contains("sharp") {
                    "sharp_left".to_string()
                } else if modifier.contains("slight") {
                    "slight_left".to_string()
                } else if modifier.contains("uturn") {
                    "u_turn_left".to_string()
                } else {
                    "left".to_string()
                }
            } else {
                "continue".to_string()
            }
        }
    }
}

fn map_traffic(c: &str) -> String {
    match c.to_lowercase().as_str() {
        "severe" => "severe".to_string(),
        "heavy" => "congested".to_string(),
        "moderate" => "slow".to_string(),
        _ => "free_flow".to_string(),
    }
}
