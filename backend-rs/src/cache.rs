use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

#[derive(Debug)]
struct CacheEntry<V> {
    value: V,
    inserted_at: Instant,
    expires_at: Instant,
    last_access: AtomicU64,
}

pub struct TtlCache<V> {
    entries: RwLock<HashMap<String, CacheEntry<V>>>,
    max_entries: usize,
    tick: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries: max_entries.max(8),
            tick: AtomicU64::new(1),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub async fn get(&self, key: &str) -> Option<V> {
        self.get_within_age(key, None).await
    }

    pub async fn get_within_age(&self, key: &str, max_age: Option<Duration>) -> Option<V> {
        let now = Instant::now();
        let guard = self.entries.read().await;
        if let Some(entry) = guard.get(key) {
            if now <= entry.expires_at {
                if let Some(limit) = max_age {
                    if now.duration_since(entry.inserted_at) > limit {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                }
                let access = self.tick.fetch_add(1, Ordering::Relaxed);
                entry.last_access.store(access, Ordering::Relaxed);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.value.clone());
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub async fn insert(&self, key: String, value: V, ttl: Duration) {
        let now = Instant::now();
        let access = self.tick.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.entries.write().await;

        if guard.len() >= self.max_entries && !guard.contains_key(&key) {
            guard.retain(|_, v| now <= v.expires_at);
            while guard.len() >= self.max_entries {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.last_access.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }

        guard.insert(
            key,
            CacheEntry {
                value,
                inserted_at: now,
                expires_at: now + ttl,
                last_access: AtomicU64::new(access),
            },
        );
    }

    pub async fn take(&self, key: &str) -> Option<V> {
        let now = Instant::now();
        let mut guard = self.entries.write().await;
        let entry = guard.remove(key)?;
        if now <= entry.expires_at {
            Some(entry.value)
        } else {
            None
        }
    }

    pub async fn stats(&self) -> (usize, u64, u64) {
        let guard = self.entries.read().await;
        (
            guard.len(),
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

pub fn quantize_coord(deg: f64, grid_deg: f64) -> i64 {
    (deg / grid_deg).round() as i64
}

pub fn places_cache_key(
    keywords: &str,
    origin: Option<(f64, f64)>,
    region: &str,
) -> String {
    let norm_kw = keywords
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    match origin {
        // ~500 m quantization so nearby searches hit cache cleanly
        Some((lon, lat)) => format!(
            "pl:{}:{}:{}:{}",
            region.to_lowercase(),
            quantize_coord(lat, 0.005),
            quantize_coord(lon, 0.005),
            norm_kw
        ),
        None => format!("pl:{}:none:{}", region.to_lowercase(), norm_kw),
    }
}

pub fn routes_cache_key(
    origin_lat: f64,
    origin_lon: f64,
    dest_lat: f64,
    dest_lon: f64,
    provider_tag: &str,
    via_sig: &str,
) -> String {
    // ~110 m grid so slightly jittered GPS fixes reuse cached route options within TTL
    format!(
        "rt:{}:{}:{},{}:{},{}:{}",
        provider_tag,
        via_sig,
        quantize_coord(origin_lat, 0.001),
        quantize_coord(origin_lon, 0.001),
        quantize_coord(dest_lat, 0.001),
        quantize_coord(dest_lon, 0.001),
        if via_sig.is_empty() { "base" } else { "via" }
    )
}
