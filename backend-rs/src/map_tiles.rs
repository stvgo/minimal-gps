use crate::cache::TtlCache;
use bytes::Bytes;
use geo_types::Geometry;
use mvt_reader::{feature::Value as MvtValue, Reader as MvtReader};
use pmtiles::{
    AsyncBackend, AsyncPmTilesReader, BackendResponse, MokaCache, PmtError, PmtResult, TileCoord,
    TileType,
};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    f64::consts::PI,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, RwLock, Semaphore};
use tracing::{info, warn};
use url::Url;

const MAP_ZOOM: u32 = 15;
const MAP_GRID_SIZE: u32 = 1 << MAP_ZOOM; // 32_768
const MAXIMUM_WEB_MERCATOR_LAT: f64 = 85.051_128_78;
const MAXIMUM_FEATURES_PER_TILE: usize = 11_500;
const MAXIMUM_POINTS_PER_TILE: usize = 110_000;
const MAXIMUM_POINTS_PER_FEATURE: usize = 2_048;
/// Margin beyond each tile's GCJ-02 bounding box (in microdegrees) used to clip
/// road polylines so long Overpass ways never violate the BLE MapScene ±100,000 E6
/// coordinate delta limit relative to a rider's view origin.
const ROAD_CLIP_MARGIN_E6: i32 = 25_000;
const BUILDING_CLIP_MARGIN_E6: i32 = 40_000;
const MAXIMUM_TILE_BYTES: usize = 8 * 1024 * 1024;
const MAXIMUM_RANGE_BYTES: usize = 8 * 1024 * 1024;
const MAXIMUM_DOWNLOAD_TILES: u64 = 38_000;

const DISK_TILE_TTL_SECS: u64 = 30 * 86_400;
const MEMORY_TILE_TTL: Duration = Duration::from_secs(7 * 86_400);
const STALE_TILE_TTL: Duration = Duration::from_secs(300);
const NEGATIVE_TILE_TTL: Duration = Duration::from_secs(20);
const MEMORY_CITY_TTL: Duration = Duration::from_secs(3_600);

const MAX_DISK_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DISK_CACHE_FILES: usize = 20_000;
const DISK_PRUNE_INTERVAL_WRITES: u64 = 128;

const PMTILES_MANIFEST_URL: &str = "https://build-metadata.protomaps.dev/builds.json";
const PMTILES_METADATA_REFRESH_INTERVAL: Duration = Duration::from_secs(86_400);
const PMTILES_METADATA_FAILURE_BACKOFF: Duration = Duration::from_secs(60);
const PMTILES_RANGE_TIMEOUT: Duration = Duration::from_secs(8);

const OVERPASS_QUERY_TIMEOUT_SECS: u64 = 5;
const OVERPASS_HTTP_TIMEOUT: Duration = Duration::from_secs(6);
const OVERPASS_TOTAL_BUDGET: Duration = Duration::from_secs(8);
const OVERPASS_ERROR_COOLDOWN: Duration = Duration::from_secs(60);
const OVERPASS_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(120);

const NOMINATIM_MIN_SPACING: Duration = Duration::from_millis(1_100);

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

    fn too_large(message: impl Into<String>) -> Self {
        Self {
            status_code: 503,
            code: "MAP_TILE_TOO_LARGE",
            message: message.into(),
            retryable: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PmTilesBuildSelection {
    pub url: String,
    pub revision: String,
    pub schema_version: Option<String>,
    pub uploaded_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProtomapsBuildItem {
    #[serde(default)]
    key: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    uploaded: String,
    #[serde(default)]
    version: String,
}

#[derive(Clone)]
struct HttpRangeBackend {
    client: reqwest::Client,
    url: String,
    slots: Arc<Semaphore>,
}

impl HttpRangeBackend {
    fn new(client: reqwest::Client, url: String, slots: Arc<Semaphore>) -> Self {
        Self { client, url, slots }
    }
}

impl AsyncBackend for HttpRangeBackend {
    async fn read(&self, offset: u64, length: usize) -> PmtResult<BackendResponse> {
        if length == 0 || length > MAXIMUM_RANGE_BYTES {
            return Err(PmtError::Reading(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PMTiles byte range length",
            )));
        }
        let requested_end = offset
            .checked_add(length as u64 - 1)
            .ok_or_else(|| PmtError::Reading(io::Error::new(io::ErrorKind::InvalidInput, "range overflow")))?;

        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| PmtError::Reading(io::Error::new(io::ErrorKind::Other, "range semaphore closed")))?;

        let resp = self
            .client
            .get(&self.url)
            .header(reqwest::header::RANGE, format!("bytes={offset}-{requested_end}"))
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(
                reqwest::header::USER_AGENT,
                "moto-gps-waveshare-gateway/0.2 (+https://github.com/stvgo/moto-gps-waveshare)",
            )
            .timeout(PMTILES_RANGE_TIMEOUT)
            .send()
            .await
            .map_err(|e| PmtError::Reading(io::Error::new(io::ErrorKind::TimedOut, e.to_string())))?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            return Err(PmtError::Reading(io::Error::new(
                io::ErrorKind::NotFound,
                format!("HTTP {status}"),
            )));
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(PmtError::Reading(io::Error::new(
                io::ErrorKind::Other,
                format!("unexpected HTTP status {status}"),
            )));
        }

        let content_range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                PmtError::Reading(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing Content-Range header",
                ))
            })?;

        let (actual_start, actual_end, total) = parse_content_range(content_range).ok_or_else(|| {
            PmtError::Reading(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Content-Range: {content_range}"),
            ))
        })?;

        let initial_eof = offset == 0 && total > 0 && total < length as u64 && actual_end == total - 1;
        if actual_start != offset
            || (!initial_eof && actual_end != requested_end)
            || total <= actual_end
            || actual_end < offset
        {
            return Err(PmtError::Reading(io::Error::new(
                io::ErrorKind::InvalidData,
                "mismatched Content-Range bounds",
            )));
        }

        let expected_len = usize::try_from(actual_end - offset + 1).map_err(|_| {
            PmtError::Reading(io::Error::new(io::ErrorKind::InvalidData, "range too large"))
        })?;
        if expected_len > MAXIMUM_RANGE_BYTES {
            return Err(PmtError::Reading(io::Error::new(
                io::ErrorKind::InvalidData,
                "range exceeds maximum bytes",
            )));
        }

        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let body = resp.bytes().await.map_err(|e| {
            PmtError::Reading(io::Error::new(io::ErrorKind::UnexpectedEof, e.to_string()))
        })?;

        if body.len() != expected_len {
            return Err(PmtError::UnexpectedNumberOfBytesReturned(
                expected_len,
                body.len(),
            ));
        }

        Ok(match etag {
            Some(tag) => BackendResponse::new_with_version(body, tag),
            None => BackendResponse::new(body),
        })
    }
}

fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    let total = total_part.trim().parse::<u64>().ok()?;
    Some((start, end, total))
}

#[derive(Debug, Clone)]
enum PmTilesMode {
    Disabled,
    Auto { manifest_url: String },
    Fixed(String),
}

struct PmTilesState {
    source: Option<PmTilesBuildSelection>,
    reader: Option<Arc<AsyncPmTilesReader<HttpRangeBackend, MokaCache>>>,
    last_metadata_attempt: Option<Instant>,
    metadata_failed: bool,
    last_metadata_refresh: Option<String>,
    last_success_at: Option<String>,
    last_error: Option<String>,
}

impl Default for PmTilesState {
    fn default() -> Self {
        Self {
            source: None,
            reader: None,
            last_metadata_attempt: None,
            metadata_failed: false,
            last_metadata_refresh: None,
            last_success_at: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MapSourceStatus {
    pub enabled: bool,
    pub provider: &'static str,
    pub pmtiles_mode: &'static str,
    pub pmtiles_revision: Option<String>,
    pub pmtiles_last_error: Option<String>,
    pub pmtiles_last_success_at: Option<String>,
    pub overpass_fallback_urls: usize,
    pub cache_dir: String,
}

pub struct MapTileManager {
    disk_dir: PathBuf,
    tile_cache: TtlCache<Bytes>,
    negative_cache: TtlCache<MapServiceError>,
    city_cache: TtlCache<serde_json::Value>,
    tile_locks: Mutex<HashMap<(u32, u32), Arc<Mutex<()>>>>,
    pmtiles_mode: PmTilesMode,
    pmtiles_client: reqwest::Client,
    pmtiles_range_slots: Arc<Semaphore>,
    pmtiles_tile_slots: Arc<Semaphore>,
    pmtiles_refresh_lock: Mutex<()>,
    pmtiles_state: RwLock<PmTilesState>,
    overpass_urls: Vec<String>,
    overpass_slots: Arc<Semaphore>,
    overpass_cooldowns: Mutex<HashMap<String, Instant>>,
    nominatim_slots: Arc<Semaphore>,
    nominatim_last_call: Mutex<Option<Instant>>,
    disk_write_count: AtomicU64,
}

impl MapTileManager {
    pub fn new(disk_dir: PathBuf) -> Self {
        let pmtiles_env = std::env::var("MOTO_MAP_PMTILES_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let pmtiles_mode = match pmtiles_env.as_deref() {
            Some("disabled") => PmTilesMode::Disabled,
            Some("auto") | None => PmTilesMode::Auto {
                manifest_url: PMTILES_MANIFEST_URL.to_string(),
            },
            Some(url) => match validate_pmtiles_url(url) {
                Ok(validated) => PmTilesMode::Fixed(validated),
                Err(msg) => {
                    warn!("Ignoring invalid MOTO_MAP_PMTILES_URL ({}): {}", url, msg);
                    PmTilesMode::Disabled
                }
            },
        };

        let overpass_urls = match std::env::var("MOTO_OVERPASS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(url) => vec![url],
            None => DEFAULT_OVERPASS_URLS.iter().map(|s| (*s).to_string()).collect(),
        };

        Self::build(disk_dir, pmtiles_mode, overpass_urls)
    }

    #[cfg(test)]
    pub fn with_test_sources(
        disk_dir: PathBuf,
        pmtiles_url: Option<&str>,
        overpass_urls: Vec<String>,
    ) -> Self {
        let mode = match pmtiles_url {
            None | Some("disabled") => PmTilesMode::Disabled,
            Some("auto") => PmTilesMode::Auto {
                manifest_url: PMTILES_MANIFEST_URL.to_string(),
            },
            Some(url) => PmTilesMode::Fixed(url.to_string()),
        };
        Self::build(disk_dir, mode, overpass_urls)
    }

    fn build(disk_dir: PathBuf, pmtiles_mode: PmTilesMode, overpass_urls: Vec<String>) -> Self {
        let pmtiles_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .pool_max_idle_per_host(8)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build pmtiles http client");

        let mut initial_state = PmTilesState::default();
        match &pmtiles_mode {
            PmTilesMode::Fixed(url) => {
                initial_state.source = Some(PmTilesBuildSelection {
                    url: url.clone(),
                    revision: revision_from_url(url),
                    schema_version: None,
                    uploaded_at: None,
                });
            }
            PmTilesMode::Auto { .. } => {
                if let Some(saved) = read_saved_pmtiles_source(&disk_dir) {
                    initial_state.source = Some(saved);
                }
            }
            PmTilesMode::Disabled => {}
        }

        Self {
            disk_dir,
            tile_cache: TtlCache::new(2_048),
            negative_cache: TtlCache::new(1_024),
            city_cache: TtlCache::new(256),
            tile_locks: Mutex::new(HashMap::new()),
            pmtiles_mode,
            pmtiles_client,
            pmtiles_range_slots: Arc::new(Semaphore::new(6)),
            pmtiles_tile_slots: Arc::new(Semaphore::new(6)),
            pmtiles_refresh_lock: Mutex::new(()),
            pmtiles_state: RwLock::new(initial_state),
            overpass_urls,
            overpass_slots: Arc::new(Semaphore::new(3)),
            overpass_cooldowns: Mutex::new(HashMap::new()),
            nominatim_slots: Arc::new(Semaphore::new(1)),
            nominatim_last_call: Mutex::new(None),
            disk_write_count: AtomicU64::new(0),
        }
    }

    pub async fn status(&self) -> MapSourceStatus {
        let st = self.pmtiles_state.read().await;
        let (pmtiles_mode, provider) = match self.pmtiles_mode {
            PmTilesMode::Disabled => ("disabled", "openstreetmap-overpass"),
            PmTilesMode::Auto { .. } => ("auto", "protomaps-pmtiles"),
            PmTilesMode::Fixed(_) => ("fixed", "protomaps-pmtiles"),
        };
        MapSourceStatus {
            enabled: true,
            provider,
            pmtiles_mode,
            pmtiles_revision: st.source.as_ref().map(|s| s.revision.clone()),
            pmtiles_last_error: st.last_error.clone(),
            pmtiles_last_success_at: st.last_success_at.clone(),
            overpass_fallback_urls: self.overpass_urls.len(),
            cache_dir: self.disk_dir.display().to_string(),
        }
    }

    pub async fn get_tile(
        &self,
        client: &reqwest::Client,
        z: i32,
        x: i32,
        y: i32,
    ) -> Result<Bytes, MapServiceError> {
        let (x, y) = validate_tile_coords(z, x, y)?;
        let cache_key = format!("15:{x}:{y}");

        if let Some(cached) = self.tile_cache.get(&cache_key).await {
            return Ok(cached);
        }

        if let Some(recent_err) = self.negative_cache.get(&cache_key).await {
            return Err(recent_err);
        }

        let lock = {
            let mut locks = self.tile_locks.lock().await;
            if locks.len() > 4096 {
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
        if let Some(recent_err) = self.negative_cache.get(&cache_key).await {
            return Err(recent_err);
        }

        let disk_path = self.disk_dir.join(format!("15-{x}-{y}.json"));
        let stale_fallback = match read_disk_tile(&disk_path, x, y).await {
            Some((bytes, true)) => {
                self.tile_cache
                    .insert(cache_key, bytes.clone(), MEMORY_TILE_TTL)
                    .await;
                return Ok(bytes);
            }
            Some((bytes, false)) => Some(bytes),
            None => None,
        };

        let mut last_err: Option<MapServiceError> = None;

        if !matches!(self.pmtiles_mode, PmTilesMode::Disabled) {
            match self.fetch_tile_from_pmtiles(x, y).await {
                Ok(bytes) => {
                    self.store_tile(&cache_key, &disk_path, bytes.clone()).await;
                    return Ok(bytes);
                }
                Err(err) => {
                    warn!(
                        "PMTiles fetch failed for 15/{}/{} ({}): {}; trying fallback",
                        x, y, err.code, err.message
                    );
                    if err.code == "MAP_TILE_TOO_LARGE" {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }

        if !self.overpass_urls.is_empty() {
            match self.fetch_tile_from_overpass(client, x, y).await {
                Ok(bytes) => {
                    self.store_tile(&cache_key, &disk_path, bytes.clone()).await;
                    return Ok(bytes);
                }
                Err(err) => {
                    warn!(
                        "Overpass fetch failed for 15/{}/{} ({}): {}",
                        x, y, err.code, err.message
                    );
                    last_err = Some(err);
                }
            }
        }

        let err = last_err.unwrap_or_else(|| MapServiceError::upstream("no map tile source available"));
        if let Some(stale) = stale_fallback {
            warn!(
                "Serving stale cached map tile 15/{}/{} after upstream error: {}",
                x, y, err.message
            );
            self.tile_cache
                .insert(cache_key, stale.clone(), STALE_TILE_TTL)
                .await;
            return Ok(stale);
        }

        self.negative_cache
            .insert(cache_key, err.clone(), NEGATIVE_TILE_TTL)
            .await;
        Err(err)
    }

    async fn store_tile(&self, cache_key: &str, disk_path: &Path, bytes: Bytes) {
        self.tile_cache
            .insert(cache_key.to_string(), bytes.clone(), MEMORY_TILE_TTL)
            .await;
        if let Err(e) = write_disk_tile(disk_path, &bytes).await {
            warn!("Failed writing tile cache {}: {}", disk_path.display(), e);
            return;
        }
        let writes = self.disk_write_count.fetch_add(1, Ordering::Relaxed) + 1;
        if writes % DISK_PRUNE_INTERVAL_WRITES == 0 {
            let dir = self.disk_dir.clone();
            tokio::spawn(async move {
                prune_disk_tiles(&dir, MAX_DISK_CACHE_BYTES, MAX_DISK_CACHE_FILES).await;
            });
        }
    }

    async fn fetch_tile_from_pmtiles(&self, x: u32, y: u32) -> Result<Bytes, MapServiceError> {
        let _permit = self
            .pmtiles_tile_slots
            .acquire()
            .await
            .map_err(|_| MapServiceError::busy("pmtiles semaphore closed"))?;

        let (reader, revision) = self.ensure_pmtiles_reader(false).await?;
        let coord = TileCoord::new(MAP_ZOOM as u8, x, y)
            .map_err(|e| MapServiceError::invalid(format!("invalid PMTiles coord: {e}")))?;

        let raw_mvt = match reader.get_tile_decompressed(coord).await {
            Ok(opt) => opt,
            Err(err) if should_refresh_pmtiles_build(&err) && matches!(self.pmtiles_mode, PmTilesMode::Auto { .. }) => {
                warn!("PMTiles archive rotated/stale ({err}); refreshing build manifest");
                let (fresh_reader, fresh_rev) = self.ensure_pmtiles_reader(true).await?;
                let retried = fresh_reader
                    .get_tile_decompressed(coord)
                    .await
                    .map_err(|e| self.record_pmtiles_error_sync_msg(e))?;
                return self.encode_pmtiles_tile(x, y, &fresh_rev, retried).await;
            }
            Err(err) => {
                self.record_pmtiles_error(&err.to_string()).await;
                return Err(MapServiceError::upstream(format!("PMTiles read error: {err}")));
            }
        };

        self.encode_pmtiles_tile(x, y, &revision, raw_mvt).await
    }

    async fn encode_pmtiles_tile(
        &self,
        x: u32,
        y: u32,
        revision: &str,
        raw_mvt: Option<Bytes>,
    ) -> Result<Bytes, MapServiceError> {
        let bbox = tile_bounds_wgs84(x, y);
        let retrieved_at = current_utc_iso8601();
        let rev = revision.to_string();

        let encoded = tokio::task::spawn_blocking(move || -> Result<Bytes, MapServiceError> {
            let doc = transform_mvt_tile(raw_mvt.as_deref(), x, y, bbox, &rev, &retrieved_at)?;
            let vec = serde_json::to_vec(&doc)
                .map_err(|e| MapServiceError::upstream(format!("JSON encode failed: {e}")))?;
            if vec.len() > MAXIMUM_TILE_BYTES {
                return Err(MapServiceError::too_large(
                    "map tile JSON exceeds the size limit",
                ));
            }
            Ok(Bytes::from(vec))
        })
        .await
        .map_err(|e| MapServiceError::upstream(format!("tile decode worker failed: {e}")))??;

        let mut st = self.pmtiles_state.write().await;
        st.last_success_at = Some(current_utc_iso8601());
        st.last_error = None;
        Ok(encoded)
    }

    async fn record_pmtiles_error(&self, msg: &str) {
        let mut st = self.pmtiles_state.write().await;
        st.last_error = Some(msg.to_string());
    }

    fn record_pmtiles_error_sync_msg(&self, err: PmtError) -> MapServiceError {
        let msg = format!("PMTiles read error after refresh: {err}");
        let state = &self.pmtiles_state;
        if let Ok(mut guard) = state.try_write() {
            guard.last_error = Some(msg.clone());
        }
        MapServiceError::upstream(msg)
    }

    async fn ensure_pmtiles_reader(
        &self,
        force_refresh: bool,
    ) -> Result<(Arc<AsyncPmTilesReader<HttpRangeBackend, MokaCache>>, String), MapServiceError> {
        if !force_refresh {
            let st = self.pmtiles_state.read().await;
            let stale_manifest = match (&self.pmtiles_mode, st.last_metadata_attempt) {
                (PmTilesMode::Auto { .. }, Some(last)) => {
                    let window = if st.metadata_failed {
                        PMTILES_METADATA_FAILURE_BACKOFF
                    } else {
                        PMTILES_METADATA_REFRESH_INTERVAL
                    };
                    last.elapsed() >= window
                }
                (PmTilesMode::Auto { .. }, None) => true,
                _ => false,
            };
            if !stale_manifest {
                if let (Some(reader), Some(source)) = (&st.reader, &st.source) {
                    return Ok((reader.clone(), source.revision.clone()));
                }
            }
        }

        let _refresh_guard = self.pmtiles_refresh_lock.lock().await;

        {
            let st = self.pmtiles_state.read().await;
            let should_skip = match (&self.pmtiles_mode, st.last_metadata_attempt) {
                (PmTilesMode::Auto { .. }, Some(last)) if st.metadata_failed => {
                    last.elapsed() < PMTILES_METADATA_FAILURE_BACKOFF
                }
                (PmTilesMode::Auto { .. }, Some(last)) if !force_refresh => {
                    last.elapsed() < PMTILES_METADATA_REFRESH_INTERVAL
                }
                (PmTilesMode::Fixed(_), _) if !force_refresh => true,
                _ => false,
            };
            if should_skip {
                if let (Some(reader), Some(source)) = (&st.reader, &st.source) {
                    return Ok((reader.clone(), source.revision.clone()));
                }
                if st.metadata_failed && st.source.is_none() {
                    return Err(MapServiceError::upstream(
                        st.last_error
                            .clone()
                            .unwrap_or_else(|| "PMTiles manifest unavailable".into()),
                    ));
                }
            }
        }

        let manifest_url = match &self.pmtiles_mode {
            PmTilesMode::Disabled => {
                return Err(MapServiceError::upstream("PMTiles disabled"));
            }
            PmTilesMode::Fixed(url) => {
                let source = PmTilesBuildSelection {
                    url: url.clone(),
                    revision: revision_from_url(url),
                    schema_version: None,
                    uploaded_at: None,
                };
                return self.open_pmtiles_reader(source).await;
            }
            PmTilesMode::Auto { manifest_url } => manifest_url.clone(),
        };

        let existing_source = self.pmtiles_state.read().await.source.clone();
        match self.fetch_latest_manifest(&manifest_url).await {
            Ok(selected) => {
                let same_url = existing_source
                    .as_ref()
                    .map(|s| s.url == selected.url)
                    .unwrap_or(false);
                if same_url {
                    let mut st = self.pmtiles_state.write().await;
                    st.last_metadata_attempt = Some(Instant::now());
                    st.metadata_failed = false;
                    st.last_metadata_refresh = Some(current_utc_iso8601());
                    if let Some(reader) = &st.reader {
                        return Ok((reader.clone(), selected.revision));
                    }
                }
                let result = self.open_pmtiles_reader(selected.clone()).await?;
                let _ = write_saved_pmtiles_source(&self.disk_dir, &selected);
                let mut st = self.pmtiles_state.write().await;
                st.last_metadata_attempt = Some(Instant::now());
                st.metadata_failed = false;
                st.last_metadata_refresh = Some(current_utc_iso8601());
                st.last_error = None;
                info!(
                    "Active Protomaps PMTiles build: {} (schema {})",
                    selected.revision,
                    selected.schema_version.as_deref().unwrap_or("unknown")
                );
                Ok(result)
            }
            Err(err_msg) => {
                {
                    let mut st = self.pmtiles_state.write().await;
                    st.last_metadata_attempt = Some(Instant::now());
                    st.metadata_failed = true;
                    st.last_error = Some(err_msg.clone());
                }
                if let Some(fallback_source) = existing_source {
                    if let Ok(opened) = self.open_pmtiles_reader(fallback_source).await {
                        return Ok(opened);
                    }
                }
                Err(MapServiceError::upstream(err_msg))
            }
        }
    }

    async fn fetch_latest_manifest(&self, manifest_url: &str) -> Result<PmTilesBuildSelection, String> {
        let resp = self
            .pmtiles_client
            .get(manifest_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::USER_AGENT,
                "moto-gps-waveshare-gateway/0.2 (+https://github.com/stvgo/moto-gps-waveshare)",
            )
            .timeout(PMTILES_RANGE_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Protomaps manifest request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("Protomaps manifest HTTP {}", resp.status()));
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Protomaps manifest read error: {e}"))?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err("Protomaps manifest exceeds 2 MiB limit".into());
        }

        let items: Vec<ProtomapsBuildItem> = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Invalid Protomaps manifest JSON: {e}"))?;
        select_latest_build(&items).map_err(|e| e.message)
    }

    async fn open_pmtiles_reader(
        &self,
        source: PmTilesBuildSelection,
    ) -> Result<(Arc<AsyncPmTilesReader<HttpRangeBackend, MokaCache>>, String), MapServiceError> {
        {
            let st = self.pmtiles_state.read().await;
            if let (Some(reader), Some(cur)) = (&st.reader, &st.source) {
                if cur.url == source.url {
                    return Ok((reader.clone(), cur.revision.clone()));
                }
            }
        }

        let backend = HttpRangeBackend::new(
            self.pmtiles_client.clone(),
            source.url.clone(),
            self.pmtiles_range_slots.clone(),
        );
        let dir_cache = MokaCache::new(256);
        let reader = AsyncPmTilesReader::try_from_source_and_cache(backend, dir_cache)
            .await
            .map_err(|e| MapServiceError::upstream(format!("PMTiles header open failed: {e}")))?;

        let header = reader.get_header();
        if header.tile_type != TileType::Mvt || header.min_zoom > MAP_ZOOM as u8 || header.max_zoom < MAP_ZOOM as u8 {
            return Err(MapServiceError::upstream(
                "PMTiles archive does not contain z15 MVT vector tiles",
            ));
        }

        let shared = Arc::new(reader);
        let rev = source.revision.clone();
        let mut st = self.pmtiles_state.write().await;
        st.source = Some(source);
        st.reader = Some(shared.clone());
        Ok((shared, rev))
    }

    async fn fetch_tile_from_overpass(
        &self,
        client: &reqwest::Client,
        x: u32,
        y: u32,
    ) -> Result<Bytes, MapServiceError> {
        let _permit = self
            .overpass_slots
            .acquire()
            .await
            .map_err(|_| MapServiceError::busy("map tile semaphore closed"))?;

        let now = Instant::now();
        let mut active_urls: Vec<String> = Vec::with_capacity(self.overpass_urls.len());
        {
            let cooldowns = self.overpass_cooldowns.lock().await;
            for url in &self.overpass_urls {
                match cooldowns.get(url) {
                    Some(until) if *until > now => continue,
                    _ => active_urls.push(url.clone()),
                }
            }
        }
        if active_urls.is_empty() {
            return Err(MapServiceError::upstream(
                "all Overpass endpoints are in temporary cooldown",
            ));
        }

        let bbox = tile_bounds_wgs84(x, y);
        let [west, south, east, north] = bbox;
        let query = format!(
            "[out:json][timeout:{OVERPASS_QUERY_TIMEOUT_SECS}];\
            (\
              way[\"highway\"~\"^(motorway|motorway_link|trunk|trunk_link|primary|primary_link|secondary|secondary_link|tertiary|tertiary_link|residential|living_street|service|unclassified|road|track)$\"]({south:.7},{west:.7},{north:.7},{east:.7});\
              way[\"building\"]({south:.7},{west:.7},{north:.7},{east:.7});\
            );\
            out geom;"
        );

        let deadline = Instant::now() + OVERPASS_TOTAL_BUDGET;
        let mut saw_rate_limit = false;
        let mut last_error = String::from("Overpass request failed");

        for url in active_urls {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < Duration::from_millis(500) {
                break;
            }
            let attempt_timeout = remaining.min(OVERPASS_HTTP_TIMEOUT);

            let res = client
                .post(&url)
                .header(
                    reqwest::header::USER_AGENT,
                    "moto-gps-waveshare-gateway/0.2 (+https://github.com/stvgo/moto-gps-waveshare)",
                )
                .timeout(attempt_timeout)
                .form(&[("data", query.as_str())])
                .send()
                .await;

            let resp = match res {
                Ok(r) => r,
                Err(e) => {
                    last_error = format!("{url}: {e}");
                    self.mark_overpass_cooldown(&url, OVERPASS_ERROR_COOLDOWN).await;
                    continue;
                }
            };

            let status = resp.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                saw_rate_limit = true;
                last_error = format!("{url}: HTTP 429");
                self.mark_overpass_cooldown(&url, OVERPASS_RATE_LIMIT_COOLDOWN).await;
                continue;
            }
            if !status.is_success() {
                last_error = format!("{url}: HTTP {status}");
                self.mark_overpass_cooldown(&url, OVERPASS_ERROR_COOLDOWN).await;
                continue;
            }

            let payload: OverpassResponse = match resp.json().await {
                Ok(parsed) => parsed,
                Err(e) => {
                    last_error = format!("{url}: invalid JSON ({e})");
                    self.mark_overpass_cooldown(&url, OVERPASS_ERROR_COOLDOWN).await;
                    continue;
                }
            };

            let retrieved_at = current_utc_iso8601();
            let doc = transform_overpass_elements(x, y, bbox, &retrieved_at, &payload.elements);
            let bytes = serde_json::to_vec(&doc)
                .map_err(|e| MapServiceError::upstream(format!("JSON encode failed: {e}")))?;
            if bytes.len() > MAXIMUM_TILE_BYTES {
                return Err(MapServiceError::too_large(
                    "map tile JSON exceeds the size limit",
                ));
            }
            return Ok(Bytes::from(bytes));
        }

        if saw_rate_limit {
            Err(MapServiceError::busy(format!(
                "map tile upstream rate-limited ({last_error})"
            )))
        } else {
            Err(MapServiceError::upstream(last_error))
        }
    }

    async fn mark_overpass_cooldown(&self, url: &str, duration: Duration) {
        let mut cooldowns = self.overpass_cooldowns.lock().await;
        cooldowns.insert(url.to_string(), Instant::now() + duration);
    }

    pub async fn search_cities(
        &self,
        client: &reqwest::Client,
        keywords: &str,
    ) -> Result<serde_json::Value, MapServiceError> {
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

        {
            let mut last = self.nominatim_last_call.lock().await;
            if let Some(prev) = *last {
                let elapsed = prev.elapsed();
                if elapsed < NOMINATIM_MIN_SPACING {
                    tokio::time::sleep(NOMINATIM_MIN_SPACING - elapsed).await;
                }
            }
            *last = Some(Instant::now());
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

fn should_refresh_pmtiles_build(err: &PmtError) -> bool {
    match err {
        PmtError::SourceModified => true,
        PmtError::Reading(io_err) => io_err.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

fn validate_pmtiles_url(raw: &str) -> Result<String, &'static str> {
    let parsed = Url::parse(raw).map_err(|_| "invalid URL")?;
    let is_loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"));
    if (parsed.scheme() != "https" && !is_loopback)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || !parsed.path().ends_with(".pmtiles")
    {
        return Err("map source must be an HTTPS .pmtiles URL without credentials or fragment");
    }
    Ok(parsed.to_string())
}

fn revision_from_url(url: &str) -> String {
    url.rsplit('/')
        .next()
        .unwrap_or("pmtiles")
        .trim_end_matches(".pmtiles")
        .to_string()
}

fn select_latest_build(items: &[ProtomapsBuildItem]) -> Result<PmTilesBuildSelection, MapServiceError> {
    let mut candidates: Vec<&ProtomapsBuildItem> = items
        .iter()
        .filter(|item| {
            is_valid_build_key(&item.key)
                && item.size > 0
                && !item.uploaded.trim().is_empty()
                && is_compatible_protomaps_schema(&item.version)
        })
        .collect();

    candidates.sort_by(|a, b| b.key.cmp(&a.key));
    let latest = candidates.first().copied().ok_or_else(|| {
        MapServiceError::upstream("Protomaps build manifest contains no compatible v4 build")
    })?;

    Ok(PmTilesBuildSelection {
        url: format!("https://build.protomaps.com/{}", latest.key),
        revision: latest.key.trim_end_matches(".pmtiles").to_string(),
        schema_version: Some(latest.version.clone()),
        uploaded_at: Some(latest.uploaded.clone()),
    })
}

fn is_valid_build_key(key: &str) -> bool {
    let Some(stem) = key.strip_suffix(".pmtiles") else {
        return false;
    };
    stem.len() == 8 && stem.bytes().all(|b| b.is_ascii_digit())
}

fn is_compatible_protomaps_schema(version: &str) -> bool {
    let mut parts = version.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("4"), Some(minor), Some(patch), None) => {
            !minor.is_empty()
                && minor.bytes().all(|b| b.is_ascii_digit())
                && !patch.is_empty()
                && patch.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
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

fn is_motor_road(detail: &str) -> bool {
    matches!(
        detail,
        "motorway"
            | "motorway_link"
            | "trunk"
            | "trunk_link"
            | "primary"
            | "primary_link"
            | "secondary"
            | "secondary_link"
            | "tertiary"
            | "tertiary_link"
            | "residential"
            | "living_street"
            | "service"
            | "unclassified"
            | "road"
            | "track"
    )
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

fn map_building_class_parts(bldg: &str, amenity: &str, has_landmark_tag: bool) -> &'static str {
    if amenity == "parking" || bldg == "parking" || bldg == "garages" {
        return "parking";
    }
    if has_landmark_tag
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

fn map_building_class(tags: &HashMap<String, String>) -> &'static str {
    let bldg = tags.get("building").map(String::as_str).unwrap_or("");
    let amenity = tags.get("amenity").map(String::as_str).unwrap_or("");
    let has_landmark_tag = tags.contains_key("tourism") || tags.contains_key("historic");
    map_building_class_parts(bldg, amenity, has_landmark_tag)
}

fn mvt_prop_str<'a>(props: &'a HashMap<String, MvtValue>, key: &str) -> Option<&'a str> {
    match props.get(key) {
        Some(MvtValue::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn mvt_xy_to_wgs84(tile_x: u32, tile_y: u32, extent: f64, lx: f64, ly: f64) -> (f64, f64) {
    let size = extent * (MAP_GRID_SIZE as f64);
    let wx = (tile_x as f64) * extent + lx;
    let wy = (tile_y as f64) * extent + ly;
    let lon = ((wx / size) * 360.0 - 180.0).clamp(-180.0, 180.0);
    let lat = row_to_lat(wy, size).clamp(-90.0, 90.0);
    (lon, lat)
}

fn tile_clip_bounds_e6(bbox_wgs84: [f64; 4], margin_e6: i32) -> [i32; 4] {
    let [west, south, east, north] = bbox_wgs84;
    let corners = [
        wgs84_to_gcj02(west, south),
        wgs84_to_gcj02(west, north),
        wgs84_to_gcj02(east, south),
        wgs84_to_gcj02(east, north),
    ];
    let mut min_lat = i32::MAX;
    let mut max_lat = i32::MIN;
    let mut min_lon = i32::MAX;
    let mut max_lon = i32::MIN;
    for (lon, lat) in corners {
        let lat_e6 = (lat * 1_000_000.0)
            .round()
            .clamp(-90_000_000.0, 90_000_000.0) as i32;
        let lon_e6 = (lon * 1_000_000.0)
            .round()
            .clamp(-180_000_000.0, 180_000_000.0) as i32;
        min_lat = min_lat.min(lat_e6);
        max_lat = max_lat.max(lat_e6);
        min_lon = min_lon.min(lon_e6);
        max_lon = max_lon.max(lon_e6);
    }
    [
        min_lat.saturating_sub(margin_e6).max(-90_000_000),
        max_lat.saturating_add(margin_e6).min(90_000_000),
        min_lon.saturating_sub(margin_e6).max(-180_000_000),
        max_lon.saturating_add(margin_e6).min(180_000_000),
    ]
}

fn point_in_bounds_e6(pt: [i32; 2], bounds: [i32; 4]) -> bool {
    pt[0] >= bounds[0] && pt[0] <= bounds[1] && pt[1] >= bounds[2] && pt[1] <= bounds[3]
}

fn clip_segment_to_bounds_e6(
    p0: [i32; 2],
    p1: [i32; 2],
    bounds: [i32; 4],
) -> Option<([i32; 2], [i32; 2])> {
    if point_in_bounds_e6(p0, bounds) && point_in_bounds_e6(p1, bounds) {
        return Some((p0, p1));
    }

    let [min_lat, max_lat, min_lon, max_lon] = bounds;
    let y0 = p0[0] as f64;
    let x0 = p0[1] as f64;
    let dy = (p1[0] as f64) - y0;
    let dx = (p1[1] as f64) - x0;

    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;

    let edges = [
        (-dx, x0 - (min_lon as f64)),
        (dx, (max_lon as f64) - x0),
        (-dy, y0 - (min_lat as f64)),
        (dy, (max_lat as f64) - y0),
    ];

    for (p, q) in edges {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }

    let c0 = if t0 <= 0.0 {
        p0
    } else {
        [
            (y0 + t0 * dy).round().clamp(min_lat as f64, max_lat as f64) as i32,
            (x0 + t0 * dx).round().clamp(min_lon as f64, max_lon as f64) as i32,
        ]
    };
    let c1 = if t1 >= 1.0 {
        p1
    } else {
        [
            (y0 + t1 * dy).round().clamp(min_lat as f64, max_lat as f64) as i32,
            (x0 + t1 * dx).round().clamp(min_lon as f64, max_lon as f64) as i32,
        ]
    };

    if c0 == c1 {
        return None;
    }
    Some((c0, c1))
}

fn clip_polyline_to_bounds_e6(pts: &[[i32; 2]], bounds: [i32; 4]) -> Vec<Vec<[i32; 2]>> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let mut runs: Vec<Vec<[i32; 2]>> = Vec::new();
    let mut current: Vec<[i32; 2]> = Vec::new();

    for seg in pts.windows(2) {
        if let Some((c0, c1)) = clip_segment_to_bounds_e6(seg[0], seg[1], bounds) {
            if current.last() == Some(&c0) {
                current.push(c1);
            } else {
                if current.len() >= 2 {
                    runs.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
                current.push(c0);
                current.push(c1);
            }
        } else if current.len() >= 2 {
            runs.push(std::mem::take(&mut current));
        } else {
            current.clear();
        }
    }

    if current.len() >= 2 {
        runs.push(current);
    }
    runs
}

fn project_lonlat_pairs_e6_raw(
    coords: impl Iterator<Item = (f64, f64)>,
    is_polygon: bool,
) -> Vec<[i32; 2]> {
    let mut pts: Vec<[i32; 2]> = Vec::new();
    for (lon_in, lat_in) in coords {
        if !lat_in.is_finite() || !lon_in.is_finite() || lat_in.abs() > 90.0 || lon_in.abs() > 180.0 {
            continue;
        }
        let (lon, lat) = wgs84_to_gcj02(lon_in, lat_in);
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
    pts
}

fn finalize_feature_points(mut pts: Vec<[i32; 2]>, is_polygon: bool) -> Vec<[i32; 2]> {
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

fn project_lonlat_pairs_e6(
    coords: impl Iterator<Item = (f64, f64)>,
    is_polygon: bool,
) -> Vec<[i32; 2]> {
    let pts = project_lonlat_pairs_e6_raw(coords, is_polygon);
    finalize_feature_points(pts, is_polygon)
}

fn project_geometry_e6(geometry: &[OverpassNode], is_polygon: bool) -> Vec<[i32; 2]> {
    project_lonlat_pairs_e6(geometry.iter().map(|n| (n.lon, n.lat)), is_polygon)
}

fn project_geometry_e6_raw(geometry: &[OverpassNode], is_polygon: bool) -> Vec<[i32; 2]> {
    project_lonlat_pairs_e6_raw(geometry.iter().map(|n| (n.lon, n.lat)), is_polygon)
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

pub fn transform_mvt_tile(
    data: Option<&[u8]>,
    x: u32,
    y: u32,
    bbox_wgs84: [f64; 4],
    revision: &str,
    retrieved_at: &str,
) -> Result<serde_json::Value, MapServiceError> {
    let mut roads: Vec<MapRoadFeature> = Vec::new();
    let mut buildings: Vec<MapBuildingFeature> = Vec::new();
    let road_clip_bounds = tile_clip_bounds_e6(bbox_wgs84, ROAD_CLIP_MARGIN_E6);
    let building_clip_bounds = tile_clip_bounds_e6(bbox_wgs84, BUILDING_CLIP_MARGIN_E6);

    if let Some(raw) = data {
        if raw.len() > MAXIMUM_TILE_BYTES {
            return Err(MapServiceError::too_large(
                "map tile exceeds decode size limit",
            ));
        }

        let reader = MvtReader::new(raw.to_vec()).map_err(|_| {
            MapServiceError::upstream("map source returned an invalid vector tile")
        })?;
        let layers = reader.get_layer_metadata().map_err(|_| {
            MapServiceError::upstream("map source returned an unreadable vector tile")
        })?;

        let mut total_points: usize = 0;

        // Decode roads before buildings so dense tiles keep full road network within caps.
        if let Some(road_layer) = layers.iter().find(|l| l.name == "roads") {
            if road_layer.feature_count > 50_000 {
                return Err(MapServiceError::too_large(
                    "map tile has too many source road features",
                ));
            }
            let extent = (road_layer.extent.max(1)) as f64;
            let features = reader.get_features_as::<i32>(road_layer.layer_index).map_err(|_| {
                MapServiceError::upstream("invalid road geometry in vector tile")
            })?;

            'road_loop: for feat in features {
                let Some(props) = feat.properties.as_ref() else {
                    continue;
                };
                let detail = mvt_prop_str(props, "kind_detail").unwrap_or("");
                if !is_motor_road(detail) {
                    continue;
                }
                let class = map_road_class(detail);
                let raw_lines: Vec<Vec<[i32; 2]>> = match feat.geometry {
                    Geometry::LineString(ls) => vec![project_lonlat_pairs_e6_raw(
                        ls.0.iter()
                            .map(|c| mvt_xy_to_wgs84(x, y, extent, c.x as f64, c.y as f64)),
                        false,
                    )],
                    Geometry::MultiLineString(mls) => mls
                        .0
                        .into_iter()
                        .map(|ls| {
                            project_lonlat_pairs_e6_raw(
                                ls.0.iter()
                                    .map(|c| mvt_xy_to_wgs84(x, y, extent, c.x as f64, c.y as f64)),
                                false,
                            )
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                for raw_pts in raw_lines {
                    for clipped in clip_polyline_to_bounds_e6(&raw_pts, road_clip_bounds) {
                        let pts = finalize_feature_points(clipped, false);
                        if pts.len() < 2 {
                            continue;
                        }
                        if roads.len() + buildings.len() >= MAXIMUM_FEATURES_PER_TILE
                            || total_points + pts.len() > MAXIMUM_POINTS_PER_TILE
                        {
                            break 'road_loop;
                        }
                        total_points += pts.len();
                        roads.push(MapRoadFeature {
                            osm_way_id: None,
                            road_class: class,
                            points_e6: pts,
                        });
                    }
                }
            }
        }

        if let Some(bldg_layer) = layers.iter().find(|l| l.name == "buildings") {
            if bldg_layer.feature_count > 50_000 {
                return Err(MapServiceError::too_large(
                    "map tile has too many source building features",
                ));
            }
            let extent = (bldg_layer.extent.max(1)) as f64;
            let features = reader.get_features_as::<i32>(bldg_layer.layer_index).map_err(|_| {
                MapServiceError::upstream("invalid building geometry in vector tile")
            })?;

            'building_loop: for feat in features {
                let Some(props) = feat.properties.as_ref() else {
                    continue;
                };
                if mvt_prop_str(props, "kind") != Some("building") {
                    continue;
                }
                let name = mvt_prop_str(props, "name")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(120).collect::<String>());
                let kind_detail = mvt_prop_str(props, "kind_detail").unwrap_or("");
                let amenity = mvt_prop_str(props, "amenity").unwrap_or("");
                let b_class = map_building_class_parts(kind_detail, amenity, false);

                let rings: Vec<Vec<[i32; 2]>> = match feat.geometry {
                    Geometry::Polygon(poly) => vec![project_lonlat_pairs_e6(
                        poly.exterior()
                            .0
                            .iter()
                            .map(|c| mvt_xy_to_wgs84(x, y, extent, c.x as f64, c.y as f64)),
                        true,
                    )],
                    Geometry::MultiPolygon(mp) => mp
                        .0
                        .into_iter()
                        .map(|poly| {
                            project_lonlat_pairs_e6(
                                poly.exterior()
                                    .0
                                    .iter()
                                    .map(|c| mvt_xy_to_wgs84(x, y, extent, c.x as f64, c.y as f64)),
                                true,
                            )
                        })
                        .collect(),
                    _ => Vec::new(),
                };

                for pts in rings {
                    if pts.len() < 3
                        || pts.first() == pts.last()
                        || !pts
                            .iter()
                            .all(|p| point_in_bounds_e6(*p, building_clip_bounds))
                    {
                        continue;
                    }
                    let distinct_count = pts.iter().collect::<HashSet<_>>().len();
                    if distinct_count < 3 {
                        continue;
                    }
                    if roads.len() + buildings.len() >= MAXIMUM_FEATURES_PER_TILE
                        || total_points + pts.len() > MAXIMUM_POINTS_PER_TILE
                    {
                        break 'building_loop;
                    }
                    total_points += pts.len();
                    buildings.push(MapBuildingFeature {
                        osm_way_id: None,
                        name: name.clone(),
                        building_class: b_class,
                        points_e6: pts,
                    });
                }
            }
        }
    }

    Ok(json!({
        "schema_version": 1,
        "coordinate_system": "GCJ-02",
        "tile": { "z": MAP_ZOOM, "x": x, "y": y },
        "roads": roads,
        "buildings": buildings,
        "source": {
            "provider": "protomaps-openstreetmap",
            "licence": "ODbL-1.0",
            "attribution_url": "https://www.openstreetmap.org/copyright",
            "retrieved_at": retrieved_at,
            "source_revision": revision,
            "bbox_wgs84": bbox_wgs84,
        }
    }))
}

fn transform_overpass_elements(
    x: u32,
    y: u32,
    bbox_wgs84: [f64; 4],
    retrieved_at: &str,
    elements: &[OverpassElement],
) -> serde_json::Value {
    let mut roads: Vec<MapRoadFeature> = Vec::new();
    let mut buildings: Vec<MapBuildingFeature> = Vec::new();
    let mut total_points: usize = 0;
    let road_clip_bounds = tile_clip_bounds_e6(bbox_wgs84, ROAD_CLIP_MARGIN_E6);
    let building_clip_bounds = tile_clip_bounds_e6(bbox_wgs84, BUILDING_CLIP_MARGIN_E6);

    'overpass_roads: for el in elements {
        if el.element_type != "way" || el.geometry.is_empty() {
            continue;
        }
        if let Some(highway) = el.tags.get("highway") {
            let raw_pts = project_geometry_e6_raw(&el.geometry, false);
            for clipped in clip_polyline_to_bounds_e6(&raw_pts, road_clip_bounds) {
                let pts = finalize_feature_points(clipped, false);
                if pts.len() < 2 {
                    continue;
                }
                if roads.len() + buildings.len() >= MAXIMUM_FEATURES_PER_TILE
                    || total_points + pts.len() > MAXIMUM_POINTS_PER_TILE
                {
                    break 'overpass_roads;
                }
                total_points += pts.len();
                roads.push(MapRoadFeature {
                    osm_way_id: el.id,
                    road_class: map_road_class(highway),
                    points_e6: pts,
                });
            }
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
        if pts.len() < 3
            || pts.first() == pts.last()
            || !pts
                .iter()
                .all(|p| point_in_bounds_e6(*p, building_clip_bounds))
        {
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

#[derive(Deserialize)]
struct TileCoordProbe {
    z: u32,
    x: u32,
    y: u32,
}

#[derive(Deserialize)]
struct TileDiskProbe {
    schema_version: u32,
    coordinate_system: String,
    tile: TileCoordProbe,
    #[allow(dead_code)]
    roads: Vec<IgnoredAny>,
    #[allow(dead_code)]
    buildings: Vec<IgnoredAny>,
    #[allow(dead_code)]
    source: IgnoredAny,
}

async fn read_disk_tile(path: &Path, expected_x: u32, expected_y: u32) -> Option<(Bytes, bool)> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.len() > MAXIMUM_TILE_BYTES as u64 {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    let probe: TileDiskProbe = serde_json::from_slice(&bytes).ok()?;
    if probe.schema_version != 1
        || probe.coordinate_system != "GCJ-02"
        || probe.tile.z != MAP_ZOOM
        || probe.tile.x != expected_x
        || probe.tile.y != expected_y
    {
        return None;
    }
    let age_ok = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .map(|age| age.as_secs() <= DISK_TILE_TTL_SECS)
        .unwrap_or(true);
    Some((Bytes::from(bytes), age_ok))
}

async fn write_disk_tile(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() > MAXIMUM_TILE_BYTES {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

async fn prune_disk_tiles(dir: &Path, max_bytes: u64, max_files: usize) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes: u64 = 0;

    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("15-") || !name_str.ends_with(".json") {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(size);
        entries.push((entry.path(), size, modified));
    }

    if total_bytes <= max_bytes && entries.len() <= max_files {
        return;
    }

    entries.sort_by_key(|(_, _, mtime)| *mtime);
    let mut remaining_files = entries.len();
    for (path, size, _) in entries {
        if total_bytes <= max_bytes && remaining_files <= max_files {
            break;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            total_bytes = total_bytes.saturating_sub(size);
            remaining_files = remaining_files.saturating_sub(1);
        }
    }
}

fn read_saved_pmtiles_source(disk_dir: &Path) -> Option<PmTilesBuildSelection> {
    let content = std::fs::read(disk_dir.join("pmtiles-source.json")).ok()?;
    let sel: PmTilesBuildSelection = serde_json::from_slice(&content).ok()?;
    if validate_pmtiles_url(&sel.url).is_ok() {
        Some(sel)
    } else {
        None
    }
}

fn write_saved_pmtiles_source(disk_dir: &Path, selection: &PmTilesBuildSelection) -> std::io::Result<()> {
    std::fs::create_dir_all(disk_dir)?;
    let path = disk_dir.join("pmtiles-source.json");
    let tmp = disk_dir.join("pmtiles-source.json.tmp");
    let data = serde_json::to_vec(selection)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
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
    use pmtiles::TileId;
    use axum::{
        body::Body,
        extract::State as AxumState,
        http::{header as ax_header, HeaderMap as AxHeaderMap, StatusCode as AxStatus},
        response::IntoResponse,
        routing::{get, post},
        Router,
    };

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
    fn protomaps_manifest_selects_latest_v4_build_only() {
        let items = vec![
            ProtomapsBuildItem {
                key: "20261128.pmtiles".into(),
                size: 100_000,
                uploaded: "2026-11-28T09:00:00Z".into(),
                version: "4.15.2".into(),
            },
            ProtomapsBuildItem {
                key: "20261129.pmtiles".into(),
                size: 100_000,
                uploaded: "2026-11-29T09:00:00Z".into(),
                version: "4.15.2".into(),
            },
            ProtomapsBuildItem {
                key: "20261130.pmtiles".into(),
                size: 100_000,
                uploaded: "2026-11-30T09:00:00Z".into(),
                version: "5.0.0".into(),
            },
            ProtomapsBuildItem {
                key: "../evil.pmtiles".into(),
                size: 100_000,
                uploaded: "2026-12-01T09:00:00Z".into(),
                version: "4.15.2".into(),
            },
        ];

        let selected = select_latest_build(&items).unwrap();
        assert_eq!(selected.revision, "20261129");
        assert_eq!(selected.url, "https://build.protomaps.com/20261129.pmtiles");
    }

    #[test]
    fn protomaps_mvt_fixtures_decode_matching_node_contract() {
        let jinan_mvt = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../backend/fixtures/protomaps-jinan-15-27044-12791.mvt"),
        )
        .unwrap();
        let jinan_bbox = tile_bounds_wgs84(27044, 12791);
        let jinan = transform_mvt_tile(
            Some(&jinan_mvt),
            27044,
            12791,
            jinan_bbox,
            "20260915",
            "2026-09-16T00:00:00Z",
        )
        .unwrap();

        assert_eq!(jinan["schema_version"], 1);
        assert_eq!(jinan["coordinate_system"], "GCJ-02");
        assert_eq!(jinan["source"]["provider"], "protomaps-openstreetmap");
        assert_eq!(jinan["source"]["source_revision"], "20260915");
        assert_eq!(jinan["roads"].as_array().unwrap().len(), 104);
        assert_eq!(jinan["buildings"].as_array().unwrap().len(), 145);

        let min_lon_e6 = jinan["roads"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r["points_e6"].as_array().unwrap())
            .map(|pt| pt[1].as_i64().unwrap())
            .min()
            .unwrap();
        assert!(min_lon_e6 > 117_116_000);

        for bldg in jinan["buildings"].as_array().unwrap() {
            let pts = bldg["points_e6"].as_array().unwrap();
            assert!(pts.len() >= 3);
            assert_ne!(pts.first(), pts.last());
        }

        let shanghai_mvt = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../backend/fixtures/protomaps-shanghai-15-27440-13389.mvt"),
        )
        .unwrap();
        let shanghai = transform_mvt_tile(
            Some(&shanghai_mvt),
            27440,
            13389,
            tile_bounds_wgs84(27440, 13389),
            "20260915",
            "2026-09-16T00:00:00Z",
        )
        .unwrap();
        assert!(shanghai["roads"].as_array().unwrap().len() > 30);
        assert!(shanghai["buildings"].as_array().unwrap().len() > 100);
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
                    OverpassNode { lat: 4.6801, lon: -74.0501 },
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
    fn overpass_transform_clips_long_highways_and_rejects_oversized_buildings() {
        let bbox = [-74.06, 4.67, -74.05, 4.68];
        let elements = vec![
            OverpassElement {
                element_type: "way".into(),
                id: Some(501),
                tags: HashMap::from([("highway".into(), "motorway".into())]),
                geometry: vec![
                    // 40+ km highway crossing straight through the tile.
                    OverpassNode { lat: 4.45, lon: -74.055 },
                    OverpassNode { lat: 4.675, lon: -74.055 },
                    OverpassNode { lat: 4.95, lon: -74.055 },
                ],
            },
            OverpassElement {
                element_type: "way".into(),
                id: Some(602),
                tags: HashMap::from([("building".into(), "yes".into())]),
                geometry: vec![
                    OverpassNode { lat: 4.675, lon: -74.055 },
                    OverpassNode { lat: 4.675, lon: -74.250 },
                    OverpassNode { lat: 4.850, lon: -74.250 },
                    OverpassNode { lat: 4.675, lon: -74.055 },
                ],
            },
        ];

        let doc = transform_overpass_elements(
            9643,
            15956,
            bbox,
            "2026-11-28T19:48:00Z",
            &elements,
        );

        let roads = doc["roads"].as_array().unwrap();
        assert_eq!(roads.len(), 1);
        let pts = roads[0]["points_e6"].as_array().unwrap();
        assert!(pts.len() >= 2);
        let bounds = tile_clip_bounds_e6(bbox, ROAD_CLIP_MARGIN_E6);
        for pt in pts {
            let lat_e6 = pt[0].as_i64().unwrap() as i32;
            let lon_e6 = pt[1].as_i64().unwrap() as i32;
            assert!(
                point_in_bounds_e6([lat_e6, lon_e6], bounds),
                "clipped highway point [{lat_e6}, {lon_e6}] outside bounds {bounds:?}"
            );
        }
        assert!(doc["buildings"].as_array().unwrap().is_empty());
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

    #[tokio::test]
    async fn overpass_circuit_breaker_and_negative_cache_prevent_repeat_timeouts() {
        let temp_dir = std::env::temp_dir().join(format!(
            "moto_tile_breaker_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        let hits = Arc::new(AtomicU64::new(0));
        let hits_clone = hits.clone();
        let mock_app = Router::new().route(
            "/api/interpreter",
            post(move || {
                let c = hits_clone.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (AxStatus::GATEWAY_TIMEOUT, "timeout")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let mgr = MapTileManager::with_test_sources(
            temp_dir.clone(),
            None,
            vec![format!("http://{addr}/api/interpreter")],
        );
        let client = reqwest::Client::new();

        // First request hits mock Overpass once, fails 503, and caches failure + opens circuit.
        let err1 = mgr.get_tile(&client, 15, 9637, 15961).await.unwrap_err();
        assert_eq!(err1.status_code, 503);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Immediate retry for same tile hits negative cache (0 upstream hits).
        let err2 = mgr.get_tile(&client, 15, 9637, 15961).await.unwrap_err();
        assert_eq!(err2.status_code, 503);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Nearby different tile also returns 503 immediately without hitting the cooled-down server!
        let err3 = mgr.get_tile(&client, 15, 9638, 15961).await.unwrap_err();
        assert_eq!(err3.status_code, 503);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn pmtiles_range_backend_serves_real_tile_and_caches_on_disk() {
        // Build an in-memory PMTiles v3 archive containing a single z15 tile using pmtiles writer?
        // Actually we test HttpRangeBackend directly against a mock HTTP range server serving a valid PMTiles archive!
        // Use backend/fixtures/protomaps-jinan-15-27044-12791.mvt inside a minimal valid PMTiles v3 archive.
        let mvt = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../backend/fixtures/protomaps-jinan-15-27044-12791.mvt"),
        )
        .unwrap();

        let archive = build_single_tile_pmtiles_v3(15, 27044, 12791, &mvt);
        let archive_shared = Arc::new(archive);
        let range_hits = Arc::new(AtomicU64::new(0));
        let rh = range_hits.clone();

        let app = Router::new()
            .route(
                "/test.pmtiles",
                get(
                    |AxumState(data): AxumState<Arc<Vec<u8>>>, headers: AxHeaderMap| async move {
                        rh.fetch_add(1, Ordering::SeqCst);
                        let range = headers
                            .get(ax_header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let Some((s, e)) = range
                            .strip_prefix("bytes=")
                            .and_then(|r| r.split_once('-'))
                            .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
                        else {
                            return (AxStatus::BAD_REQUEST, Body::empty()).into_response();
                        };
                        let end = e.min(data.len() - 1);
                        let slice = Bytes::copy_from_slice(&data[s..=end]);
                        let cr = format!("bytes {s}-{end}/{}", data.len());
                        (
                            AxStatus::PARTIAL_CONTENT,
                            [
                                (ax_header::CONTENT_RANGE, cr),
                                (ax_header::ETAG, "\"test-v1\"".to_string()),
                            ],
                            Body::from(slice),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(archive_shared);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp_dir = std::env::temp_dir().join(format!(
            "moto_pmtiles_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        let url = format!("http://{addr}/test.pmtiles");
        let mgr = MapTileManager::with_test_sources(temp_dir.clone(), Some(&url), vec![]);
        let client = reqwest::Client::new();

        let bytes = mgr.get_tile(&client, 15, 27044, 12791).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["roads"].as_array().unwrap().len(), 104);
        assert_eq!(parsed["buildings"].as_array().unwrap().len(), 145);
        assert_eq!(parsed["source"]["provider"], "protomaps-openstreetmap");

        let hits_after_first = range_hits.load(Ordering::SeqCst);
        assert!(hits_after_first >= 2); // header + tile range

        // Second request must hit memory cache without any range requests.
        let bytes2 = mgr.get_tile(&client, 15, 27044, 12791).await.unwrap();
        assert_eq!(bytes, bytes2);
        assert_eq!(range_hits.load(Ordering::SeqCst), hits_after_first);

        // Fresh manager with same disk dir must hit disk cache (0 range requests).
        let mgr2 = MapTileManager::with_test_sources(temp_dir.clone(), Some(&url), vec![]);
        let bytes3 = mgr2.get_tile(&client, 15, 27044, 12791).await.unwrap();
        assert_eq!(bytes, bytes3);
        assert_eq!(range_hits.load(Ordering::SeqCst), hits_after_first);

        server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn build_single_tile_pmtiles_v3(z: u8, x: u32, y: u32, raw_mvt: &[u8]) -> Vec<u8> {
        let tile_id: u64 = TileId::from(TileCoord::new(z, x, y).unwrap()).into();
        // Encode minimal PMTiles v3 directory: 1 entry (tile_id, run_length=1, length, offset=0)
        let mut dir = Vec::new();
        encode_varint(1, &mut dir); // num_entries
        encode_varint(tile_id, &mut dir); // tile_id[0] delta from 0
        encode_varint(1, &mut dir); // run_length[0]
        encode_varint(raw_mvt.len() as u64, &mut dir); // length[0]
        encode_varint(1, &mut dir); // offset[0] = 0 -> encoded as 0 + 1 = 1

        let root_offset: u64 = 127;
        let root_length: u64 = dir.len() as u64;
        let metadata = b"{}";
        let metadata_offset = root_offset + root_length;
        let metadata_length = metadata.len() as u64;
        let data_offset = metadata_offset + metadata_length;
        let data_length = raw_mvt.len() as u64;

        let mut header = [0u8; 127];
        header[0..7].copy_from_slice(b"PMTiles");
        header[7] = 3; // version
        header[8..16].copy_from_slice(&root_offset.to_le_bytes());
        header[16..24].copy_from_slice(&root_length.to_le_bytes());
        header[24..32].copy_from_slice(&metadata_offset.to_le_bytes());
        header[32..40].copy_from_slice(&metadata_length.to_le_bytes());
        header[40..48].copy_from_slice(&0u64.to_le_bytes()); // leaf_offset
        header[48..56].copy_from_slice(&0u64.to_le_bytes()); // leaf_length
        header[56..64].copy_from_slice(&data_offset.to_le_bytes());
        header[64..72].copy_from_slice(&data_length.to_le_bytes());
        header[72..80].copy_from_slice(&1u64.to_le_bytes()); // n_addressed_tiles
        header[80..88].copy_from_slice(&1u64.to_le_bytes()); // n_tile_entries
        header[88..96].copy_from_slice(&1u64.to_le_bytes()); // n_tile_contents
        header[96] = 1; // clustered
        header[97] = 1; // internal_compression: None
        header[98] = 1; // tile_compression: None
        header[99] = 1; // tile_type: Mvt
        header[100] = z; // min_zoom
        header[101] = z; // max_zoom

        let mut out = Vec::with_capacity(data_offset as usize + raw_mvt.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&dir);
        out.extend_from_slice(metadata);
        out.extend_from_slice(raw_mvt);
        out
    }

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
}
