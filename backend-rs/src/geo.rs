use crate::models::Point;

const EARTH_RADIUS_M: f64 = 6_371_000.0;

pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let lat1_rad = lat1.to_radians();
    let lat2_rad = lat2.to_radians();
    let a = (d_lat * 0.5).sin().powi(2)
        + lat1_rad.cos() * lat2_rad.cos() * (d_lon * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).max(0.0).sqrt());
    EARTH_RADIUS_M * c
}

pub fn point_distance_m(a: &Point, b: &Point) -> f64 {
    haversine_m(a.latitude_deg, a.longitude_deg, b.latitude_deg, b.longitude_deg)
}

pub fn distance_u32_m(a: &Point, b: &Point) -> u32 {
    point_distance_m(a, b).round().max(0.0) as u32
}

pub fn polyline_length_m(points: &[Point]) -> f64 {
    if points.len() < 2 {
        return 0.0;
    }
    points
        .windows(2)
        .map(|w| point_distance_m(&w[0], &w[1]))
        .sum()
}

pub fn cumulative_distances_m(points: &[Point]) -> Vec<f64> {
    let mut out = Vec::with_capacity(points.len());
    let mut acc = 0.0;
    for (idx, pt) in points.iter().enumerate() {
        if idx > 0 {
            acc += point_distance_m(&points[idx - 1], pt);
        }
        out.push(acc);
    }
    out
}

pub fn point_to_segment_projection_m(p: &Point, a: &Point, b: &Point) -> (f64, f64) {
    let ref_lat = ((a.latitude_deg + b.latitude_deg + p.latitude_deg) / 3.0).to_radians();
    let cos_lat = ref_lat.cos();
    let ax = (a.longitude_deg - p.longitude_deg).to_radians() * cos_lat * EARTH_RADIUS_M;
    let ay = (a.latitude_deg - p.latitude_deg).to_radians() * EARTH_RADIUS_M;
    let bx = (b.longitude_deg - p.longitude_deg).to_radians() * cos_lat * EARTH_RADIUS_M;
    let by = (b.latitude_deg - p.latitude_deg).to_radians() * EARTH_RADIUS_M;

    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        return ((ax * ax + ay * ay).sqrt(), 0.0);
    }
    let t = (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0);
    let px = ax + t * dx;
    let py = ay + t * dy;
    ((px * px + py * py).sqrt(), t)
}

pub fn point_to_segment_distance_m(p: &Point, a: &Point, b: &Point) -> f64 {
    point_to_segment_projection_m(p, a, b).0
}

pub fn min_distance_to_polyline_m(p: &Point, line: &[Point]) -> f64 {
    if line.is_empty() {
        return f64::INFINITY;
    }
    if line.len() == 1 {
        return point_distance_m(p, &line[0]);
    }
    let mut best = f64::INFINITY;
    for seg in line.windows(2) {
        let d = point_to_segment_distance_m(p, &seg[0], &seg[1]);
        if d < best {
            best = d;
        }
    }
    best
}

pub fn bearing_deg(a: &Point, b: &Point) -> f64 {
    let lat1 = a.latitude_deg.to_radians();
    let lat2 = b.latitude_deg.to_radians();
    let d_lon = (b.longitude_deg - a.longitude_deg).to_radians();
    let y = d_lon.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * d_lon.cos();
    let deg = y.atan2(x).to_degrees();
    (deg + 360.0) % 360.0
}

pub fn bearing_bucket(deg: f64) -> u8 {
    (((deg + 22.5) % 360.0) / 45.0).floor() as u8
}

/// Ramer-Douglas-Peucker simplification bounded by `max_points`.
pub fn rdp_simplify(points: &[Point], epsilon_m: f64, max_points: usize) -> Vec<Point> {
    if points.len() <= 2 || max_points <= 2 {
        return points.to_vec();
    }

    let mut eps = epsilon_m.max(1.0);
    for _ in 0..6 {
        let simplified = rdp_pass(points, eps);
        if simplified.len() <= max_points {
            return simplified;
        }
        eps *= 1.65;
    }

    let simplified = rdp_pass(points, eps);
    if simplified.len() <= max_points {
        return simplified;
    }
    let step = (simplified.len() - 1) as f64 / (max_points - 1) as f64;
    let mut out = Vec::with_capacity(max_points);
    for i in 0..(max_points - 1) {
        let idx = ((i as f64) * step).round() as usize;
        out.push(simplified[idx.min(simplified.len() - 1)].clone());
    }
    out.push(simplified.last().unwrap().clone());
    out
}

fn rdp_pass(points: &[Point], epsilon_m: f64) -> Vec<Point> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[points.len() - 1] = true;
    let mut stack = vec![(0usize, points.len() - 1)];

    while let Some((first, last)) = stack.pop() {
        if last <= first + 1 {
            continue;
        }
        let mut max_dist = 0.0;
        let mut furthest = first;
        for i in (first + 1)..last {
            let d = point_to_segment_distance_m(&points[i], &points[first], &points[last]);
            if d > max_dist {
                max_dist = d;
                furthest = i;
            }
        }
        if max_dist > epsilon_m && furthest > first {
            keep[furthest] = true;
            stack.push((first, furthest));
            stack.push((furthest, last));
        }
    }

    points
        .iter()
        .enumerate()
        .filter_map(|(i, p)| if keep[i] { Some(p.clone()) } else { None })
        .collect()
}

/// Symmetric overlap ratio in `[0.0, 1.0]` between two polylines within `tolerance_m`.
pub fn polyline_overlap_ratio(a: &[Point], b: &[Point], tolerance_m: f64) -> f64 {
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let frac = |src: &[Point], dst: &[Point]| -> f64 {
        let sample_count = src.len().min(32);
        let mut hits = 0usize;
        for i in 0..sample_count {
            let idx = if sample_count == 1 {
                0
            } else {
                i * (src.len() - 1) / (sample_count - 1)
            };
            if min_distance_to_polyline_m(&src[idx], dst) <= tolerance_m {
                hits += 1;
            }
        }
        hits as f64 / sample_count as f64
    };
    frac(a, b).min(frac(b, a))
}

/// Deterministic 64-bit FNV-1a hex digest so `route_id`s remain stable across restarts.
pub fn fnv1a_64_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Decode standard Google Encoded Polyline (precision 1e5).
pub fn decode_encoded_polyline(encoded: &str) -> Vec<Point> {
    let bytes = encoded.as_bytes();
    let mut index = 0usize;
    let mut lat: i64 = 0;
    let mut lon: i64 = 0;
    let mut points = Vec::new();

    while index < bytes.len() {
        let d_lat = match decode_next_value(bytes, &mut index) {
            Some(v) => v,
            None => break,
        };
        let d_lon = match decode_next_value(bytes, &mut index) {
            Some(v) => v,
            None => break,
        };
        lat += d_lat;
        lon += d_lon;
        points.push(Point::new(
            (lon as f64) / 1e5,
            (lat as f64) / 1e5,
        ));
    }
    points
}

fn decode_next_value(bytes: &[u8], index: &mut usize) -> Option<i64> {
    let mut result: i64 = 0;
    let mut shift: u32 = 0;
    loop {
        if *index >= bytes.len() {
            return None;
        }
        let b = (bytes[*index] as i64) - 63;
        *index += 1;
        if b < 0 {
            return None;
        }
        result |= (b & 0x1f) << shift;
        shift += 5;
        if b < 0x20 || shift > 60 {
            break;
        }
    }
    Some(if (result & 1) != 0 {
        !(result >> 1)
    } else {
        result >> 1
    })
}
