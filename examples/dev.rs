use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, Request, State};
use axum::response::Response;
use axum::routing::{any, get, post};
use chrono::{DateTime, Utc};
use conflux::accounts::{Provider, Store};
use conflux::config::{Config, Endpoints, Paths, Role};
use conflux::oauth::{self, LoginTokens};
use conflux::refresh::Refresher;
use conflux::setup::{self, ClientPaths};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

struct Seed {
    name: &'static str,
    provider: Provider,
    short_pct: f64,
    long_pct: f64,
    days_to_long_reset: i64,
}

const SEEDS: [Seed; 6] = [
    Seed {
        name: "dev-a",
        provider: Provider::Claude,
        short_pct: 20.0,
        long_pct: 35.0,
        days_to_long_reset: 1,
    },
    Seed {
        name: "dev-b",
        provider: Provider::Claude,
        short_pct: 5.0,
        long_pct: 60.0,
        days_to_long_reset: 4,
    },
    Seed {
        name: "dev-c",
        provider: Provider::Codex,
        short_pct: 10.0,
        long_pct: 45.0,
        days_to_long_reset: 2,
    },
    Seed {
        name: "dev-d",
        provider: Provider::Codex,
        short_pct: 30.0,
        long_pct: 15.0,
        days_to_long_reset: 5,
    },
    Seed {
        name: "dev-e",
        provider: Provider::Grok,
        short_pct: 0.0,
        long_pct: 25.0,
        days_to_long_reset: 3,
    },
    Seed {
        name: "dev-f",
        provider: Provider::Muse,
        short_pct: 15.0,
        long_pct: 40.0,
        days_to_long_reset: 6,
    },
];

const SHORT_WINDOW_SECS: i64 = 5 * 3600;
const RESETS_GIVEN: u64 = 2;
const LONG_WINDOW_SECS: i64 = 7 * 86400;

#[derive(Clone)]
struct Quota {
    short_pct: f64,
    long_pct: f64,
    short_resets: DateTime<Utc>,
    long_resets: DateTime<Utc>,
    exhausted: bool,
    resets_left: u64,
    resets_used: u64,
    spent_credits: HashSet<u64>,
}

impl Quota {
    fn short_used(&self) -> f64 {
        if self.exhausted { 100.0 } else { self.short_pct }
    }

    fn fable_used(&self) -> f64 {
        (self.long_pct * 1.5).min(100.0)
    }
}

struct Pretend {
    quotas: Mutex<HashMap<String, Quota>>,
    turns: AtomicU64,
    release: Mutex<Option<String>>,
    spent_requests: Mutex<HashSet<String>>,
    unconfirm_next: Mutex<HashSet<String>>,
    settling: Mutex<HashSet<String>>,
}

impl Pretend {
    fn new() -> Arc<Self> {
        let now = Utc::now();
        let quotas = SEEDS
            .iter()
            .map(|s| {
                let quota = Quota {
                    short_pct: s.short_pct,
                    long_pct: s.long_pct,
                    short_resets: now + chrono::Duration::hours(3),
                    long_resets: now + chrono::Duration::days(s.days_to_long_reset),
                    exhausted: false,
                    resets_left: RESETS_GIVEN,
                    resets_used: 0,
                    spent_credits: HashSet::new(),
                };
                (s.name.to_string(), quota)
            })
            .collect();
        Arc::new(Self {
            quotas: Mutex::new(quotas),
            turns: AtomicU64::new(0),
            release: Mutex::new(None),
            spent_requests: Mutex::default(),
            unconfirm_next: Mutex::default(),
            settling: Mutex::default(),
        })
    }

    fn caller(&self, headers: &HeaderMap) -> Option<(String, Quota)> {
        self.caller_with(headers, "Bearer at-")
    }

    fn caller_with(&self, headers: &HeaderMap, prefix: &str) -> Option<(String, Quota)> {
        let name = headers
            .get("authorization")?
            .to_str()
            .ok()?
            .strip_prefix(prefix)?
            .to_string();
        let quota = self.quotas.lock().unwrap().get(&name)?.clone();
        Some((name, quota))
    }

    fn next_turn(&self) -> u64 {
        self.turns.fetch_add(1, Ordering::SeqCst) + 1
    }
}

fn respond(status: StatusCode, content_type: &str, headers: Vec<(&str, String)>, body: String) -> Response {
    let mut response = Response::builder().status(status).header("content-type", content_type);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    response.body(Body::from(body)).expect("valid response")
}

fn json_reply(status: StatusCode, headers: Vec<(&str, String)>, body: Value) -> Response {
    respond(status, "application/json", headers, body.to_string())
}

fn event_stream(headers: Vec<(&str, String)>, events: &[Value]) -> Response {
    let body = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or("message")))
        .collect();
    respond(StatusCode::OK, "text/event-stream", headers, body)
}

fn unknown_account() -> Response {
    json_reply(
        StatusCode::UNAUTHORIZED,
        vec![],
        json!({"type": "error", "error": {"type": "authentication_error", "message": "the dev provider does not know this token"}}),
    )
}

fn reply_text(name: &str) -> String {
    format!("Hello from the conflux dev provider. Account {name} answered.")
}

fn claude_limit_headers(q: &Quota) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        (
            "anthropic-ratelimit-unified-5h-utilization",
            (q.short_used() / 100.0).to_string(),
        ),
        (
            "anthropic-ratelimit-unified-5h-reset",
            q.short_resets.timestamp().to_string(),
        ),
        (
            "anthropic-ratelimit-unified-7d-utilization",
            (q.long_pct / 100.0).to_string(),
        ),
        (
            "anthropic-ratelimit-unified-7d-reset",
            q.long_resets.timestamp().to_string(),
        ),
    ];
    if q.exhausted {
        headers.push(("anthropic-ratelimit-unified-status", "rejected".into()));
        headers.push(("anthropic-ratelimit-unified-5h-status", "rejected".into()));
    }
    headers
}

async fn claude_messages(State(pretend): State<Arc<Pretend>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((name, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    let limits = claude_limit_headers(&quota);
    if quota.exhausted {
        println!("provider: {name} refused a Claude request, out of quota");
        return json_reply(
            StatusCode::TOO_MANY_REQUESTS,
            limits,
            json!({"type": "error", "error": {"type": "rate_limit_error", "message": "This dev account is out of quota."}}),
        );
    }
    println!("provider: {name} answered a Claude request");
    let asked: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = asked["model"].as_str().unwrap_or("dev");
    let id = format!("msg_dev_{}", pretend.next_turn());
    let text = reply_text(&name);
    if asked["stream"] != true {
        return json_reply(
            StatusCode::OK,
            limits,
            json!({
                "id": id, "type": "message", "role": "assistant", "model": model,
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn", "stop_sequence": null,
                "usage": {"input_tokens": 1, "output_tokens": 12}
            }),
        );
    }
    event_stream(
        limits,
        &[
            json!({"type": "message_start", "message": {
                "id": id, "type": "message", "role": "assistant", "model": model, "content": [],
                "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 12}}),
            json!({"type": "message_stop"}),
        ],
    )
}

async fn claude_usage(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((_, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    json_reply(
        StatusCode::OK,
        vec![],
        json!({
            "five_hour": {"utilization": quota.short_used(), "resets_at": quota.short_resets.to_rfc3339()},
            "seven_day": {"utilization": quota.long_pct, "resets_at": quota.long_resets.to_rfc3339()},
            "limits": [{
                "kind": "weekly_scoped", "percent": quota.fable_used(), "resets_at": quota.long_resets.to_rfc3339(),
                "scope": {"model": {"display_name": "Fable"}}
            }],
            "cedar_ember": {
                "eligible": true, "ineligible_reason": null, "at_limit": quota.exhausted,
                "exhausted": if quota.exhausted { vec!["five_hour"] } else { vec![] },
                "grants": [{
                    "id": "weekly_dev", "label": "Weekly reset", "resets_total": RESETS_GIVEN,
                    "resets_left": quota.resets_left, "starts_at": null,
                    "ends_at": (quota.long_resets + chrono::Duration::days(30)).to_rfc3339(),
                    "clears": ["five_hour", "seven_day"], "paused": false, "usable_now": quota.resets_left > 0,
                    "use_requires_limit": false, "percent_used": {}, "blocking": [], "type": "weekly",
                    "gives_back_weekly": false, "unavailable_reason": null
                }],
                "next_grant_id": "weekly_dev", "weekly_resets_at": null, "cooldown_until": null
            }
        }),
    )
}

enum Spend {
    Used(u64),
    Repeated,
    NoneLeft,
    Unconfirmed,
}

fn spend_reset(pretend: &Pretend, name: &str, request_id: &str) -> Spend {
    if pretend.spent_requests.lock().unwrap().contains(request_id) {
        println!("provider: {name} repeated request {request_id}, which already used a reset");
        return Spend::Repeated;
    }
    let settled = pretend.settling.lock().unwrap().remove(request_id);
    if !settled && pretend.unconfirm_next.lock().unwrap().remove(name) {
        pretend.settling.lock().unwrap().insert(request_id.to_string());
        println!("provider: {name} is still settling request {request_id}, answering HTTP 502");
        return Spend::Unconfirmed;
    }
    let mut quotas = pretend.quotas.lock().unwrap();
    let Some(q) = quotas.get_mut(name).filter(|q| q.resets_left > 0) else {
        return Spend::NoneLeft;
    };
    q.resets_left -= 1;
    q.resets_used += 1;
    q.exhausted = false;
    q.short_pct = 0.0;
    q.long_pct = 0.0;
    println!("provider: {name} used a limit reset, {} left", q.resets_left);
    pretend.spent_requests.lock().unwrap().insert(request_id.to_string());
    Spend::Used(q.resets_left)
}

fn gateway_error() -> Response {
    respond(StatusCode::BAD_GATEWAY, "text/plain", vec![], "bad gateway\n".into())
}

async fn claude_reset(State(pretend): State<Arc<Pretend>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let Some((name, _)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    let Some(request_id) = body["request_id"].as_str().filter(|_| body["program"] == "cedar_ember") else {
        return json_reply(
            StatusCode::OK,
            vec![],
            json!({"result": "unavailable", "reason": "unknown_grant"}),
        );
    };
    let answer = match spend_reset(&pretend, &name, request_id) {
        Spend::Unconfirmed => return gateway_error(),
        Spend::Used(left) => {
            json!({"result": "reset", "reason": null, "resets_left": left, "cleared": ["five_hour", "seven_day"]})
        }
        Spend::Repeated | Spend::NoneLeft => {
            json!({"result": "already_used", "reason": null, "resets_left": null, "cleared": []})
        }
    };
    json_reply(StatusCode::OK, vec![], answer)
}

async fn codex_credits(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((_, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    let credits: Vec<Value> = (1..=quota.resets_used + quota.resets_left)
        .filter(|n| !quota.spent_credits.contains(n))
        .map(|n| {
            json!({
                "id": format!("credit-{n:04}"), "reset_type": "codex_rate_limits", "status": "available",
                "granted_at": (quota.long_resets - chrono::Duration::days(7)).to_rfc3339(),
                "expires_at": (quota.long_resets + chrono::Duration::days(30)).to_rfc3339(),
                "title": "Full reset (Weekly + 5 hr)", "description": "Ready to redeem"
            })
        })
        .collect();
    json_reply(
        StatusCode::OK,
        vec![],
        json!({"credits": credits, "available_count": quota.resets_left}),
    )
}

async fn codex_consume(State(pretend): State<Arc<Pretend>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let Some((name, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    let Some(request_id) = body["redeem_request_id"].as_str() else {
        return json_reply(
            StatusCode::BAD_REQUEST,
            vec![],
            json!({"detail": "redeem_request_id is required"}),
        );
    };
    let credit = body["credit_id"]
        .as_str()
        .and_then(|id| id.strip_prefix("credit-")?.parse::<u64>().ok())
        .filter(|n| *n >= 1 && *n <= quota.resets_used + quota.resets_left && !quota.spent_credits.contains(n));
    let repeated = pretend.spent_requests.lock().unwrap().contains(request_id);
    let Some(credit) = credit.or(repeated.then_some(0)) else {
        return json_reply(StatusCode::OK, vec![], json!({"code": "no_credit", "windows_reset": 0}));
    };
    let answer = match spend_reset(&pretend, &name, request_id) {
        Spend::Unconfirmed => return gateway_error(),
        Spend::Used(_) => {
            if let Some(q) = pretend.quotas.lock().unwrap().get_mut(&name) {
                q.spent_credits.insert(credit);
            }
            json!({"code": "reset", "windows_reset": 2})
        }
        Spend::Repeated => json!({"code": "already_redeemed", "windows_reset": 0}),
        Spend::NoneLeft => json!({"code": "no_credit", "windows_reset": 0}),
    };
    json_reply(StatusCode::OK, vec![], answer)
}

async fn unconfirm(State(pretend): State<Arc<Pretend>>, UrlPath(name): UrlPath<String>) -> Response {
    pretend.unconfirm_next.lock().unwrap().insert(name.clone());
    let text = format!("{name}'s next limit reset answers HTTP 502 and settles when the same request comes again.\n");
    respond(StatusCode::OK, "text/plain", vec![], text)
}

async fn codex_usage(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((_, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    json_reply(
        StatusCode::OK,
        vec![],
        json!({"rate_limit": {
            "primary_window": {
                "used_percent": quota.short_used(),
                "reset_at": quota.short_resets.timestamp(),
                "limit_window_seconds": SHORT_WINDOW_SECS
            },
            "secondary_window": {
                "used_percent": quota.long_pct,
                "reset_at": quota.long_resets.timestamp(),
                "limit_window_seconds": LONG_WINDOW_SECS
            }
        }, "rate_limit_reset_credits": {"available_count": quota.resets_left}}),
    )
}

fn codex_events(name: &str, turn: u64, q: &Quota) -> Vec<Value> {
    let id = format!("resp_dev_{turn}");
    vec![
        json!({"type": "response.created", "response": {"id": id}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {
            "type": "message", "id": format!("msg_dev_{turn}"), "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": reply_text(name), "annotations": []}]
        }}),
        json!({"type": "codex.rate_limits", "rate_limits": {
            "primary": {
                "used_percent": q.short_used(),
                "window_minutes": SHORT_WINDOW_SECS / 60,
                "reset_at": q.short_resets.timestamp()
            },
            "secondary": {
                "used_percent": q.long_pct,
                "window_minutes": LONG_WINDOW_SECS / 60,
                "reset_at": q.long_resets.timestamp()
            }
        }}),
        json!({"type": "response.completed", "response": {"id": id, "usage": {
            "input_tokens": 1, "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 12, "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 13
        }}}),
    ]
}

fn codex_out_of_quota(q: &Quota) -> Value {
    json!({"error": {
        "type": "usage_limit_reached",
        "message": "This dev account is out of quota.",
        "resets_in_seconds": (q.short_resets - Utc::now()).num_seconds().max(60)
    }})
}

async fn codex_socket(pretend: Arc<Pretend>, name: String, mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(_) = message else { continue };
        let Some(quota) = pretend.quotas.lock().unwrap().get(&name).cloned() else {
            return;
        };
        if quota.exhausted {
            println!("provider: {name} refused a Codex turn over WebSocket, out of quota");
            let mut refusal = codex_out_of_quota(&quota);
            refusal["type"] = "error".into();
            let _ = socket.send(Message::Text(refusal.to_string().into())).await;
            return;
        }
        println!("provider: {name} answered a Codex turn over WebSocket");
        for event in codex_events(&name, pretend.next_turn(), &quota) {
            if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                return;
            }
        }
    }
}

async fn codex_responses(
    State(pretend): State<Arc<Pretend>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Some((name, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    if quota.exhausted {
        println!("provider: {name} refused a Codex request, out of quota");
        return json_reply(StatusCode::TOO_MANY_REQUESTS, vec![], codex_out_of_quota(&quota));
    }
    match upgrade {
        Ok(upgrade) => upgrade.on_upgrade(move |socket| codex_socket(pretend, name, socket)),
        Err(_) => {
            println!("provider: {name} answered a Codex turn over HTTP");
            event_stream(vec![], &codex_events(&name, pretend.next_turn(), &quota))
        }
    }
}

async fn grok_usage(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((_, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    let used = if quota.exhausted { 100.0 } else { quota.long_pct };
    let start = quota.long_resets - chrono::Duration::seconds(LONG_WINDOW_SECS);
    json_reply(
        StatusCode::OK,
        vec![],
        json!({"config": {
            "currentPeriod": {"start": start.to_rfc3339(), "end": quota.long_resets.to_rfc3339()},
            "creditUsagePercent": used
        }}),
    )
}

fn grok_events(name: &str, turn: u64) -> Vec<Value> {
    let id = format!("resp_dev_{turn}");
    let item = format!("msg_dev_{turn}");
    let text = reply_text(name);
    let response = |status: &str, output: Value, usage: Value| {
        json!({
            "id": id, "object": "response", "created_at": Utc::now().timestamp(), "model": "grok-dev",
            "status": status, "output": output, "usage": usage, "error": null
        })
    };
    let message = json!({
        "id": item, "type": "message", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "logprobs": [], "annotations": []}]
    });
    let usage = json!({
        "input_tokens": 1, "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": 12, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 13
    });
    let mut events = vec![
        json!({"type": "response.created", "response": response("in_progress", json!([]), Value::Null)}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": item, "type": "message", "role": "assistant", "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "item_id": item, "delta": text, "logprobs": []}),
        json!({"type": "response.output_text.done", "output_index": 0, "content_index": 0, "item_id": item, "text": text, "logprobs": []}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": message}),
        json!({"type": "response.completed", "response": response("completed", json!([message]), usage)}),
    ];
    for (n, e) in events.iter_mut().enumerate() {
        e["sequence_number"] = n.into();
    }
    events
}

async fn grok_responses(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((name, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    if quota.exhausted {
        println!("provider: {name} refused a Grok request, out of quota");
        return json_reply(StatusCode::TOO_MANY_REQUESTS, vec![], codex_out_of_quota(&quota));
    }
    println!("provider: {name} answered a Grok request");
    let events = grok_events(&name, pretend.next_turn());
    event_stream(vec![], &events)
}

fn muse_subscription(q: &Quota) -> Value {
    json!({
        "tier": "dev",
        "window": {"used_percent": q.short_used(), "resets_at": q.short_resets.timestamp(), "window_duration_mins": SHORT_WINDOW_SECS / 60},
        "weekly": {"used_percent": q.long_pct, "resets_at": q.long_resets.timestamp()}
    })
}

async fn muse_key(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((name, quota)) = pretend.caller_with(&headers, "Bearer rt-") else {
        return unknown_account();
    };
    json_reply(
        StatusCode::OK,
        vec![],
        json!({
            "api_key": format!("at-{name}"),
            "user_email": format!("{name}@example.com"),
            "subs_tier_name": "Dev",
            "subs_usage": muse_subscription(&quota)
        }),
    )
}

async fn muse_responses(State(pretend): State<Arc<Pretend>>, headers: HeaderMap) -> Response {
    let Some((name, quota)) = pretend.caller(&headers) else {
        return unknown_account();
    };
    if quota.exhausted {
        println!("provider: {name} refused a Muse request, out of quota");
        let refusal = json!({"error": {
            "code": "tier_limit",
            "type": "rate_limit_error",
            "message": "This dev account is out of quota.",
            "resets_at": quota.short_resets.timestamp()
        }});
        return json_reply(StatusCode::TOO_MANY_REQUESTS, vec![], refusal);
    }
    println!("provider: {name} answered a Muse request");
    let mut events = grok_events(&name, pretend.next_turn());
    events.push(json!({"type": "response.subscription_usage", "subscription": muse_subscription(&quota)}));
    event_stream(vec![], &events)
}

fn set_exhausted(pretend: &Pretend, name: &str, exhausted: bool) -> Response {
    let known = pretend
        .quotas
        .lock()
        .unwrap()
        .get_mut(name)
        .map(|q| {
            q.exhausted = exhausted;
            if !exhausted {
                q.resets_left = RESETS_GIVEN;
            }
        })
        .is_some();
    let (status, text) = match (known, exhausted) {
        (false, _) => (
            StatusCode::NOT_FOUND,
            format!("There is no dev account named {name}.\n"),
        ),
        (true, true) => (
            StatusCode::OK,
            format!("{name} is out of quota until you restore it.\n"),
        ),
        (true, false) => (
            StatusCode::OK,
            format!("{name} has quota and {RESETS_GIVEN} limit resets again.\n"),
        ),
    };
    respond(status, "text/plain", vec![], text)
}

async fn exhaust(State(pretend): State<Arc<Pretend>>, UrlPath(name): UrlPath<String>) -> Response {
    set_exhausted(&pretend, &name, true)
}

async fn restore(State(pretend): State<Arc<Pretend>>, UrlPath(name): UrlPath<String>) -> Response {
    set_exhausted(&pretend, &name, false)
}

async fn offer_release(State(pretend): State<Arc<Pretend>>, UrlPath(version): UrlPath<String>) -> Response {
    let version = version.trim_start_matches('v').to_string();
    *pretend.release.lock().unwrap() = Some(version.clone());
    let text = format!("The dev copy now offers v{version}. Press Check for updates to see it.\n");
    respond(StatusCode::OK, "text/plain", vec![], text)
}

async fn latest_release(State(pretend): State<Arc<Pretend>>, req: Request) -> Response {
    let offered = pretend.release.lock().unwrap().clone();
    match offered {
        Some(version) => Response::builder()
            .status(StatusCode::FOUND)
            .header("location", format!("/releases/tag/v{version}"))
            .body(Body::empty())
            .unwrap(),
        None => no_reply(req).await,
    }
}

async fn no_reply(req: Request) -> Response {
    println!("provider: no reply for {} {}", req.method(), req.uri().path());
    json_reply(
        StatusCode::NOT_FOUND,
        vec![],
        json!({"type": "error", "error": {"type": "not_found_error", "message": "the dev provider has no reply for this path"}}),
    )
}

async fn start_provider() -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let routes = axum::Router::new()
        .route("/v1/messages", post(claude_messages))
        .route("/api/oauth/usage", get(claude_usage))
        .route("/api/organizations/{org}/reset_rate_limits", post(claude_reset))
        .route("/backend-api/wham/usage", get(codex_usage))
        .route("/backend-api/wham/rate-limit-reset-credits", get(codex_credits))
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(codex_consume),
        )
        .route("/backend-api/codex/responses", any(codex_responses))
        .route("/grok-api/responses", post(grok_responses))
        .route("/grok-api/billing", get(grok_usage))
        .route("/meta/v1/responses", post(muse_responses))
        .route("/meta/muse-code/key", post(muse_key))
        .route("/dev/exhaust/{name}", post(exhaust))
        .route("/dev/restore/{name}", post(restore))
        .route("/dev/unconfirm/{name}", post(unconfirm))
        .route("/dev/release/{version}", post(offer_release))
        .route("/releases/latest", get(latest_release))
        .fallback(no_reply)
        .with_state(Pretend::new());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    Ok(base)
}

fn build_conflux() -> Result<PathBuf> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = std::process::Command::new(cargo);
    build
        .args(["build", "--bin", "conflux"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    if !build.status().context("run cargo")?.success() {
        bail!("could not build conflux");
    }
    let exe = std::env::current_exe()?;
    let profile_dir = exe
        .parent()
        .and_then(Path::parent)
        .context("find the target directory")?;
    Ok(profile_dir.join(format!("conflux{}", std::env::consts::EXE_SUFFIX)))
}

fn build_app(conflux: &Path) -> Result<PathBuf> {
    if cfg!(windows) {
        return Ok(conflux.to_path_buf());
    }
    if !cfg!(target_os = "macos") {
        bail!("--app needs macOS or Windows");
    }
    let out = conflux.parent().context("find the target directory")?.join("dev-app");
    let built = std::process::Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("macos/build-app.sh"))
        .arg(conflux)
        .arg(&out)
        .env("CONFLUX_BUNDLE_ID", "dev.conflux.app.dev")
        .status()
        .context("run macos/build-app.sh")?;
    if !built.success() {
        bail!("could not build the Mac app");
    }
    Ok(out.join("Conflux.app/Contents/MacOS/Conflux"))
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn endpoint_env(ep: &Endpoints) -> Vec<(&'static str, String)> {
    vec![
        ("CONFLUX_ANTHROPIC_API", ep.anthropic_api.clone()),
        ("CONFLUX_CLAUDE_AUTHORIZE", ep.claude_authorize.clone()),
        ("CONFLUX_CLAUDE_TOKEN", ep.claude_token.clone()),
        ("CONFLUX_CODEX_API", ep.codex_api.clone()),
        ("CONFLUX_CHATGPT_BACKEND", ep.chatgpt_backend.clone()),
        ("CONFLUX_OPENAI_AUTH", ep.openai_auth.clone()),
        ("CONFLUX_GROK_API", ep.grok_api.clone()),
        ("CONFLUX_XAI_AUTH", ep.xai_auth.clone()),
        ("CONFLUX_META_API", ep.meta_api.clone()),
        ("CONFLUX_META_AUTH", ep.meta_auth.clone()),
        ("CONFLUX_RELEASES", ep.releases.clone()),
    ]
}

async fn add_accounts(paths: &Paths, ep: &Endpoints) -> Result<()> {
    let store = Arc::new(Store::load(&paths.accounts_dir())?);
    let refresher = Refresher::new(store, ep.clone(), oauth::control_client(), true);
    for seed in &SEEDS {
        let name = seed.name;
        refresher
            .install_login(LoginTokens {
                provider: seed.provider,
                identity: match seed.provider {
                    Provider::Claude => format!(
                        "{name}:{}",
                        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes())
                    ),
                    _ => name.into(),
                },
                email: Some(format!("{name}@example.com")),
                plan: None,
                chatgpt_account_id: (seed.provider == Provider::Codex).then(|| format!("acct-{name}")),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at: Utc::now() + chrono::Duration::days(30),
                id_token: None,
            })
            .await?;
    }
    Ok(())
}

struct Machine<'a> {
    conflux: &'a Path,
    home: &'a Path,
    name: &'a str,
    clients: &'a Path,
}

impl Machine<'_> {
    fn start(&self, env: &[(&'static str, String)]) -> Result<Child> {
        Command::new(self.conflux)
            .arg("worker")
            .env("CONFLUX_HOME", self.home)
            .env("CONFLUX_HOSTNAME", self.name)
            .env("CLAUDE_CONFIG_DIR", self.clients.join("claude"))
            .env("CODEX_HOME", self.clients.join("codex"))
            .env("GROK_HOME", self.clients.join("grok"))
            .env("XDG_CONFIG_HOME", self.clients)
            .env_remove("CONFLUX_HANDOFF")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start {}", self.name))
    }
}

async fn wait_until_up(child: &mut Child, port: u16, name: &str) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/conflux/api/status");
    let http = reqwest::Client::new();
    for _ in 0..300 {
        if let Some(status) = child.try_wait()? {
            bail!("{name} stopped before it was ready ({status})");
        }
        let up = http.get(&url).send().await.is_ok_and(|r| r.status().is_success());
        if up {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("{name} did not start in time")
}

async fn remove_when_released(dir: PathBuf) {
    for attempt in 0..=40 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {}
            _ => return,
        }
    }
    eprintln!("could not remove {}. Delete it by hand.", dir.display());
}

async fn stop_requested(stop_file: &Path) {
    let file_appears = async {
        while !stop_file.exists() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("watch for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
            () = file_appears => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = file_appears => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let real = std::env::args().any(|a| a == "--real");
    let conflux = build_conflux()?;
    let app = std::env::args()
        .any(|a| a == "--app")
        .then(|| build_app(&conflux))
        .transpose()?;
    let dir = tempfile::tempdir()?;
    let hub_home = dir.path().join("hub");
    let node_home = dir.path().join("node");
    let hub_paths = Paths::under(&hub_home);
    let node_paths = Paths::under(&node_home);
    let hub_port = free_port()?;
    let node_port = free_port()?;

    Config {
        role: Role::Hub,
        port: hub_port,
        ..Config::default()
    }
    .save(&hub_paths)?;
    Config {
        role: Role::Node,
        hub: Some("127.0.0.1".into()),
        port: node_port,
        ..Config::default()
    }
    .save(&node_paths)?;
    let clients = ClientPaths {
        claude_settings: dir.path().join("claude").join("settings.json"),
        codex_config: dir.path().join("codex").join("config.toml"),
        grok_config: dir.path().join("grok").join("config.toml"),
        muse_settings: dir.path().join("muse").join("settings.json"),
    };
    std::fs::create_dir_all(dir.path().join("grok"))?;
    std::fs::create_dir_all(dir.path().join("muse"))?;
    setup::apply(&clients, &node_paths.config_dir, node_port)?;

    let provider = if real { None } else { Some(start_provider().await?) };
    let mut env = Vec::new();
    if let Some(base) = &provider {
        let ep = Endpoints::all_at(base);
        add_accounts(&hub_paths, &ep).await?;
        env = endpoint_env(&ep);
    }

    env.push((
        "CONFLUX_SSH",
        std::env::var("CONFLUX_SSH").unwrap_or_else(|_| "false".into()),
    ));
    let mut hub = Machine {
        conflux: &conflux,
        home: &hub_home,
        name: "dev-hub",
        clients: dir.path(),
    }
    .start(&env)?;
    wait_until_up(&mut hub, hub_port, "the dev hub").await?;
    env.push(("CONFLUX_HUB_PORT", hub_port.to_string()));
    let mut node = Machine {
        conflux: &conflux,
        home: &node_home,
        name: "dev-node",
        clients: dir.path(),
    }
    .start(&env)?;
    wait_until_up(&mut node, node_port, "the dev node").await?;
    let menu_bar = app
        .as_ref()
        .map(|app| {
            let mut command = Command::new(app);
            #[cfg(windows)]
            command
                .arg("tray")
                .env("CONFLUX_TRAY_MODE", "quiet")
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            command
                .env("CONFLUX_HOME", &node_home)
                .env("CLAUDE_CONFIG_DIR", dir.path().join("claude"))
                .env("CODEX_HOME", dir.path().join("codex"))
                .env("GROK_HOME", dir.path().join("grok"))
                .env("XDG_CONFIG_HOME", dir.path())
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("start the app")
        })
        .transpose()?;

    let conflux = conflux.display();
    let hub_home = hub_home.display();
    let node_home = node_home.display();
    let claude_dir = dir.path().join("claude");
    let codex_dir = dir.path().join("codex");
    let grok_dir = dir.path().join("grok");
    println!();
    println!("The conflux dev copy is running. It does not touch the real install.");
    println!();
    println!("  Dashboard  http://127.0.0.1:{hub_port}/");
    println!("  Hub        port {hub_port}");
    println!("  Node       port {node_port}, forwards to the hub");
    println!("  Files      {}", dir.path().display());
    println!();
    println!("Run Claude Code through the node:");
    println!("  CLAUDE_CONFIG_DIR={} claude -p \"say hi\"", claude_dir.display());
    println!("Run Codex through the node:");
    println!(
        "  CODEX_HOME={} codex exec --skip-git-repo-check \"say hi\"",
        codex_dir.display()
    );
    println!("Run Grok Build through the node:");
    println!("  GROK_HOME={} grok -p \"say hi\"", grok_dir.display());
    println!("Run Muse Code through the node:");
    println!("  XDG_CONFIG_HOME={} muse exec \"say hi\"", dir.path().display());
    println!("Run the CLI against the hub:");
    println!("  CONFLUX_HOME={hub_home} {conflux} status");
    match &provider {
        Some(base) => {
            println!("Use up an account's quota, then give it back:");
            println!("  curl -X POST {base}/dev/exhaust/dev-a");
            println!("  curl -X POST {base}/dev/restore/dev-a");
            println!("Use a Claude or Codex limit reset from the dashboard, or list and use one with the CLI:");
            println!("  CONFLUX_HOME={hub_home} {conflux} reset <account> [reset]");
            println!("Make an account's next reset come back unconfirmed until it is retried:");
            println!("  curl -X POST {base}/dev/unconfirm/dev-a");
            println!("Offer a newer release, so the machines show an update:");
            println!("  curl -X POST {base}/dev/release/9.9.9");
        }
        None => {
            println!("Add a real account, and approve it in a browser:");
            println!("  CONFLUX_HOME={hub_home} {conflux} login claude");
            println!("  CONFLUX_HOME={hub_home} {conflux} login codex");
            println!("  CONFLUX_HOME={hub_home} {conflux} login grok");
            println!("  CONFLUX_HOME={hub_home} {conflux} login muse");
        }
    }
    if app.is_some() && cfg!(windows) {
        println!("The tray app is in the notification area and shows the node.");
    } else if let Some(app) = &app {
        println!("The Mac app is in the menu bar and shows the node. Draw its menu to a picture:");
        println!("  CONFLUX_HOME={node_home} {} --snapshot menu.png", app.display());
    }
    println!();
    let stop_file = dir.path().join("stop");
    if cfg!(windows) {
        println!(
            "Press Ctrl-C or run `New-Item '{}'` in PowerShell to stop. The files are removed on exit.",
            stop_file.display().to_string().replace('\'', "''")
        );
    } else {
        println!(
            "Press Ctrl-C or run `kill {}` to stop. The files are removed on exit.",
            std::process::id()
        );
    }
    println!();

    let stopped = tokio::select! {
        () = stop_requested(&stop_file) => None,
        status = hub.wait() => Some(format!("the dev hub stopped ({})", status?)),
        status = node.wait() => Some(format!("the dev node stopped ({})", status?)),
    };
    if let Some(mut menu_bar) = menu_bar {
        let _ = menu_bar.kill().await;
    }
    let _ = hub.kill().await;
    let _ = node.kill().await;
    remove_when_released(dir.keep()).await;
    match stopped {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}
