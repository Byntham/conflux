mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use common::{
    Harness, Reply, Socket, Tailnet, ask, claude, codex_socket, eventually, fetch, hub_on, poll_until, whois,
};
use conflux::accounts::Provider;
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

async fn hub_with_backup() -> (Harness, Harness) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Harness::paired(listener, pair("[::1]", "hub-under-test", false)).await;
    let backup = backup_at(hub.port).await;
    eventually(|| {
        let machines = hub.app.machines.list();
        machines.into_iter().find(|m| m.online && m.role == "backup")
    })
    .await;
    (hub, backup)
}

async fn share_an_account(hub: &Harness, backup: &Harness) {
    hub.add(Provider::Claude, "a").await;
    let id = backup.add(Provider::Claude, "a").await;
    let store = &backup.app.store;
    eventually(|| store.in_use(&store.get(&id).unwrap()).then_some(())).await;
}

async fn only_answers_status(address: &str, port: u16, status: Value) {
    let status = axum::routing::get(async move || axum::Json(status));
    let routes = axum::Router::new().route("/conflux/api/status", status);
    let listener = TcpListener::bind((address, port)).await.unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
}

async fn frame(socket: &mut Socket) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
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

#[tokio::test]
async fn an_old_hub_gets_every_account_back_when_it_leads_again() {
    let (old, new) = hub_with_backup().await;
    old.add(Provider::Claude, "a").await;
    let only_here = old.add(Provider::Codex, "only-here").await;
    new.add(Provider::Claude, "a").await;
    let in_use = || old.app.store.in_use(&old.app.store.get(&only_here).unwrap());
    let lead = async |from: &Harness| {
        let machine = json!({"machine": "hub-under-test"});
        let (status, body) = ask(from, Method::POST, "/conflux/api/hub/move", machine).await;
        assert_eq!(
            (status, &body["status"]),
            (StatusCode::OK, &json!("promoted")),
            "{body}"
        );
    };

    lead(&old).await;
    assert!(old.app.is_backup() && !new.app.is_backup());
    assert!(!in_use(), "it waits for the new hub's list");
    tokio::spawn(backup::run(old.app.clone()));
    eventually(|| (!in_use()).then_some(())).await;
    view(&new, |v| v["online"] == true).await;

    lead(&new).await;
    assert!(!old.app.is_backup() && new.app.is_backup());
    assert!(in_use(), "an account the other hub lacked still works here");
}

#[tokio::test]
async fn a_guest_removed_just_before_a_handover_stays_removed() {
    let (hub, backup) = hub_with_backup().await;
    let guest = |approved| json!({"n7": {"approved": approved, "hostname": "friend", "login": "friend@example.com", "ask": ""}});
    let set = |approved| {
        hub.app
            .guests
            .replace(serde_json::from_value(guest(approved)).unwrap())
            .unwrap()
    };
    set(true);
    eventually(|| backup.app.guests.is_approved("n7").then_some(())).await;
    set(false);
    let (status, body) = ask(
        &hub,
        Method::POST,
        "/conflux/api/hub/move",
        json!({"machine": "hub-under-test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!backup.app.is_backup());
    assert!(!backup.app.guests.is_approved("n7"));
}

#[tokio::test]
async fn an_approved_guest_is_let_in_by_the_backup_during_an_outage() {
    let (hub, line) = Line::to_a_hub().await;
    hub.add(Provider::Claude, "a").await;
    let guests = json!({"n2": {"approved": true, "hostname": "friend", "login": "friend@example.com", "ask": ""}});
    hub.app.guests.replace(serde_json::from_value(guests).unwrap()).unwrap();
    let tailnet = Tailnet::with_caller(whois(1, &[]));
    let listener = TcpListener::bind(("::1", line.port)).await.unwrap();
    let standby = pair("127.0.0.1", "hub-under-test", true);
    let backup = Harness::paired_on(listener, tailnet.fake(), standby).await;
    backup.app.refresh_names(&tailnet.status.lock().unwrap().clone());
    tokio::spawn(backup::run(backup.app.clone()));
    eventually(|| backup.app.guests.is_approved("n2").then_some(())).await;
    view(&backup, |v| v["missing"].as_array().is_some_and(|m| m.len() == 1)).await;
    line.down(Wire::Cut).await;

    for (user, frames) in [(2, vec!["access", "providers"]), (3, vec![])] {
        tailnet.calls_from(&backup, whois(user, &[]));
        let url = format!("ws://[::1]:{}/conflux/control", line.port);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let report = json!({"hostname": "friend", "version": "0.1.0", "ask": "1", "via_backup": true});
        socket.send(Message::Text(report.to_string().into())).await.unwrap();
        for kind in &frames {
            let told = frame(&mut socket).await;
            assert_eq!(told["type"], *kind, "{told}");
        }
        let more = tokio::time::timeout(Duration::from_millis(500), socket.next()).await;
        assert!(more.is_err(), "user {user} was also told {more:?}");
    }
}

#[tokio::test]
async fn an_account_turned_off_just_before_a_handover_stays_off() {
    for from_the_backup in [false, true] {
        let (hub, backup) = hub_with_backup().await;
        let id = hub.add(Provider::Claude, "a").await;
        backup.add(Provider::Claude, "a").await;
        let settings = || backup.app.store.get(&id).unwrap().settings();
        view(&backup, |v| v["missing"] == json!([]) && v["online"] == true).await;
        eventually(|| {
            backup
                .app
                .store
                .in_use(&backup.app.store.get(&id).unwrap())
                .then_some(())
        })
        .await;

        let path = format!("/conflux/api/accounts/{id}");
        let (status, _) = ask(&hub, Method::PATCH, &path, json!({"enabled": false})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(settings().enabled, "the change has not reached the backup yet");
        let (status, body) = if from_the_backup {
            ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await
        } else {
            let machine = json!({"machine": "hub-under-test"});
            ask(&hub, Method::POST, "/conflux/api/hub/move", machine).await
        };
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!backup.app.is_backup());
        assert!(!settings().enabled);
        eventually(|| hub.app.is_backup().then_some(())).await;
    }
}

#[tokio::test]
async fn a_backup_uses_no_account_until_the_hub_lists_it() {
    let (hub, line) = Line::to_a_hub().await;
    line.down(Wire::Cut).await;
    let backup = backup_at(line.port).await;
    let id = backup.add(Provider::Claude, "a").await;
    let in_use = || backup.app.store.in_use(&backup.app.store.get(&id).unwrap());
    assert!(!in_use());
    let refused = claude(&backup.http, &backup.base, json!({"model": "claude-x"}))
        .send()
        .await;
    let refused = refused.unwrap().text().await.unwrap();
    assert!(refused.contains("the backup hub has no claude login"), "{refused}");
    hub.add(Provider::Claude, "a").await;
    line.restore().await;
    eventually(|| in_use().then_some(())).await;
}

#[tokio::test]
async fn logging_in_again_on_the_backup_keeps_the_hubs_settings() {
    let (hub, backup) = hub_with_backup().await;
    let id = hub.add(Provider::Claude, "a").await;
    let path = format!("/conflux/api/accounts/{id}");
    let (status, _) = ask(&hub, Method::PATCH, &path, json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK);
    backup.add(Provider::Claude, "a").await;
    let enabled = || backup.app.store.get(&id).unwrap().settings().enabled;
    eventually(|| (!enabled()).then_some(())).await;

    let (status, _) = ask(&backup, Method::DELETE, &path, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    backup.add(Provider::Claude, "a").await;
    assert!(!enabled());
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
async fn a_backup_takes_over_from_a_hub_that_started_over_with_its_own_settings() {
    let (backup, mut follower) = backup_of_a_script().await;
    let id = backup.add(Provider::Claude, "a").await;
    let account = json!({"id": id, "provider": "claude", "email": null, "settings": {"keep_rolling": true}});
    let shared = json!({"name": "hub-under-test", "term": 3, "guests": {}, "accounts": [account]});
    let empty = json!({"name": "hub-under-test", "term": 0, "guests": {}, "accounts": []});
    for command in [
        json!({"type": "shared", "shared": shared}),
        json!({"type": "promote", "shared": empty}),
    ] {
        follower.send(Message::Text(command.to_string().into())).await.unwrap();
    }
    eventually(|| (!backup.app.is_backup()).then_some(())).await;
    let entry = backup.app.store.get(&id).unwrap();
    assert!(backup.app.store.in_use(&entry) && entry.settings().keep_rolling);
}

#[tokio::test]
async fn a_new_hub_asks_an_old_one_that_started_over_to_step_back() {
    for (old, asks) in [
        (json!({"role": "hub", "term": 0}), true),
        (json!({"role": "hub", "term": 0, "backup_of": "hub-under-test"}), false),
        (json!({"role": "hub", "term": 1}), false),
    ] {
        let asked = Arc::new(AtomicBool::new(false));
        let seen = asked.clone();
        let control = axum::routing::any(async move |upgrade: axum::extract::ws::WebSocketUpgrade| {
            upgrade.on_upgrade(async move |mut socket| {
                while let Some(Ok(frame)) = socket.recv().await {
                    let report: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    if report["backup"]["wants_to_lead"] == true && report["backup"]["term"] == 1 {
                        seen.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            })
        });
        let status = old.clone();
        let status = axum::routing::get(async move || axum::Json(status));
        let routes = axum::Router::new()
            .route("/conflux/api/status", status)
            .route("/conflux/control", control);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let hub = Harness::behind(port, pair("127.0.0.1", "attic", true)).await;
        hub.app.promote().unwrap();
        let old_hub = hub.app.backup.pair().unwrap();
        hub.app.lead_a_hub_that_started_over(&old_hub).await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), asks, "{old}");
    }
}

#[tokio::test]
async fn a_hub_keeps_the_saved_address_of_the_backup_that_asks_to_lead() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let saved = pair("[::1]", "garage", false);
    let hub = Harness::paired(listener, saved.clone()).await;
    let elsewhere = "127.0.0.1".parse().unwrap();
    backup::let_backup_lead(hub.app.clone(), "garage".into(), elsewhere, 5).await;
    assert_eq!(hub.app.backup.pair(), Some(saved));
}

#[tokio::test]
async fn a_hub_that_started_over_steps_back_when_its_old_backup_takes_over() {
    for already_picked in [None, Some(pair("[::1]", "shed", false))] {
        steps_back_for_its_old_backup(already_picked).await;
    }
}

async fn steps_back_for_its_old_backup(already_picked: Option<Pair>) {
    let backups_address = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = backups_address.local_addr().unwrap().port();
    drop(backups_address);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tailnet = Tailnet::with_caller(whois(1, &[]));
    let empty = Harness::configured(listener, tailnet.fake(), "false", already_picked.clone(), Some(port)).await;
    let connect = async |name: &str, backup: Option<Value>| {
        let stream = TcpStream::connect(empty.base.trim_start_matches("http://"))
            .await
            .unwrap();
        let url = format!("ws://127.0.0.1:{port}/conflux/control");
        let stream = tokio_tungstenite::MaybeTlsStream::Plain(stream);
        let (mut socket, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
        let report = json!({"hostname": name, "version": "0.1.0", "backup": backup});
        socket.send(Message::Text(report.to_string().into())).await.unwrap();
        socket
    };
    let mut laptop = connect("laptop", None).await;
    assert_eq!(frame(&mut laptop).await["type"], "providers");
    only_answers_status("127.0.0.1", port, json!({"role": "hub", "term": 4})).await;

    let mut attic = whois(1, &[]);
    attic["Node"]["StableID"] = json!("n9");
    tailnet.calls_from(&empty, attic);
    let mut backup = connect("attic", Some(json!({"accounts": [], "term": 3}))).await;
    assert_eq!(frame(&mut backup).await["type"], "stop_backup");
    assert_eq!(empty.app.backup.pair(), already_picked);
    let asks = json!({"accounts": [], "term": 3, "wants_to_lead": true});
    let report = json!({"hostname": "attic", "version": "0.1.0", "backup": asks});
    backup.send(Message::Text(report.to_string().into())).await.unwrap();
    while frame(&mut backup).await["type"] != "promote" {}
    eventually(|| empty.app.is_backup().then_some(())).await;
    let mut told = frame(&mut laptop).await;
    if told["type"] == "providers" {
        told = frame(&mut laptop).await;
    }
    assert_eq!(told, json!({"type": "hub", "hub": "127.0.0.1", "backup": true}));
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
async fn a_late_sync_does_not_restrict_a_backup_that_took_over() {
    let (backup, mut follower) = backup_of_a_script().await;
    let own = backup.add(Provider::Claude, "only-here").await;
    let shared = json!({"name": "hub-under-test", "term": 0, "guests": {}, "accounts": []});
    for kind in ["promote", "shared", "shared"] {
        let command = json!({"type": kind, "shared": shared});
        follower.feed(Message::Text(command.to_string().into())).await.unwrap();
    }
    follower.flush().await.unwrap();
    while let Some(Ok(_)) = follower.next().await {}
    assert!(!backup.app.is_backup());
    assert!(backup.app.store.in_use(&backup.app.store.get(&own).unwrap()));
}

#[tokio::test]
async fn a_machine_that_ignores_a_correction_is_not_told_again_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup = Harness::paired(listener, pair("[::1]", "attic", true)).await;
    let url = format!("ws://127.0.0.1:{}/conflux/control", backup.port);
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let report = json!({"hostname": "laptop", "version": "0.1.0"}).to_string();
    for _ in 0..20 {
        socket.send(Message::Text(report.clone().into())).await.unwrap();
    }
    assert_eq!(
        frame(&mut socket).await,
        json!({"type": "hub", "hub": "[::1]", "backup": true})
    );
    let again = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
    assert!(again.is_err(), "{again:?}");
}

#[tokio::test]
async fn a_machine_that_joins_during_an_outage_routes_the_hubs_providers() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    hub.add(Provider::Claude, "a").await;
    view(&backup, |v| v["missing"].as_array().is_some_and(|m| m.len() == 1)).await;
    line.down(Wire::Cut).await;

    let (node, _, dir) = machine_of(line.port, Some("[::1]")).await;
    let config_dir = Paths::under(dir.path()).config_dir;
    let routed = || conflux::setup::load_joined(&config_dir).unwrap().map(|j| j.providers);
    let known = eventually(routed).await;
    assert_eq!(known.into_iter().collect::<Vec<_>>(), [Provider::Claude]);
    assert!(node.on_backup());
    let saved = Config::load(&Paths::under(dir.path())).unwrap();
    assert_eq!(saved.backup.as_deref(), Some("[::1]"));
}

#[tokio::test]
async fn a_backup_stopped_while_away_never_stays_a_second_hub() {
    let (hub, backup) = hub_with_backup().await;
    backup.add(Provider::Claude, "a").await;
    let friend = json!({"n7": {"approved": true, "hostname": "friend", "login": "friend@example.com", "ask": ""}});
    backup
        .app
        .guests
        .replace(serde_json::from_value(friend).unwrap())
        .unwrap();
    backup.app.promote().unwrap();
    let stop = json!({"machine": "hub-under-test"});
    let (status, _) = ask(&hub, Method::DELETE, "/conflux/api/hub/backup", stop).await;
    assert_eq!(status, StatusCode::OK);

    let paths = &backup.app.paths;
    eventually(|| (Config::load(paths).unwrap().role == Role::Node).then_some(())).await;
    assert_eq!(Config::load(paths).unwrap().hub.as_deref(), Some("127.0.0.1"));
    let retired = std::fs::read_dir(&paths.data_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("retired-"));
    assert!(retired, "the logins are kept aside");
    assert!(!paths.config_dir.join("guests.json").exists());
    assert!(!hub.app.is_backup());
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

#[tokio::test]
async fn a_machine_that_did_not_confirm_in_time_never_stays_a_second_hub() {
    let hub = hub_on(&Tailnet::with_caller(whois(1, &[]))).await;
    let url = format!("ws://127.0.0.1:{}/conflux/control", hub.port);
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let report = json!({"hostname": "laptop", "version": conflux::update::CURRENT, "routing": true});
    socket.send(Message::Text(report.to_string().into())).await.unwrap();
    eventually(|| hub.app.machines.find("laptop")).await;
    let before = hub.app.standing()["term"].as_u64().unwrap();
    let no_answer = async {
        while frame(&mut socket).await["type"] != "become_backup" {}
        tokio::time::pause();
    };
    let choice = json!({"machine": "laptop", "force": true});
    let ((status, body), ()) = tokio::join!(ask(&hub, Method::POST, "/conflux/api/hub/backup", choice), no_answer);
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    let after = hub.app.standing()["term"].as_u64().unwrap();
    assert!(
        after > before + 2,
        "above the backup's own take-over: {before} -> {after}"
    );
}

#[tokio::test]
async fn machines_stay_with_a_backup_that_took_over() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    share_an_account(&hub, &backup).await;
    let (node, base, dir) = machine_of(line.port, Some("[::1]")).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    line.down(Wire::Cut).await;
    requests_reach(&backup, &base).await;

    let (status, _) = ask(&backup, Method::POST, "/conflux/api/hub/take-over", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    eventually(|| (node.hub() == "[::1]").then_some(())).await;
    assert!(!node.on_backup());
    let saved = Config::load(&Paths::under(dir.path())).unwrap();
    assert_eq!(saved.hub.as_deref(), Some("[::1]"));
    line.restore().await;
    requests_reach(&backup, &base).await;
    assert_eq!(node.hub(), "[::1]");
}

#[tokio::test]
async fn a_machine_leaves_the_backup_for_a_hub_that_only_answers_requests() {
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    share_an_account(&hub, &backup).await;
    let (node, base, _dir) = machine_of(line.port, Some("[::1]")).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    line.down(Wire::Cut).await;
    requests_reach(&backup, &base).await;

    only_answers_status("127.0.0.1", line.port, json!({"role": "hub"})).await;
    eventually(|| (!node.on_backup()).then_some(())).await;
}

#[tokio::test]
async fn a_websocket_stuck_on_a_dead_hub_ends_when_the_backup_takes_over() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stuck = axum::Router::new()
        .route("/conflux/api/status", axum::routing::get(StatusCode::BAD_GATEWAY))
        .route("/conflux/control", axum::routing::get(StatusCode::BAD_GATEWAY))
        .fallback(async || std::future::pending::<StatusCode>().await);
    tokio::spawn(async move { axum::serve(listener, stuck).await.unwrap() });
    let (node, base, _dir) = machine_of(port, Some("[::1]")).await;
    let node_port = base.rsplit(':').next().unwrap().parse().unwrap();
    let socket = tokio::spawn(async move { codex_socket(node_port, &[]).await.err() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!socket.is_finished());

    let _backup = backup_at(port).await;
    let ended = tokio::time::timeout(Duration::from_secs(10), socket).await;
    assert!(ended.expect("the WebSocket stayed on the dead hub").unwrap().is_some());
    assert!(node.on_backup());
}

#[tokio::test]
async fn the_recovery_page_can_pick_another_hub() {
    let tailnet = Tailnet::with_caller(whois(1, &[]));
    let peer = |ip: &str| json!({"Online": true, "OS": "linux", "UserID": 1, "TailscaleIPs": [ip]});
    *tailnet.status.lock().unwrap() =
        json!({"Self": {"UserID": 1}, "Peer": {"a": peer("127.0.0.1"), "b": peer("::1")}});
    let (hub, line) = Line::to_a_hub().await;
    let backup = backup_at(line.port).await;
    let (node, base, dir) = machine_on(tailnet.fake(), line.port, None).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    let listed = async || {
        let options = fetch(hub.http.get(format!("{base}/conflux/node/recovery"))).await;
        let hubs = options["hubs"].as_array().unwrap().clone();
        hubs.iter()
            .map(|h| h["address"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let post = async |action: &str, body: Value| {
        let url = format!("{base}/conflux/node/{action}");
        hub.http.post(url).json(&body).send().await.unwrap().status()
    };
    assert_eq!(listed().await, ["127.0.0.1"], "a working hub hides its backup");
    assert_eq!(post("become-hub", json!({})).await, StatusCode::CONFLICT);

    backup.app.promote().unwrap();
    assert_eq!(post("use-hub", json!({"address": "::1"})).await, StatusCode::OK);
    eventually(|| backup.app.machines.find("laptop").filter(|(m, _)| m.online)).await;
    eventually(|| hub.app.machines.find("laptop").filter(|(m, _)| !m.online)).await;
    assert_eq!(node.hub(), "[::1]");
    let saved = Config::load(&Paths::under(dir.path())).unwrap();
    assert_eq!(saved.hub.as_deref(), Some("[::1]"));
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
    share_an_account(&hub, &backup).await;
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

    old.app.yield_if_replaced().await.unwrap();
    assert!(old.app.is_backup() && !backup.app.is_backup());
    assert!(!backup.app.yield_if_replaced().await.unwrap());
    assert!(Config::load(&old.app.paths).unwrap().pair.unwrap().backup);
}

#[tokio::test]
async fn a_hub_steps_back_for_a_newer_one_that_is_now_a_backup() {
    for (backup_of, steps_back) in [("attic", true), ("hub-under-test", false)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old = Harness::paired(listener, pair("[::1]", "garage", false)).await;
        let status = json!({"role": "hub", "term": 3, "backup_of": backup_of});
        only_answers_status("::1", old.port, status).await;
        assert_eq!(old.app.yield_if_replaced().await.unwrap(), steps_back);
        assert_eq!(old.app.is_backup(), steps_back);
    }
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
    let not_a_hub = axum::Router::new().fallback(async || axum::Json(json!({"role": "waiting"})));
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move { axum::serve(listener, not_a_hub).await.unwrap() });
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
    let told = async |socket: &mut Socket| frame(socket).await["type"].as_str().unwrap().to_string();

    let another_backup = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let another_backup = Harness::paired(another_backup, pair("100.64.0.9", "attic", true)).await;
    let url = format!("ws://127.0.0.1:{}/conflux/control", another_backup.port);
    let (mut stranded, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let report = json!({"hostname": "stranded", "version": "0.1.0", "backup": {"accounts": []}});
    stranded.send(Message::Text(report.to_string().into())).await.unwrap();
    assert_eq!(told(&mut stranded).await, "stop_backup");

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
