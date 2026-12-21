use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::FromRequestParts;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message as ClientMsg, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpstreamCloseFrame;
use tokio_tungstenite::tungstenite::{self, Message as UpstreamMsg};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::guests::ApprovedGuest;
use crate::proxy::{self, MAX_REQUEST_BODY, Rejection};
use crate::refresh::RefreshResult;
use crate::requests::{self, RequestRecord};
use crate::router::{self, NoAccount, RouteRequest};

pub const RESPONSES_WEBSOCKETS_BETA: &str = "responses_websockets=2026-02-06";

type Upstream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn client_upgrade(
    parts: &mut http::request::Parts,
) -> Result<WebSocketUpgrade, WebSocketUpgradeRejection> {
    let upgrade = WebSocketUpgrade::from_request_parts(parts, &()).await?;
    Ok(upgrade
        .max_frame_size(MAX_REQUEST_BODY)
        .max_message_size(MAX_REQUEST_BODY))
}

pub(crate) async fn dial(
    req: tungstenite::handshake::client::Request,
) -> Result<(Upstream, tungstenite::handshake::client::Response), tungstenite::Error> {
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(MAX_REQUEST_BODY))
        .max_message_size(Some(MAX_REQUEST_BODY));
    tokio_tungstenite::connect_async_with_config(req, Some(config), false).await
}

pub async fn handle(app: Arc<App>, mut parts: http::request::Parts, upstream: String) -> Response {
    let upgrade = match client_upgrade(&mut parts).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let headers = parts.headers.clone();
    let guest = parts.extensions.get::<ApprovedGuest>().map(|g| g.0.clone());
    let in_flight = app.lifecycle.in_flight();
    upgrade.on_upgrade(move |socket| async move {
        relay(app, socket, headers, upstream, guest).await;
        drop(in_flight);
    })
}

#[derive(Deserialize)]
struct FrameKind<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
}

#[derive(Default, Deserialize)]
struct FrameFields {
    #[serde(rename = "type")]
    kind: Option<String>,
    generate: Option<Value>,
    model: Option<Value>,
    prompt_cache_key: Option<Value>,
    response: Option<Value>,
}

struct FrameRoute {
    creates: bool,
    warmup: bool,
    model: Option<String>,
    cache_key: Option<String>,
}

fn frame_route(frame: &[u8]) -> FrameRoute {
    let f: FrameFields = serde_json::from_slice(frame).unwrap_or_default();
    let field = |top: &Option<Value>, key: &str| {
        top.as_ref()
            .and_then(Value::as_str)
            .or_else(|| f.response.as_ref().and_then(|r| r[key].as_str()))
            .map(str::to_string)
    };
    FrameRoute {
        creates: matches!(f.kind.as_deref(), Some("response.create" | "response.append")),
        warmup: f.kind.as_deref() == Some("response.create") && f.generate == Some(Value::Bool(false)),
        model: field(&f.model, "model"),
        cache_key: field(&f.prompt_cache_key, "prompt_cache_key"),
    }
}

#[derive(Default)]
pub struct TurnTracker {
    running: bool,
}

impl TurnTracker {
    pub fn started() -> Self {
        Self { running: true }
    }

    pub fn client_sent(&mut self, msg: &ClientMsg) {
        if matches!(msg, ClientMsg::Text(_) | ClientMsg::Binary(_)) {
            self.running = true;
        }
    }

    pub fn upstream_sent(&mut self, text: &str) {
        let kind = serde_json::from_str::<FrameKind>(text).ok().and_then(|f| f.kind);
        if requests::is_response_end(kind.as_deref()) || kind.as_deref() == Some("error") {
            self.running = false;
        }
    }

    pub fn idle(&self) -> bool {
        !self.running
    }
}

pub fn error_frame(status: u16, kind: &str, message: &str, reset: Option<(DateTime<Utc>, i64)>) -> String {
    let mut error = json!({ "type": kind, "message": message });
    if let Some((at, secs)) = reset {
        error["resets_in_seconds"] = json!(secs);
        error["resets_at"] = json!(at.timestamp());
    }
    json!({ "type": "error", "status": status, "error": error }).to_string()
}

fn no_account_frame(why: NoAccount) -> String {
    match why {
        NoAccount::NoneConfigured => error_frame(
            503,
            "server_error",
            "conflux: no codex account is logged in on the hub. Run `conflux login codex` there.",
            None,
        ),
        NoAccount::AllLimited(soonest) => {
            let reset = soonest.map(proxy::pool_reset);
            error_frame(
                429,
                "usage_limit_reached",
                &proxy::all_limited_message(Provider::Codex, reset),
                reset,
            )
        }
    }
}

async fn close_with(client: &mut WebSocket, text: String) {
    let _ = client.send(ClientMsg::Text(text.into())).await;
    let _ = client.send(ClientMsg::Close(None)).await;
}

fn first_frame_route(headers: &HeaderMap, frame: FrameRoute) -> RouteRequest {
    RouteRequest {
        provider: Provider::Codex,
        model: frame.model,
        session: proxy::codex_session(headers, &Value::Null).or(frame.cache_key),
    }
}

const WS_HANDSHAKE_HEADERS: &[&str] = &[
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
    "sec-websocket-accept",
];

pub fn upstream_headers(client: &HeaderMap, account: &AccountEntry) -> HeaderMap {
    let mut h = proxy::forward_request_headers(client);
    for name in WS_HANDSHAKE_HEADERS {
        h.remove(*name);
    }
    proxy::apply_account_auth(Provider::Codex, account, &mut h);
    let has_ws_beta = h
        .get("openai-beta")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("responses_websockets"));
    if !has_ws_beta {
        h.insert("openai-beta", HeaderValue::from_static(RESPONSES_WEBSOCKETS_BETA));
    }
    h
}

fn ws_url(http_url: &str) -> String {
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_string()
    }
}

enum ConnectError {
    Rejected {
        status: u16,
        headers: HeaderMap,
        body: Vec<u8>,
    },
    NotSent(String),
    Failed(String),
}

async fn connect(
    app: &App,
    account: &AccountEntry,
    client_headers: &HeaderMap,
    url: &str,
) -> Result<Upstream, ConnectError> {
    let mut req = url
        .into_client_request()
        .map_err(|e| ConnectError::Failed(e.to_string()))?;
    for (k, v) in upstream_headers(client_headers, account) {
        if let Some(k) = k {
            req.headers_mut().insert(k, v);
        }
    }
    match dial(req).await {
        Ok((ws, resp)) => {
            app.usage.observe_headers(&account.id, Provider::Codex, resp.headers());
            Ok(ws)
        }
        Err(tungstenite::Error::Http(resp)) => Err(ConnectError::Rejected {
            status: resp.status().as_u16(),
            headers: resp.headers().clone(),
            body: resp.body().clone().unwrap_or_default(),
        }),
        Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            Err(ConnectError::NotSent(e.to_string()))
        }
        Err(e) => Err(ConnectError::Failed(e.to_string())),
    }
}

pub async fn stop_requested(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn relay(app: Arc<App>, mut client: WebSocket, headers: HeaderMap, upstream: String, guest: Option<String>) {
    let mut access_changed = app.guests.watch();
    let first = loop {
        match client.recv().await {
            Some(Ok(ClientMsg::Text(t))) => break t.to_string(),
            Some(Ok(ClientMsg::Binary(b))) => break String::from_utf8_lossy(&b).to_string(),
            Some(Ok(ClientMsg::Ping(_) | ClientMsg::Pong(_))) => continue,
            _ => return,
        }
    };
    if guest.as_deref().is_some_and(|id| !app.guests.is_approved(id)) {
        let _ = client.send(ClientMsg::Close(None)).await;
        return;
    }
    let frame = frame_route(first.as_bytes());
    let warmup = frame.warmup;
    let mut route = first_frame_route(&headers, frame);
    let url = ws_url(&upstream);
    let started = Instant::now();
    let mut cooldowns = app.router.watch_cooldowns();

    let mut tried = HashSet::new();
    let mut refreshed = HashSet::new();
    let mut last_rejection: Option<String> = None;
    let (upstream, account) = loop {
        let account = match app.router.pick(&route, &tried) {
            Ok(a) => a,
            Err(why) => {
                let frame = match last_rejection {
                    Some(f) if !matches!(why, NoAccount::AllLimited(Some(_))) => f,
                    _ => no_account_frame(why),
                };
                return close_with(&mut client, frame).await;
            }
        };
        if !app.accepting_requests() {
            let frame = error_frame(503, "server_error", proxy::HUB_NOT_ACTIVE, None);
            return close_with(&mut client, frame).await;
        }
        let sent_generation = account.credentials().generation;
        match connect(&app, &account, &headers, &url).await {
            Ok(ws) => {
                if app.usage.get(&account.id).exhausted(Utc::now()) {
                    match app.router.pick_preferring(&route, &tried, Some(&account.id)) {
                        Ok(next) if next.id != account.id => continue,
                        Err(why) => return close_with(&mut client, no_account_frame(why)).await,
                        _ => {}
                    }
                }
                break (ws, account);
            }
            Err(ConnectError::Rejected { status: 401, body, .. }) => {
                let token_renewed = refreshed.insert(account.id.clone())
                    && app.refresher.refresh_rejected(&account, sent_generation).await == RefreshResult::Refreshed;
                if !token_renewed {
                    app.router.cool(
                        &account.id,
                        router::ACCOUNT,
                        Utc::now() + chrono::Duration::seconds(60),
                        router::UNAUTHORIZED,
                    );
                    tried.insert(account.id.clone());
                    last_rejection = Some(error_frame(401, "server_error", &String::from_utf8_lossy(&body), None));
                }
            }
            Err(ConnectError::Rejected {
                status: 429,
                headers: h,
                body,
            }) => {
                app.usage.observe_headers(&account.id, Provider::Codex, &h);
                let rejection = proxy::classify_codex_429(&h, &body, route.model.as_deref(), Utc::now());
                apply_rejection(&app, &account, &rejection);
                tried.insert(account.id.clone());
                last_rejection = Some(String::from_utf8_lossy(&body).to_string()).filter(|s| !s.is_empty());
            }
            Err(ConnectError::Rejected { status, body, .. }) => {
                let text = String::from_utf8_lossy(&body).to_string();
                tracing::warn!(account = %account.id, status, "upstream websocket handshake rejected");
                return close_with(&mut client, error_frame(status, "server_error", &text, None)).await;
            }
            Err(ConnectError::NotSent(e)) => {
                tracing::warn!(account = %account.id, "upstream websocket connect failed: {e}");
                tried.insert(account.id.clone());
                last_rejection = Some(error_frame(
                    502,
                    "server_error",
                    "conflux: could not reach the upstream",
                    None,
                ));
            }
            Err(ConnectError::Failed(e)) => {
                tracing::warn!(account = %account.id, "upstream websocket failed: {e}");
                return close_with(
                    &mut client,
                    error_frame(502, "server_error", "conflux: upstream websocket failed", None),
                )
                .await;
            }
        }
    };

    let mut turn = Turn {
        warmup,
        machine: proxy::machine_name(&app, &headers),
        started: Cell::new(started),
        record: Cell::new(None),
        streamed: Cell::new(false),
    };
    let (mut up_tx, mut up_rx) = upstream.split();
    if up_tx.send(UpstreamMsg::Text(first.into())).await.is_err() {
        return close_with(
            &mut client,
            error_frame(502, "server_error", "conflux: upstream closed", None),
        )
        .await;
    }

    let mut shutdown = app.ws_shutdown.subscribe();
    let mut drain = app.lifecycle.watch_drain();
    let mut turns = TurnTracker::started();
    let header_session = proxy::codex_session(&headers, &Value::Null);
    loop {
        tokio::select! {
            biased;
            () = stop_requested(&mut shutdown) => {
                let _ = client.send(ClientMsg::Close(None)).await;
                let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                break;
            }
            Ok(()) = cooldowns.changed(), if turns.idle() => {
                if app.router.blocked_account_wide(&account.id) {
                    let _ = client.send(ClientMsg::Close(None)).await;
                    let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                    break;
                }
            }
            changed = access_changed.changed(), if guest.is_some() && turns.idle() => {
                if changed.is_err() || guest.as_deref().is_some_and(|id| !app.guests.is_approved(id)) {
                    let _ = client.send(ClientMsg::Close(None)).await;
                    let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                    break;
                }
            }
            msg = client.recv() => {
                let Some(Ok(msg)) = msg else {
                    let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                    break;
                };
                turns.client_sent(&msg);
                let closing = matches!(msg, ClientMsg::Close(_));
                let frame = match &msg {
                    ClientMsg::Text(t) => Some(t.as_str().as_bytes()),
                    ClientMsg::Binary(b) => Some(&b[..]),
                    _ => None,
                };
                if let Some(frame) = frame {
                    turn.started.set(Instant::now());
                    let next = frame_route(frame);
                    if next.creates {
                        turn.warmup = next.warmup;
                        turn.streamed.set(false);
                    }
                    if let Some(model) = next.model {
                        route.model = Some(model);
                    }
                    if let Some(key) = next.cache_key
                        && header_session.is_none()
                    {
                        route.session = Some(key);
                    }
                    if next.creates && app.usage.get(&account.id).exhausted(Utc::now()) {
                        match app.router.pick_preferring(&route, &HashSet::new(), Some(&account.id)) {
                            Ok(next) if next.id == account.id => {}
                            result => {
                                if let Err(why) = result {
                                    let _ = client.send(ClientMsg::Text(no_account_frame(why).into())).await;
                                }
                                let _ = client.send(ClientMsg::Close(None)).await;
                                let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                                break;
                            }
                        }
                    }
                }
                if up_tx.send(to_upstream(msg)).await.is_err() || closing {
                    break;
                }
            }
            msg = up_rx.next() => {
                let Some(Ok(msg)) = msg else {
                    let _ = client.send(ClientMsg::Close(None)).await;
                    break;
                };
                let mut verdict = Verdict::Relay;
                if let UpstreamMsg::Text(t) = &msg {
                    verdict = inspect_event(&app, &account, &route, &turn, t.as_str());
                    turns.upstream_sent(t.as_str());
                }
                if verdict == Verdict::Refused
                    && route.session.is_some()
                    && app.router.move_session(&route, &account.id, &HashSet::new()).is_some()
                {
                    tracing::info!(account = %account.id, "account refused the request; moving the session to another");
                    let _ = client.send(ClientMsg::Close(None)).await;
                    let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                    break;
                }
                if verdict == Verdict::QuotaHit {
                    let own = |frame: String| Some(ClientMsg::Text(frame.into()));
                    let spent = HashSet::from([account.id.clone()]);
                    let out = match (app.router.pick(&route, &spent), turn.streamed.get()) {
                        (Ok(_), false) => None,
                        (Ok(_), true) => own(error_frame(
                            429,
                            "usage_limit_reached",
                            "conflux: this codex account ran out of quota. Another account has room, so try again in a minute.",
                            Some(proxy::pool_reset(Utc::now() + chrono::Duration::minutes(1))),
                        )),
                        (Err(why @ NoAccount::AllLimited(Some(_))), _) => own(no_account_frame(why)),
                        (Err(_), true) => own(no_account_frame(NoAccount::AllLimited(None))),
                        (Err(_), false) => to_client(msg),
                    };
                    if let Some(out) = out {
                        let _ = client.send(out).await;
                    }
                    let _ = client.send(ClientMsg::Close(None)).await;
                    let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                    break;
                }
                let closing = matches!(msg, UpstreamMsg::Close(_));
                let Some(out) = to_client(msg) else { continue };
                if client.send(out).await.is_err() || closing {
                    break;
                }
            }
            () = stop_requested(&mut drain), if turns.idle() => {
                let _ = client.send(ClientMsg::Close(None)).await;
                let _ = up_tx.send(UpstreamMsg::Close(None)).await;
                break;
            }
        }
    }
    if let Some(unfinished) = turn.record.take() {
        app.requests.finish(&unfinished);
    }
}

fn apply_rejection(app: &App, account: &AccountEntry, rejection: &Rejection) {
    match rejection {
        Rejection::Quota { scope, until, reason } => app.router.cool(&account.id, scope, *until, reason),
        Rejection::Short { scope, until } => app.router.cool(&account.id, scope, *until, router::SHORT_THROTTLE),
    }
}

pub fn rate_limit_headers(event: &Value) -> HeaderMap {
    let mut h = HeaderMap::new();
    for key in ["primary", "secondary"] {
        let w = &event["rate_limits"][key];
        for (field, suffix) in [
            ("used_percent", "used-percent"),
            ("window_minutes", "window-minutes"),
            ("reset_after_seconds", "reset-after-seconds"),
            ("reset_at", "reset-at"),
        ] {
            let v = &w[field];
            let text = v
                .as_f64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string));
            if let (Some(text), Ok(name)) = (
                text,
                HeaderName::from_bytes(format!("x-codex-{key}-{suffix}").as_bytes()),
            ) && let Ok(val) = HeaderValue::from_str(&text)
            {
                h.insert(name, val);
            }
        }
    }
    h
}

struct Turn {
    warmup: bool,
    machine: String,
    started: Cell<Instant>,
    record: Cell<Option<RequestRecord>>,
    streamed: Cell<bool>,
}

#[derive(PartialEq)]
enum Verdict {
    Relay,
    QuotaHit,
    Refused,
}

fn inspect_event(app: &App, account: &AccountEntry, route: &RouteRequest, turn: &Turn, text: &str) -> Verdict {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Verdict::Relay;
    };
    let kind = v["type"].as_str();
    if requests::is_response_end(kind)
        && let Some(mut record) = turn.record.take()
    {
        requests::apply_event(Provider::Codex, &mut record.usage, &v);
        app.requests.finish(&record);
    }
    if kind == Some("error")
        && let Some(record) = turn.record.take()
    {
        app.requests.stop_streaming(record.id);
        turn.record.set(Some(record));
    }
    match kind {
        Some("response.created") => {
            turn.streamed.set(true);
            if let Some(unfinished) = turn.record.take() {
                app.requests.finish(&unfinished);
            }
            if turn.warmup {
                return Verdict::Relay;
            }
            let record = proxy::log_attempt(
                app,
                Provider::Codex,
                account,
                route,
                &turn.machine,
                200,
                turn.started.get(),
            );
            app.requests.set_transport(record.id, "ws");
            turn.record.set(Some(record));
            Verdict::Relay
        }
        Some("codex.rate_limits") => {
            app.usage.observe_event(&account.id, Provider::Codex, &v);
            Verdict::Relay
        }
        Some("error" | "response.failed") if proxy::is_codex_usage_limit(&v) => {
            let now = Utc::now();
            let until = proxy::codex_reset(&v, now).unwrap_or(now + chrono::Duration::minutes(15));
            let rejection = Rejection::Quota {
                scope: router::ACCOUNT.into(),
                until,
                reason: "Codex usage limit".into(),
            };
            apply_rejection(app, account, &rejection);
            Verdict::QuotaHit
        }
        Some("error") if !turn.streamed.get() && proxy::is_account_refusal(&v) => Verdict::Refused,
        _ => Verdict::Relay,
    }
}

pub fn to_upstream(msg: ClientMsg) -> UpstreamMsg {
    match msg {
        ClientMsg::Text(t) => UpstreamMsg::Text(t.as_str().into()),
        ClientMsg::Binary(b) => UpstreamMsg::Binary(b),
        ClientMsg::Ping(b) => UpstreamMsg::Ping(b),
        ClientMsg::Pong(b) => UpstreamMsg::Pong(b),
        ClientMsg::Close(frame) => UpstreamMsg::Close(frame.map(|f| UpstreamCloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().into(),
        })),
    }
}

pub fn to_client(msg: UpstreamMsg) -> Option<ClientMsg> {
    Some(match msg {
        UpstreamMsg::Text(t) => ClientMsg::Text(t.as_str().into()),
        UpstreamMsg::Binary(b) => ClientMsg::Binary(b),
        UpstreamMsg::Ping(b) => ClientMsg::Ping(b),
        UpstreamMsg::Pong(b) => ClientMsg::Pong(b),
        UpstreamMsg::Close(frame) => ClientMsg::Close(frame.map(|f| CloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().into(),
        })),
        UpstreamMsg::Frame(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_routing() {
        let mut h = HeaderMap::new();
        h.insert("session_id", HeaderValue::from_static("s1"));
        let r = first_frame_route(&h, frame_route(br#"{"type":"response.create","model":"gpt-6.1-sol"}"#));
        assert_eq!(r.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(r.session.as_deref(), Some("s1"));
    }

    #[test]
    fn error_frame_shape() {
        let v: Value = serde_json::from_str(&error_frame(
            429,
            "usage_limit_reached",
            "m",
            Some(proxy::pool_reset(Utc::now())),
        ))
        .unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["status"], 429);
        assert!(proxy::is_codex_usage_limit(&v));
    }
}
