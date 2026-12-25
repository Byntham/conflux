mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::routing::{get, post};
use common::Harness;
use conflux::accounts::Provider;
use conflux::config::{Config, Paths, Role};
use conflux::setup::{self, ClientPaths};
use http::StatusCode;
use serde_json::json;

fn configure(dir: &tempfile::TempDir, role: Role, port: u16) -> Paths {
    let paths = Paths::under(dir.path());
    Config {
        role,
        port,
        ..Config::default()
    }
    .save(&paths)
    .unwrap();
    paths
}

async fn run(dir: &tempfile::TempDir, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
    let ran = tokio::process::Command::new(env!("CARGO_BIN_EXE_conflux"))
        .args(args)
        .envs(common::isolated_env(dir))
        .envs(env.iter().copied())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(20), ran)
        .await
        .expect("the command never finished")
        .unwrap();
    let said = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(said).unwrap())
}

async fn serve(listener: tokio::net::TcpListener, routes: axum::Router) -> u16 {
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    port
}

#[tokio::test]
async fn status_skips_the_shell_proxy_and_shows_an_exhausted_account() {
    let hub = Harness::new().await;
    let spent = hub.add(Provider::Claude, "a").await;
    let room = hub.add(Provider::Claude, "b").await;
    for (account, used) in [(&spent, "1"), (&room, "0.5")] {
        let mut headers = http::HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-7d-utilization", used.parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-7d-reset", "4102444800".parse().unwrap());
        hub.app.usage.observe_headers(account, Provider::Claude, &headers);
    }
    let dir = tempfile::tempdir().unwrap();
    configure(&dir, Role::Hub, hub.port);
    let dead = "http://127.0.0.1:1";
    let proxied = [
        ("HTTP_PROXY", dead),
        ("http_proxy", dead),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
    ];
    let (ok, said) = run(&dir, &["status"], &proxied).await;
    assert!(ok, "{said}");
    let row = |id: &str| said.lines().find(|l| l.starts_with(id)).unwrap();
    assert!(
        row(&spent).ends_with("out of quota until 2100-01-01T00:00:00Z"),
        "{said}"
    );
    assert!(row(&room).ends_with(" ok"), "{said}");
}

#[tokio::test]
async fn a_guest_that_waits_for_approval_sees_its_own_update_finish() {
    let polls = std::sync::Arc::new(AtomicUsize::new(0));
    let own = move || {
        let updated = polls.fetch_add(1, Ordering::SeqCst) > 1;
        async move {
            Json(json!({
                "hostname": "guest-box",
                "guest": !updated,
                "version": if updated { "9.9.9" } else { "0.1.0" },
            }))
        }
    };
    let refused = || async { (StatusCode::FORBIDDEN, Json(json!({ "error": "not approved" }))) };
    let routes = axum::Router::new()
        .route("/conflux/node", get(own))
        .route(
            "/conflux/api/update",
            post(|| async { Json(json!({ "version": "9.9.9", "started": ["guest-box"], "skipped": [] })) }),
        )
        .route("/conflux/api/dashboard", get(refused))
        .route(
            "/conflux/api/status",
            get(|| async { Json(json!({ "role": "hub", "hub": "hub" })) }),
        );
    let port = serve(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(), routes).await;
    let dir = tempfile::tempdir().unwrap();
    configure(&dir, Role::Node, port);
    let (ok, said) = run(&dir, &["update"], &[]).await;
    assert!(ok && said.contains("guest-box: now on v9.9.9"), "{said}");
}

#[tokio::test]
async fn off_and_on_say_when_a_machine_has_not_joined() {
    let dir = tempfile::tempdir().unwrap();
    let paths = configure(&dir, Role::Node, 1);
    let (ok, said) = run(&dir, &["off"], &[]).await;
    assert!(ok && said.contains("has not joined a hub"), "{said}");
    std::fs::create_dir_all(paths.accounts_dir()).unwrap();
    std::fs::write(paths.accounts_dir().join("claude-a.json"), "{}").unwrap();
    let (ok, said) = run(&dir, &["on"], &[]).await;
    assert!(!ok && said.contains("has not joined a hub"), "{said}");
    assert!(setup::load_joined(&paths.config_dir).unwrap().is_none());
}

#[tokio::test]
async fn on_waits_for_a_new_approval_while_the_daemon_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let paths = configure(&dir, Role::Node, 1);
    let clients = ClientPaths::under(dir.path());
    setup::set_providers(&clients, &paths.config_dir, 1, [Provider::Claude].into()).unwrap();
    Config {
        route_once_approved: true,
        ..Config::load(&paths).unwrap()
    }
    .save(&paths)
    .unwrap();
    let (ok, said) = run(&dir, &["on"], &[]).await;
    assert!(ok && said.contains("until the hub's owner approves it"), "{said}");
    assert!(!setup::routing(&paths.config_dir));
}

#[tokio::test]
async fn join_takes_an_ipv6_address_and_notices_a_machine_that_is_no_hub() {
    let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
        return;
    };
    let role = std::sync::Arc::new(std::sync::Mutex::new("waiting"));
    let told = role.clone();
    let routes = axum::Router::new().route(
        "/conflux/api/status",
        get(move || {
            let role = *told.lock().unwrap();
            async move { Json(json!({ "role": role })) }
        }),
    );
    let port = serve(listener, routes).await;
    let dir = tempfile::tempdir().unwrap();
    let paths = configure(&dir, Role::Waiting, port);
    let join = ["join", "::1", "--no-service"];
    let (_, said) = run(&dir, &join, &[]).await;
    assert!(said.contains("not a conflux hub"), "{said}");
    *role.lock().unwrap() = "hub";
    let (ok, said) = run(&dir, &join, &[]).await;
    assert!(ok && said.contains("Reached the hub at ::1."), "{said}");
    assert_eq!(Config::load(&paths).unwrap().hub.as_deref(), Some("[::1]"));
}

async fn log_in(answers: Vec<Option<(StatusCode, serde_json::Value)>>) -> (bool, String) {
    let answers = std::sync::Arc::new(std::sync::Mutex::new(answers.into_iter()));
    let routes = axum::Router::new()
        .route(
            "/conflux/api/login/codex/start",
            post(|| async { Json(json!({ "login_id": "one", "status": { "state": "pending" } })) }),
        )
        .route(
            "/conflux/api/login/one",
            get(move || {
                let answer = answers.lock().unwrap().next().expect("polled after the last answer");
                async move {
                    answer
                        .map(|(status, body)| (status, Json(body)))
                        .expect("cut the connection")
                }
            }),
        );
    let port = serve(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(), routes).await;
    let dir = tempfile::tempdir().unwrap();
    configure(&dir, Role::Hub, port);
    run(&dir, &["login", "codex"], &[]).await
}

#[tokio::test]
async fn a_login_outlasts_failed_polls() {
    let (ok, said) = log_in(vec![
        None,
        Some((StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "busy" }))),
        Some((StatusCode::OK, json!({ "state": "done", "account": "codex-a" }))),
    ])
    .await;
    assert!(ok && said.contains("as account codex-a"), "{said}");
}

#[tokio::test]
async fn a_login_ends_on_a_real_answer() {
    for (answer, reason) in [
        (
            (StatusCode::NOT_FOUND, json!({ "error": "no such login" })),
            "no such login",
        ),
        (
            (StatusCode::OK, json!({ "state": "failed", "error": "denied" })),
            "denied",
        ),
    ] {
        let (ok, said) = log_in(vec![Some(answer)]).await;
        assert!(!ok && said.contains(reason), "{said}");
    }
}
