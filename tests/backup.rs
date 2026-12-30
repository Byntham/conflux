mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::{Harness, LIMIT, Reply, Socket, Tailnet, ask, claude, eventually, fetch, hub_on, poll_until, whois};
use conflux::accounts::Provider;
use conflux::analytics::Ledger;
use conflux::app::App;
use conflux::backup;
use conflux::config::{Config, Pair, Paths, Role};
use conflux::keeprolling;
use conflux::node::Node;
use conflux::setup::ClientPaths;
use conflux::tailnet::Tailscale;
use futures_util::{SinkExt, StreamExt};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Copy, PartialEq)]
enum Wire {
    Up,
    Frozen,
    Cut,
}

struct Line {
    port: u16,
    target: SocketAddr,
    wire: watch::Sender<Wire>,
}

impl Line {
    async fn to_a_hub() -> (Harness, Self) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hub = Harness::behind(port, pair("[::1]", "hub-under-test", false)).await;
        let line = Self {
            port,
            target: hub.base.trim_start_matches("http://").parse().unwrap(),
            wire: watch::Sender::new(Wire::Up),
        };
        line.carry(listener);
        (hub, line)
    }

    fn carry(&self, listener: TcpListener) {
        let target = self.target;
        let mut wire = self.wire.subscribe();
        tokio::spawn(async move {
            loop {
                let (mut from, _) = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap(),
                    _ = wire.wait_for(|w| *w != Wire::Up) => return,
                };
                let mut wire = wire.clone();
                tokio::spawn(async move {
                    let mut to = TcpStream::connect(target).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut from, &mut to) => return,
                        _ = wire.wait_for(|w| *w != Wire::Up) => {}
                    }
                    let _ = wire.wait_for(|w| *w == Wire::Cut).await;
                });
            }
        });
    }

    async fn down(&self, how: Wire) {
        self.wire.send_replace(how);
        let refused = async || TcpStream::connect(("127.0.0.1", self.port)).await.is_err();
        assert!(poll_until(refused, |refused| *refused).await);
    }

    async fn restore(&self) {
        let listener = TcpListener::bind(("127.0.0.1", self.port)).await.unwrap();
        self.wire.send_replace(Wire::Up);
        self.carry(listener);
    }
}

fn pair(peer: &str, name: &str, backup: bool) -> Pair {
    Pair {
        peer: peer.into(),
        name: name.into(),
        backup,
    }
}

async fn backup_at(port: u16) -> Harness {
    let listener = TcpListener::bind(("::1", port)).await.unwrap();
    let backup = Harness::paired(listener, pair("127.0.0.1", "hub-under-test", true)).await;
    tokio::spawn(backup::run(backup.app.clone()));
    backup
}

async fn machine_of(hub_port: u16, backup: Option<&str>) -> (Arc<Node>, String, tempfile::TempDir) {
    machine_on(Arc::new(|_: &[&str]| None), hub_port, backup).await
}

async fn machine_on(
    tailscale: Tailscale,
    hub_port: u16,
    backup: Option<&str>,
) -> (Arc<Node>, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    Config {
        role: Role::Node,
        hub: Some("127.0.0.1".into()),
        backup: backup.map(str::to_string),
        port,
        ..Config::default()
    }
    .save(&paths)
    .unwrap();
    let mut node = Node::named(
        Some("laptop".into()),
        "127.0.0.1".into(),
        hub_port,
        port,
        paths,
        ClientPaths::under(dir.path()),
        tailscale,
    );
    Arc::get_mut(&mut node).unwrap().failover_after = Duration::ZERO;
    let routes = node.routes();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    tokio::spawn(node.clone().run_control());
    (node, format!("http://127.0.0.1:{port}"), dir)
}

async fn requests_reach(side: &Harness, base: &str) {
    let before = side.hits_for("at-a");
    let reached = async || {
        let _ = claude(&side.http, base, json!({"model": "claude-x"})).send().await;
        side.hits_for("at-a") > before
    };
    assert!(poll_until(reached, |reached| *reached).await);
}

async fn count_a_request(side: &Harness, base: &str) {
    let answer = json!({"usage": {"input_tokens": 3, "output_tokens": 4}}).to_string();
    side.reply("at-a", Reply::Json(200, vec![], answer));
    fetch(claude(&side.http, base, json!({"model": "claude-x"}))).await;
}

async fn share_an_account(hub: &Harness, backup: &Harness) {
    hub.add(Provider::Claude, "a").await;
    let id = backup.add(Provider::Claude, "a").await;
    let store = &backup.app.store;
    eventually(|| store.in_use(&store.get(&id).unwrap()).then_some(())).await;
}

async fn frame(socket: &mut Socket) -> Value {
    let frame = tokio::time::timeout(LIMIT, socket.next()).await;
    serde_json::from_str(frame.unwrap().unwrap().unwrap().to_text().unwrap()).unwrap()
}

async fn view(hub: &Harness, done: impl Fn(&Value) -> bool) -> Value {
    let seen = poll_until(
        async || hub.get("/conflux/api/dashboard").await["backup"].clone(),
        &done,
    )
    .await;
    assert!(done(&seen), "{seen}");
    seen
}

#[tokio::test]
async fn a_backup_copies_settings_and_guests_but_not_logins() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Harness::paired(listener, pair("127.0.0.1", "spare", false)).await;
    let shared = hub.add(Provider::Claude, "shared").await;
    let not_there = hub.add(Provider::Codex, "hub-only").await;
    hub.app
        .guests
        .replace(
            serde_json::from_value(
                json!({"n7": {"approved": true, "hostname": "friend", "login": "friend@example.com", "ask": ""}}),
            )
            .unwrap(),
        )
        .unwrap();
    let path = format!("/conflux/api/accounts/{shared}");
    let (status, _) = ask(&hub, Method::PATCH, &path, json!({"keep_rolling": true})).await;
    assert_eq!(status, StatusCode::OK);

    let backup = backup_at(hub.port).await;
    backup.add(Provider::Claude, "shared").await;
    let gone = backup.add(Provider::Claude, "removed-from-the-hub").await;

    let settings = |id: &str| backup.app.store.get(id).unwrap().settings();
    eventually(|| settings(&shared).keep_rolling.then_some(())).await;
    eventually(|| backup.app.guests.is_approved("n7").then_some(())).await;
    let store = &backup.app.store;
    let later = backup.add(Provider::Claude, "never-on-the-hub").await;
    for id in [&gone, &later] {
        eventually(|| (!store.in_use(&store.get(id).unwrap())).then_some(())).await;
        assert!(settings(id).enabled, "the choice to use {id} is kept");
    }
    assert!(store.in_use(&store.get(&shared).unwrap()));

    let missing = |v: &Value| v["missing"].as_array().is_some_and(|m| m.len() == 1);
    for (side, role) in [(&hub, "hub"), (&backup, "backup")] {
        let seen = view(side, |v| v["online"] == true && missing(v)).await;
        assert_eq!(seen["role"], role, "{seen}");
        assert_eq!(seen["missing"][0]["id"], not_there, "{seen}");
        assert!(!seen.to_string().contains("rt-"), "{seen}");
    }
    assert_eq!(backup.hits_for("at-hub-only"), 0);

    let paths = &backup.app.paths;
    let still_a_backup = Config {
        pair: Some(pair("127.0.0.1", "hub-under-test", true)),
        ..Config::default()
    };
    let restarted = App::new(still_a_backup, paths, backup.app.ep.clone()).unwrap();
    assert_eq!(restarted.backup_view().unwrap()["missing"][0]["id"], not_there);
    assert!(!restarted.store.in_use(&restarted.store.get(&gone).unwrap()));

    let (status, _) = ask(&hub, Method::DELETE, &path, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    eventually(|| (!settings(&shared).enabled).then_some(())).await;
}

async fn backup_of_a_script() -> (Harness, tokio_tungstenite::WebSocketStream<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup = backup_at(listener.local_addr().unwrap().port()).await;
    let (stream, _) = listener.accept().await.unwrap();
    let mut follower = tokio_tungstenite::accept_async(stream).await.unwrap();
    follower.next().await.unwrap().unwrap();
    (backup, follower)
}

#[tokio::test]
async fn a_hub_that_started_over_does_not_make_the_backup_drop_its_logins() {
    let (backup, mut follower) = backup_of_a_script().await;
    backup.add(Provider::Claude, "a").await;
    let shared = json!({"name": "hub-under-test", "term": 3, "guests": {}, "accounts": []});
    let mut told = async |command: Value| {
        follower.send(Message::Text(command.to_string().into())).await.unwrap();
        while let Some(Ok(frame)) = follower.next().await {
            if frame.is_text() {
                break;
            }
        }
    };
    told(json!({"type": "shared", "shared": shared})).await;
    told(json!({"type": "stop_backup", "term": 0})).await;
    let paths = &backup.app.paths;
    assert_eq!(Config::load(paths).unwrap().role, Role::Hub);
    assert!(paths.has_accounts());
    told(json!({"type": "stop_backup", "term": 3})).await;
    eventually(|| (Config::load(paths).unwrap().role == Role::Node).then_some(())).await;
    assert!(!paths.has_accounts());
}

#[tokio::test]
async fn a_guest_the_hub_removed_forgets_the_backup() {
    let tailnet = Tailnet::with_caller(whois(2, &[]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Harness::paired_on(listener, tailnet.fake(), pair("[::1]", "attic", false)).await;
    let set = |approved| {
        let list =
            json!({"n2": {"approved": approved, "hostname": "friend", "login": "friend@example.com", "ask": ""}});
        hub.app.guests.replace(serde_json::from_value(list).unwrap()).unwrap();
    };
    set(true);
    let (_node, base, dir) = machine_on(tailnet.fake(), hub.port, Some("[::1]")).await;
    let access = async || fetch(hub.http.get(format!("{base}/conflux/node"))).await["access"]["state"].clone();
    assert_eq!(poll_until(access, |state| *state == "approved").await, "approved");
    let backup = || Config::load(&Paths::under(dir.path())).unwrap().backup;
    assert_eq!(backup().as_deref(), Some("[::1]"));
    set(false);
    eventually(|| backup().is_none().then_some(())).await;
}

#[tokio::test]
async fn choosing_a_backup_turns_the_machine_into_one() {
    let tailnet = Tailnet::with_caller(whois(1, &[]));
    let hub = hub_on(&tailnet).await;
    let (node, _, dir) = machine_on(tailnet.fake(), hub.port, None).await;
    let machine = eventually(|| hub.app.machines.list().into_iter().find(|m| m.online)).await;
    let choose = async |name: &str| {
        let choice = json!({"machine": name, "force": true});
        ask(&hub, Method::POST, "/conflux/api/hub/backup", choice).await
    };
    let restarted_backup = async {
        eventually(|| node.lifecycle.is_draining().then_some(())).await;
        let url = format!("ws://127.0.0.1:{}/conflux/control", hub.port);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let report =
            json!({"hostname": "laptop", "use_tailnet_name": true, "version": "0.1.0", "backup": {"accounts": []}});
        socket.send(Message::Text(report.to_string().into())).await.unwrap();
        socket
    };
    let ((status, body), mut socket) = tokio::join!(choose(&machine.hostname), restarted_backup);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(frame(&mut socket).await["type"], "shared");

    let cfg = Config::load(&Paths::under(dir.path())).unwrap();
    assert_eq!((cfg.role, cfg.hub), (Role::Hub, None));
    assert_eq!(cfg.pair, Some(pair("127.0.0.1", "hub-under-test", true)));
    let (status, _) = choose("another").await;
    assert_eq!(status, StatusCode::CONFLICT);

    let status = json!({
        "Self": {"UserID": 1},
        "Peer": {"p": {"ID": "n1", "DNSName": "garage.example.ts.net.", "UserID": 1}},
    });
    hub.app.refresh_names(&status);
    let report =
        json!({"hostname": "laptop", "use_tailnet_name": true, "version": "0.1.0", "backup": {"accounts": []}});
    socket.send(Message::Text(report.to_string().into())).await.unwrap();
    view(&hub, |v| v["name"] == "garage").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_with_no_hub_left_becomes_the_hub_once() {
    let (_hub, line) = Line::to_a_hub().await;
    let (_node, base, dir) = machine_of(line.port, None).await;
    line.down(Wire::Cut).await;
    let become_hub = async || {
        let url = format!("{base}/conflux/node/become-hub");
        reqwest::Client::new()
            .post(url)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
    };
    let paths = Paths::under(dir.path());
    let old_approvals = paths.config_dir.join("guests.json");
    std::fs::write(&old_approvals, "{}").unwrap();
    let answers = futures_util::future::join_all((0..8).map(|_| become_hub())).await;
    let accepted = answers.iter().filter(|s| **s == StatusCode::ACCEPTED).count();
    assert_eq!(accepted, 1, "{answers:?}");
    assert!(!old_approvals.exists());
    let cfg = Config::load(&paths).unwrap();
    assert_eq!((cfg.role, cfg.hub, cfg.pair), (Role::Hub, None, None));
}

#[tokio::test]
async fn machines_follow_the_backup_through_an_outage_and_a_take_over() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    share_an_account(&hub, &backup).await;
    let (node, base, dir) = machine_of(line.port, Some("[::1]")).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    requests_reach(&hub, &base).await;
    let recorded = |side: &Harness, rows: usize| (side.ledger().len() == rows).then_some(());
    count_a_request(&hub, &base).await;
    eventually(|| recorded(&backup, 1)).await;

    line.down(Wire::Cut).await;
    requests_reach(&backup, &base).await;
    count_a_request(&backup, &base).await;
    assert!(node.on_backup());
    assert_eq!(node.hub(), "127.0.0.1");
    eventually(|| backup.app.machines.find("laptop").filter(|(m, _)| m.online)).await;

    line.restore().await;
    requests_reach(&hub, &base).await;
    assert!(!node.on_backup());
    eventually(|| recorded(&hub, 2)).await;
    let copies = Ledger::open(Paths::under(dir.path()).analytics_dir());
    let copied = || {
        copies
            .read(Utc::now() - chrono::Duration::hours(1), Utc::now())
            .unwrap()
    };
    eventually(|| (copied().len() == 2).then_some(())).await;
    assert_eq!(backup.ledger().len(), 2, "each request is counted once");

    line.down(Wire::Cut).await;
    requests_reach(&backup, &base).await;
    let (status, _) = ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    eventually(|| (node.hub() == "[::1]").then_some(())).await;
    let saved = Config::load(&Paths::under(dir.path())).unwrap();
    assert_eq!(saved.hub.as_deref(), Some("[::1]"));

    line.restore().await;
    assert!(hub.app.yield_if_replaced().await.unwrap());
    assert!(hub.app.is_backup() && !backup.app.is_backup());
    requests_reach(&backup, &base).await;
    assert_eq!(node.hub(), "[::1]");
}

#[tokio::test]
async fn a_request_stuck_on_a_dead_hub_ends_when_the_backup_takes_over() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    share_an_account(&hub, &backup).await;
    let (_node, base, _dir) = machine_of(line.port, Some("[::1]")).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    hub.reply("at-a", Reply::Endless);
    let mut stuck = claude(&hub.http, &base, json!({"model": "claude-x"}))
        .send()
        .await
        .unwrap();
    assert!(stuck.chunk().await.unwrap().is_some());

    line.down(Wire::Frozen).await;
    requests_reach(&backup, &base).await;
    let ended = tokio::time::timeout(LIMIT, async { while let Ok(Some(_)) = stuck.chunk().await {} });
    ended.await.expect("the request stayed on the dead hub");
}

#[tokio::test]
async fn the_dashboard_address_always_opens_something() {
    let (_hub, line) = Line::to_a_hub().await;
    let port = line.port;
    let (_node, base, _dir) = machine_of(port, Some("[::1]")).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let opens = async || http.get(format!("{base}/")).send().await.unwrap();
    let location = |r: &reqwest::Response| r.headers()["location"].to_str().unwrap().to_string();

    assert_eq!(location(&opens().await), format!("http://127.0.0.1:{port}/"));

    line.down(Wire::Cut).await;
    assert_eq!(opens().await.status(), StatusCode::OK);
    let options = fetch(http.get(format!("{base}/conflux/node/recovery"))).await;
    assert_eq!(
        (&options["hub"], &options["machine"]),
        (&json!("127.0.0.1"), &json!("laptop"))
    );

    let refused = http
        .post(format!("{base}/conflux/node/use-hub"))
        .json(&json!({"address": "100.64.0.9"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);

    let _backup = backup_at(port).await;
    assert_eq!(location(&opens().await), format!("http://[::1]:{port}/"));
}

#[tokio::test]
async fn a_backup_leaves_resets_and_keep_rolling_to_the_hub() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup = Harness::paired(listener, pair("[::1]", "attic", true)).await;
    let app = &backup.app;
    let codex = backup.add(Provider::Codex, "c").await;
    let codex = app.store.get(&codex).unwrap();
    let claude = backup.add(Provider::Claude, "a").await;
    let entry = app.store.get(&claude).unwrap();
    entry.update_settings(|s| s.keep_rolling = true).unwrap();
    let in_minutes = |n| Utc::now() + chrono::Duration::minutes(n);
    let mut limits = http::HeaderMap::new();
    for (window, used, reset) in [("5h", "0.4", -1), ("7d", "0.1", 6000)] {
        for (field, value) in [
            ("utilization", used.to_string()),
            ("reset", in_minutes(reset).timestamp().to_string()),
        ] {
            let name = format!("anthropic-ratelimit-unified-{window}-{field}");
            limits.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
    }
    app.usage.observe_headers(&claude, Provider::Claude, &limits);
    let expiring = json!({"credits": [{"id": "r", "status": "available", "expires_at": in_minutes(8).to_rfc3339()}]});
    for reply in [expiring, json!({"code": "reset"})] {
        backup.reply("at-c", Reply::Json(200, vec![], reply.to_string()));
    }
    let background = async || {
        app.usage
            .clone()
            .check_expiring_reset(app.store.clone(), codex.clone())
            .await;
        keeprolling::check(app, &mut keeprolling::State::default()).await;
        (backup.hits_for("at-c") > 0, backup.hits_for("at-a") > 0)
    };

    assert_eq!(background().await, (false, false));
    app.promote().unwrap();
    assert_eq!(background().await, (true, true));
}
