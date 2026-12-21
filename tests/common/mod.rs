#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use conflux::accounts::Provider;
use conflux::app::App;
use conflux::config::{Config, Endpoints, Paths};
use conflux::oauth::LoginTokens;
use serde_json::{Value, json};

pub fn isolated_env(dir: &tempfile::TempDir) -> [(&'static str, std::path::PathBuf); 7] {
    let home = dir.path();
    [
        ("CONFLUX_HOME", home.into()),
        ("HOME", home.into()),
        ("USERPROFILE", home.into()),
        ("CLAUDE_CONFIG_DIR", home.join("claude")),
        ("CODEX_HOME", home.join("codex")),
        ("GROK_HOME", home.join("grok")),
        ("XDG_CONFIG_HOME", home.into()),
    ]
}

#[derive(Clone)]
pub enum Reply {
    Json(u16, Vec<(&'static str, String)>, String),
    Raw(Vec<(&'static str, String)>, Vec<u8>),
    Endless,
    Delayed(Duration, Box<Reply>),
    EventsWithPause(String, Duration, String),
}

#[derive(Clone, Copy)]
pub enum WsScript {
    Normal,
    CreditBalance,
    CreditsAtHandshake,
    QuotaMidStream,
    RefuseAudio,
    QuotaAfterCreated,
    QuotaFailedAfterCreated,
    QuotaAfterError,
    QuotaAfterInterrupt,
    QuotaAfterFullWindow,
    QuotaWithFullWindow,
    SlowTurn,
    FailedTurn,
    ErroredTurn,
    RestartedTurn,
    CutTurn,
    LargeEvent(usize),
    RejectHandshake429(i64),
    RejectHandshake401,
}

#[derive(Default)]
pub struct Fake {
    pub by_token: Mutex<HashMap<String, VecDeque<Reply>>>,
    pub ws_by_token: Mutex<HashMap<String, VecDeque<WsScript>>>,
    pub refresh_replies: Mutex<VecDeque<Reply>>,
    pub hits: Mutex<Vec<(String, String)>>,
    pub ws_headers: Mutex<Vec<http::HeaderMap>>,
    pub http_headers: Mutex<Vec<http::HeaderMap>>,
    pub bodies: Mutex<Vec<(String, Vec<u8>)>>,
    pub stream_dropped: Arc<AtomicBool>,
    pub release: Mutex<Option<(String, std::path::PathBuf)>>,
    pub prices: Mutex<Option<Value>>,
}

pub fn audio_refusal(ws_status: Option<u16>) -> Value {
    let error = json!({
        "message": "Audio input is not supported by this model.",
        "type": "invalid_request_error", "param": "input", "code": "invalid_value"
    });
    match ws_status {
        Some(status) => json!({"type": "error", "error": error, "status": status}),
        None => json!({"error": error}),
    }
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn build(reply: Reply, dropped: Arc<AtomicBool>) -> Response {
    match reply {
        Reply::Json(status, headers, body) => {
            let mut r = Response::builder()
                .status(status)
                .header("content-type", "application/json");
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.body(Body::from(body)).unwrap()
        }
        Reply::Raw(headers, bytes) => {
            let mut r = Response::builder().status(200);
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.body(Body::from(bytes)).unwrap()
        }
        Reply::Delayed(..) => unreachable!("delays are handled before building"),
        Reply::EventsWithPause(first, pause, rest) => {
            let parts = [(Duration::ZERO, first), (pause, rest)];
            let s = futures_util::stream::unfold(parts.into_iter(), |mut parts| async move {
                let (wait, part) = parts.next()?;
                tokio::time::sleep(wait).await;
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(part)), parts))
            });
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }
        Reply::Endless => {
            let flag = DropFlag(dropped);
            let s = futures_util::stream::unfold(flag, |flag| async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Some((
                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"data: tick\n\n")),
                    flag,
                ))
            });
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }
    }
}

fn bearer(h: &http::HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_start_matches("Bearer ")
        .to_string()
}

async fn fake_ws(fake: Arc<Fake>, req: Request) -> Response {
    let (mut parts, _) = req.into_parts();
    let token = bearer(&parts.headers);
    fake.ws_headers.lock().unwrap().push(parts.headers.clone());
    let script = fake
        .ws_by_token
        .lock()
        .unwrap()
        .get_mut(&token)
        .and_then(|q| q.pop_front())
        .unwrap_or(WsScript::Normal);
    if let WsScript::RejectHandshake429(secs) = script {
        let body = json!({"error": {"type": "usage_limit_reached", "resets_in_seconds": secs}}).to_string();
        return Response::builder()
            .status(429)
            .header("x-codex-primary-used-percent", "100")
            .header("x-codex-primary-reset-after-seconds", (secs * 2).to_string())
            .body(Body::from(body))
            .unwrap();
    }
    if let WsScript::RejectHandshake401 = script {
        return Response::builder()
            .status(401)
            .body(Body::from("token revoked"))
            .unwrap();
    }
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .unwrap()
        .max_frame_size(128 * 1024 * 1024)
        .max_message_size(128 * 1024 * 1024);
    let mut response = upgrade.on_upgrade(move |mut socket| async move {
        let mut n = 0;
        while let Some(Ok(msg)) = socket.recv().await {
            let (Message::Text(_) | Message::Binary(_)) = msg else { continue };
            n += 1;
            if let WsScript::SlowTurn = script {
                let id = format!("resp_{token}_{n}");
                let created = json!({"type": "response.created", "response": {"id": id}});
                if socket.send(Message::Text(created.to_string().into())).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
                let completed = json!({"type": "response.completed", "response": {"id": id, "usage": {"output_tokens": 7}}});
                if socket.send(Message::Text(completed.to_string().into())).await.is_err() {
                    return;
                }
                continue;
            }
            let frames = match script {
                WsScript::CreditBalance => vec![
                    json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":100}},
                        "credits":{"has_credits":n == 1, "unlimited":false, "balance":if n == 1 {"5"} else {"0"}}}),
                    json!({"type":"response.completed"}),
                ],
                WsScript::QuotaMidStream => vec![json!({
                    "type": "error", "status": 429,
                    "error": {"type": "usage_limit_reached", "message": "limit", "resets_in_seconds": 600}
                })],
                WsScript::RefuseAudio => vec![audio_refusal(Some(400))],
                WsScript::QuotaFailedAfterCreated => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}")}}),
                    json!({"type": "response.failed", "response": {"id": format!("resp_{token}_{n}"), "error": {
                        "code": "usage_limit_reached", "message": "limit", "resets_in_seconds": 600
                    }}}),
                ],
                WsScript::QuotaWithFullWindow => vec![
                    json!({"type": "codex.rate_limits", "rate_limits": {"primary": {"used_percent": 100, "window_minutes": 300}}}),
                    json!({"type": "error", "error": {"type": "usage_limit_reached", "message": "limit"}}),
                ],
                WsScript::QuotaAfterFullWindow => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}")}}),
                    json!({"type": "codex.rate_limits", "rate_limits": {"primary": {"used_percent": 100, "window_minutes": 300}}}),
                    json!({"type": "response.failed", "response": {"id": format!("resp_{token}_{n}"), "error": {
                        "code": "usage_limit_reached", "message": "limit"
                    }}}),
                ],
                WsScript::QuotaAfterInterrupt if n == 1 => {
                    vec![json!({"type": "response.created", "response": {"id": format!("resp_{token}_1")}})]
                }
                WsScript::QuotaAfterInterrupt => vec![json!({
                    "type": "error", "status": 429,
                    "error": {"type": "usage_limit_reached", "message": "limit", "resets_in_seconds": 600}
                })],
                WsScript::QuotaAfterError if n == 1 => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_1")}}),
                    json!({"type": "error", "status": 500, "error": {"type": "server_error", "message": "boom"}}),
                ],
                WsScript::QuotaAfterError => vec![json!({
                    "type": "error", "status": 429,
                    "error": {"type": "usage_limit_reached", "message": "limit", "resets_in_seconds": 600}
                })],
                WsScript::QuotaAfterCreated => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}")}}),
                    json!({
                        "type": "error", "status": 429,
                        "error": {"type": "usage_limit_reached", "message": "limit", "resets_in_seconds": 600}
                    }),
                ],
                WsScript::LargeEvent(size) => vec![json!({"type": "response.output_item.done", "item": "x".repeat(size)})],
                WsScript::CutTurn => vec![json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}")}})],
                WsScript::ErroredTurn if n == 1 => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_1")}}),
                    json!({"type": "error", "status": 500, "error": {"type": "server_error", "message": "boom"}}),
                ],
                WsScript::ErroredTurn => vec![
                    json!({"type": "response.completed", "response": {"id": format!("resp_{token}_1"), "usage": {"output_tokens": 5}}}),
                ],
                WsScript::RestartedTurn => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}_a")}}),
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}_b")}}),
                    json!({"type": "response.completed", "response": {"id": format!("resp_{token}_{n}_b")}}),
                ],
                WsScript::FailedTurn => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}")}}),
                    json!({"type": "response.failed", "response": {"id": format!("resp_{token}_{n}"), "service_tier": "priority", "usage": {
                        "input_tokens": 50, "input_tokens_details": {"cached_tokens": 40}, "output_tokens": 3
                    }}}),
                ],
                _ => vec![
                    json!({"type": "response.created", "response": {"id": format!("resp_{token}_{n}"), "model": "resolved-by-upstream"}}),
                    json!({"type": "codex.rate_limits", "rate_limits": {
                        "primary": {"used_percent": 33.0, "window_minutes": 300, "reset_after_seconds": 100}}}),
                    json!({"type": "response.completed", "response": {"id": format!("resp_{token}_{n}"), "token": token, "usage": {"output_tokens": 1}}}),
                ],
            };
            for f in frames {
                if socket.send(Message::Text(f.to_string().into())).await.is_err() {
                    return;
                }
            }
            if let WsScript::CutTurn = script {
                return;
            }
        }
    });
    if let WsScript::CreditsAtHandshake = script {
        let h = response.headers_mut();
        h.insert("x-codex-primary-used-percent", "100".parse().unwrap());
        h.insert("x-codex-credits-has-credits", "true".parse().unwrap());
        h.insert("x-codex-credits-unlimited", "false".parse().unwrap());
        h.insert("x-codex-credits-balance", "5".parse().unwrap());
    }
    response
}

async fn fake_handler(State(fake): State<Arc<Fake>>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let token = bearer(req.headers());
    fake.hits.lock().unwrap().push((path.clone(), token.clone()));
    fake.http_headers.lock().unwrap().push(req.headers().clone());
    if req.headers().get("upgrade").is_some() {
        return fake_ws(fake, req).await.into_response();
    }
    if path == "/prices.json" {
        let prices = fake.prices.lock().unwrap().clone();
        return match prices {
            Some(doc) => Response::new(Body::from(doc.to_string())),
            None => Response::builder().status(404).body(Body::empty()).unwrap(),
        };
    }
    if path == "/releases/latest" {
        return Response::builder()
            .status(301)
            .header("location", "/renamed/releases/latest")
            .body(Body::empty())
            .unwrap();
    }
    if let Some(rest) = path
        .strip_prefix("/releases/")
        .or_else(|| path.strip_prefix("/renamed/releases/"))
    {
        let release = fake.release.lock().unwrap().clone();
        return match release {
            Some((version, _)) if rest == "latest" => Response::builder()
                .status(302)
                .header("location", format!("/releases/tag/v{version}"))
                .body(Body::empty())
                .unwrap(),
            Some((version, _)) if rest.starts_with("download/") => Response::builder()
                .status(302)
                .header(
                    "location",
                    format!(
                        "/renamed/releases/assets/{}/v{version}",
                        rest.rsplit('/').next().unwrap()
                    ),
                )
                .body(Body::empty())
                .unwrap(),
            Some((_, binary)) if rest.starts_with("assets/") => {
                Response::new(Body::from(tokio::fs::read(binary).await.unwrap()))
            }
            _ => Response::builder().status(404).body(Body::empty()).unwrap(),
        };
    }
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    fake.bodies.lock().unwrap().push((path.clone(), body.to_vec()));
    let reply = if path == "/v1/oauth/token" || path == "/oauth/token" || path == "/xai/oauth2/token" {
        fake.refresh_replies.lock().unwrap().pop_front()
    } else {
        fake.by_token
            .lock()
            .unwrap()
            .get_mut(&token)
            .and_then(|q| q.pop_front())
    };
    let dropped = fake.stream_dropped.clone();
    match reply {
        Some(Reply::Delayed(wait, inner)) => {
            tokio::time::sleep(wait).await;
            build(*inner, dropped)
        }
        Some(r) => build(r, dropped),
        None => build(
            Reply::Json(200, vec![], json!({"ok": true, "token": token}).to_string()),
            dropped,
        ),
    }
}

pub struct Harness {
    pub dir: tempfile::TempDir,
    pub app: Arc<App>,
    pub fake: Arc<Fake>,
    pub base: String,
    pub port: u16,
    pub http: reqwest::Client,
}

impl Harness {
    pub async fn new() -> Self {
        Self::on(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()).await
    }

    pub async fn on(listener: tokio::net::TcpListener) -> Self {
        Self::on_tailnet(listener, conflux::tailnet::system_tailscale(), "false").await
    }

    pub async fn on_tailnet(
        listener: tokio::net::TcpListener,
        tailscale: conflux::tailnet::Tailscale,
        ssh: &str,
    ) -> Self {
        let fake = Arc::new(Fake::default());
        let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_addr = fake_listener.local_addr().unwrap();
        let fake_app = axum::Router::new().fallback(fake_handler).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(fake_listener, fake_app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let cfg = Config {
            port,
            ..Config::default()
        };
        let mut app = App::on_tailnet(
            cfg,
            &Paths::under(dir.path()),
            Endpoints::all_at(&format!("http://{fake_addr}")),
            tailscale,
        )
        .unwrap();
        let hub = Arc::get_mut(&mut app).unwrap();
        hub.hostname = "hub-under-test".into();
        hub.ssh = ssh.into();
        hub.clients = conflux::setup::ClientPaths::under(dir.path());
        let routes = app
            .routes()
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self {
            dir,
            app,
            fake,
            base: format!("http://{addr}"),
            port,
            http: reqwest::Client::new(),
        }
    }

    pub async fn add(&self, provider: Provider, name: &str) -> String {
        let e = self
            .app
            .refresher
            .install_login(LoginTokens {
                provider,
                identity: name.into(),
                email: Some(format!("{name}@example.com")),
                plan: None,
                chatgpt_account_id: (provider == Provider::Codex).then(|| format!("acct-{name}")),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at: Utc::now() + chrono::Duration::hours(8),
                id_token: None,
            })
            .await
            .unwrap();
        e.id.clone()
    }

    pub fn reply(&self, token: &str, r: Reply) {
        self.fake
            .by_token
            .lock()
            .unwrap()
            .entry(token.to_string())
            .or_default()
            .push_back(r);
    }

    pub fn ws_script(&self, token: &str, s: WsScript) {
        self.fake
            .ws_by_token
            .lock()
            .unwrap()
            .entry(token.to_string())
            .or_default()
            .push_back(s);
    }

    pub fn hits_for(&self, token: &str) -> usize {
        self.fake
            .hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t == token)
            .count()
    }

    pub fn claude(&self, body: serde_json::Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}/v1/messages", self.base))
            .header("user-agent", "claude-cli/2.1.280 (external, cli)")
            .header("x-app", "cli")
            .header("authorization", "Bearer conflux")
            .json(&body)
    }
}

pub fn whois(user: u64, tags: &[&str]) -> Value {
    json!({
        "Node": { "StableID": format!("n{user}"), "Name": "peer.example.ts.net.", "Tags": tags },
        "UserProfile": { "ID": user, "LoginName": format!("user{user}@example.com") },
    })
}

pub fn fake_tailscale(status: Arc<Mutex<Value>>, caller: Arc<Mutex<Value>>) -> conflux::tailnet::Tailscale {
    Arc::new(move |args: &[&str]| match args.first() {
        Some(&"status") => Some(status.lock().unwrap().clone()),
        Some(&"whois") => Some(caller.lock().unwrap().clone()),
        _ => None,
    })
}
