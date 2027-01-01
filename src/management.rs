use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use axum::Json;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::access::refuse;
use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::config::Endpoints;
use crate::fsutil;
use crate::proxy;

const TOKEN_PLACEHOLDER: &str = "$TOKEN$";
const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_MODEL_LIST: usize = 16 * 1024 * 1024;
const NEWER_THAN_ANY_CODEX: &str = "99.99.99";
const REFRESH_MODELS_AFTER: Duration = Duration::from_secs(5 * 60);

pub type ModelLists = Mutex<HashMap<String, (Instant, Vec<String>)>>;

pub fn load_or_create_key(file: &Path) -> Result<String> {
    match std::fs::read_to_string(file) {
        Ok(existing) if !existing.trim().is_empty() => return Ok(existing.trim().to_string()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("read {}", file.display()));
        }
        _ => {}
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(dir) = file.parent() {
        fsutil::ensure_private_dir(dir)?;
    }
    fsutil::write_durable(file, key.as_bytes())?;
    Ok(key)
}

pub fn api_call_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build api-call client")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub async fn require_key(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let presented = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if !constant_time_eq(presented.as_bytes(), app.management_key.as_bytes()) {
        return refuse(StatusCode::UNAUTHORIZED, "invalid management key");
    }
    next.run(req).await
}

fn live_account(app: &App, id: &str) -> Option<Arc<AccountEntry>> {
    app.store.get(id).filter(|e| e.credentials().generation > 0)
}

fn without_nulls(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k, without_nulls(x)))
                .collect(),
        ),
        other => other,
    }
}

fn t3_provider(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some("claude"),
        Provider::Codex => Some("codex"),
        Provider::Grok => Some("xai"),
        Provider::Muse => None,
    }
}

pub async fn auth_files(State(app): State<Arc<App>>) -> Json<Value> {
    let files: Vec<Value> = app
        .store
        .all()
        .iter()
        .filter(|e| e.credentials().generation > 0)
        .filter_map(|e| Some((e, t3_provider(e.provider)?)))
        .map(|(e, provider)| {
            let c = e.credentials();
            let mut file = json!({
                "id": e.id,
                "auth_index": e.id,
                "provider": provider,
                "email": c.email,
                "disabled": !app.store.in_use(e),
            });
            if e.provider == Provider::Codex {
                file["id_token"] = json!({
                    "chatgpt_account_id": c.chatgpt_account_id,
                    "chatgpt_plan_type": c.plan,
                    "plan_type": c.plan,
                });
            }
            without_nulls(file)
        })
        .collect();
    Json(json!({ "files": files }))
}

#[derive(Deserialize)]
pub struct ModelsOf {
    name: String,
}

pub async fn auth_file_models(State(app): State<Arc<App>>, Query(of): Query<ModelsOf>) -> Response {
    let Some(account) = live_account(&app, &of.name) else {
        return refuse(StatusCode::NOT_FOUND, "account not found");
    };
    if !matches!(account.provider, Provider::Claude | Provider::Codex) {
        return refuse(StatusCode::NOT_FOUND, "conflux does not list this provider's models");
    }
    let known = app.model_lists.lock().unwrap().get(&account.id).cloned();
    let stale = known
        .as_ref()
        .is_none_or(|(at, _)| at.elapsed() >= REFRESH_MODELS_AFTER);
    let refresh_outliving_this_request = stale.then(|| tokio::spawn(refresh_models(app, account)));
    let models = match (known, refresh_outliving_this_request) {
        (Some((_, models)), _) => Some(models),
        (None, Some(refresh)) => refresh.await.ok().flatten(),
        (None, None) => None,
    };
    let Some(models) = models else {
        return refuse(StatusCode::BAD_GATEWAY, "the provider's models could not be read");
    };
    let models: Vec<Value> = models.iter().map(|id| json!({ "id": id })).collect();
    Json(json!({ "models": models })).into_response()
}

async fn refresh_models(app: Arc<App>, account: Arc<AccountEntry>) -> Option<Vec<String>> {
    match fetch_models(&app, &account).await {
        Ok(models) => {
            let fetched = (Instant::now(), models.clone());
            app.model_lists.lock().unwrap().insert(account.id.clone(), fetched);
            Some(models)
        }
        Err(e) => {
            tracing::warn!(account = %account.id, "could not list models: {e:#}");
            None
        }
    }
}

async fn fetch_models(app: &App, account: &AccountEntry) -> Result<Vec<String>> {
    let mut headers = HeaderMap::new();
    proxy::apply_account_auth(account.provider, account, &mut headers);
    let (url, user_agent, list, id) = match account.provider {
        Provider::Claude => {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            let url = format!("{}/v1/models?limit=1000", app.ep.anthropic_api);
            (url, "claude-cli/2.1.273 (external, cli)", "data", "id")
        }
        Provider::Codex => {
            headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
            let url = format!("{}/models?client_version={NEWER_THAN_ANY_CODEX}", app.ep.codex_api);
            (url, "codex_cli_rs/0.200.0", "models", "slug")
        }
        Provider::Grok | Provider::Muse => bail!("no model list"),
    };
    headers.insert("user-agent", HeaderValue::from_static(user_agent));
    let resp = app.api_call_http.get(url).headers(headers).send().await?;
    let resp = resp.error_for_status()?;
    let body: Value = serde_json::from_slice(&read_capped(resp, MAX_MODEL_LIST).await?)?;
    let mut models = Vec::new();
    for model in body[list].as_array().into_iter().flatten() {
        let Some(id) = model[id].as_str() else { continue };
        models.extend(without_date(id).map(str::to_string));
        models.push(id.to_string());
    }
    ensure!(!models.is_empty(), "the provider listed no models");
    Ok(models)
}

fn without_date(id: &str) -> Option<&str> {
    let (name, date) = id.rsplit_once('-')?;
    (date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

fn allowed_call(ep: &Endpoints, method: &str, url: &str) -> Option<(Provider, Method, String)> {
    let (provider, method, base, path) = match (method.to_ascii_uppercase().as_str(), url) {
        ("GET", "https://api.anthropic.com/api/oauth/usage") => {
            (Provider::Claude, Method::GET, &ep.anthropic_api, "/api/oauth/usage")
        }
        ("GET", "https://chatgpt.com/backend-api/wham/usage") => {
            (Provider::Codex, Method::GET, &ep.chatgpt_backend, "/wham/usage")
        }
        ("GET", "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits") => (
            Provider::Codex,
            Method::GET,
            &ep.chatgpt_backend,
            "/wham/rate-limit-reset-credits",
        ),
        ("POST", "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume") => (
            Provider::Codex,
            Method::POST,
            &ep.chatgpt_backend,
            "/wham/rate-limit-reset-credits/consume",
        ),
        ("GET", "https://cli-chat-proxy.grok.com/v1/billing?format=credits") => {
            (Provider::Grok, Method::GET, &ep.grok_api, "/billing?format=credits")
        }
        _ => return None,
    };
    Some((provider, method, format!("{base}{path}")))
}

#[derive(Deserialize)]
pub struct ApiCall {
    auth_index: String,
    method: String,
    url: String,
    #[serde(default)]
    header: BTreeMap<String, String>,
    #[serde(default)]
    data: Option<String>,
}

pub(crate) async fn read_capped(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, reqwest::Error> {
    let mut out = Vec::new();
    while out.len() < limit
        && let Some(chunk) = resp.chunk().await?
    {
        out.extend_from_slice(&chunk[..chunk.len().min(limit - out.len())]);
    }
    Ok(out)
}

pub async fn api_call(State(app): State<Arc<App>>, Json(call): Json<ApiCall>) -> Response {
    let Some((provider, method, url)) = allowed_call(&app.ep, &call.method, &call.url) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "this hub only allows the usage and reset-credit calls T3 Code makes",
        );
    };
    let Some(account) = live_account(&app, &call.auth_index) else {
        return refuse(StatusCode::NOT_FOUND, "account not found");
    };
    if account.provider != provider {
        return refuse(
            StatusCode::BAD_REQUEST,
            "this call does not match the account's provider",
        );
    }
    let token = account.access_token();
    let mut req = app.api_call_http.request(method, url);
    for (k, v) in &call.header {
        req = req.header(k.as_str(), v.replace(TOKEN_PLACEHOLDER, &token));
    }
    if let Some(data) = call.data {
        req = req.body(data.replace(TOKEN_PLACEHOLDER, &token));
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(account = %account.id, "api-call failed: {e}");
            return refuse(StatusCode::BAD_GATEWAY, "the provider could not be reached");
        }
    };
    let status_code = resp.status().as_u16();
    let header: BTreeMap<String, Vec<String>> = resp
        .headers()
        .keys()
        .map(|k| {
            let values = resp
                .headers()
                .get_all(k)
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect();
            (k.to_string(), values)
        })
        .collect();
    match read_capped(resp, MAX_RESPONSE).await {
        Ok(body) => {
            let body = String::from_utf8_lossy(&body);
            Json(json!({ "status_code": status_code, "header": header, "body": body })).into_response()
        }
        Err(_) => refuse(StatusCode::BAD_GATEWAY, "the provider response could not be read"),
    }
}

#[derive(Deserialize)]
pub struct ResetQuota {
    auth_index: String,
}

pub async fn reset_quota(State(app): State<Arc<App>>, Json(req): Json<ResetQuota>) -> Response {
    let Some(account) = live_account(&app, &req.auth_index) else {
        return refuse(StatusCode::NOT_FOUND, "account not found");
    };
    app.router.clear(&account.id);
    app.usage.invalidate(&account.id);
    let usage = app.usage.clone();
    tokio::spawn(async move {
        if let Err(e) = usage.poll(&account).await {
            tracing::warn!(account = %account.id, "usage poll after reset failed: {e}");
        }
    });
    Json(json!({ "status": "ok", "auth_index": req.auth_index })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_calls_are_allowed() {
        let ep = Endpoints::default();
        for (provider, method, url) in [
            (Provider::Claude, "GET", "https://api.anthropic.com/api/oauth/usage"),
            (Provider::Codex, "GET", "https://chatgpt.com/backend-api/wham/usage"),
            (
                Provider::Codex,
                "GET",
                "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
            ),
            (
                Provider::Codex,
                "POST",
                "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
            ),
            (
                Provider::Grok,
                "GET",
                "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
            ),
        ] {
            let sent = Some((provider, method.parse().unwrap(), url.to_string()));
            assert_eq!(allowed_call(&ep, method, url), sent);
            assert_eq!(allowed_call(&ep, &method.to_lowercase(), url), sent);
            let other = if method == "GET" { "POST" } else { "GET" };
            assert_eq!(allowed_call(&ep, other, url), None);
            assert_eq!(allowed_call(&ep, method, &format!("{url}/")), None);
        }
        assert_eq!(allowed_call(&ep, "GET", "https://api.anthropic.com/v1/messages"), None);
        assert_eq!(allowed_call(&ep, "GET", "https://evil.example/wham/usage"), None);
    }

    #[test]
    fn only_a_missing_or_empty_key_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("management-key");
        let key = load_or_create_key(&file).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(load_or_create_key(&file).unwrap(), key);

        std::fs::write(&file, " \n").unwrap();
        assert_eq!(load_or_create_key(&file).unwrap().len(), 64);

        std::fs::write(&file, [0xff, 0xfe]).unwrap();
        let error = format!("{:#}", load_or_create_key(&file).unwrap_err());
        assert!(error.contains(&file.display().to_string()), "{error}");
        assert_eq!(std::fs::read(&file).unwrap(), [0xff, 0xfe]);
    }
}
