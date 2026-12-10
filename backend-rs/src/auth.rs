use crate::{
    cache::TtlCache,
    models::{AuthExchangeRequest, AuthMeResponse, AuthSessionResponse, UserProfile},
    storage::{current_epoch_ms, encode_hex, random_bytes, AppStorage},
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{
    digest::{digest, SHA256},
    hmac,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, env, sync::Arc, time::Duration};
use tracing::warn;

const TOKEN_PREFIX: &str = "mgps.v1.";
const SESSION_TTL_MS: u64 = 90 * 24 * 60 * 60 * 1_000;
const REFRESH_THRESHOLD_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const ALLOWED_APP_REDIRECT: &str = "motogps://auth/callback";

#[derive(Clone, Debug)]
pub struct GoogleOAuthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: Option<String>,
    pub allowed_emails: HashSet<String>,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    pub tokeninfo_endpoint: String,
    pub userinfo_endpoint: String,
}

impl GoogleOAuthConfig {
    pub fn from_env() -> Option<Self> {
        let client_id = env::var("GOOGLE_OAUTH_CLIENT_ID")
            .unwrap_or_default()
            .trim()
            .to_string();
        let client_secret = env::var("GOOGLE_OAUTH_CLIENT_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        if client_id.is_empty() || client_secret.is_empty() {
            return None;
        }
        let redirect_uri = env::var("GOOGLE_OAUTH_REDIRECT_URI")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let allowed_emails: HashSet<String> = env::var("ALLOWED_GOOGLE_EMAILS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        Some(Self {
            client_id,
            client_secret,
            redirect_uri,
            allowed_emails,
            auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_endpoint: "https://oauth2.googleapis.com/token".to_string(),
            tokeninfo_endpoint: "https://oauth2.googleapis.com/tokeninfo".to_string(),
            userinfo_endpoint: "https://openidconnect.googleapis.com/v1/userinfo".to_string(),
        })
    }

    pub fn resolve_redirect_uri(&self, headers: &HeaderMap) -> Option<String> {
        if let Some(ref uri) = self.redirect_uri {
            return Some(uri.clone());
        }
        let host = headers
            .get("x-forwarded-host")
            .or_else(|| headers.get(header::HOST))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("").trim())
            .filter(|s| !s.is_empty())?;
        let is_local = host.starts_with("localhost")
            || host.starts_with("127.0.0.1")
            || host.starts_with("[::1]");
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("").trim().to_lowercase())
            .filter(|p| p == "http" || p == "https")
            .unwrap_or_else(|| if is_local { "http".into() } else { "https".into() });
        let scheme = if is_local { proto.as_str() } else { "https" };
        Some(format!("{scheme}://{host}/v1/auth/google/callback"))
    }
}

#[derive(Clone)]
pub struct TokenSigner {
    key: hmac::Key,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SessionClaims {
    pub sub: String,
    pub iat: u64,
    pub exp: u64,
}

impl TokenSigner {
    pub fn new(secret: &[u8]) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
        }
    }

    pub fn sign_user(&self, user_id: &str) -> Result<(String, u64), String> {
        let now = current_epoch_ms();
        let exp = now + SESSION_TTL_MS;
        let claims = SessionClaims {
            sub: user_id.to_string(),
            iat: now,
            exp,
        };
        let payload = serde_json::to_vec(&claims).map_err(|e| e.to_string())?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload);
        let tag = hmac::sign(&self.key, payload_b64.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
        Ok((format!("{TOKEN_PREFIX}{payload_b64}.{sig_b64}"), exp))
    }

    pub fn verify(&self, token: &str) -> Option<SessionClaims> {
        let rest = token.strip_prefix(TOKEN_PREFIX)?;
        let (payload_b64, sig_b64) = rest.split_once('.')?;
        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
        hmac::verify(&self.key, payload_b64.as_bytes(), &sig_bytes).ok()?;
        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
        let claims: SessionClaims = serde_json::from_slice(&payload_bytes).ok()?;
        if claims.sub.is_empty() || claims.exp <= current_epoch_ms() {
            return None;
        }
        Some(claims)
    }

    pub fn should_refresh(claims: &SessionClaims) -> bool {
        let now = current_epoch_ms();
        claims.exp.saturating_sub(now) < REFRESH_THRESHOLD_MS
    }
}

#[derive(Clone, Debug)]
pub struct PendingOAuthState {
    pub app_redirect: String,
    pub client_challenge: String,
    pub google_code_verifier: String,
    pub redirect_uri: String,
    pub platform: String,
}

#[derive(Clone, Debug)]
pub struct AuthTicket {
    pub user_id: String,
    pub client_challenge: String,
}

#[derive(Clone)]
pub struct AuthService {
    pub google: Option<GoogleOAuthConfig>,
    pub signer: TokenSigner,
    pub pending_states: Arc<TtlCache<PendingOAuthState>>,
    pub pending_tickets: Arc<TtlCache<AuthTicket>>,
}

impl AuthService {
    pub async fn init(storage: &AppStorage) -> Result<Self, String> {
        let secret = match env::var("AUTH_SESSION_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(s) => s.into_bytes(),
            None => storage.get_or_init_auth_secret().await?,
        };
        Ok(Self {
            google: GoogleOAuthConfig::from_env(),
            signer: TokenSigner::new(&secret),
            pending_states: Arc::new(TtlCache::new(500)),
            pending_tickets: Arc::new(TtlCache::new(500)),
        })
    }
}

#[derive(Deserialize, Debug)]
pub struct GoogleStartQuery {
    pub app_redirect: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub platform: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct GoogleCallbackQuery {
    pub state: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize, Debug)]
struct GoogleTokenResponse {
    access_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Deserialize, Debug)]
struct GoogleTokenInfo {
    sub: String,
    aud: String,
    email: Option<String>,
    email_verified: Option<serde_json::Value>,
    name: Option<String>,
    picture: Option<String>,
}

#[derive(Deserialize, Debug)]
struct GoogleUserInfo {
    sub: Option<String>,
    email: Option<String>,
    email_verified: Option<bool>,
    name: Option<String>,
    picture: Option<String>,
}

pub fn auth_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({
            "protocol_version": 1,
            "error": {
                "code": code,
                "message": message,
                "retryable": false
            }
        })),
    )
        .into_response()
}

pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let token = raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer "))?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub async fn authenticate_user(
    auth: &AuthService,
    storage: &AppStorage,
    headers: &HeaderMap,
) -> Result<(UserProfile, SessionClaims), Response> {
    let token = extract_bearer_token(headers).ok_or_else(|| {
        auth_error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Inicia sesión con Google para continuar.",
        )
    })?;
    let claims = auth.signer.verify(token).ok_or_else(|| {
        auth_error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_TOKEN",
            "Tu sesión expiró. Vuelve a iniciar sesión con Google.",
        )
    })?;
    let user = storage
        .get_user_by_id(&claims.sub)
        .await
        .map_err(|_| {
            auth_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "STORAGE_ERROR",
                "No se pudo validar tu sesión.",
            )
        })?
        .ok_or_else(|| {
            auth_error_response(
                StatusCode::UNAUTHORIZED,
                "USER_NOT_FOUND",
                "Cuenta no encontrada. Inicia sesión nuevamente.",
            )
        })?;
    Ok((user, claims))
}

pub fn optional_user_id(auth: &AuthService, headers: &HeaderMap) -> Option<String> {
    let token = extract_bearer_token(headers)?;
    auth.signer.verify(token).map(|c| c.sub)
}

pub async fn google_auth_start(
    State(state): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    Query(query): Query<GoogleStartQuery>,
) -> Response {
    let Some(ref google) = state.auth.google else {
        return auth_error_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Inicio de sesión con Google no configurado",
            "Configura GOOGLE_OAUTH_CLIENT_ID y GOOGLE_OAUTH_CLIENT_SECRET en Railway.",
            None,
        );
    };

    let app_redirect = query
        .app_redirect
        .as_deref()
        .map(str::trim)
        .unwrap_or(ALLOWED_APP_REDIRECT);
    if app_redirect != ALLOWED_APP_REDIRECT {
        return auth_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REDIRECT",
            "app_redirect no permitido.",
        );
    }

    let method = query
        .code_challenge_method
        .as_deref()
        .unwrap_or("S256")
        .trim();
    if method != "S256" {
        return auth_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PKCE",
            "Solo se admite code_challenge_method=S256.",
        );
    }

    let challenge = query.code_challenge.as_deref().unwrap_or("").trim();
    if !is_valid_pkce_token(challenge) {
        return auth_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PKCE",
            "code_challenge inválido.",
        );
    }

    let Some(redirect_uri) = google.resolve_redirect_uri(&headers) else {
        return auth_error_response(
            StatusCode::BAD_REQUEST,
            "MISSING_HOST",
            "No se pudo resolver la URL de callback.",
        );
    };

    let platform = match query.platform.as_deref().map(str::trim) {
        Some("android") => "android",
        _ => "ios",
    }
    .to_string();

    let oauth_state = URL_SAFE_NO_PAD.encode(random_bytes(24));
    let google_verifier = URL_SAFE_NO_PAD.encode(random_bytes(32));
    let google_challenge = s256_challenge(&google_verifier);

    state
        .auth
        .pending_states
        .insert(
            oauth_state.clone(),
            PendingOAuthState {
                app_redirect: app_redirect.to_string(),
                client_challenge: challenge.to_string(),
                google_code_verifier: google_verifier,
                redirect_uri: redirect_uri.clone(),
                platform,
            },
            Duration::from_secs(600),
        )
        .await;

    let mut auth_url = match url::Url::parse(&google.auth_endpoint) {
        Ok(u) => u,
        Err(_) => {
            return auth_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "OAUTH_CONFIG_ERROR",
                "URL de Google OAuth inválida.",
            )
        }
    };
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", &google.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", "openid email profile")
        .append_pair("state", &oauth_state)
        .append_pair("code_challenge", &google_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");

    Redirect::temporary(auth_url.as_str()).into_response()
}

pub async fn google_auth_callback(
    State(state): State<Arc<crate::AppState>>,
    Query(query): Query<GoogleCallbackQuery>,
) -> Response {
    let Some(ref google) = state.auth.google else {
        return auth_error_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google OAuth no configurado",
            "Faltan las credenciales de Google en el servidor.",
            None,
        );
    };

    let state_key = query.state.as_deref().unwrap_or("").trim();
    let Some(pending) = state.auth.pending_states.take(state_key).await else {
        return auth_error_page(
            StatusCode::BAD_REQUEST,
            "Sesión de inicio expirada",
            "La solicitud tardó demasiado o ya fue usada. Vuelve a intentarlo desde la app.",
            Some(&format!("{ALLOWED_APP_REDIRECT}?error=expired_state")),
        );
    };

    if let Some(ref err) = query.error {
        let code = if err == "access_denied" {
            "cancelled"
        } else {
            "google_oauth_error"
        };
        return finish_mobile_redirect(&pending, &format!("{}?error={}", pending.app_redirect, urlencoding::encode(code)));
    }

    let code = query.code.as_deref().unwrap_or("").trim();
    if code.is_empty() {
        return finish_mobile_redirect(&pending, &format!("{}?error=missing_code", pending.app_redirect));
    }

    let token_res = state
        .http_client
        .post(&google.token_endpoint)
        .form(&[
            ("code", code),
            ("client_id", google.client_id.as_str()),
            ("client_secret", google.client_secret.as_str()),
            ("redirect_uri", pending.redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
            ("code_verifier", pending.google_code_verifier.as_str()),
        ])
        .send()
        .await;

    let token_body: GoogleTokenResponse = match token_res {
        Ok(resp) if resp.status().is_success() => match resp.json().await {
            Ok(parsed) => parsed,
            Err(e) => {
                warn!("Google token JSON decode failed: {}", e);
                return finish_mobile_redirect(&pending, &format!("{}?error=token_exchange_failed", pending.app_redirect));
            }
        },
        Ok(resp) => {
            warn!("Google token exchange HTTP {}", resp.status());
            return finish_mobile_redirect(&pending, &format!("{}?error=token_exchange_failed", pending.app_redirect));
        }
        Err(e) => {
            warn!("Google token exchange error: {}", e);
            return finish_mobile_redirect(&pending, &format!("{}?error=token_exchange_failed", pending.app_redirect));
        }
    };

    let Some(id_token) = token_body.id_token.as_deref().filter(|s| !s.is_empty()) else {
        return finish_mobile_redirect(&pending, &format!("{}?error=missing_id_token", pending.app_redirect));
    };

    let mut info_url = match url::Url::parse(&google.tokeninfo_endpoint) {
        Ok(u) => u,
        Err(_) => {
            return finish_mobile_redirect(&pending, &format!("{}?error=token_verify_failed", pending.app_redirect));
        }
    };
    info_url.query_pairs_mut().append_pair("id_token", id_token);

    let info_res = state.http_client.get(info_url).send().await;
    let info: GoogleTokenInfo = match info_res {
        Ok(resp) if resp.status().is_success() => match resp.json().await {
            Ok(parsed) => parsed,
            Err(e) => {
                warn!("Google tokeninfo decode failed: {}", e);
                return finish_mobile_redirect(&pending, &format!("{}?error=token_verify_failed", pending.app_redirect));
            }
        },
        _ => {
            return finish_mobile_redirect(&pending, &format!("{}?error=token_verify_failed", pending.app_redirect));
        }
    };

    if info.aud != google.client_id || info.sub.trim().is_empty() {
        return finish_mobile_redirect(&pending, &format!("{}?error=invalid_audience", pending.app_redirect));
    }

    let mut email = info.email.clone().unwrap_or_default().trim().to_lowercase();
    let mut email_verified = is_json_truthy(info.email_verified.as_ref());
    let mut display_name = info.name.clone().unwrap_or_default();
    let mut avatar_url = info.picture.clone();

    if (display_name.trim().is_empty() || avatar_url.is_none() || email.is_empty())
        && token_body.access_token.as_deref().is_some_and(|t| !t.is_empty())
    {
        if let Ok(resp) = state
            .http_client
            .get(&google.userinfo_endpoint)
            .bearer_auth(token_body.access_token.as_deref().unwrap_or_default())
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(ui) = resp.json::<GoogleUserInfo>().await {
                    if ui.sub.as_deref().is_none_or(|s| s == info.sub) {
                        if email.is_empty() {
                            if let Some(e) = ui.email {
                                email = e.trim().to_lowercase();
                            }
                        }
                        if !email_verified {
                            email_verified = ui.email_verified.unwrap_or(false);
                        }
                        if display_name.trim().is_empty() {
                            if let Some(n) = ui.name {
                                display_name = n;
                            }
                        }
                        if avatar_url.is_none() {
                            avatar_url = ui.picture;
                        }
                    }
                }
            }
        }
    }

    if email.is_empty() || !email_verified {
        return finish_mobile_redirect(&pending, &format!("{}?error=email_unverified", pending.app_redirect));
    }

    if !google.allowed_emails.is_empty() && !google.allowed_emails.contains(&email) {
        return finish_mobile_redirect(&pending, &format!("{}?error=account_not_allowed", pending.app_redirect));
    }

    let user = match state
        .storage
        .upsert_google_user(&info.sub, &email, &display_name, avatar_url.as_deref())
        .await
    {
        Ok(u) => u,
        Err(e) => {
            warn!("User upsert failed: {}", e);
            return finish_mobile_redirect(&pending, &format!("{}?error=server_error", pending.app_redirect));
        }
    };

    let ticket = encode_hex(&random_bytes(24));
    state
        .auth
        .pending_tickets
        .insert(
            ticket.clone(),
            AuthTicket {
                user_id: user.id,
                client_challenge: pending.client_challenge.clone(),
            },
            Duration::from_secs(120),
        )
        .await;

    let callback_url = format!("{}?ticket={}", pending.app_redirect, urlencoding::encode(&ticket));
    finish_mobile_redirect(&pending, &callback_url)
}

pub async fn exchange_auth_ticket(
    State(state): State<Arc<crate::AppState>>,
    Json(payload): Json<AuthExchangeRequest>,
) -> Response {
    let ticket_key = payload.ticket.trim();
    let verifier = payload.code_verifier.trim();
    if ticket_key.is_empty() || !is_valid_pkce_token(verifier) {
        return auth_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Ticket o code_verifier inválido.",
        );
    }

    let Some(ticket) = state.auth.pending_tickets.take(ticket_key).await else {
        return auth_error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_TICKET",
            "El código de inicio de sesión expiró o ya fue usado.",
        );
    };

    if s256_challenge(verifier) != ticket.client_challenge {
        return auth_error_response(
            StatusCode::UNAUTHORIZED,
            "INVALID_PKCE",
            "La verificación PKCE no coincide.",
        );
    }

    let Ok(Some(user)) = state.storage.get_user_by_id(&ticket.user_id).await else {
        return auth_error_response(
            StatusCode::UNAUTHORIZED,
            "USER_NOT_FOUND",
            "No se encontró el usuario.",
        );
    };

    let Ok((access_token, expires_at_ms)) = state.auth.signer.sign_user(&user.id) else {
        return auth_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "TOKEN_SIGN_ERROR",
            "No se pudo emitir la sesión.",
        );
    };

    Json(AuthSessionResponse {
        protocol_version: 1,
        access_token,
        expires_at_ms,
        user,
    })
    .into_response()
}

pub async fn get_auth_me(
    State(state): State<Arc<crate::AppState>>,
    headers: HeaderMap,
) -> Response {
    let (user, claims) = match authenticate_user(&state.auth, &state.storage, &headers).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let (refreshed_token, expires_at_ms) = if TokenSigner::should_refresh(&claims) {
        match state.auth.signer.sign_user(&user.id) {
            Ok((tok, exp)) => (Some(tok), Some(exp)),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    Json(AuthMeResponse {
        protocol_version: 1,
        user,
        refreshed_token,
        expires_at_ms,
    })
    .into_response()
}

pub async fn logout_auth() -> impl IntoResponse {
    Json(serde_json::json!({
        "protocol_version": 1,
        "status": "ok"
    }))
}

fn finish_mobile_redirect(pending: &PendingOAuthState, target_url: &str) -> Response {
    if pending.platform == "android" {
        let escaped_html = escape_html(target_url);
        let json_url = serde_json::to_string(target_url).unwrap_or_else(|_| "\"\"".to_string());
        return Html(format!(
            r#"<!DOCTYPE html>
<html lang="es">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>Volviendo a MOTO GPS…</title>
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; background: #0d1117; color: #f0f6fc; display: flex; justify-content: center; align-items: center; min-height: 100vh; margin: 0; padding: 24px; }}
    .card {{ background: #161b22; border: 1px solid #30363d; border-radius: 16px; padding: 28px; max-width: 380px; width: 100%; text-align: center; }}
    h1 {{ font-size: 20px; margin: 0 0 12px; }}
    p {{ color: #8b949e; font-size: 14px; line-height: 1.5; margin: 0 0 20px; }}
    .btn {{ display: inline-block; background: #2f81f7; color: #fff; text-decoration: none; font-weight: 600; padding: 12px 22px; border-radius: 10px; }}
  </style>
</head>
<body>
  <div class="card">
    <h1>Autenticación completada</h1>
    <p>Volviendo automáticamente a MOTO GPS. Si no se abre, toca el botón:</p>
    <a class="btn" href="{escaped_html}">Abrir MOTO GPS</a>
  </div>
  <script>window.location.replace({json_url});</script>
</body>
</html>"#
        ))
        .into_response();
    }

    Redirect::temporary(target_url).into_response()
}

fn auth_error_page(
    status: StatusCode,
    title: &str,
    message: &str,
    return_url: Option<&str>,
) -> Response {
    let button = return_url
        .map(|u| format!(r#"<a class="btn" href="{}">Volver a MOTO GPS</a>"#, escape_html(u)))
        .unwrap_or_default();
    let html = Html(format!(
        r#"<!DOCTYPE html>
<html lang="es">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>{}</title>
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; background: #0d1117; color: #f0f6fc; display: flex; justify-content: center; align-items: center; min-height: 100vh; margin: 0; padding: 24px; }}
    .card {{ background: #161b22; border: 1px solid #30363d; border-radius: 16px; padding: 28px; max-width: 400px; width: 100%; text-align: center; }}
    h1 {{ font-size: 20px; margin: 0 0 12px; color: #ff7b72; }}
    p {{ color: #8b949e; font-size: 14px; line-height: 1.5; margin: 0 0 20px; }}
    .btn {{ display: inline-block; background: #2f81f7; color: #fff; text-decoration: none; font-weight: 600; padding: 12px 22px; border-radius: 10px; }}
  </style>
</head>
<body>
  <div class="card">
    <h1>{}</h1>
    <p>{}</p>
    {button}
  </div>
</body>
</html>"#,
        escape_html(title),
        escape_html(title),
        escape_html(message)
    ));
    (status, html).into_response()
}

pub fn s256_challenge(verifier: &str) -> String {
    let hash = digest(&SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn is_valid_pkce_token(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~')
}

fn is_json_truthy(val: Option<&serde_json::Value>) -> bool {
    match val {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
