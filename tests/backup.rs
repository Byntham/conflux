mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use common::{Harness, Reply, Socket, ask, claude, eventually, fetch, poll_until};
use conflux::accounts::Provider;
use conflux::backup;
use conflux::config::{Config, Pair, Paths, Role};
use conflux::keeprolling;
use conflux::node::Node;
use conflux::setup::ClientPaths;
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
        Arc::new(|_: &[&str]| None),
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

async fn view(hub: &Harness, done: impl Fn(&Value) -> bool) -> Value {
    poll_until(async || hub.get("/conflux/api/dashboard").await["backup"].clone(), done).await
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
    eventually(|| (!settings(&gone).enabled).then_some(())).await;

    let missing = |v: &Value| v["missing"].as_array().is_some_and(|m| m.len() == 1);
    for (side, role) in [(&hub, "hub"), (&backup, "backup")] {
        let seen = view(side, |v| v["online"] == true && missing(v)).await;
        assert_eq!(seen["role"], role, "{seen}");
        assert_eq!(seen["missing"][0]["id"], not_there, "{seen}");
        assert!(!seen.to_string().contains("rt-"), "{seen}");
    }
    assert_eq!(backup.hits_for("at-hub-only"), 0);
}

#[tokio::test]
async fn a_backup_refuses_changes_until_it_takes_over() {
    let (_hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    let id = backup.add(Provider::Claude, "a").await;
    let path = format!("/conflux/api/accounts/{id}");
    let change = json!({"enabled": false});

    let (status, body) = ask(&backup, Method::PATCH, &path, change.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("hub-under-test"), "{body}");

    let (status, _) = ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ask(&backup, Method::PATCH, &path, change).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_machine_uses_the_backup_only_while_the_hub_is_down() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    hub.add(Provider::Claude, "a").await;
    backup.add(Provider::Claude, "a").await;
    let (node, base, _dir) = machine_of(line.port, Some("[::1]")).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    requests_reach(&hub, &base).await;

    line.down(Wire::Cut).await;
    requests_reach(&backup, &base).await;
    assert!(node.on_backup());
    assert_eq!(node.hub(), "127.0.0.1");
    eventually(|| backup.app.machines.find("laptop").filter(|(m, _)| m.online)).await;

    line.restore().await;
    requests_reach(&hub, &base).await;
    assert!(!node.on_backup());
}

#[tokio::test]
async fn a_machine_stays_with_a_hub_that_still_answers_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let probes = Arc::new(AtomicUsize::new(0));
    let seen = probes.clone();
    let status = axum::routing::get(async move || {
        seen.fetch_add(1, Ordering::SeqCst);
        axum::Json(json!({"role": "hub"}))
    });
    let hub_without_control = axum::Router::new().route("/conflux/api/status", status);
    tokio::spawn(async move { axum::serve(listener, hub_without_control).await.unwrap() });
    let _backup = backup_at(port).await;
    let (node, _, _dir) = machine_of(port, Some("[::1]")).await;
    let mut switched = false;
    eventually(|| {
        switched |= node.on_backup();
        (probes.load(Ordering::SeqCst) >= 3).then_some(())
    })
    .await;
    assert!(!switched);
}

#[tokio::test]
async fn a_request_stuck_on_a_dead_hub_ends_when_the_backup_takes_over() {
    let (hub, line) = Line::to_a_hub().await;
    hub.add(Provider::Claude, "a").await;
    let backup = backup_at(line.port).await;
    backup.add(Provider::Claude, "a").await;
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
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(_)) = stuck.chunk().await {}
    });
    ended.await.expect("the request stayed on the dead hub");
}

#[tokio::test]
async fn a_hub_that_was_replaced_becomes_the_backup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old = Harness::paired(listener, pair("[::1]", "hub-under-test", false)).await;
    let backup = backup_at(old.port).await;
    assert!(!old.app.yield_if_replaced().await.unwrap());

    let (status, _) = ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await;
    assert_eq!(status, StatusCode::OK);

    assert!(old.app.yield_if_replaced().await.unwrap());
    assert!(old.app.is_backup() && !backup.app.is_backup());
    assert!(!backup.app.yield_if_replaced().await.unwrap());
    assert!(Config::load(&old.app.paths).unwrap().pair.unwrap().backup);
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
    let page = opens().await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.unwrap().contains("Can't reach the hub"));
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
async fn a_backup_the_hub_no_longer_wants_is_told_to_stop() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Harness::paired(listener, pair("100.64.0.9", "spare", false)).await;
    let connect = async |name: &str| {
        let url = format!("ws://127.0.0.1:{}/conflux/control", hub.port);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let report = json!({"hostname": name, "version": "0.1.0", "backup": {"accounts": []}});
        socket.send(Message::Text(report.to_string().into())).await.unwrap();
        socket
    };
    let told = async |socket: &mut Socket| {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
        let frame: Value = serde_json::from_str(frame.unwrap().unwrap().unwrap().to_text().unwrap()).unwrap();
        frame["type"].as_str().unwrap().to_string()
    };

    let mut spare = connect("spare").await;
    assert_eq!(told(&mut spare).await, "shared");
    assert_eq!(told(&mut connect("an-old-backup").await).await, "stop_backup");

    let stop = json!({"machine": "spare"});
    let (status, _) = ask(&hub, Method::DELETE, "/conflux/api/hub/backup", stop).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(told(&mut spare).await, "stop_backup");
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
