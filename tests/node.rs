mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Harness, fake_tailscale, whois};
use conflux::accounts::Provider;
use conflux::config::{Config, Paths, Role};
use conflux::hubstate::HubState;
use conflux::machines;
use conflux::node::Node;
use conflux::setup::{self, ClientPaths};
use conflux::tailnet::Tailscale;
use conflux::update::UpdateStatus;
use futures_util::{SinkExt, StreamExt};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const LARGE_CODEX_HISTORY: usize = 88 * 1024 * 1024;

struct NodeHarness {
    node: Arc<Node>,
    base: String,
    port: u16,
    dir: tempfile::TempDir,
    clients: ClientPaths,
    http: reqwest::Client,
}

async fn start_node(hub_port: u16) -> NodeHarness {
    start_node_on(hub_port, Arc::new(|_: &[&str]| None), "").await
}

async fn start_node_on(hub_port: u16, tailscale: Tailscale, releases: &str) -> NodeHarness {
    start_named_node(hub_port, tailscale, releases, Some("node-one".into())).await
}

async fn start_named_node(
    hub_port: u16,
    tailscale: Tailscale,
    releases: &str,
    hostname: Option<String>,
) -> NodeHarness {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let clients = ClientPaths::under(dir.path());
    let mut node = Node::named(
        hostname,
        "127.0.0.1".into(),
        hub_port,
        port,
        Paths::under(dir.path()),
        clients.clone(),
        tailscale,
    );
    Arc::get_mut(&mut node).unwrap().updater = conflux::update::Updater::new(releases);
    let routes = node.routes();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    NodeHarness {
        node,
        base: format!("http://127.0.0.1:{port}"),
        port,
        dir,
        clients,
        http: reqwest::Client::new(),
    }
}

fn claude(n: &NodeHarness) -> reqwest::RequestBuilder {
    n.http
        .post(format!("{}/v1/messages", n.base))
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .header("authorization", "Bearer conflux")
        .json(&json!({"model": "claude-sonnet-5-5"}))
}

#[tokio::test]
async fn request_flows_through_node_and_hub() {
    let hub = Harness::new().await;
    hub.add(Provider::Claude, "a").await;
    let n = start_node(hub.port).await;
    let reply = json!({"token": "at-a", "usage": {"input_tokens": 3, "output_tokens": 4}});
    hub.reply("at-a", common::Reply::Json(200, vec![], reply.to_string()));
    let r = claude(&n).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["token"], "at-a");
    let now = chrono::Utc::now();
    let machines = eventually(|| {
        let rows = hub
            .app
            .requests
            .ledger()
            .read(now - chrono::Duration::hours(1), now)
            .unwrap();
        (!rows.is_empty()).then(|| rows.into_iter().map(|r| r.machine).collect::<Vec<_>>())
    })
    .await;
    assert_eq!(machines, ["node-one"], "the hub records the node's machine");
    let upstream = hub.fake.http_headers.lock().unwrap()[0].clone();
    assert!(
        upstream.get("x-conflux-node").is_none(),
        "node header stays inside conflux"
    );

    std::fs::create_dir_all(&hub.app.paths.config_dir).unwrap();
    std::fs::write(hub.app.paths.dashboard_css(), "body { background: rebeccapurple; }").unwrap();
    let page = |query: &str| n.http.get(format!("{}/{query}", n.base)).send();
    assert!(page("").await.unwrap().text().await.unwrap().contains("rebeccapurple"));
    let built_in = page("?default").await.unwrap().text().await.unwrap();
    assert!(
        built_in.contains("<title>conflux</title>") && !built_in.contains("rebeccapurple"),
        "?default survives the node's redirect to the hub"
    );

    let unpacked = reqwest::Client::builder().no_gzip().build().unwrap();
    let dashboard = || unpacked.get(format!("{}/conflux/api/dashboard", n.base));
    let packed = dashboard().header("accept-encoding", "gzip").send().await.unwrap();
    assert_eq!(
        packed.headers()["content-encoding"],
        "gzip",
        "the hub's gzip reaches a client behind the node"
    );
    let seen = dashboard().send().await.unwrap().headers()["etag"].clone();
    let again = dashboard().header("if-none-match", seen).send().await.unwrap();
    assert_eq!(
        again.status(),
        304,
        "an unchanged dashboard is not sent again through the node"
    );
    let usage_view: Value = unpacked
        .get(format!("{}/conflux/api/dashboard?usage=1", n.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        usage_view["usage_written_at"].is_i64(),
        "the node passes the Usage view's question on to the hub: {usage_view}"
    );
}

#[tokio::test]
async fn client_credentials_stop_at_the_node() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let hub = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let record = record.clone();
        async move {
            record
                .lock()
                .unwrap()
                .push((req.uri().path().to_string(), req.headers().clone()));
            "{}"
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });
    let n = start_node(hub_port).await;
    for (method, path) in [
        (Method::POST, "/grok/v1/responses"),
        (Method::POST, "/muse/v1/responses"),
        (Method::GET, "/muse-code/models"),
        (Method::GET, "/conflux/api/status"),
    ] {
        n.http
            .request(method, format!("{}{path}", n.base))
            .header("authorization", "Bearer users-own-token")
            .send()
            .await
            .unwrap();
    }
    let seen = seen.lock().unwrap();
    let auth = |path: &str| {
        seen.iter()
            .find(|(p, _)| p == path)
            .map(|(_, h)| h.get("authorization").is_some())
    };
    assert_eq!(auth("/grok/v1/responses"), Some(false));
    assert_eq!(auth("/muse/v1/responses"), Some(false));
    assert_eq!(auth("/muse-code/models"), Some(false));
    assert_eq!(auth("/conflux/api/status"), Some(true));
}

#[tokio::test]
async fn codex_http_history_over_64_mib_reaches_the_provider() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    let n = start_node(hub.port).await;
    let mut body = br#"{"input":""#.to_vec();
    body.resize(LARGE_CODEX_HISTORY, b'x');
    body.extend_from_slice(br#"","model":"m"}"#);
    let body = bytes::Bytes::from(body);
    let reply = n
        .http
        .post(format!("{}/v1/responses", n.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .header("content-type", "application/json")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(hub.fake.bodies.lock().unwrap()[0].1 == body);
    assert_eq!(hub.app.requests.recent()[0].model.as_deref(), Some("m"));
}

#[tokio::test]
async fn codex_http_stream_without_content_type_records_usage() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    let n = start_node(hub.port).await;
    let completed = json!({"type": "response.completed", "response": {"usage": {
        "input_tokens": 1234, "input_tokens_details": {"cached_tokens": 900}, "output_tokens": 56
    }}});
    let stream = format!("event: response.completed\ndata: {completed}\n\n");
    hub.reply("at-c", common::Reply::Raw(vec![], stream.as_bytes().to_vec()));
    let reply = n
        .http
        .post(format!("{}/v1/responses", n.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .json(&json!({"model": "m", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.text().await.unwrap(), stream);
    let usage = eventually(|| {
        let record = hub.app.requests.recent().into_iter().next()?;
        (!record.streaming).then_some(record.usage)
    })
    .await;
    assert_eq!((usage.input, usage.cache_read, usage.output), (334, 900, 56));
}

#[tokio::test]
async fn large_codex_frame_flows_through_node_and_hub() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    let n = start_node(hub.port).await;
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", n.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let history = "x".repeat(LARGE_CODEX_HISTORY);
    let request = format!(r#"{{"type":"response.create","model":"m","input":"{history}"}}"#);
    ws.send(Message::Text(request.into())).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(60), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(v["type"], "response.created");
    let now = chrono::Utc::now();
    let machines = eventually(|| {
        let rows = hub
            .app
            .requests
            .ledger()
            .read(now - chrono::Duration::hours(1), now + chrono::Duration::minutes(1))
            .unwrap();
        (!rows.is_empty()).then(|| rows.into_iter().map(|r| r.machine).collect::<Vec<_>>())
    })
    .await;
    assert_eq!(
        machines,
        ["node-one"],
        "a Codex turn through a node is recorded under the node"
    );
}

#[tokio::test]
async fn large_provider_event_flows_through_hub_and_node() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    let size = 20 * 1024 * 1024;
    hub.ws_script("at-c", common::WsScript::LargeEvent(size));
    let n = start_node(hub.port).await;
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", n.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    let config = WebSocketConfig::default().max_frame_size(None).max_message_size(None);
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(req, Some(config), false)
        .await
        .unwrap();
    ws.send(Message::Text(r#"{"type":"response.create","model":"m"}"#.into()))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(60), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(event, Message::Text(text) if text.len() > size));
}

#[tokio::test]
async fn a_refused_websocket_keeps_repeated_headers_in_both_directions() {
    let hub = axum::Router::new().fallback(|headers: http::HeaderMap| async move {
        let echoed = headers.get_all("openai-beta").iter().cloned();
        (
            StatusCode::TOO_MANY_REQUESTS,
            axum::response::AppendHeaders(echoed.map(|beta| ("x-beta", beta)).collect::<Vec<_>>()),
            [("retry-after", "7")],
            axum::Json(json!({})),
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let n = start_node(listener.local_addr().unwrap().port()).await;
    tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });

    let mut req = format!("ws://127.0.0.1:{}/v1/responses", n.port)
        .into_client_request()
        .unwrap();
    for beta in ["first=1", "second=2"] {
        req.headers_mut().append("openai-beta", beta.parse().unwrap());
    }
    let Err(tokio_tungstenite::tungstenite::Error::Http(refused)) = tokio_tungstenite::connect_async(req).await else {
        panic!("the hub refuses the upgrade");
    };

    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let betas: Vec<_> = refused.headers().get_all("x-beta").iter().collect();
    assert_eq!(betas, ["first=1", "second=2"]);
    assert_eq!(refused.headers()["content-type"], "application/json");
    assert_eq!(refused.headers()["retry-after"], "7");
}

#[tokio::test]
async fn hub_down_names_the_hub_and_the_way_out() {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = probe.local_addr().unwrap().port();
    drop(probe);
    let n = start_node(dead_port).await;
    let r = claude(&n).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("127.0.0.1") && message.contains("conflux off"));
}

async fn eventually<T>(mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(found) = check() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the expected state never arrived");
}

async fn connect(hub: &Harness, n: &NodeHarness) -> tokio::task::JoinHandle<()> {
    let control = tokio::spawn(n.node.clone().run_control());
    eventually(|| hub.app.machines.list().into_iter().find(|m| m.online)).await;
    control
}

fn claude_base_url(clients: &ClientPaths) -> Option<String> {
    let text = std::fs::read_to_string(&clients.claude_settings).unwrap_or_default();
    let settings: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    settings["env"]["ANTHROPIC_BASE_URL"].as_str().map(str::to_string)
}

async fn set_routing(hub: &Harness, machine: &str, on: bool) -> reqwest::Response {
    hub.http
        .patch(format!("{}/conflux/api/machines/{machine}", hub.base))
        .json(&json!({ "routing": on }))
        .send()
        .await
        .unwrap()
}

struct Tailnet {
    status: Arc<Mutex<Value>>,
    caller: Arc<Mutex<Value>>,
}

impl Tailnet {
    fn new() -> Self {
        Self {
            status: Arc::new(Mutex::new(json!({ "Self": { "UserID": 1 } }))),
            caller: Arc::default(),
        }
    }

    fn fake(&self) -> Tailscale {
        fake_tailscale(self.status.clone(), self.caller.clone())
    }

    fn calls_from(&self, hub: &Harness, caller: Value) {
        *self.caller.lock().unwrap() = caller;
        hub.app.forget_identities();
    }
}

async fn hub_on(tailnet: &Tailnet) -> Harness {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Harness::on_tailnet(listener, tailnet.fake(), "false").await
}

type ControlSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_control(hub: &Harness, report: Value) -> Result<ControlSocket, tokio_tungstenite::tungstenite::Error> {
    let url = format!("ws://127.0.0.1:{}/conflux/control", hub.port);
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await?;
    socket.send(Message::Text(report.to_string().into())).await?;
    Ok(socket)
}

async fn next_command(socket: &mut ControlSocket) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = frame {
            let command: Value = serde_json::from_str(text.as_str()).unwrap();
            if command["type"] != "providers" {
                return command;
            }
        }
    }
}

fn online_named(hub: &Harness, name: &str) -> Vec<(bool, Option<bool>)> {
    hub.app
        .machines
        .list()
        .into_iter()
        .filter(|m| m.hostname == name && m.online)
        .map(|m| (m.guest, m.routing))
        .collect()
}

fn fleet_routing(hub: &Harness) -> Vec<(String, Option<bool>)> {
    hub.app.fleet().iter().map(|m| (m.role.clone(), m.routing)).collect()
}

#[tokio::test]
async fn the_dashboard_follows_a_tailnet_rename_on_the_same_connection() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    tailnet.calls_from(&hub, whois(1, &[]));
    let node = start_named_node(hub.port, tailnet.fake(), &hub.app.ep.releases, None).await;
    let _control = connect(&hub, &node).await;
    let (first, link) = hub.app.machines.find("peer").unwrap();
    assert_eq!(first.id.as_deref(), Some("n1"));

    hub.app.machines.import(&json!([{
        "node": "n0", "report": {"hostname": "studio", "version": "0.1.0"},
        "last_seen": "2026-01-01T00:00:00Z"
    }, {
        "node": "n2", "guest": true, "report": {"hostname": "studio", "version": "0.1.0"},
        "last_seen": "2026-01-01T00:00:00Z"
    }]));
    let status = json!({"Peer": {
        "key": {"ID": "n1", "DNSName": "Studio.example.ts.net."},
        "other": {"ID": "n2", "DNSName": "peer.example.ts.net."}
    }});
    hub.app.refresh_names(&status);
    assert_eq!(hub.app.machines.find("studio").unwrap().1, link);
    assert_eq!(set_routing(&hub, "peer", true).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(set_routing(&hub, "studio", true).await.status(), StatusCode::OK);
    let local: Value = node
        .http
        .get(format!("{}/conflux/node", node.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local["hostname"], "studio");
    let (_, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
    let rows = dashboard["machines"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["guest"], true);
    assert_eq!(rows[2]["hostname"], "studio");
    assert_eq!(rows[1]["hostname"], "studio");
    assert_eq!(rows[1]["tailnet_name"], "studio.example.ts.net");
    assert_eq!(rows[1]["id"], "n1");
    assert_eq!(rows[1]["online"], true);
    assert_eq!(rows[1]["routing"], true);

    let caller = hub.app.identify("127.0.0.1".parse().unwrap()).await;
    let conflux::tailnet::Caller::Peer(peer) = caller else {
        panic!("missing peer")
    };
    assert_eq!(peer.name.as_deref(), Some("studio.example.ts.net"));
}

#[tokio::test]
async fn the_dashboard_turns_routing_on_and_off_for_each_machine() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    hub.add(Provider::Claude, "a").await;
    let n = start_node(hub.port).await;
    let node_config = Paths::under(n.dir.path()).config_dir;
    setup::apply(&n.clients, &node_config, n.port).unwrap();
    setup::restore(&n.clients, &node_config, n.port).unwrap();
    let own_grok = "[ui]\nyolo = false\n";
    std::fs::create_dir_all(n.clients.grok_config.parent().unwrap()).unwrap();
    std::fs::write(&n.clients.grok_config, own_grok).unwrap();
    setup::apply(&hub.app.clients, &Paths::under(hub.dir.path()).config_dir, hub.port).unwrap();
    assert_eq!(claude_base_url(&hub.app.clients), None);
    tokio::spawn(hub.app.clone().route_accounts());
    let hub_url = format!("http://127.0.0.1:{}", hub.port);
    eventually(|| (claude_base_url(&hub.app.clients) == Some(hub_url.clone())).then_some(())).await;
    let before_update = json!({ "hostname": "node-one", "version": "0.1.0" });
    hub.app
        .machines
        .import(&json!([[before_update, "2026-01-01T00:00:00Z"]]));
    assert!(
        hub.app
            .machines
            .list()
            .iter()
            .any(|m| m.hostname == "node-one" && !m.online)
    );
    tailnet.calls_from(&hub, whois(1, &[]));
    let control = connect(&hub, &n).await;
    tailnet.calls_from(&hub, Value::Null);
    assert_eq!(online_named(&hub, "node-one").len(), 1);
    assert_eq!(hub.app.machines.list().len(), 1);
    assert_eq!(hub.app.machines.list()[0].hostname, "node-one");
    assert_eq!(
        fleet_routing(&hub),
        [("hub".to_string(), Some(true)), ("node".to_string(), Some(false))]
    );

    let r = set_routing(&hub, "node-one", true).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(
        claude_base_url(&n.clients),
        Some(format!("http://127.0.0.1:{}", n.port))
    );
    assert_eq!(
        fleet_routing(&hub),
        [("hub".to_string(), Some(true)), ("node".to_string(), Some(true))]
    );
    assert_eq!(std::fs::read_to_string(&n.clients.grok_config).unwrap(), own_grok);
    assert!(!n.clients.codex_config.exists());

    let grok = hub.add(Provider::Grok, "g").await;
    let node_grok = format!("http://127.0.0.1:{}/grok/v1", n.port);
    eventually(|| {
        std::fs::read_to_string(&n.clients.grok_config)
            .unwrap()
            .contains(&node_grok)
            .then_some(())
    })
    .await;
    let r = hub
        .http
        .delete(format!("{}/conflux/api/accounts/{grok}", hub.base))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    eventually(|| (std::fs::read_to_string(&n.clients.grok_config).unwrap() == own_grok).then_some(())).await;
    assert_eq!(
        claude_base_url(&n.clients),
        Some(format!("http://127.0.0.1:{}", n.port))
    );

    let r = set_routing(&hub, "hub-under-test", false).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(claude_base_url(&hub.app.clients), None);
    assert_eq!(
        claude_base_url(&n.clients),
        Some(format!("http://127.0.0.1:{}", n.port))
    );

    let r = set_routing(&hub, "node-one", false).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(claude_base_url(&n.clients), None);
    assert_eq!(
        fleet_routing(&hub),
        [("hub".to_string(), Some(false)), ("node".to_string(), Some(false))]
    );

    Config {
        role: Role::Node,
        hub: Some("127.0.0.1".into()),
        port: n.port,
        ..Config::default()
    }
    .save(&Paths::under(n.dir.path()))
    .unwrap();
    std::fs::create_dir_all(n.clients.muse_settings.parent().unwrap()).unwrap();
    std::fs::write(&n.clients.muse_settings, "{}").unwrap();
    hub.add(Provider::Grok, "g").await;
    hub.add(Provider::Muse, "m").await;
    eventually(|| {
        let providers = setup::load_joined(&node_config).unwrap()?.providers;
        (providers.contains(&Provider::Grok) && providers.contains(&Provider::Muse)).then_some(())
    })
    .await;
    for (command, routing) in [("on", true), ("off", false)] {
        let ran = tokio::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
            .arg(command)
            .envs(common::isolated_env(&n.dir))
            .output()
            .await
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        let grok = std::fs::read_to_string(&n.clients.grok_config).unwrap();
        let muse = std::fs::read_to_string(&n.clients.muse_settings).unwrap();
        assert_eq!(grok.contains(&node_grok), routing);
        assert_eq!(muse.contains(&format!("http://127.0.0.1:{}/muse/v1", n.port)), routing);
        eventually(|| {
            hub.app
                .machines
                .list()
                .into_iter()
                .find(|m| m.hostname == "node-one" && m.routing == Some(routing))
        })
        .await;
    }

    let mut old = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/conflux/control", hub.port))
        .await
        .unwrap()
        .0;
    old.send(Message::Text(
        json!({ "hostname": "old-node", "version": "0.1.5" }).to_string().into(),
    ))
    .await
    .unwrap();
    eventually(|| hub.app.machines.list().into_iter().find(|m| m.hostname == "old-node")).await;
    assert_eq!(set_routing(&hub, "old-node", true).await.status(), StatusCode::CONFLICT);

    tailnet.calls_from(&hub, whois(2, &[]));
    let impostor = json!({ "hostname": "node-one", "version": "0.1.0", "routing": true });
    let mut guest = open_control(&hub, impostor.clone()).await.unwrap();
    assert_eq!(next_command(&mut guest).await["state"], "pending");
    eventually(|| (online_named(&hub, "node-one").len() == 2).then_some(())).await;
    tailnet.calls_from(&hub, Value::Null);
    assert!(online_named(&hub, "node-one").contains(&(false, Some(false))));
    assert!(online_named(&hub, "node-one").contains(&(true, Some(true))));
    let r = set_routing(&hub, "node-one", true).await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(
        claude_base_url(&n.clients),
        Some(format!("http://127.0.0.1:{}", n.port))
    );
    hub.app.machines.broadcast(&machines::hub_moved("127.0.0.1"));
    assert_eq!(next_command(&mut guest).await["type"], "hub");
    set_routing(&hub, "node-one", false).await;
    drop(guest);
    tailnet.calls_from(&hub, whois(2, &[]));
    let mut guest = open_control(
        &hub,
        json!({ "hostname": "guest-only", "version": "0.1.0", "routing": true }),
    )
    .await
    .unwrap();
    assert_eq!(next_command(&mut guest).await["state"], "pending");
    eventually(|| (online_named(&hub, "guest-only") == [(true, Some(true))]).then_some(())).await;
    tailnet.calls_from(&hub, Value::Null);
    assert_eq!(
        set_routing(&hub, "guest-only", false).await.status(),
        StatusCode::FORBIDDEN
    );
    hub.app.machines.broadcast(&machines::hub_moved("127.0.0.1"));
    assert_eq!(next_command(&mut guest).await["type"], "hub");

    *tailnet.status.lock().unwrap() = Value::Null;
    tailnet.calls_from(&hub, whois(2, &[]));
    let before = hub.app.machines.list().len();
    let refused = open_control(&hub, json!({ "hostname": "unknown-box", "version": "0.1.0" })).await;
    assert!(
        matches!(&refused, Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 503),
        "{refused:?}"
    );
    assert_eq!(hub.app.machines.list().len(), before);
    *tailnet.status.lock().unwrap() = json!({ "Self": { "UserID": 1 } });
    tailnet.calls_from(&hub, Value::Null);

    control.abort();
    eventually(|| {
        hub.app
            .machines
            .list()
            .into_iter()
            .find(|m| m.hostname == "node-one" && !m.guest && !m.online)
    })
    .await;
    assert_eq!(set_routing(&hub, "node-one", true).await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn nodes_follow_a_hub_move_at_once() {
    let hub = Harness::new().await;
    let tagged = Tailnet::new();
    *tagged.status.lock().unwrap() = json!({ "Self": { "UserID": 1, "Tags": ["tag:server"] } });
    *tagged.caller.lock().unwrap() = whois(1, &[]);
    *hub.fake.release.lock().unwrap() = Some((conflux::update::CURRENT.into(), "unused".into()));
    let before = start_node_on(hub.port, tagged.fake(), &hub.app.ep.releases).await;
    connect(&hub, &before).await;
    eventually(|| before.node.updater.latest()).await;
    *hub.fake.release.lock().unwrap() = Some(("9.9.9".into(), "unused".into()));
    let post = |path: &str| before.http.post(format!("{}/conflux/api/update{path}", before.base));
    let checked: Value = post("/check")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(checked["latest_version"], "9.9.9", "{checked}");
    let status: Value = before
        .http
        .get(format!("{}/conflux/node", before.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["guest"], true);
    let updates = &status["guest_updates"];
    assert_eq!(updates["latest_version"], "9.9.9");
    let machines = updates["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0]["hostname"], "node-one");
    assert_eq!(machines[0]["guest"], true);
    assert_eq!(machines[0]["outdated"], true);
    let asked: Value = post("")
        .json(&json!({ "machines": ["someone-else"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(asked["skipped"][0]["reason"], "unknown machine");
    assert!(hub.app.updater.latest().is_none());
    assert!(hub.app.machines.send("node-one", machines::set_routing(true)));
    assert!(
        hub.app
            .machines
            .send("node-one", json!({ "type": "update", "version": "9.9.9" }))
    );
    let moving = HubState::Moving {
        id: "x".into(),
        hub: "100.64.0.9".into(),
        address: Some(std::net::Ipv4Addr::LOCALHOST.into()),
    };
    assert!(hub.app.hub_state.compare_and_set(&HubState::Active, moving).unwrap());
    let r = hub
        .http
        .post(format!("{}/conflux/move/commit", hub.base))
        .json(&json!({"id": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    eventually(|| (before.node.hub() == "100.64.0.9").then_some(())).await;
    assert_eq!(claude_base_url(&before.clients), None);
    assert!(before.node.updater.status().is_none());

    let after = start_node(hub.port).await;
    tokio::spawn(after.node.clone().run_control());
    eventually(|| (after.node.hub() == "100.64.0.9").then_some(())).await;
}

#[tokio::test]
async fn update_reaches_connected_nodes_and_shows_their_failures() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    *hub.fake.release.lock().unwrap() = Some(("9.9.9".into(), "unused".into()));
    let n = start_node(hub.port).await;
    connect(&hub, &n).await;
    tailnet.calls_from(&hub, whois(2, &[]));
    let mut guest = open_control(&hub, json!({ "hostname": "node-one", "version": "0.1.0" }))
        .await
        .unwrap();
    assert_eq!(next_command(&mut guest).await["state"], "pending");
    eventually(|| (online_named(&hub, "node-one").len() == 2).then_some(())).await;
    tailnet.calls_from(&hub, Value::Null);

    let v: Value = hub
        .http
        .post(format!("{}/conflux/api/update", hub.base))
        .json(&json!({"machines": ["node-one", "node-typo"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["version"], "9.9.9");
    assert_eq!(v["started"], json!(["node-one"]));
    assert_eq!(
        v["skipped"],
        json!([
            {"machine": "node-one", "reason": "guest machine"},
            {"machine": "node-typo", "reason": "unknown machine"}
        ])
    );
    hub.app.machines.broadcast(&machines::hub_moved("127.0.0.1"));
    assert_eq!(next_command(&mut guest).await["type"], "hub");

    let failed = eventually(|| {
        hub.app
            .fleet()
            .into_iter()
            .find(|m| matches!(m.update, Some(UpdateStatus::Failed { .. })))
    })
    .await;
    assert_eq!(failed.hostname, "node-one");
    assert!(failed.outdated && failed.online);
}

#[tokio::test]
async fn commands_reach_each_of_two_machines_with_one_name() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    *hub.fake.release.lock().unwrap() = Some(("9.9.9".into(), "unused".into()));
    let mut sockets = Vec::new();
    for id in ["n1", "n2"] {
        let mut caller = whois(1, &[]);
        caller["Node"]["StableID"] = json!(id);
        tailnet.calls_from(&hub, caller);
        let report = json!({ "hostname": "studio", "version": "0.1.0", "routing": id == "n2" });
        sockets.push(open_control(&hub, report).await.unwrap());
        eventually(|| (online_named(&hub, "studio").len() == sockets.len()).then_some(())).await;
    }
    tailnet.calls_from(&hub, Value::Null);

    let (_, v) = ask(
        &hub,
        Method::POST,
        "/conflux/api/update",
        json!({ "machines": ["studio"] }),
    )
    .await;
    assert_eq!(v["started"], json!(["studio", "studio"]));
    for socket in &mut sockets {
        assert_eq!(next_command(socket).await["type"], "update");
    }

    let unconfirmed = set_routing(&hub, "studio", true).await;
    assert_eq!(unconfirmed.status(), StatusCode::GATEWAY_TIMEOUT);
    drop(sockets.remove(0));
    eventually(|| (online_named(&hub, "studio").len() == 1).then_some(())).await;
    assert_eq!(set_routing(&hub, "studio", true).await.status(), StatusCode::OK);
    assert_eq!(next_command(&mut sockets[0]).await["type"], "routing");
}

#[tokio::test]
async fn a_draining_node_closes_the_socket_only_after_the_turn_ends() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    hub.ws_script("at-c", common::WsScript::SlowTurn);
    let n = start_node(hub.port).await;
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", n.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "m"}).to_string().into(),
    ))
    .await
    .unwrap();
    let mut next_type = async || {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap();
        match frame {
            Some(Ok(Message::Text(t))) => serde_json::from_str::<Value>(t.as_str()).unwrap()["type"]
                .as_str()
                .map(str::to_string),
            _ => None,
        }
    };
    assert_eq!(next_type().await.as_deref(), Some("response.created"));
    n.node.lifecycle.begin_drain();
    assert_eq!(
        next_type().await.as_deref(),
        Some("response.completed"),
        "the running turn finishes"
    );
    assert_eq!(next_type().await, None, "the idle socket closes");
}

#[tokio::test]
async fn a_draining_node_ignores_frames_that_start_no_response() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    hub.ws_script("at-c", common::WsScript::OneTurn);
    let n = start_node(hub.port).await;
    let mut ws = codex_ws(&n).await.unwrap();
    ws.send(Message::Text(json!({"type": "response.processed"}).to_string().into()))
        .await
        .unwrap();
    assert_eq!(next_command(&mut ws).await["type"], "seen");
    n.node.lifecycle.begin_drain();
    let closed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
    assert!(matches!(closed, Ok(Some(Ok(Message::Close(_))))), "{closed:?}");
}

#[tokio::test]
async fn only_tailnet_redirects_are_followed() {
    let hub = Harness::new().await;
    let tailnet = Tailnet::new();
    *tailnet.status.lock().unwrap() =
        json!({ "Self": { "UserID": 1, "TailscaleIPs": ["100.64.0.8", "fd7a:115c:a1e0::8"] } });
    let n = start_node_on(hub.port, tailnet.fake(), &hub.app.ep.releases).await;
    let paths = Paths::under(n.dir.path());
    Config {
        role: Role::Node,
        hub: Some("127.0.0.1".into()),
        ..Config::default()
    }
    .save(&paths)
    .unwrap();

    assert!(!n.node.follow_redirect("evil.example.com").await.unwrap());
    assert!(!n.node.follow_redirect("8.8.8.8").await.unwrap());
    for me in ["100.64.0.8", "[fd7a:115c:a1e0::8]"] {
        assert!(
            !n.node.follow_redirect(me).await.unwrap(),
            "a node never makes itself its own hub: {me}"
        );
    }
    assert_eq!(n.node.hub(), "127.0.0.1");

    assert!(n.node.follow_redirect("100.64.0.9").await.unwrap());
    assert_eq!(n.node.hub(), "100.64.0.9");
    assert_eq!(Config::load(&paths).unwrap().hub.as_deref(), Some("100.64.0.9"));
}

#[tokio::test]
async fn node_applies_its_own_host_and_origin_checks() {
    let hub = Harness::new().await;
    hub.add(Provider::Claude, "a").await;
    let n = start_node(hub.port).await;
    let r = claude(&n).header("host", "evil.example").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
    let r = claude(&n)
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(hub.hits_for("at-a"), 0);
}

#[tokio::test]
async fn control_api_reaches_the_hub_through_the_node() {
    let hub = Harness::new().await;
    hub.add(Provider::Claude, "a").await;
    let n = start_node(hub.port).await;
    let v: Value = n
        .http
        .get(format!("{}/conflux/api/status", n.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["accounts"].as_array().unwrap().len(), 1);
    let v: Value = n
        .http
        .get(format!("{}/conflux/node", n.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["role"], "node");
    assert_eq!(v["hub"], "127.0.0.1");
}

#[test]
fn bare_conflux_prints_the_dashboard_link() {
    let dir = tempfile::tempdir().unwrap();
    let run = |role: Role, hub: Option<&str>| {
        Config {
            role,
            hub: hub.map(str::to_string),
            port: 4321,
            ..Config::default()
        }
        .save(&Paths::under(dir.path()))
        .unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
            .envs(common::isolated_env(&dir))
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };

    let node = run(Role::Node, Some("example-hub"));
    assert!(node.contains("Commands:"), "{node}");
    assert!(
        node.trim_end().ends_with("Dashboard: http://example-hub:4321"),
        "{node}"
    );

    let hub = run(Role::Hub, None);
    let last = hub.trim_end().lines().last().unwrap();
    assert!(
        last.starts_with("Dashboard: http://") && last.ends_with(":4321"),
        "{hub}"
    );

    assert!(!run(Role::Waiting, None).contains("Dashboard:"));

    let joined = std::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
        .args(["join", "self", "--no-service"])
        .envs(common::isolated_env(&dir))
        .output()
        .unwrap();
    assert!(joined.status.success(), "{joined:?}");
    let joined = String::from_utf8(joined.stdout).unwrap();
    assert!(
        joined.contains("Dashboard: http://") && joined.contains(":4321"),
        "{joined}"
    );
}

async fn ask(hub: &Harness, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let r = hub
        .http
        .request(method, format!("{}{path}", hub.base))
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn guests_learn_that_an_account_past_its_limit_still_serves() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    let account = hub.add(Provider::Claude, "a").await;
    let entry = hub.app.store.get(&account).unwrap();
    entry.update_settings(|s| s.allow_overage = true).unwrap();
    let approved = conflux::guests::Guest {
        approved: true,
        ..Default::default()
    };
    hub.app.guests.set("n2", approved).unwrap();
    tailnet.calls_from(&hub, whois(2, &[]));

    for (used, extra_usage, serves) in [(20, true, false), (100, false, false), (100, true, true)] {
        let usage = json!({
            "extra_usage": {"is_enabled": extra_usage},
            "five_hour": {"utilization": used, "resets_at": "2099-01-01T00:00:00Z"}
        });
        hub.reply("at-a", common::Reply::Json(200, vec![], usage.to_string()));
        hub.app.usage.poll(&entry).await.unwrap();
        let (_, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
        let seen = &dashboard["accounts"][0];
        assert_eq!(dashboard["guest"], true);
        assert_eq!(
            seen["serves_past_limit"] == true,
            serves,
            "{used}% used, extra usage {extra_usage}"
        );
        assert_eq!(seen["allow_overage"], false, "the owner's billing choice stays private");
    }

    let codex = hub.add(Provider::Codex, "c").await;
    let entry = hub.app.store.get(&codex).unwrap();
    entry
        .update_settings(|s| s.credit_mode = conflux::accounts::CreditMode::Pool)
        .unwrap();
    let usage = json!({
        "rate_limit": {"primary_window": {"used_percent": 100, "reset_at": 4070908800u64, "limit_window_seconds": 18000}},
        "credits": {"has_credits": true, "unlimited": false, "balance": "5"}
    });
    hub.reply("at-c", common::Reply::Json(200, vec![], usage.to_string()));
    hub.app.usage.poll(&entry).await.unwrap();
    hub.app.usage.invalidate(&account);
    hub.app.usage.invalidate(&codex);
    for (user, claude_serves) in [(2, Value::Null), (1, json!(true))] {
        tailnet.calls_from(&hub, whois(user, &[]));
        let (_, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
        let serves = |id: &str| {
            let accounts = dashboard["accounts"].as_array().unwrap();
            accounts.iter().find(|a| a["id"] == id).unwrap()["serves_past_limit"].clone()
        };
        assert_eq!(serves(&account), claude_serves, "the router ignores old Claude limits");
        assert_eq!(serves(&codex), true, "the router still trusts old Codex limits");
    }
}

#[tokio::test]
async fn install_commands_name_the_hub_when_the_dashboard_is_opened_by_ipv6_address() {
    let hub = Harness::new().await;
    let host = format!("[fd7a:115c:a1e0::1]:{}", hub.port);
    hub.app.allowed_hosts.write().unwrap().push(host.clone());
    let r = hub.http.get(format!("{}/conflux/api/dashboard", hub.base));
    let dashboard: Value = r.header("host", host).send().await.unwrap().json().await.unwrap();
    let command = dashboard["add_machine"]["command"].as_str().unwrap();
    assert!(command.ends_with(" -- hub-under-test"), "{command}");
}

#[tokio::test]
async fn guests_see_the_hub_and_their_own_machines_and_change_nothing() {
    let tailnet = Tailnet::new();
    let hub = hub_on(&tailnet).await;
    let account = hub.add(Provider::Claude, "a").await;
    let usage = json!({"extra_usage":{"is_enabled":true,"used_credits":1234,"monthly_limit":5000,"currency":"EUR"}});
    hub.reply("at-a", common::Reply::Json(200, vec![], usage.to_string()));
    let entry = hub.app.store.get(&account).unwrap();
    entry.update_settings(|s| s.allow_overage = true).unwrap();
    hub.app.usage.poll(&entry).await.unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-representative-claim",
        "overage".parse().unwrap(),
    );
    headers.insert("anthropic-ratelimit-unified-overage-status", "allowed".parse().unwrap());
    hub.app.usage.observe_headers(&account, Provider::Claude, &headers);
    hub.app.updater.set_latest(Some("9.9.9".into()));
    let report = |name: &str| json!({ "hostname": name, "version": "0.1.0" });
    let _owner_box = open_control(&hub, report("owner-box")).await.unwrap();
    let mut someone_else = whois(3, &[]);
    someone_else["Node"]["Name"] = json!("other.example.ts.net.");
    tailnet.calls_from(&hub, someone_else);
    let _other_guest = open_control(&hub, report("other-guest")).await.unwrap();
    tailnet.calls_from(&hub, whois(2, &[]));
    let _guest_box = open_control(&hub, report("guest-box")).await.unwrap();
    eventually(|| (hub.app.machines.list().len() == 3).then_some(())).await;

    for page in ["/conflux/api/dashboard", "/conflux/api/dashboard/history"] {
        let (status, refused) = ask(&hub, Method::GET, page, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{page}");
        assert!(refused["error"].as_str().unwrap().contains("approve"), "{refused}");
    }
    std::fs::create_dir_all(&hub.app.paths.config_dir).unwrap();
    std::fs::write(hub.app.paths.dashboard_css(), "body { background: rebeccapurple; }").unwrap();
    let page = hub.http.get(format!("{}/", hub.base)).send().await.unwrap();
    let page = page.text().await.unwrap();
    assert!(
        page.contains("rebeccapurple"),
        "guests see the owner's dashboard.css too"
    );
    let font = page
        .split("url(\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    assert!(font.ends_with(&format!("?v={}", conflux::update::CURRENT)), "{font}");
    let served = hub.http.get(format!("{}{font}", hub.base)).send().await.unwrap();
    assert_eq!(served.status(), StatusCode::OK, "{font}");
    assert_eq!(served.headers()["content-type"], "font/woff2", "{font}");
    assert!(served.bytes().await.unwrap().starts_with(b"wOF2"));
    let icon = page
        .split("rel=\"icon\" href=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    assert!(icon.ends_with(&format!("?v={}", conflux::update::CURRENT)), "{icon}");
    assert_eq!(page.matches(icon).count(), 1, "only the browser tab uses {icon}");
    let served = hub.http.get(format!("{}{icon}", hub.base)).send().await.unwrap();
    assert_eq!(served.status(), StatusCode::OK, "{icon}");
    assert_eq!(served.headers()["content-type"], "image/svg+xml", "{icon}");
    assert!(served.text().await.unwrap().contains("<circle"), "{icon}");
    let approved = conflux::guests::Guest {
        approved: true,
        ..Default::default()
    };
    hub.app.guests.set("n2", approved).unwrap();
    hub.app.refresh_names(&json!({"Peer": {
        "guest": {"ID": "n2", "DNSName": "renamed.example.ts.net."},
        "other": {"ID": "n3", "DNSName": "peer.example.ts.net."}
    }}));
    tailnet.calls_from(&hub, whois(2, &[]));
    let (status, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(dashboard["guest"], true);
    assert_eq!(dashboard["accounts"][0]["id"], account);
    assert_eq!(dashboard["accounts"][0]["email"], Value::Null);
    assert!(dashboard["accounts"][0]["usage"]["extra_usage"].is_null());
    assert_eq!(dashboard["accounts"][0]["allow_overage"], false);
    assert_eq!(dashboard["accounts"][0]["usage"]["overage_in_use"], false);
    let rows: Vec<_> = dashboard["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["hostname"].as_str().unwrap(), m["outdated"].as_bool().unwrap()))
        .collect();
    assert_eq!(rows, [("hub-under-test", false), ("guest-box", true)]);
    let (status, history) = ask(&hub, Method::GET, "/conflux/api/dashboard/history", Value::Null).await;
    assert_eq!((status, history["usage_history"].is_object()), (StatusCode::OK, true));
    let (status, _) = ask(&hub, Method::GET, "/conflux/api/dashboard/requests", Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a guest cannot read the request log");
    assert_eq!(dashboard["add_machine"], Value::Null);
    let (_, status) = ask(&hub, Method::GET, "/conflux/api/status", Value::Null).await;
    assert_eq!(
        status,
        json!({ "role": "hub", "version": conflux::update::CURRENT, "hub": "hub-under-test" })
    );

    let owner_only = [
        (
            Method::PATCH,
            format!("/conflux/api/accounts/{account}"),
            json!({ "enabled": false }),
        ),
        (Method::POST, "/conflux/api/update/check".into(), json!({})),
        (
            Method::POST,
            format!("/conflux/api/accounts/{account}/reset"),
            json!({}),
        ),
        (
            Method::PATCH,
            "/conflux/api/machines/owner-box".into(),
            json!({ "routing": false }),
        ),
        (Method::GET, "/conflux/api/discover".into(), Value::Null),
        (
            Method::GET,
            format!("/conflux/api/usage?buckets={}", chrono::Utc::now().timestamp() - 3600),
            Value::Null,
        ),
    ];
    for (method, path, body) in &owner_only {
        let (status, _) = ask(&hub, method.clone(), path, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    assert!(hub.app.store.all()[0].settings().enabled);

    tailnet.calls_from(&hub, whois(1, &[]));
    let (_, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
    assert_eq!(dashboard["guest"], false);
    assert_eq!(dashboard["accounts"][0]["email"], "a@example.com");
    let extra = &dashboard["accounts"][0]["usage"]["extra_usage"];
    assert_eq!(extra["spent"], "EUR 12.34");
    assert_eq!(extra["monthly_limit"], "EUR 50.00");
    assert_eq!(dashboard["accounts"][0]["allow_overage"], true);
    assert_eq!(dashboard["accounts"][0]["usage"]["overage_in_use"], true);
    assert_eq!(dashboard["machines"].as_array().unwrap().len(), 4);
    let requests = || ask(&hub, Method::GET, "/conflux/api/dashboard/requests", Value::Null);
    assert_eq!(requests().await.0, 200);
    *tailnet.status.lock().unwrap() = Value::Null;
    assert_eq!(requests().await.0, 200);
    hub.app.forget_identities();
    assert_eq!(requests().await.0, StatusCode::SERVICE_UNAVAILABLE);
    tailnet.calls_from(&hub, Value::Null);
    assert_eq!(requests().await.0, 200);

    let moving = HubState::Moving {
        id: "secret".into(),
        hub: "new-hub".into(),
        address: None,
    };
    assert!(hub.app.hub_state.compare_and_set(&HubState::Active, moving).unwrap());
    *tailnet.status.lock().unwrap() = json!({ "Self": { "UserID": 1 } });
    tailnet.calls_from(&hub, whois(2, &[]));
    let (_, dashboard) = ask(&hub, Method::GET, "/conflux/api/dashboard", Value::Null).await;
    assert_eq!(dashboard["hub"]["state"], json!({ "state": "moving" }));
}

async fn as_owner(hub: &Harness, tailnet: &Tailnet, req: reqwest::RequestBuilder) -> Value {
    let guest = tailnet.caller.lock().unwrap().clone();
    tailnet.calls_from(hub, whois(1, &[]));
    let r = req.send().await.unwrap();
    tailnet.calls_from(hub, guest);
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

fn guest_rows(hub: &Harness) -> Vec<(String, Option<conflux::guests::Access>)> {
    hub.app
        .fleet()
        .into_iter()
        .filter(|m| m.guest)
        .map(|m| (m.hostname, m.access))
        .collect()
}

async fn node_access(n: &NodeHarness, state: &str) {
    for _ in 0..200 {
        let v: Value = n
            .http
            .get(format!("{}/conflux/node", n.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if v["access"]["state"] == state {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the node never reached access {state}");
}

async fn open_codex(n: &NodeHarness) -> Result<ControlSocket, tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", n.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    Ok(tokio_tungstenite::connect_async(req).await?.0)
}

async fn codex_ws(n: &NodeHarness) -> Result<ControlSocket, tokio_tungstenite::tungstenite::Error> {
    let mut ws = open_codex(n).await?;
    ws.send(Message::Text(
        json!({"type": "response.create", "model": "m"}).to_string().into(),
    ))
    .await?;
    while next_command(&mut ws).await["type"] != "response.completed" {}
    Ok(ws)
}

#[tokio::test]
async fn a_guest_uses_the_hub_only_while_the_owner_approves_it() {
    use conflux::guests::Access;

    let tailnet = Tailnet::new();
    *tailnet.caller.lock().unwrap() = whois(2, &[]);
    let hub = hub_on(&tailnet).await;
    hub.add(Provider::Claude, "a").await;
    hub.add(Provider::Codex, "c").await;
    let guest_api = |method: reqwest::Method, name: &str| {
        hub.http
            .request(method, format!("{}/conflux/api/guests/{name}", hub.base))
            .header("content-type", "application/json")
    };

    let r = hub.claude(json!({})).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(guest_rows(&hub).is_empty());

    let mut raw = open_control(&hub, json!({ "hostname": "guest-box", "version": "0.1.0", "ask": "x" }))
        .await
        .unwrap();
    assert_eq!(next_command(&mut raw).await["state"], "pending");
    assert_eq!(guest_rows(&hub), [("guest-box".to_string(), Some(Access::Pending))]);
    let status = as_owner(&hub, &tailnet, hub.http.get(format!("{}/conflux/api/status", hub.base))).await;
    assert_eq!(status["guests_waiting"][0]["hostname"], "guest-box");
    let status: Value = hub
        .http
        .get(format!("{}/conflux/api/status", hub.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["guests_waiting"].is_null());

    as_owner(
        &hub,
        &tailnet,
        guest_api(reqwest::Method::POST, "guest-box").json(&json!({ "approve": true })),
    )
    .await;
    assert_eq!(next_command(&mut raw).await["state"], "approved");
    as_owner(&hub, &tailnet, guest_api(reqwest::Method::DELETE, "guest-box")).await;
    assert_eq!(next_command(&mut raw).await["state"], "denied");
    let closed = tokio::time::timeout(Duration::from_secs(5), raw.next()).await.unwrap();
    assert!(
        matches!(closed, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "{closed:?}"
    );

    let reconnect = json!({ "hostname": "guest-box", "version": "0.1.0", "ask": "x" });
    let mut raw = open_control(&hub, reconnect.clone()).await.unwrap();
    assert_eq!(next_command(&mut raw).await["state"], "denied");
    assert!(guest_rows(&hub).is_empty());
    raw.send(Message::Text(
        json!({ "hostname": "guest-box", "version": "0.1.0", "ask": "y" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(next_command(&mut raw).await["state"], "pending");
    as_owner(
        &hub,
        &tailnet,
        guest_api(reqwest::Method::POST, "guest-box").json(&json!({ "approve": false })),
    )
    .await;
    assert_eq!(next_command(&mut raw).await["state"], "denied");
    drop(raw);

    let hub_owner = Tailnet::new();
    *hub_owner.caller.lock().unwrap() = whois(2, &[]);
    let n = start_node_on(hub.port, hub_owner.fake(), &hub.app.ep.releases).await;
    Config {
        role: Role::Node,
        ask: Some("first".into()),
        route_once_approved: true,
        ..Config::default()
    }
    .save(&Paths::under(n.dir.path()))
    .unwrap();
    tokio::spawn(n.node.clone().run_control());
    node_access(&n, "pending").await;
    let r = claude(&n).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let v: Value = r.json().await.unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("conflux off"), "{v}");
    let refused = codex_ws(&n).await;
    assert!(
        matches!(&refused, Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 403),
        "{refused:?}"
    );
    assert_eq!(claude_base_url(&n.clients), None);
    assert!(
        setup::load_joined(&Paths::under(n.dir.path()).config_dir)
            .unwrap()
            .is_none()
    );

    as_owner(
        &hub,
        &tailnet,
        guest_api(reqwest::Method::POST, "node-one").json(&json!({ "approve": true })),
    )
    .await;
    node_access(&n, "approved").await;
    let routed = Some(format!("http://127.0.0.1:{}", n.port));
    eventually(|| (claude_base_url(&n.clients) == routed).then_some(())).await;
    assert!(!Config::load(&Paths::under(n.dir.path())).unwrap().route_once_approved);
    assert_eq!(claude(&n).send().await.unwrap().status(), 200);
    let mut open_socket = codex_ws(&n).await.unwrap();
    let mut idle_socket = open_codex(&n).await.unwrap();

    as_owner(&hub, &tailnet, guest_api(reqwest::Method::DELETE, "node-one")).await;
    assert_eq!(claude(&n).send().await.unwrap().status(), StatusCode::FORBIDDEN);
    let closed = tokio::time::timeout(Duration::from_secs(5), open_socket.next())
        .await
        .unwrap();
    assert!(
        matches!(closed, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "{closed:?}"
    );
    let turn = json!({"type": "response.create", "model": "m"}).to_string();
    let _ = idle_socket.send(Message::Text(turn.into())).await;
    let refused = tokio::time::timeout(Duration::from_secs(5), idle_socket.next())
        .await
        .unwrap();
    assert!(
        matches!(refused, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "{refused:?}"
    );
    node_access(&n, "denied").await;
    assert_eq!(claude_base_url(&n.clients), None);
    let r = n
        .http
        .post(format!("{}/conflux/node/ask", n.base))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    node_access(&n, "pending").await;
    assert_eq!(guest_rows(&hub), [("node-one".to_string(), Some(Access::Pending))]);
    as_owner(
        &hub,
        &tailnet,
        guest_api(reqwest::Method::POST, "n2").json(&json!({ "approve": true })),
    )
    .await;
    node_access(&n, "approved").await;
    eventually(|| claude_base_url(&n.clients)).await;

    *tailnet.status.lock().unwrap() = Value::Null;
    hub.app.forget_identities();
    let r = hub
        .http
        .get(format!("{}/conflux/api/dashboard", hub.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn off_and_on_hold_for_a_guest_that_waits_for_approval() {
    let tailnet = Tailnet::new();
    *tailnet.caller.lock().unwrap() = whois(2, &[]);
    let hub = hub_on(&tailnet).await;
    let hub_owner = Tailnet::new();
    *hub_owner.caller.lock().unwrap() = whois(2, &[]);
    let n = start_node_on(hub.port, hub_owner.fake(), "").await;
    let paths = Paths::under(n.dir.path());
    Config {
        role: Role::Node,
        port: n.port,
        ask: Some("first".into()),
        route_once_approved: true,
        ..Config::default()
    }
    .save(&paths)
    .unwrap();
    tokio::spawn(n.node.clone().run_control());
    node_access(&n, "pending").await;

    let conflux = async |command: &str| {
        let ran = tokio::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
            .arg(command)
            .envs(common::isolated_env(&n.dir))
            .output()
            .await
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        String::from_utf8(ran.stdout).unwrap()
    };
    let routes_once_approved = || Config::load(&paths).unwrap().route_once_approved;
    assert!(conflux("off").await.contains("this machine's own logins"));
    assert!(!routes_once_approved());
    assert!(conflux("on").await.contains("until the hub's owner approves it"));
    assert!(routes_once_approved());
    assert!(setup::load_joined(&paths.config_dir).unwrap().is_none());
    for _ in 0..2 {
        assert!(conflux("off").await.contains("this machine's own logins"));
    }

    let approve = hub
        .http
        .post(format!("{}/conflux/api/guests/node-one", hub.base))
        .json(&json!({ "approve": true }));
    as_owner(&hub, &tailnet, approve).await;
    node_access(&n, "approved").await;
    assert!(!setup::routing(&paths.config_dir));
    conflux("on").await;
    hub.add(Provider::Claude, "a").await;
    let routed = Some(format!("http://127.0.0.1:{}", n.port));
    eventually(|| (claude_base_url(&n.clients) == routed).then_some(())).await;
}

#[tokio::test]
async fn on_routes_a_node_that_is_no_longer_a_guest() {
    let hub = Harness::new().await;
    let n = start_node(hub.port).await;
    let paths = Paths::under(n.dir.path());
    Config {
        role: Role::Node,
        port: n.port,
        route_once_approved: true,
        ..Config::default()
    }
    .save(&paths)
    .unwrap();
    connect(&hub, &n).await;
    let ran = tokio::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
        .arg("on")
        .envs(common::isolated_env(&n.dir))
        .output()
        .await
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert!(setup::routing(&paths.config_dir), "{ran:?}");
    assert!(!Config::load(&paths).unwrap().route_once_approved);
}

#[tokio::test]
async fn an_unreadable_request_body_is_not_blamed_on_the_hub() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let hub = Harness::new().await;
    let n = start_node(hub.port).await;
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", n.port)).await.unwrap();
    let request = format!(
        "POST /v1/responses HTTP/1.1\r\nhost: 127.0.0.1:{}\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{{}}\r\nnot-a-size\r\n",
        n.port
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert!(answer.contains("could not read the request body"), "{answer}");
}

#[tokio::test]
async fn a_client_that_closes_first_gets_a_close_back_through_the_node() {
    let hub = Harness::new().await;
    hub.add(Provider::Codex, "c").await;
    let n = start_node(hub.port).await;
    let mut ws = codex_ws(&n).await.unwrap();
    ws.close(None).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
    assert!(matches!(closed, Ok(Some(Ok(Message::Close(_))))), "{closed:?}");
}
