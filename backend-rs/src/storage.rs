use crate::models::{
    CreateFavoriteRequest, FavoriteAddress, Point, UpdateFavoriteRequest, UserProfile,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::RwLock;
use tokio_postgres::{Client, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

const MAX_FAVORITES_PER_USER: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    InvalidInput(String),
    NotFound(String),
    LimitExceeded(String),
    Internal(String),
}

impl StorageError {
    pub fn code(&self) -> &'static str {
        match self {
            StorageError::InvalidInput(_) => "INVALID_REQUEST",
            StorageError::NotFound(_) => "NOT_FOUND",
            StorageError::LimitExceeded(_) => "LIMIT_EXCEEDED",
            StorageError::Internal(_) => "STORAGE_ERROR",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            StorageError::InvalidInput(m)
            | StorageError::NotFound(m)
            | StorageError::LimitExceeded(m)
            | StorageError::Internal(m) => m,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct StoredUserRecord {
    pub id: String,
    pub google_sub: String,
    pub email: String,
    pub name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_login_at_ms: u64,
}

impl From<&StoredUserRecord> for UserProfile {
    fn from(r: &StoredUserRecord) -> Self {
        Self {
            id: r.id.clone(),
            email: r.email.clone(),
            name: r.name.clone(),
            avatar_url: r.avatar_url.clone(),
            created_at_ms: r.created_at_ms,
            last_login_at_ms: r.last_login_at_ms,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct StoredFavoriteRecord {
    pub user_id: String,
    pub favorite: FavoriteAddress,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct LocalUsersData {
    users: Vec<StoredUserRecord>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
struct LocalFavoritesData {
    favorites: Vec<StoredFavoriteRecord>,
}

pub struct AppStorage {
    backend: StorageBackend,
}

enum StorageBackend {
    Postgres(PostgresStore),
    LocalFile(LocalFileStore),
}

struct LocalFileStore {
    data_dir: PathBuf,
    lock: RwLock<()>,
}

struct PostgresStore {
    database_url: String,
    client: RwLock<Option<Arc<Client>>>,
}

impl AppStorage {
    pub async fn open(database_url: Option<String>, data_dir: PathBuf) -> Result<Self, String> {
        if let Some(url) = database_url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            let store = PostgresStore::connect_and_migrate(url).await?;
            tracing::info!("Persistent storage active: PostgreSQL (DATABASE_URL)");
            return Ok(Self {
                backend: StorageBackend::Postgres(store),
            });
        }

        std::fs::create_dir_all(&data_dir).map_err(|e| format!("create data_dir failed: {e}"))?;
        tracing::info!(
            "Persistent storage active: local disk ({})",
            data_dir.display()
        );
        Ok(Self {
            backend: StorageBackend::LocalFile(LocalFileStore {
                data_dir,
                lock: RwLock::new(()),
            }),
        })
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            StorageBackend::Postgres(_) => "postgres",
            StorageBackend::LocalFile(_) => "local-file",
        }
    }

    pub fn is_postgres(&self) -> bool {
        matches!(&self.backend, StorageBackend::Postgres(_))
    }

    pub async fn get_or_init_auth_secret(&self) -> Result<Vec<u8>, String> {
        if let Some(hex) = self.load_kv("auth_session_secret").await? {
            if let Some(bytes) = decode_hex(hex.trim()) {
                if bytes.len() >= 32 {
                    return Ok(bytes);
                }
            }
        }
        let secret = random_bytes(32);
        let hex = encode_hex(&secret);
        self.save_kv("auth_session_secret", &hex).await?;
        Ok(secret)
    }

    pub async fn load_kv(&self, key: &str) -> Result<Option<String>, String> {
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await?;
                let row = client
                    .query_opt("SELECT value FROM app_kv WHERE key = $1", &[&key])
                    .await
                    .map_err(|e| format!("load_kv query failed: {e}"))?;
                Ok(row.map(|r| r.get::<_, String>(0)))
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.read().await;
                let path = kv_file_path(&fs.data_dir, key);
                match std::fs::read_to_string(path) {
                    Ok(content) => Ok(Some(content)),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(format!("read kv failed: {err}")),
                }
            }
        }
    }

    pub async fn save_kv(&self, key: &str, value: &str) -> Result<(), String> {
        let now_ms = current_epoch_ms() as i64;
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await?;
                client
                    .execute(
                        "INSERT INTO app_kv (key, value, updated_at_ms)
                         VALUES ($1, $2, $3)
                         ON CONFLICT (key) DO UPDATE
                         SET value = EXCLUDED.value, updated_at_ms = EXCLUDED.updated_at_ms",
                        &[&key, &value, &now_ms],
                    )
                    .await
                    .map_err(|e| format!("save_kv query failed: {e}"))?;
                Ok(())
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.write().await;
                let path = kv_file_path(&fs.data_dir, key);
                atomic_write_string(&path, value)
            }
        }
    }

    pub async fn upsert_google_user(
        &self,
        google_sub: &str,
        email: &str,
        name: &str,
        avatar_url: Option<&str>,
    ) -> Result<UserProfile, String> {
        let sub = google_sub.trim();
        let email = email.trim().to_lowercase();
        let clean_name = name.trim();
        let display_name = if clean_name.is_empty() {
            email.split('@').next().unwrap_or("Piloto").to_string()
        } else {
            clean_name.chars().take(120).collect()
        };
        let avatar = avatar_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(500).collect::<String>());
        let now_ms = current_epoch_ms();

        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await?;
                let candidate_id = format!("usr_{}", encode_hex(&random_bytes(12)));
                let now_i64 = now_ms as i64;
                let row = client
                    .query_one(
                        "INSERT INTO users (id, google_sub, email, name, avatar_url, created_at_ms, updated_at_ms, last_login_at_ms)
                         VALUES ($1, $2, $3, $4, $5, $6, $6, $6)
                         ON CONFLICT (google_sub) DO UPDATE
                         SET email = EXCLUDED.email,
                             name = EXCLUDED.name,
                             avatar_url = EXCLUDED.avatar_url,
                             updated_at_ms = EXCLUDED.updated_at_ms,
                             last_login_at_ms = EXCLUDED.last_login_at_ms
                         RETURNING id, email, name, avatar_url, created_at_ms, last_login_at_ms",
                        &[&candidate_id, &sub, &email, &display_name, &avatar, &now_i64],
                    )
                    .await
                    .map_err(|e| format!("upsert user failed: {e}"))?;
                Ok(UserProfile {
                    id: row.get(0),
                    email: row.get(1),
                    name: row.get(2),
                    avatar_url: row.get(3),
                    created_at_ms: row.get::<_, i64>(4).max(0) as u64,
                    last_login_at_ms: row.get::<_, i64>(5).max(0) as u64,
                })
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.write().await;
                let path = fs.data_dir.join("users.json");
                let mut data: LocalUsersData = read_json_or_default(&path);
                let profile = if let Some(existing) = data.users.iter_mut().find(|u| u.google_sub == sub) {
                    existing.email = email;
                    existing.name = display_name;
                    existing.avatar_url = avatar;
                    existing.updated_at_ms = now_ms;
                    existing.last_login_at_ms = now_ms;
                    UserProfile::from(&*existing)
                } else {
                    let record = StoredUserRecord {
                        id: format!("usr_{}", encode_hex(&random_bytes(12))),
                        google_sub: sub.to_string(),
                        email,
                        name: display_name,
                        avatar_url: avatar,
                        created_at_ms: now_ms,
                        updated_at_ms: now_ms,
                        last_login_at_ms: now_ms,
                    };
                    let prof = UserProfile::from(&record);
                    data.users.push(record);
                    prof
                };
                write_json_atomic(&path, &data)?;
                Ok(profile)
            }
        }
    }

    pub async fn get_user_by_id(&self, user_id: &str) -> Result<Option<UserProfile>, String> {
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await?;
                let row = client
                    .query_opt(
                        "SELECT id, email, name, avatar_url, created_at_ms, last_login_at_ms
                         FROM users WHERE id = $1",
                        &[&user_id],
                    )
                    .await
                    .map_err(|e| format!("get_user_by_id failed: {e}"))?;
                Ok(row.map(|r| UserProfile {
                    id: r.get(0),
                    email: r.get(1),
                    name: r.get(2),
                    avatar_url: r.get(3),
                    created_at_ms: r.get::<_, i64>(4).max(0) as u64,
                    last_login_at_ms: r.get::<_, i64>(5).max(0) as u64,
                }))
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.read().await;
                let path = fs.data_dir.join("users.json");
                let data: LocalUsersData = read_json_or_default(&path);
                Ok(data
                    .users
                    .iter()
                    .find(|u| u.id == user_id)
                    .map(UserProfile::from))
            }
        }
    }

    pub async fn list_favorites(&self, user_id: &str) -> Result<Vec<FavoriteAddress>, StorageError> {
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await.map_err(StorageError::Internal)?;
                let rows = client
                    .query(
                        "SELECT id, label, icon, place_id, place_name, address, city, district, display_area,
                                longitude_deg, latitude_deg, sort_order, created_at_ms, updated_at_ms
                         FROM favorites
                         WHERE user_id = $1
                         ORDER BY sort_order ASC, updated_at_ms DESC",
                        &[&user_id],
                    )
                    .await
                    .map_err(|e| StorageError::Internal(format!("list_favorites failed: {e}")))?;
                Ok(rows.into_iter().map(|r| favorite_from_pg_row(&r)).collect())
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.read().await;
                let path = fs.data_dir.join("favorites.json");
                let data: LocalFavoritesData = read_json_or_default(&path);
                let mut list: Vec<FavoriteAddress> = data
                    .favorites
                    .into_iter()
                    .filter(|f| f.user_id == user_id)
                    .map(|f| f.favorite)
                    .collect();
                sort_favorites(&mut list);
                Ok(list)
            }
        }
    }

    pub async fn create_favorite(
        &self,
        user_id: &str,
        req: CreateFavoriteRequest,
    ) -> Result<(FavoriteAddress, bool), StorageError> {
        if !req.location.is_valid() {
            return Err(StorageError::InvalidInput(
                "Las coordenadas de la dirección favorita no son válidas.".to_string(),
            ));
        }
        let label = clean_text(&req.label, 60);
        if label.is_empty() {
            return Err(StorageError::InvalidInput(
                "El nombre de la dirección favorita es obligatorio.".to_string(),
            ));
        }
        let place_name = {
            let clean = clean_text(&req.place_name, 160);
            if clean.is_empty() {
                label.clone()
            } else {
                clean
            }
        };
        let icon = normalize_icon(req.icon.as_deref());
        let place_id = clean_text(req.place_id.as_deref().unwrap_or(""), 160);
        let address = clean_text(req.address.as_deref().unwrap_or(""), 240);
        let city = clean_text(req.city.as_deref().unwrap_or(""), 100);
        let district = clean_text(req.district.as_deref().unwrap_or(""), 100);
        let display_area = clean_text(req.display_area.as_deref().unwrap_or(""), 160);
        let location = Point::new(req.location.longitude_deg, req.location.latitude_deg);
        let now_ms = current_epoch_ms();

        let existing = self.list_favorites(user_id).await?;
        let duplicate = existing.iter().find(|f| {
            (!place_id.is_empty() && f.place_id == place_id)
                || (place_id.is_empty()
                    && f.place_name.eq_ignore_ascii_case(&place_name)
                    && crate::geo::point_distance_m(&f.location, &location) <= 15.0)
        });

        if let Some(dup) = duplicate {
            let updated = FavoriteAddress {
                id: dup.id.clone(),
                label,
                icon,
                place_id: if place_id.is_empty() {
                    dup.place_id.clone()
                } else {
                    place_id
                },
                place_name,
                address,
                city,
                district,
                display_area,
                location,
                sort_order: req.sort_order.unwrap_or(dup.sort_order),
                created_at_ms: dup.created_at_ms,
                updated_at_ms: now_ms,
            };
            self.save_updated_favorite(user_id, &updated).await?;
            return Ok((updated, false));
        }

        if existing.len() >= MAX_FAVORITES_PER_USER {
            return Err(StorageError::LimitExceeded(format!(
                "Máximo {MAX_FAVORITES_PER_USER} direcciones favoritas por cuenta."
            )));
        }

        let next_order = req.sort_order.unwrap_or_else(|| {
            existing
                .iter()
                .map(|f| f.sort_order)
                .max()
                .map(|m| m + 1)
                .unwrap_or(0)
        });
        let fav = FavoriteAddress {
            id: format!("fav_{}", encode_hex(&random_bytes(12))),
            label,
            icon,
            place_id,
            place_name,
            address,
            city,
            district,
            display_area,
            location,
            sort_order: next_order,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };

        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await.map_err(StorageError::Internal)?;
                let created_i64 = fav.created_at_ms as i64;
                let updated_i64 = fav.updated_at_ms as i64;
                client
                    .execute(
                        "INSERT INTO favorites (
                            id, user_id, label, icon, place_id, place_name, address, city, district,
                            display_area, longitude_deg, latitude_deg, sort_order, created_at_ms, updated_at_ms
                         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
                        &[
                            &fav.id,
                            &user_id,
                            &fav.label,
                            &fav.icon,
                            &fav.place_id,
                            &fav.place_name,
                            &fav.address,
                            &fav.city,
                            &fav.district,
                            &fav.display_area,
                            &fav.location.longitude_deg,
                            &fav.location.latitude_deg,
                            &fav.sort_order,
                            &created_i64,
                            &updated_i64,
                        ],
                    )
                    .await
                    .map_err(|e| StorageError::Internal(format!("insert favorite failed: {e}")))?;
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.write().await;
                let path = fs.data_dir.join("favorites.json");
                let mut data: LocalFavoritesData = read_json_or_default(&path);
                data.favorites.push(StoredFavoriteRecord {
                    user_id: user_id.to_string(),
                    favorite: fav.clone(),
                });
                write_json_atomic(&path, &data).map_err(StorageError::Internal)?;
            }
        }
        Ok((fav, true))
    }

    pub async fn update_favorite(
        &self,
        user_id: &str,
        fav_id: &str,
        req: UpdateFavoriteRequest,
    ) -> Result<FavoriteAddress, StorageError> {
        let mut current = self
            .list_favorites(user_id)
            .await?
            .into_iter()
            .find(|f| f.id == fav_id)
            .ok_or_else(|| StorageError::NotFound("Dirección favorita no encontrada.".to_string()))?;

        if let Some(ref raw_label) = req.label {
            let label = clean_text(raw_label, 60);
            if label.is_empty() {
                return Err(StorageError::InvalidInput(
                    "El nombre no puede quedar vacío.".to_string(),
                ));
            }
            current.label = label;
        }
        if let Some(ref raw_icon) = req.icon {
            current.icon = normalize_icon(Some(raw_icon));
        }
        if let Some(order) = req.sort_order {
            current.sort_order = order;
        }
        current.updated_at_ms = current_epoch_ms();
        self.save_updated_favorite(user_id, &current).await?;
        Ok(current)
    }

    async fn save_updated_favorite(
        &self,
        user_id: &str,
        fav: &FavoriteAddress,
    ) -> Result<(), StorageError> {
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await.map_err(StorageError::Internal)?;
                let updated_i64 = fav.updated_at_ms as i64;
                let affected = client
                    .execute(
                        "UPDATE favorites
                         SET label = $3, icon = $4, place_id = $5, place_name = $6,
                             address = $7, city = $8, district = $9, display_area = $10,
                             longitude_deg = $11, latitude_deg = $12, sort_order = $13, updated_at_ms = $14
                         WHERE id = $1 AND user_id = $2",
                        &[
                            &fav.id,
                            &user_id,
                            &fav.label,
                            &fav.icon,
                            &fav.place_id,
                            &fav.place_name,
                            &fav.address,
                            &fav.city,
                            &fav.district,
                            &fav.display_area,
                            &fav.location.longitude_deg,
                            &fav.location.latitude_deg,
                            &fav.sort_order,
                            &updated_i64,
                        ],
                    )
                    .await
                    .map_err(|e| StorageError::Internal(format!("update favorite failed: {e}")))?;
                if affected == 0 {
                    return Err(StorageError::NotFound(
                        "Dirección favorita no encontrada.".to_string(),
                    ));
                }
                Ok(())
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.write().await;
                let path = fs.data_dir.join("favorites.json");
                let mut data: LocalFavoritesData = read_json_or_default(&path);
                let entry = data
                    .favorites
                    .iter_mut()
                    .find(|f| f.user_id == user_id && f.favorite.id == fav.id)
                    .ok_or_else(|| {
                        StorageError::NotFound("Dirección favorita no encontrada.".to_string())
                    })?;
                entry.favorite = fav.clone();
                write_json_atomic(&path, &data).map_err(StorageError::Internal)
            }
        }
    }

    pub async fn delete_favorite(&self, user_id: &str, fav_id: &str) -> Result<(), StorageError> {
        match &self.backend {
            StorageBackend::Postgres(pg) => {
                let client = pg.client().await.map_err(StorageError::Internal)?;
                let affected = client
                    .execute(
                        "DELETE FROM favorites WHERE id = $1 AND user_id = $2",
                        &[&fav_id, &user_id],
                    )
                    .await
                    .map_err(|e| StorageError::Internal(format!("delete favorite failed: {e}")))?;
                if affected == 0 {
                    return Err(StorageError::NotFound(
                        "Dirección favorita no encontrada.".to_string(),
                    ));
                }
                Ok(())
            }
            StorageBackend::LocalFile(fs) => {
                let _guard = fs.lock.write().await;
                let path = fs.data_dir.join("favorites.json");
                let mut data: LocalFavoritesData = read_json_or_default(&path);
                let before = data.favorites.len();
                data.favorites
                    .retain(|f| !(f.user_id == user_id && f.favorite.id == fav_id));
                if data.favorites.len() == before {
                    return Err(StorageError::NotFound(
                        "Dirección favorita no encontrada.".to_string(),
                    ));
                }
                write_json_atomic(&path, &data).map_err(StorageError::Internal)
            }
        }
    }
}

impl PostgresStore {
    async fn connect_and_migrate(database_url: String) -> Result<Self, String> {
        let mut last_err = None;
        for attempt in 0..3 {
            match connect_pg(&database_url).await {
                Ok(client) => {
                    run_migrations(&client).await?;
                    return Ok(Self {
                        database_url,
                        client: RwLock::new(Some(Arc::new(client))),
                    });
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| "PostgreSQL connection failed".to_string()))
    }

    async fn client(&self) -> Result<Arc<Client>, String> {
        {
            let guard = self.client.read().await;
            if let Some(ref c) = *guard {
                if !c.is_closed() {
                    return Ok(c.clone());
                }
            }
        }
        let mut guard = self.client.write().await;
        if let Some(ref c) = *guard {
            if !c.is_closed() {
                return Ok(c.clone());
            }
        }
        let fresh = Arc::new(connect_pg(&self.database_url).await?);
        *guard = Some(fresh.clone());
        Ok(fresh)
    }
}

async fn connect_pg(database_url: &str) -> Result<Client, String> {
    let parsed = url::Url::parse(database_url)
        .map_err(|e| format!("Invalid DATABASE_URL: {e}"))?;
    let host = parsed.host_str().unwrap_or("");
    let explicit_sslmode = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("sslmode"))
        .map(|(_, v)| v.to_lowercase());

    let mode = explicit_sslmode.unwrap_or_else(|| {
        if host == "localhost" || host == "127.0.0.1" || host.ends_with(".railway.internal") {
            "disable".to_string()
        } else {
            "prefer".to_string()
        }
    });

    if mode == "disable" {
        return connect_pg_notls(database_url).await;
    }

    match connect_pg_tls(database_url).await {
        Ok(client) => Ok(client),
        Err(tls_err) if mode == "prefer" => {
            tracing::warn!("Postgres TLS failed in prefer mode ({}); falling back to NoTls", tls_err);
            connect_pg_notls(database_url).await
        }
        Err(err) => Err(err),
    }
}

async fn connect_pg_notls(database_url: &str) -> Result<Client, String> {
    let (client, connection) = tokio_postgres::connect(database_url, NoTls)
        .await
        .map_err(|e| format!("Postgres connect (NoTls) failed: {e}"))?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!("Postgres connection error: {}", e);
        }
    });
    Ok(client)
}

async fn connect_pg_tls(database_url: &str) -> Result<Client, String> {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("rustls protocol versions failed: {e}"))?
    .with_root_certificates(root_store)
    .with_no_client_auth();
    let connector = MakeRustlsConnect::new(config);

    let (client, connection) = tokio_postgres::connect(database_url, connector)
        .await
        .map_err(|e| format!("Postgres connect (TLS) failed: {e}"))?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!("Postgres TLS connection error: {}", e);
        }
    });
    Ok(client)
}

async fn run_migrations(client: &Client) -> Result<(), String> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                google_sub TEXT UNIQUE NOT NULL,
                email TEXT NOT NULL,
                name TEXT NOT NULL,
                avatar_url TEXT,
                created_at_ms BIGINT NOT NULL,
                updated_at_ms BIGINT NOT NULL,
                last_login_at_ms BIGINT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS favorites (
                id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                label TEXT NOT NULL,
                icon TEXT NOT NULL DEFAULT 'star',
                place_id TEXT NOT NULL DEFAULT '',
                place_name TEXT NOT NULL,
                address TEXT NOT NULL DEFAULT '',
                city TEXT NOT NULL DEFAULT '',
                district TEXT NOT NULL DEFAULT '',
                display_area TEXT NOT NULL DEFAULT '',
                longitude_deg DOUBLE PRECISION NOT NULL,
                latitude_deg DOUBLE PRECISION NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0,
                created_at_ms BIGINT NOT NULL,
                updated_at_ms BIGINT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_favorites_user_id
                ON favorites(user_id, sort_order, updated_at_ms DESC);
            CREATE TABLE IF NOT EXISTS app_kv (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at_ms BIGINT NOT NULL
            );",
        )
        .await
        .map_err(|e| format!("Postgres migrations failed: {e}"))
}

fn favorite_from_pg_row(r: &tokio_postgres::Row) -> FavoriteAddress {
    FavoriteAddress {
        id: r.get(0),
        label: r.get(1),
        icon: r.get(2),
        place_id: r.get(3),
        place_name: r.get(4),
        address: r.get(5),
        city: r.get(6),
        district: r.get(7),
        display_area: r.get(8),
        location: Point::new(r.get(9), r.get(10)),
        sort_order: r.get(11),
        created_at_ms: r.get::<_, i64>(12).max(0) as u64,
        updated_at_ms: r.get::<_, i64>(13).max(0) as u64,
    }
}

fn sort_favorites(list: &mut [FavoriteAddress]) {
    list.sort_by(|a, b| {
        a.sort_order
            .cmp(&b.sort_order)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
    });
}

fn normalize_icon(raw: Option<&str>) -> String {
    match raw.unwrap_or("star").trim().to_lowercase().as_str() {
        "home" => "home",
        "work" => "work",
        "wrench" | "garage" | "workshop" => "wrench",
        "heart" => "heart",
        "pin" | "place" => "pin",
        _ => "star",
    }
    .to_string()
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn kv_file_path(dir: &Path, key: &str) -> PathBuf {
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    dir.join(format!("kv_{safe}.txt"))
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    atomic_write_string(path, &json)
}

fn atomic_write_string(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut buf);
    buf
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let byte = u8::from_str_radix(&hex[i..i + 2], 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

pub fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
