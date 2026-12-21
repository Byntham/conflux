use std::collections::HashSet;
use std::io::{BufReader, Read};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::response::Response;
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use futures_util::{Stream, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use serde::Deserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::refresh::RefreshResult;
use crate::requests::{self, BodyScanner, RequestRecord, ResponseTap, TokenUsage};
use crate::router::{self, NoAccount, RouteRequest};

pub(crate) const MAX_REQUEST_BODY: usize = 1024 * 1024 * 1024;
const MAX_REJECTION_BODY: usize = 1024 * 1024;
const MAX_DECODED_REJECTION: usize = 32 * 1024 * 1024;
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CLAUDE_OAUTH_BETA: &str = "oauth-2025-04-20";
pub const HUB_NOT_ACTIVE: &str = "conflux: the hub is moving to another machine. Try again in a minute.";

pub const GROK_PREFIX: &str = "/grok/v1/";
pub const MUSE_PREFIX: &str = "/muse/v1/";
pub const MUSE_CODE_PREFIX: &str = "/muse-code/";
const INFERENCE_PATHS: &[&str] = &["responses"];
const MUSE_CODE_PATHS: &[&str] = &["models", "search", "browser_open", "feedback"];

fn first_segment_in(path: &str, prefix: &str, allowed: &[&str]) -> bool {
    path.strip_prefix(prefix)
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|first| allowed.contains(&first))
}

pub fn provider_for(path: &str, user_agent: &str) -> Option<Provider> {
    if path.starts_with(GROK_PREFIX) {
        Some(Provider::Grok)
    } else if first_segment_in(path, MUSE_PREFIX, INFERENCE_PATHS)
        || first_segment_in(path, MUSE_CODE_PREFIX, MUSE_CODE_PATHS)
    {
        Some(Provider::Muse)
    } else if path.starts_with("/v1/messages") {
        Some(Provider::Claude)
    } else if path.starts_with("/backend-api/codex/") {
        Some(Provider::Codex)
    } else if path.starts_with("/v1/") {
        Some(if is_claude_cli(user_agent) {
            Provider::Claude
        } else {
            Provider::Codex
        })
    } else {
        None
    }
}

fn is_inference(provider: Provider, path: &str) -> bool {
    match provider {
        Provider::Grok => first_segment_in(path, GROK_PREFIX, INFERENCE_PATHS),
        Provider::Muse => first_segment_in(path, MUSE_PREFIX, INFERENCE_PATHS),
        Provider::Claude | Provider::Codex => true,
    }
}

fn is_claude_cli(user_agent: &str) -> bool {
    user_agent.starts_with("claude-cli/")
}

pub fn is_claude_code(h: &HeaderMap) -> bool {
    let ua = h.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let app = h.get("x-app").and_then(|v| v.to_str().ok()).unwrap_or("");
    is_claude_cli(ua) && app.eq_ignore_ascii_case("cli")
}

pub fn upstream_url(app: &App, provider: Provider, path: &str, query: Option<&str>) -> Option<String> {
    let (base, rest) = match provider {
        Provider::Claude => (&app.ep.anthropic_api, path),
        Provider::Codex => (
            &app.ep.codex_api,
            path.strip_prefix("/backend-api/codex")
                .or_else(|| path.strip_prefix("/v1"))
                .unwrap_or(path),
        ),
        Provider::Grok => (&app.ep.grok_api, path.strip_prefix("/grok/v1").unwrap_or(path)),
        Provider::Muse => (
            &app.ep.meta_api,
            path.strip_prefix("/muse")
                .filter(|r| r.starts_with('/'))
                .unwrap_or(path),
        ),
    };
    let lower = rest.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return None;
    }
    let q = query.map(|q| format!("?{q}")).unwrap_or_default();
    let url = format!("{base}{rest}{q}");
    let base_path = url::Url::parse(base).ok()?.path().trim_end_matches('/').to_string();
    let parsed = url::Url::parse(&url).ok()?;
    (parsed.path() == format!("{base_path}{rest}")).then_some(url)
}

const DROPPED_REQUEST_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "chatgpt-account-id",
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "cookie",
    "forwarded",
    "content-length",
    "origin",
];

const DROPPED_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "content-length",
];

fn is_dropped(name: &str, list: &[&str]) -> bool {
    list.contains(&name)
        || name.starts_with("proxy-")
        || name.starts_with("x-forwarded-")
        || name.starts_with("x-conflux-")
}

pub fn forward_request_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in src {
        if !is_dropped(k.as_str(), DROPPED_REQUEST_HEADERS) {
            out.append(k.clone(), v.clone());
        }
    }
    out
}

fn forward_response_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in src {
        if !is_dropped(k.as_str(), DROPPED_RESPONSE_HEADERS) {
            out.append(k.clone(), v.clone());
        }
    }
    out
}

pub fn apply_account_auth(provider: Provider, account: &AccountEntry, h: &mut HeaderMap) {
    let creds = account.credentials();
    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", creds.grant.access_token)) {
        h.insert(header::AUTHORIZATION, v);
    }
    match provider {
        Provider::Claude => {
            let beta = h
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let has = beta.split(',').any(|b| b.trim() == CLAUDE_OAUTH_BETA);
            let merged = match (has, beta.trim().is_empty()) {
                (true, _) => beta,
                (false, true) => CLAUDE_OAUTH_BETA.to_string(),
                (false, false) => format!("{beta},{CLAUDE_OAUTH_BETA}"),
            };
            if let Ok(v) = HeaderValue::from_str(&merged) {
                h.insert("anthropic-beta", v);
            }
        }
        Provider::Codex => {
            if let Some(acct) = creds
                .chatgpt_account_id
                .as_deref()
                .and_then(|a| HeaderValue::from_str(a).ok())
            {
                h.insert("chatgpt-account-id", acct);
            }
        }
        Provider::Grok | Provider::Muse => {}
    }
}

fn header_str<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn claude_session(h: &HeaderMap, body: &Value) -> Option<String> {
    if let Some(s) = header_str(h, "x-claude-code-session-id") {
        return Some(s.to_string());
    }
    let user_id = body["metadata"]["user_id"].as_str()?;
    if let Ok(v) = serde_json::from_str::<Value>(user_id)
        && let Some(s) = v["session_id"].as_str()
    {
        return Some(s.to_string());
    }
    user_id.rsplit_once("_session_").map(|(_, s)| s.to_string())
}

pub fn codex_session(h: &HeaderMap, body: &Value) -> Option<String> {
    for name in [
        "session_id",
        "session-id",
        "conversation_id",
        "conversation-id",
        "thread-id",
        "thread_id",
    ] {
        if let Some(s) = header_str(h, name) {
            return Some(s.to_string());
        }
    }
    if let Some(meta) = header_str(h, "x-codex-turn-metadata").and_then(|m| serde_json::from_str::<Value>(m).ok()) {
        for key in ["session_id", "thread_id"] {
            if let Some(s) = meta[key].as_str() {
                return Some(s.to_string());
            }
        }
    }
    body["prompt_cache_key"].as_str().map(str::to_string)
}

fn header_or_cache_key(h: &HeaderMap, header: &str, body: &Value) -> Option<String> {
    header_str(h, header)
        .map(str::to_string)
        .or_else(|| body["prompt_cache_key"].as_str().map(str::to_string))
}

struct RouteFields;

impl<'de> Visitor<'de> for RouteFields {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a request object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if matches!(key.as_str(), "model" | "metadata" | "prompt_cache_key") {
                fields.insert(key, map.next_value()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Value::Object(fields))
    }
}

fn route_fields<'de>(mut json: serde_json::Deserializer<impl serde_json::de::Read<'de>>) -> serde_json::Result<Value> {
    let fields = json.deserialize_map(RouteFields)?;
    json.end()?;
    Ok(fields)
}

pub fn route_request(provider: Provider, h: &HeaderMap, body: &[u8]) -> RouteRequest {
    let raw = || route_fields(serde_json::Deserializer::from_slice(body));
    let json = match requests::decompressor(header_str(h, "content-encoding"), body) {
        Some(reader) => {
            let mut decoded = BufReader::new(reader.take(MAX_REQUEST_BODY as u64));
            match std::io::BufRead::fill_buf(&mut decoded) {
                Ok(bytes) if !bytes.is_empty() => route_fields(serde_json::Deserializer::from_reader(decoded)),
                _ => raw(),
            }
        }
        None => raw(),
    }
    .unwrap_or(Value::Null);
    RouteRequest {
        provider,
        model: json["model"].as_str().map(str::to_string),
        session: match provider {
            Provider::Claude => claude_session(h, &json),
            Provider::Codex => codex_session(h, &json),
            Provider::Grok => header_or_cache_key(h, "x-grok-session-id", &json),
            Provider::Muse => header_or_cache_key(h, "x-tbh-session-id", &json),
        },
    }
}

#[derive(Debug, PartialEq)]
pub enum Rejection {
    Quota {
        scope: String,
        until: DateTime<Utc>,
        reason: String,
    },
    Short {
        scope: String,
        until: DateTime<Utc>,
    },
}

fn parse_epoch_or_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<f64>() {
        let secs = if n > 1e12 { n / 1000.0 } else { n };
        return Utc.timestamp_opt(secs as i64, 0).single();
    }
    DateTime::parse_from_rfc3339(raw).ok().map(|d| d.with_timezone(&Utc))
}

fn retry_after(h: &HeaderMap, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    header_str(h, "retry-after")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|s| now + chrono::Duration::seconds(s))
}

fn model_scope_or_account(model: Option<&str>) -> String {
    model
        .map(router::model_scope)
        .unwrap_or_else(|| router::ACCOUNT.to_string())
}

pub fn classify_claude_429(h: &HeaderMap, model: Option<&str>, now: DateTime<Utc>) -> Rejection {
    let status = |tag: &str| header_str(h, &format!("anthropic-ratelimit-unified-{tag}status")).map(str::to_lowercase);
    let reset =
        |tag: &str| header_str(h, &format!("anthropic-ratelimit-unified-{tag}reset")).and_then(parse_epoch_or_rfc3339);
    let util_full = |tag: &str| {
        header_str(h, &format!("anthropic-ratelimit-unified-{tag}-utilization"))
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(|u| u >= 1.0)
    };
    let rejected_5h = status("5h-").as_deref() == Some("rejected");
    let rejected_7d = status("7d-").as_deref() == Some("rejected");
    let rejected_any = status("").as_deref() == Some("rejected");
    let fallback = retry_after(h, now).unwrap_or(now + chrono::Duration::minutes(5));

    if rejected_5h || rejected_7d || (rejected_any && (util_full("5h") || util_full("7d"))) {
        let mut resets = Vec::new();
        if rejected_5h || util_full("5h") {
            resets.extend(reset("5h-"));
        }
        if rejected_7d || util_full("7d") {
            resets.extend(reset("7d-"));
        }
        let until = resets.into_iter().max().or_else(|| reset("")).unwrap_or(fallback);
        return Rejection::Quota {
            scope: router::ACCOUNT.into(),
            until,
            reason: "Claude subscription limit".into(),
        };
    }
    if rejected_any {
        let until = reset("7d_oi-").or_else(|| reset("")).unwrap_or(fallback);
        return Rejection::Quota {
            scope: model_scope_or_account(model),
            until,
            reason: "Claude model-scoped or overage limit".into(),
        };
    }
    Rejection::Short {
        scope: model_scope_or_account(model),
        until: retry_after(h, now).unwrap_or(now + router::SHORT_COOLDOWN),
    }
}

pub fn codex_error_object(v: &Value) -> Option<&Value> {
    [&v["error"], &v["body"]["error"], &v["response"]["error"], v]
        .into_iter()
        .find(|e| e["type"].is_string() || e["code"].is_string())
}

fn quota_codes(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Grok => &["usage_limit_reached", "usage_pool_exhausted"],
        Provider::Muse => &["tier_limit", "ai_spend_budget_exceeded"],
        _ => &["usage_limit_reached"],
    }
}

fn is_usage_limit(provider: Provider, v: &Value) -> bool {
    let codes = quota_codes(provider);
    codex_error_object(v).is_some_and(|e| {
        [&e["type"], &e["code"]]
            .into_iter()
            .any(|c| c.as_str().is_some_and(|c| codes.contains(&c)))
    })
}

pub fn is_account_refusal(v: &Value) -> bool {
    codex_error_object(v).is_some_and(|e| {
        e["type"] == "invalid_request_error"
            && e["param"] == "input"
            && e["message"]
                .as_str()
                .is_some_and(|m| m.contains("not supported by this model"))
    })
}

pub fn is_codex_usage_limit(v: &Value) -> bool {
    is_usage_limit(Provider::Codex, v)
}

pub fn codex_reset(v: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let e = codex_error_object(v)?;
    if let Some(t) = e["resets_at"].as_f64() {
        return Utc.timestamp_opt(t as i64, 0).single();
    }
    e["resets_in_seconds"]
        .as_i64()
        .map(|s| now + chrono::Duration::seconds(s))
}

pub fn classify_codex_429(h: &HeaderMap, body: &[u8], model: Option<&str>, now: DateTime<Utc>) -> Rejection {
    classify_responses_429(Provider::Codex, h, body, model, now)
}

pub fn classify_responses_429(
    provider: Provider,
    h: &HeaderMap,
    body: &[u8],
    model: Option<&str>,
    now: DateTime<Utc>,
) -> Rejection {
    let plain = requests::decompressed(header_str(h, "content-encoding"), body, MAX_DECODED_REJECTION);
    let v: Value = serde_json::from_slice(&plain).unwrap_or(Value::Null);
    if is_usage_limit(provider, &v) {
        let until = codex_reset(&v, now)
            .or_else(|| retry_after(h, now))
            .unwrap_or(now + chrono::Duration::minutes(15));
        return Rejection::Quota {
            scope: router::ACCOUNT.into(),
            until,
            reason: format!("{} usage limit", provider.display_name()),
        };
    }
    Rejection::Short {
        scope: model_scope_or_account(model),
        until: retry_after(h, now).unwrap_or(now + router::SHORT_COOLDOWN),
    }
}

fn json_response(status: StatusCode, body: Value, extra: Option<(HeaderName, String)>) -> Response {
    let mut r = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some((k, v)) = extra {
        r = r.header(k, v);
    }
    r.body(Body::from(body.to_string())).expect("valid response")
}

pub fn provider_error(provider: Provider, status: StatusCode, kind: &str, message: &str) -> Response {
    let body = match provider {
        Provider::Claude => json!({"type": "error", "error": {"type": kind, "message": message}}),
        Provider::Codex | Provider::Grok | Provider::Muse => json!({"error": {"type": kind, "message": message}}),
    };
    json_response(status, body, None)
}

pub fn whole_second_after(t: DateTime<Utc>) -> DateTime<Utc> {
    let up = i64::from(t.timestamp_subsec_nanos() > 0);
    DateTime::from_timestamp(t.timestamp() + up, 0).unwrap_or(t)
}

pub fn pool_reset(soonest: DateTime<Utc>) -> (DateTime<Utc>, i64) {
    let at = whole_second_after(soonest);
    (at, (at.timestamp() - Utc::now().timestamp()).max(1))
}

pub fn all_limited_message(provider: Provider, reset: Option<(DateTime<Utc>, i64)>) -> String {
    let head = format!("conflux: every {provider} account is out of quota or rate limited.");
    match reset {
        Some((at, secs)) => format!(
            "{head} The soonest resets at {} (reset after {}h {}m {}s).",
            at.to_rfc3339_opts(SecondsFormat::Secs, true),
            secs / 3600,
            secs % 3600 / 60,
            secs % 60
        ),
        None => head,
    }
}

fn no_account_response(provider: Provider, why: NoAccount) -> Response {
    match why {
        NoAccount::NoneConfigured => provider_error(
            provider,
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            &format!("conflux: no {provider} account is logged in on the hub. Run `conflux login {provider}` there."),
        ),
        NoAccount::AllLimited(soonest) => {
            let reset = soonest.map(pool_reset);
            let secs = reset.map(|(_, s)| s);
            let message = all_limited_message(provider, reset);
            let body = match provider {
                Provider::Claude => json!({"type": "error", "error": {"type": "rate_limit_error", "message": message}}),
                Provider::Codex | Provider::Grok | Provider::Muse => json!({"error": {
                    "type": "usage_limit_reached",
                    "message": message,
                    "resets_in_seconds": secs,
                    "resets_at": reset.map(|(t, _)| t.timestamp()),
                }}),
            };
            json_response(
                StatusCode::TOO_MANY_REQUESTS,
                body,
                secs.map(|s| (header::RETRY_AFTER, s.to_string())),
            )
        }
    }
}

fn buffered_response(status: StatusCode, headers: &HeaderMap, body: Bytes) -> Response {
    let mut r = Response::builder().status(status);
    if let Some(h) = r.headers_mut() {
        *h = forward_response_headers(headers);
    }
    r.body(Body::from(body)).expect("valid response")
}

async fn read_limited(resp: reqwest::Response, limit: usize) -> Bytes {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        let room = limit.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= limit {
            break;
        }
    }
    Bytes::from(out)
}

async fn read_request_body(body: Body, limit: usize) -> Option<Bytes> {
    let oversized = body.size_hint().lower() > limit as u64;
    let mut out = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        let needed = out.len() + chunk.len();
        if oversized || needed > limit {
            let mut discarded = needed;
            drop(out);
            while discarded <= 2 * limit
                && let Some(Ok(chunk)) = stream.next().await
            {
                discarded += chunk.len();
            }
            return None;
        }
        if needed > out.capacity() {
            let target = (2 * out.capacity()).max(needed).min(limit);
            out.reserve_exact(target - out.len());
        }
        out.extend_from_slice(&chunk);
    }
    Some(Bytes::from(out))
}

struct Attempt<'a> {
    app: &'a App,
    provider: Provider,
    method: &'a http::Method,
    url: String,
    headers: &'a HeaderMap,
    body: &'a Bytes,
}

impl Attempt<'_> {
    async fn send(&self, account: &AccountEntry) -> Result<reqwest::Response, reqwest::Error> {
        let mut h = forward_request_headers(self.headers);
        apply_account_auth(self.provider, account, &mut h);
        self.app
            .proxy_http
            .request(self.method.clone(), &self.url)
            .headers(h)
            .body(self.body.clone())
            .send()
            .await
    }
}

pub fn machine_name(app: &App, h: &HeaderMap) -> String {
    header_str(h, crate::node::NODE_HEADER)
        .map(str::to_string)
        .unwrap_or_else(|| app.machine_name())
}

pub fn log_attempt(
    app: &App,
    provider: Provider,
    account: &AccountEntry,
    route: &RouteRequest,
    machine: &str,
    status: u16,
    started: Instant,
) -> RequestRecord {
    app.requests.add(RequestRecord {
        id: 0,
        at: Utc::now(),
        machine: machine.to_string(),
        provider,
        account: account.id.clone(),
        email: account.credentials().email,
        model: route.model.clone(),
        session: route.session.clone(),
        transport: "http".into(),
        status,
        latency_ms: started.elapsed().as_millis() as u64,
        usage: TokenUsage::default(),
        streaming: status < 400,
        revision: 0,
    })
}

pub async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let ua = header_str(&parts.headers, "user-agent").unwrap_or("").to_string();
    let target =
        provider_for(&path, &ua).and_then(|p| upstream_url(&app, p, &path, parts.uri.query()).map(|url| (p, url)));
    let Some((provider, url)) = target else {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}), None);
    };
    if header_str(&parts.headers, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) {
        if provider != Provider::Codex {
            return provider_error(
                provider,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "conflux: websockets are only supported for Codex",
            );
        }
        return crate::ws::handle(app.clone(), parts, url).await;
    }
    if provider == Provider::Claude && app.cfg.claude_code_only && !is_claude_code(&parts.headers) {
        return provider_error(
            provider,
            StatusCode::FORBIDDEN,
            "permission_error",
            "conflux: Claude subscription accounts only serve Claude Code",
        );
    }
    let body = match read_request_body(body, MAX_REQUEST_BODY).await {
        Some(b) => b,
        None => {
            return provider_error(
                provider,
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "conflux: request body is over 1 GiB",
            );
        }
    };
    let inference = is_inference(provider, &path);
    let route = route_request(provider, &parts.headers, if inference { &body } else { &[] });
    let machine = machine_name(&app, &parts.headers);
    let started = Instant::now();
    let logged = inference && parts.method == http::Method::POST && !path.ends_with("/count_tokens");
    let log = |account: &AccountEntry, status: u16| {
        logged.then(|| log_attempt(&app, provider, account, &route, &machine, status, started))
    };
    let attempt = Attempt {
        app: &app,
        provider,
        method: &parts.method,
        url,
        headers: &parts.headers,
        body: &body,
    };

    let mut tried = HashSet::new();
    let mut last_rejection: Option<Response> = None;
    let mut next: Option<Arc<AccountEntry>> = None;
    loop {
        let picked = next.take().map_or_else(|| app.router.pick(&route, &tried), Ok);
        let account = match picked {
            Ok(a) => a,
            Err(why) => {
                return match last_rejection {
                    Some(r) if !matches!(why, NoAccount::AllLimited(Some(_))) => r,
                    _ => no_account_response(provider, why),
                };
            }
        };
        if !app.accepting_requests() {
            return provider_error(provider, StatusCode::SERVICE_UNAVAILABLE, "api_error", HUB_NOT_ACTIVE);
        }
        tried.insert(account.id.clone());
        let sent_generation = account.credentials().generation;

        let mut resp = match attempt.send(&account).await {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                tracing::warn!(account = %account.id, "upstream connect failed: {e}");
                last_rejection = Some(provider_error(
                    provider,
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "conflux: could not reach the upstream",
                ));
                continue;
            }
            Err(e) => {
                tracing::warn!(account = %account.id, "upstream request failed after send: {e}");
                return provider_error(
                    provider,
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "conflux: upstream request failed",
                );
            }
        };

        if resp.status() == StatusCode::UNAUTHORIZED {
            match app.refresher.refresh_rejected(&account, sent_generation).await {
                RefreshResult::Refreshed => match attempt.send(&account).await {
                    Ok(r) => resp = r,
                    Err(e) => {
                        tracing::warn!(account = %account.id, "retry after refresh failed: {e}");
                        return provider_error(
                            provider,
                            StatusCode::BAD_GATEWAY,
                            "api_error",
                            "conflux: upstream request failed",
                        );
                    }
                },
                other => {
                    tracing::warn!(account = %account.id, result = ?other, "401 and refresh did not help");
                }
            }
            if resp.status() == StatusCode::UNAUTHORIZED {
                let headers = resp.headers().clone();
                let bytes = read_limited(resp, MAX_REJECTION_BODY).await;
                app.router.cool(
                    &account.id,
                    router::ACCOUNT,
                    Utc::now() + chrono::Duration::seconds(60),
                    router::UNAUTHORIZED,
                );
                log(&account, 401);
                last_rejection = Some(buffered_response(StatusCode::UNAUTHORIZED, &headers, bytes));
                continue;
            }
        }

        app.usage.observe_headers(&account.id, provider, resp.headers());

        if inference && resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let headers = resp.headers().clone();
            let bytes = read_limited(resp, MAX_REJECTION_BODY).await;
            let now = Utc::now();
            let rejection = match provider {
                Provider::Claude => classify_claude_429(&headers, route.model.as_deref(), now),
                _ => classify_responses_429(provider, &headers, &bytes, route.model.as_deref(), now),
            };
            match &rejection {
                Rejection::Quota { scope, until, reason } => app.router.cool(&account.id, scope, *until, reason),
                Rejection::Short { scope, until } => {
                    app.router.cool(&account.id, scope, *until, router::SHORT_THROTTLE)
                }
            }
            log(&account, 429);
            last_rejection = Some(buffered_response(StatusCode::TOO_MANY_REQUESTS, &headers, bytes));
            continue;
        }

        if provider == Provider::Codex && inference && resp.status() == StatusCode::BAD_REQUEST {
            let headers = resp.headers().clone();
            let bytes = read_limited(resp, MAX_REJECTION_BODY).await;
            let plain = requests::decompressed(header_str(&headers, "content-encoding"), &bytes, MAX_DECODED_REJECTION);
            let refused = serde_json::from_slice(&plain).is_ok_and(|v| is_account_refusal(&v));
            log(&account, 400);
            let rejection = buffered_response(StatusCode::BAD_REQUEST, &headers, bytes);
            next = refused
                .then(|| app.router.move_session(&route, &account.id, &tried))
                .flatten();
            if next.is_none() {
                return rejection;
            }
            tracing::info!(account = %account.id, "account refused the request; trying another");
            last_rejection = Some(rejection);
            continue;
        }

        let record = log(&account, resp.status().as_u16());
        let scanner = BodyScanner::new(
            header_str(resp.headers(), "content-encoding"),
            header_str(resp.headers(), "content-type"),
        );
        let mut tap = ResponseTap::new(scanner, provider, record, app.requests.clone());
        if matches!(provider, Provider::Codex | Provider::Muse) {
            tap = tap.watching_quota(app.usage.clone(), account.id.clone());
        }
        return stream_response(resp, tap);
    }
}

fn stream_response(resp: reqwest::Response, mut tap: ResponseTap) -> Response {
    let status = resp.status();
    let headers = forward_response_headers(resp.headers());
    let stream = guarded_stream(resp.bytes_stream(), move |chunk| tap.feed(chunk));
    let mut r = Response::builder().status(status);
    if let Some(h) = r.headers_mut() {
        *h = headers;
    }
    r.body(Body::from_stream(stream)).expect("valid response")
}

fn guarded_stream<S, F>(inner: S, mut on_chunk: F) -> impl Stream<Item = Result<Bytes, std::io::Error>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin + Send + 'static,
    F: FnMut(&[u8]) + Send + 'static,
{
    futures_util::stream::unfold(Some(inner), |state| async move {
        let mut inner = state?;
        match tokio::time::timeout(STREAM_IDLE_TIMEOUT, inner.next()).await {
            Ok(Some(Ok(chunk))) => Some((Ok(chunk), Some(inner))),
            Ok(Some(Err(e))) => Some((Err(std::io::Error::other(e)), None)),
            Ok(None) => None,
            Err(_) => Some((
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream idle")),
                None,
            )),
        }
    })
    .map(move |item| {
        if let Ok(chunk) = &item {
            on_chunk(chunk);
        }
        item
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn provider_detection() {
        assert_eq!(provider_for("/v1/messages", "anything"), Some(Provider::Claude));
        assert_eq!(provider_for("/v1/messages/count_tokens", ""), Some(Provider::Claude));
        assert_eq!(
            provider_for("/v1/models", "claude-cli/2.1 (external, cli)"),
            Some(Provider::Claude)
        );
        assert_eq!(provider_for("/v1/models", "codex_cli_rs/0.1"), Some(Provider::Codex));
        assert_eq!(provider_for("/v1/responses", ""), Some(Provider::Codex));
        assert_eq!(provider_for("/backend-api/codex/responses", ""), Some(Provider::Codex));
        assert_eq!(provider_for("/conflux/api/status", ""), None);
    }

    #[test]
    fn header_denylist() {
        let h = hm(&[
            ("authorization", "Bearer client"),
            ("x-api-key", "k"),
            ("cookie", "c"),
            ("x-forwarded-for", "1.2.3.4"),
            ("proxy-authorization", "p"),
            ("anthropic-beta", "a"),
            ("x-codex-routing-hint", "model=x"),
            ("accept-encoding", "gzip"),
        ]);
        let out = forward_request_headers(&h);
        let names: Vec<_> = out.keys().map(|k| k.as_str()).collect();
        assert_eq!(names, vec!["anthropic-beta", "x-codex-routing-hint", "accept-encoding"]);
    }

    #[test]
    fn claude_code_detection() {
        assert!(is_claude_code(&hm(&[
            ("user-agent", "claude-cli/2.1.280 (external, cli)"),
            ("x-app", "cli")
        ])));
        assert!(!is_claude_code(&hm(&[(
            "user-agent",
            "claude-cli/2.1.280 (external, cli)"
        )])));
        assert!(!is_claude_code(&hm(&[("user-agent", "curl/8"), ("x-app", "cli")])));
    }

    #[test]
    fn sessions() {
        let session = |provider, h: HeaderMap, body: Value| {
            route_request(provider, &h, &serde_json::to_vec(&body).unwrap()).session
        };
        let h = hm(&[("x-claude-code-session-id", "s-hdr")]);
        assert_eq!(session(Provider::Claude, h, Value::Null).as_deref(), Some("s-hdr"));
        let body = json!({"metadata": {"user_id": "{\"device_id\":\"d\",\"session_id\":\"s-json\"}"}});
        assert_eq!(
            session(Provider::Claude, HeaderMap::new(), body).as_deref(),
            Some("s-json")
        );
        let body = json!({"metadata": {"user_id": "user_abc_account_def_session_s-legacy"}});
        assert_eq!(
            session(Provider::Claude, HeaderMap::new(), body).as_deref(),
            Some("s-legacy")
        );
        let body = json!({"prompt_cache_key": "pk"});
        let h = hm(&[("x-codex-turn-metadata", "{\"session_id\":\"cx\"}")]);
        assert_eq!(session(Provider::Codex, h, body.clone()).as_deref(), Some("cx"));
        for (provider, header) in [
            (Provider::Codex, "session_id"),
            (Provider::Grok, "x-grok-session-id"),
            (Provider::Muse, "x-tbh-session-id"),
        ] {
            assert_eq!(
                session(provider, hm(&[(header, "a")]), body.clone()).as_deref(),
                Some("a")
            );
            assert_eq!(session(provider, HeaderMap::new(), body.clone()).as_deref(), Some("pk"));
        }
    }

    #[test]
    fn routing_uses_only_top_level_fields_and_keeps_the_last_value() {
        let route = |body: &[u8]| route_request(Provider::Codex, &HeaderMap::new(), body);
        let request =
            route(br#"{"model":"first","input":[{"model":"nested"}],"model":"last","prompt_cache_key":"pk"}"#);
        assert_eq!(request.model.as_deref(), Some("last"));
        assert_eq!(request.session.as_deref(), Some("pk"));
        assert!(route(br#"["model",null,"pk"]"#).model.is_none());
        assert!(route(br#"{"model":"m"}bad"#).model.is_none());
    }

    #[tokio::test]
    async fn request_body_stops_one_byte_over_the_limit() {
        let chunked = |size: usize| {
            let chunks = vec![b'x'; size]
                .chunks(3)
                .map(|c| Ok::<_, std::io::Error>(Bytes::copy_from_slice(c)))
                .collect::<Vec<_>>();
            Body::from_stream(futures_util::stream::iter(chunks))
        };
        for body in [Body::from(vec![b'x'; 10]), chunked(10)] {
            assert_eq!(read_request_body(body, 10).await.unwrap().len(), 10);
        }
        for body in [Body::from(vec![b'x'; 11]), chunked(11)] {
            assert!(read_request_body(body, 10).await.is_none());
        }
    }

    #[test]
    fn compressed_codex_history_keeps_routing_fields_beyond_32_mib() {
        let mut body = br#"{"input":""#.to_vec();
        body.resize(32 * 1024 * 1024, b'x');
        body.extend_from_slice(br#"","model":"m","prompt_cache_key":"session-one"}"#);
        let compressed = zstd::encode_all(body.as_slice(), 1).unwrap();
        let route = route_request(Provider::Codex, &hm(&[("content-encoding", "zstd")]), &compressed);
        assert_eq!(route.model.as_deref(), Some("m"));
        assert_eq!(route.session.as_deref(), Some("session-one"));
    }

    #[test]
    fn claude_429_scopes() {
        let now = Utc::now();
        let shared = hm(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-reset", "1900000000"),
        ]);
        match classify_claude_429(&shared, Some("claude-fable-5-1"), now) {
            Rejection::Quota { scope, until, .. } => {
                assert_eq!(scope, router::ACCOUNT);
                assert_eq!(until.timestamp(), 1_900_000_000);
            }
            r => panic!("{r:?}"),
        }
        let scoped = hm(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
        ]);
        match classify_claude_429(&scoped, Some("claude-fable-5-1"), now) {
            Rejection::Quota { scope, .. } => assert_eq!(scope, router::model_scope("claude-fable-5-1")),
            r => panic!("{r:?}"),
        }
        let short = hm(&[("retry-after", "12")]);
        match classify_claude_429(&short, Some("m"), now) {
            Rejection::Short { until, .. } => assert_eq!((until - now).num_seconds(), 12),
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn codex_error_envelopes() {
        let now = Utc::now();
        for body in [
            json!({"error": {"type": "usage_limit_reached", "resets_in_seconds": 100}}),
            json!({"type": "usage_limit_reached", "resets_in_seconds": 100}),
            json!({"type": "error", "body": {"error": {"type": "usage_limit_reached", "resets_in_seconds": 100}}}),
            json!({"type": "response.failed", "response": {"error": {"code": "usage_limit_reached", "resets_in_seconds": 100}}}),
        ] {
            assert!(is_codex_usage_limit(&body), "{body}");
            assert_eq!((codex_reset(&body, now).unwrap() - now).num_seconds(), 100);
        }
        let capacity = json!({"error": {"type": "rate_limit_error"}});
        assert!(matches!(
            classify_codex_429(&HeaderMap::new(), capacity.to_string().as_bytes(), None, now),
            Rejection::Short { .. }
        ));
    }
}
