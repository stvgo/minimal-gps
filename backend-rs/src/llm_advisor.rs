use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum LlmProvider {
    Gemini { api_key: String, model: String },
    OpenAiCompatible { api_key: String, base_url: String, model: String },
}

#[derive(Clone, Debug)]
pub struct LlmConfig {
    pub provider: LlmProvider,
}

impl LlmConfig {
    pub fn from_env() -> Option<Self> {
        if let Ok(key) = std::env::var("GEMINI_API_KEY") {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                let model = std::env::var("LLM_MODEL")
                    .unwrap_or_else(|_| "gemini-2.5-flash".to_string());
                return Some(Self {
                    provider: LlmProvider::Gemini {
                        api_key: trimmed.to_string(),
                        model,
                    },
                });
            }
        }
        if let Ok(key) = std::env::var("OPENAI_API_KEY") {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                let base_url = std::env::var("LLM_BASE_URL")
                    .unwrap_or_else(|_| "https://api.openai.com/v1".to_string())
                    .trim_end_matches('/')
                    .to_string();
                let model = std::env::var("LLM_MODEL")
                    .unwrap_or_else(|_| "gpt-4o-mini".to_string());
                return Some(Self {
                    provider: LlmProvider::OpenAiCompatible {
                        api_key: trimmed.to_string(),
                        base_url,
                        model,
                    },
                });
            }
        }
        None
    }

    pub fn provider_name(&self) -> &'static str {
        match &self.provider {
            LlmProvider::Gemini { .. } => "gemini",
            LlmProvider::OpenAiCompatible { .. } => "openai-compatible",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TripCandidateSummary {
    pub id: String,
    pub destination_name: String,
    pub hour_colombia: u8,
    pub actual_duration_s: u32,
    pub recommended_duration_s: Option<u32>,
    pub deviated: bool,
    pub preference_count: u32,
    pub corridor_summary: String,
    pub origin_dist_m: u32,
    pub dest_dist_m: u32,
}

#[derive(Deserialize)]
struct LlmMatchResponse {
    #[serde(default)]
    selected_ids: Vec<String>,
}

/// Ask the configured LLM (with a strict 1.2s timeout) which historical trips/shortcuts
/// semantically fit this route query best. Always returns empty on error or timeout so
/// navigation falls back instantaneously to deterministic scoring.
pub async fn select_similar_trips(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    origin_lat: f64,
    origin_lon: f64,
    dest_lat: f64,
    dest_lon: f64,
    dest_name: Option<&str>,
    hour_colombia: u8,
    candidates: &[TripCandidateSummary],
) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let candidate_lines: Vec<String> = candidates
        .iter()
        .take(10)
        .map(|c| {
            format!(
                "- id={} | dest='{}' | hora={}h | dur_real={}s | dur_api={:?}s | desvio={} | veces={} | orig_dist={}m | dest_dist={}m | resumen='{}'",
                c.id,
                c.destination_name,
                c.hour_colombia,
                c.actual_duration_s,
                c.recommended_duration_s,
                c.deviated,
                c.preference_count,
                c.origin_dist_m,
                c.dest_dist_m,
                c.corridor_summary
            )
        })
        .collect();

    let prompt = format!(
        "Eres un asesor de rutas para motociclista en Colombia. El usuario busca ir desde ({:.5}, {:.5}) hasta '{}' ({:.5}, {:.5}) a las {}h.\n\
        Estas son rutas o atajos históricos guardados por el motociclista:\n{}\n\
        Selecciona hasta 2 IDs cuyo corredor, destino u hora sean realmente útiles como ruta similar o atajo preferido para este viaje. \
        Devuelve SOLO JSON con {{\"selected_ids\": [\"...\"]}}.",
        origin_lat,
        origin_lon,
        dest_name.unwrap_or("destino"),
        dest_lat,
        dest_lon,
        hour_colombia,
        candidate_lines.join("\n")
    );

    let schema = json!({
        "type": "OBJECT",
        "properties": {
            "selected_ids": {
                "type": "ARRAY",
                "items": { "type": "STRING" }
            }
        },
        "required": ["selected_ids"]
    });

    let raw = match call_llm_json(client, cfg, &prompt, Some(schema), Duration::from_millis(1200)).await {
        Ok(text) => text,
        Err(err) => {
            tracing::debug!("LLM route match skipped ({})", err);
            return Vec::new();
        }
    };

    serde_json::from_str::<LlmMatchResponse>(&raw)
        .map(|r| r.selected_ids)
        .unwrap_or_default()
}

pub async fn summarize_recorded_trip(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    dest_name: &str,
    hour_colombia: u8,
    distance_m: f64,
    actual_duration_s: u32,
    recommended_duration_s: Option<u32>,
    deviated: bool,
    avg_speed_kph: f64,
) -> Option<String> {
    let prompt = format!(
        "Resume en una sola frase corta en español (máximo 12 palabras, sin comillas) este recorrido de moto hacia '{}': \
        hora={}h, distancia={:.1}km, tiempo_real={}min, tiempo_api={:?}s, se_desvio={}, velocidad_media={:.0}km/h.",
        dest_name,
        hour_colombia,
        distance_m / 1000.0,
        (actual_duration_s + 30) / 60,
        recommended_duration_s,
        deviated,
        avg_speed_kph
    );

    match call_llm_text(client, cfg, &prompt, Duration::from_millis(4000)).await {
        Ok(text) => {
            let clean = text.trim().trim_matches('"').chars().take(120).collect::<String>();
            if clean.is_empty() { None } else { Some(clean) }
        }
        Err(_) => None,
    }
}

const GEMINI_MODE_UNKNOWN: u8 = 0;
const GEMINI_MODE_AISTUDIO: u8 = 1;
const GEMINI_MODE_VERTEX_EXPRESS: u8 = 2;

static GEMINI_ENDPOINT_CACHE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(GEMINI_MODE_UNKNOWN);

fn gemini_endpoint_url(mode: u8, model: &str) -> String {
    match mode {
        GEMINI_MODE_VERTEX_EXPRESS => format!(
            "https://aiplatform.googleapis.com/v1/publishers/google/models/{}:generateContent",
            model
        ),
        _ => format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            model
        ),
    }
}

fn gemini_endpoints_for_key(
    api_key: &str,
    model: &str,
    cached_mode: u8,
    env_override: Option<&str>,
) -> Vec<(u8, String)> {
    if let Some(raw) = env_override {
        let mode = match raw.trim().to_ascii_lowercase().as_str() {
            "vertex" | "vertex_express" | "aiplatform" => GEMINI_MODE_VERTEX_EXPRESS,
            _ => GEMINI_MODE_AISTUDIO,
        };
        return vec![(mode, gemini_endpoint_url(mode, model))];
    }

    if cached_mode == GEMINI_MODE_AISTUDIO || cached_mode == GEMINI_MODE_VERTEX_EXPRESS {
        return vec![(cached_mode, gemini_endpoint_url(cached_mode, model))];
    }

    // Standard `AIza...` keys belong to Google AI Studio; `AQ....` keys are issued
    // for both Vertex AI Express Mode and newer Gemini Auth flows, so probe both once.
    if api_key.trim().starts_with("AQ.") {
        vec![
            (
                GEMINI_MODE_AISTUDIO,
                gemini_endpoint_url(GEMINI_MODE_AISTUDIO, model),
            ),
            (
                GEMINI_MODE_VERTEX_EXPRESS,
                gemini_endpoint_url(GEMINI_MODE_VERTEX_EXPRESS, model),
            ),
        ]
    } else {
        vec![(
            GEMINI_MODE_AISTUDIO,
            gemini_endpoint_url(GEMINI_MODE_AISTUDIO, model),
        )]
    }
}

async fn call_gemini_generate(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
    prompt: &str,
    temperature: f32,
    response_mime_type: Option<&str>,
    gemini_schema: Option<Value>,
    timeout: Duration,
) -> Result<String, String> {
    let mut gen_cfg = json!({ "temperature": temperature });
    if let Some(mime) = response_mime_type {
        gen_cfg["responseMimeType"] = json!(mime);
    }
    if let Some(schema) = gemini_schema {
        gen_cfg["responseSchema"] = schema;
    }
    let body = json!({
        "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
        "generationConfig": gen_cfg
    });

    let env_override = std::env::var("GEMINI_ENDPOINT").ok();
    let cached_mode = GEMINI_ENDPOINT_CACHE.load(std::sync::atomic::Ordering::Relaxed);
    let endpoints = gemini_endpoints_for_key(
        api_key,
        model,
        cached_mode,
        env_override.as_deref(),
    );

    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_err = String::from("Gemini request failed");

    for (idx, (mode, url)) in endpoints.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt_timeout = if idx == 0 {
            timeout
        } else {
            remaining.max(Duration::from_millis(600))
        };

        let res = match client
            .post(url)
            .header("x-goog-api-key", api_key)
            .timeout(attempt_timeout)
            .json(&body)
            .send()
            .await
        {
            Ok(res) => res,
            Err(err) => {
                last_err = err.to_string();
                continue;
            }
        };

        let status = res.status();
        if !status.is_success() {
            last_err = format!("Gemini HTTP {}", status);
            let should_probe_next = idx + 1 < endpoints.len()
                && matches!(status.as_u16(), 400 | 401 | 403 | 404);
            if should_probe_next {
                continue;
            }
            return Err(last_err);
        }

        GEMINI_ENDPOINT_CACHE.store(*mode, std::sync::atomic::Ordering::Relaxed);
        let payload: Value = res.json().await.map_err(|e| e.to_string())?;
        return payload
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| "Gemini missing text".to_string());
    }

    Err(last_err)
}

async fn call_openai_chat(
    client: &reqwest::Client,
    api_key: &str,
    base_url: &str,
    model: &str,
    prompt: &str,
    temperature: f32,
    json_mode: bool,
    timeout: Duration,
) -> Result<String, String> {
    let url = format!("{base_url}/chat/completions");
    let mut body = json!({
        "model": model,
        "temperature": temperature,
        "messages": [{ "role": "user", "content": prompt }]
    });
    if json_mode {
        body["response_format"] = json!({ "type": "json_object" });
    }
    let res = client
        .post(&url)
        .bearer_auth(api_key)
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("OpenAI HTTP {}", res.status()));
    }
    let payload: Value = res.json().await.map_err(|e| e.to_string())?;
    payload
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .ok_or_else(|| "OpenAI missing content".to_string())
}

async fn call_llm_json(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    prompt: &str,
    gemini_schema: Option<Value>,
    timeout: Duration,
) -> Result<String, String> {
    match &cfg.provider {
        LlmProvider::Gemini { api_key, model } => {
            call_gemini_generate(
                client,
                api_key,
                model,
                prompt,
                0.1,
                Some("application/json"),
                gemini_schema,
                timeout,
            )
            .await
        }
        LlmProvider::OpenAiCompatible {
            api_key,
            base_url,
            model,
        } => {
            call_openai_chat(
                client, api_key, base_url, model, prompt, 0.1, true, timeout,
            )
            .await
        }
    }
}

async fn call_llm_text(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    prompt: &str,
    timeout: Duration,
) -> Result<String, String> {
    match &cfg.provider {
        LlmProvider::Gemini { api_key, model } => {
            call_gemini_generate(client, api_key, model, prompt, 0.2, None, None, timeout).await
        }
        LlmProvider::OpenAiCompatible {
            api_key,
            base_url,
            model,
        } => {
            call_openai_chat(
                client, api_key, base_url, model, prompt, 0.2, false, timeout,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aq_key_probes_both_aistudio_and_vertex_express() {
        let urls = gemini_endpoints_for_key("AQ.Ab8testkey", "gemini-2.5-flash", 0, None);
        assert_eq!(urls.len(), 2);
        assert!(urls[0].1.contains("generativelanguage.googleapis.com"));
        assert!(urls[1].1.contains("aiplatform.googleapis.com/v1/publishers/google/models/"));
    }

    #[test]
    fn aiza_key_uses_aistudio_only_and_cache_pins_mode() {
        let urls = gemini_endpoints_for_key("AIzaSyTest", "gemini-2.5-flash", 0, None);
        assert_eq!(urls.len(), 1);
        assert!(urls[0].1.contains("generativelanguage.googleapis.com"));

        let cached = gemini_endpoints_for_key(
            "AQ.Ab8testkey",
            "gemini-2.5-flash",
            GEMINI_MODE_VERTEX_EXPRESS,
            None,
        );
        assert_eq!(cached.len(), 1);
        assert!(cached[0].1.contains("aiplatform.googleapis.com"));

        let forced = gemini_endpoints_for_key("AIzaSyTest", "gemini-2.5-flash", 0, Some("vertex"));
        assert_eq!(forced.len(), 1);
        assert!(forced[0].1.contains("aiplatform.googleapis.com"));
    }
}
