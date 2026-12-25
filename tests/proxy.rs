mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use common::{Harness, Reply};
use conflux::accounts::{Provider, RefreshState};
use conflux::config::Paths;
use conflux::refresh::RefreshResult;
use http::StatusCode;
use serde_json::json;

fn quota_429_5h_resetting_in(wait: chrono::Duration) -> Reply {
    let reset = (Utc::now() + wait).timestamp().to_string();
    Reply::Json(
        429,
        vec![
            ("anthropic-ratelimit-unified-status", "rejected".into()),
            ("anthropic-ratelimit-unified-5h-status", "rejected".into()),
            ("anthropic-ratelimit-unified-5h-reset", reset),
        ],
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "limit"}}).to_string(),
    )
}

#[tokio::test]
async fn swaps_client_auth_for_account_token() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let r = h.claude(json!({"model": "claude-sonnet-5-5"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["token"], "at-a");
    assert_eq!(h.fake.hits.lock().unwrap()[0].0, "/v1/messages");
}

#[tokio::test]
async fn every_client_beta_header_reaches_claude_once() {
    for sent in [&["a", "b, c"][..], &["a", "oauth-2025-04-20", "b, c"]] {
        let h = Harness::new().await;
        h.add(Provider::Claude, "a").await;
        let mut req = h.claude(json!({}));
        for beta in sent {
            req = req.header("anthropic-beta", *beta);
        }
        assert_eq!(req.send().await.unwrap().status(), 200);
        let seen = &h.fake.http_headers.lock().unwrap()[0];
        assert_eq!(seen.get_all("anthropic-beta").iter().count(), 1);
        let mut betas: Vec<_> = seen["anthropic-beta"].to_str().unwrap().split(',').collect();
        betas.sort_unstable();
        assert_eq!(betas, ["a", "b", "c", "oauth-2025-04-20"], "sent {sent:?}");
    }
}

#[tokio::test]
async fn an_unreadable_request_body_is_not_called_too_large() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", h.port)).await.unwrap();
    let request = format!(
        "POST /v1/responses HTTP/1.1\r\nhost: 127.0.0.1:{}\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{{}}\r\nnot-a-size\r\n",
        h.port
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert!(answer.contains("could not read the request body"), "{answer}");
    assert_eq!(h.hits_for("at-c"), 0);
}

#[tokio::test]
async fn passes_compressed_bytes_through_unchanged() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let payload: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    h.reply(
        "at-a",
        Reply::Raw(
            vec![
                ("content-encoding", "gzip".into()),
                ("content-type", "text/event-stream".into()),
            ],
            payload.clone(),
        ),
    );
    let client = reqwest::Client::builder().no_gzip().build().unwrap();
    let r = client
        .post(format!("{}/v1/messages", h.base))
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers().get("content-encoding").unwrap(), "gzip");
    assert_eq!(r.bytes().await.unwrap().to_vec(), payload);

    let plain = client
        .post(format!("{}/v1/messages", h.base))
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .header("accept-encoding", "gzip")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert!(
        plain.headers().get("content-encoding").is_none(),
        "the hub compresses its own pages, never a provider's reply"
    );
    assert_eq!(plain.json::<serde_json::Value>().await.unwrap()["token"], "at-a");
}

#[tokio::test]
async fn quota_rejection_fails_over_and_cools_the_account() {
    for reset_in in [chrono::Duration::hours(2), chrono::Duration::minutes(-1)] {
        let h = Harness::new().await;
        let a = h.add(Provider::Claude, "a").await;
        let b = h.add(Provider::Claude, "b").await;
        let first = if a < b { "at-a" } else { "at-b" };
        let first_id = if a < b { a.clone() } else { b.clone() };
        let second = if a < b { "at-b" } else { "at-a" };
        h.reply(first, quota_429_5h_resetting_in(reset_in));
        let r = h.claude(json!({"model": "claude-sonnet-5-5"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["token"], second);
        assert_eq!(h.app.router.cooldowns(&first_id).len(), 1);

        let r = h.claude(json!({"model": "claude-sonnet-5-5"})).send().await.unwrap();
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(
            v["token"], second,
            "cooled account is skipped when the reset is {reset_in} away"
        );
    }
}

#[tokio::test]
async fn all_accounts_limited_reports_the_soonest_reset() {
    let (soon, late) = (chrono::Duration::minutes(30), chrono::Duration::hours(2));
    for (wait_a, wait_b) in [(soon, late), (late, soon)] {
        let h = Harness::new().await;
        h.add(Provider::Claude, "a").await;
        h.add(Provider::Claude, "b").await;
        h.reply("at-a", quota_429_5h_resetting_in(wait_a));
        h.reply("at-b", quota_429_5h_resetting_in(wait_b));
        for _ in 0..2 {
            let r = h.claude(json!({})).send().await.unwrap();
            assert_eq!(r.status(), 429);
            let retry_after: i64 = r.headers()["retry-after"].to_str().unwrap().parse().unwrap();
            assert!((1790..=1802).contains(&retry_after), "{retry_after}");
            let v: serde_json::Value = r.json().await.unwrap();
            let message = v["error"]["message"].as_str().unwrap();
            assert!(
                message.contains("(reset after 0h 29m") || message.contains("(reset after 0h 30m"),
                "{message}"
            );
            let reset_at = message.split(" resets at ").nth(1).and_then(|r| r.split(' ').next());
            assert!(
                reset_at.is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok()),
                "{message}"
            );
            assert!(
                message.contains("out of quota") && message.ends_with("s)."),
                "{message}"
            );
        }
        assert_eq!(h.hits_for("at-a"), 1);
        assert_eq!(h.hits_for("at-b"), 1);
    }

    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    h.add(Provider::Claude, "b").await;
    h.reply("at-a", quota_429_5h_resetting_in(chrono::Duration::days(30)));
    h.reply("at-b", quota_429_5h_resetting_in(chrono::Duration::days(30)));
    let r = h.claude(json!({})).send().await.unwrap();
    assert_eq!(r.status(), 429);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(
        v["error"]["message"], "limit",
        "with no known pool reset the upstream 429 passes through"
    );
}

#[tokio::test]
async fn a_401_does_not_hide_the_pool_reset_in_either_order() {
    for quota_first in [true, false] {
        let h = Harness::new().await;
        let a = h.add(Provider::Claude, "a").await;
        let b = h.add(Provider::Claude, "b").await;
        let (first, second) = if a < b { ("at-a", "at-b") } else { ("at-b", "at-a") };
        let (quota, revoked) = if quota_first { (first, second) } else { (second, first) };
        h.reply(quota, quota_429_5h_resetting_in(chrono::Duration::minutes(30)));
        h.reply(revoked, Reply::Json(401, vec![], "{}".into()));
        h.fake
            .refresh_replies
            .lock()
            .unwrap()
            .push_back(Reply::Json(503, vec![], "busy".into()));
        let r = h.claude(json!({})).send().await.unwrap();
        assert_eq!(r.status(), 429);
        let v: serde_json::Value = r.json().await.unwrap();
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("(reset after 0h 29m") || message.contains("(reset after 0h 30m"),
            "{message}"
        );
        assert_eq!(h.hits_for(first), 1);
        assert_eq!(h.hits_for(second), 1);
    }
}

#[tokio::test]
async fn server_errors_are_not_replayed() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    h.add(Provider::Claude, "b").await;
    h.reply("at-a", Reply::Json(500, vec![], "{}".into()));
    h.reply("at-b", Reply::Json(500, vec![], "{}".into()));
    let r = h.claude(json!({})).send().await.unwrap();
    assert_eq!(r.status(), 500);
    assert_eq!(h.hits_for("at-a") + h.hits_for("at-b"), 1);
}

#[tokio::test]
async fn unauthorized_refreshes_then_retries_once() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.reply("at-a", Reply::Json(401, vec![], "{}".into()));
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Json(
        200,
        vec![],
        json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 28800}).to_string(),
    ));
    let r = h.claude(json!({})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["token"], "at-new");
    let c = h.app.store.get(&id).unwrap().credentials();
    assert_eq!(c.generation, 2);
    assert_eq!(c.grant.refresh_token, "rt-new");
}

#[tokio::test]
async fn refresh_outcomes() {
    let h = Harness::new().await;
    let refresh = |r: Reply| h.fake.refresh_replies.lock().unwrap().push_back(r);

    let keep = h.add(Provider::Claude, "keep").await;
    refresh(Reply::Json(
        200,
        vec![],
        json!({"access_token": "x", "expires_in": 100}).to_string(),
    ));
    let e = h.app.store.get(&keep).unwrap();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Refreshed);
    assert_eq!(e.credentials().grant.refresh_token, "rt-keep");

    let codex = h.add(Provider::Codex, "cx").await;
    refresh(Reply::Json(
        200,
        vec![],
        json!({"access_token": "x", "expires_in": 100}).to_string(),
    ));
    let e = h.app.store.get(&codex).unwrap();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Unknown);
    let before = h.fake.hits.lock().unwrap().len();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Unknown);
    assert_eq!(
        h.fake.hits.lock().unwrap().len(),
        before,
        "an unknown grant is never posted again"
    );

    let bad = h.add(Provider::Claude, "bad").await;
    refresh(Reply::Json(400, vec![], json!({"error": "invalid_grant"}).to_string()));
    let e = h.app.store.get(&bad).unwrap();
    assert!(matches!(h.app.refresher.refresh(&e).await, RefreshResult::Rejected(_)));
    assert!(e.needs_login().is_some());

    let busy = h.add(Provider::Claude, "busy").await;
    refresh(Reply::Json(429, vec![("retry-after", "1".into())], "{}".into()));
    let e = h.app.store.get(&busy).unwrap();
    assert!(matches!(h.app.refresher.refresh(&e).await, RefreshResult::Waiting(_)));
    assert!(matches!(e.refresh_state(), RefreshState::RetryAt { retries: 1, .. }));

    let down = h.add(Provider::Claude, "down").await;
    refresh(Reply::Json(503, vec![], "busy".into()));
    let e = h.app.store.get(&down).unwrap();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Unknown);
}

#[tokio::test]
async fn login_replaces_an_unknown_refresh() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.fake
        .refresh_replies
        .lock()
        .unwrap()
        .push_back(Reply::Json(503, vec![], "".into()));
    let e = h.app.store.get(&id).unwrap();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Unknown);
    h.add(Provider::Claude, "a").await;
    assert_eq!(e.refresh_state(), RefreshState::Normal);
    assert_eq!(e.credentials().generation, 2);
    let reloaded = conflux::accounts::Store::load(&Paths::under(h.dir.path()).accounts_dir()).unwrap();
    assert_eq!(reloaded.get(&id).unwrap().refresh_state(), RefreshState::Normal);
}

#[tokio::test]
async fn browser_origins_are_rejected_on_proxy_routes() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let r = h
        .claude(json!({}))
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(h.hits_for("at-a"), 0);
}

#[tokio::test]
async fn wrong_host_is_rejected() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let r = h
        .claude(json!({}))
        .header("host", "evil.example:8317")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn non_claude_code_clients_are_rejected() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let r = h
        .http
        .post(format!("{}/v1/messages", h.base))
        .header("user-agent", "curl/8")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(h.hits_for("at-a"), 0);
}

#[tokio::test]
async fn codex_paths_and_account_header() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let r = h
        .http
        .post(format!("{}/v1/responses", h.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .json(&json!({"model": "gpt-6.1-sol"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(h.fake.hits.lock().unwrap()[0].0, "/backend-api/codex/responses");

    let r = h
        .http
        .get(format!("{}/v1/models?client_version=0.200.0", h.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(h.fake.hits.lock().unwrap()[1].0, "/backend-api/codex/models");
    let logged = h.app.requests.recent();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].model.as_deref(), Some("gpt-6.1-sol"));
}

#[tokio::test]
async fn codex_usage_limit_fails_over() {
    let limit = |secs: i64| {
        let body = json!({"error": {"type": "usage_limit_reached", "resets_in_seconds": secs}});
        Reply::Json(429, vec![], body.to_string())
    };
    for (secs_1, secs_2) in [(600, 3600), (3600, 600)] {
        let h = Harness::new().await;
        h.add(Provider::Codex, "c1").await;
        h.add(Provider::Codex, "c2").await;
        h.reply("at-c1", limit(secs_1));
        h.reply("at-c2", limit(secs_2));
        for _ in 0..2 {
            let r = h
                .http
                .post(format!("{}/v1/responses", h.base))
                .header("user-agent", "codex_cli_rs/0.200.0")
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 429);
            let retry_after: i64 = r.headers()["retry-after"].to_str().unwrap().parse().unwrap();
            assert!((590..=602).contains(&retry_after), "{retry_after}");
            let v: serde_json::Value = r.json().await.unwrap();
            assert_eq!(v["error"]["resets_in_seconds"], retry_after);
            let resets_in = v["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
            assert!((590..=602).contains(&resets_in), "{v}");
        }
        assert_eq!(h.hits_for("at-c1"), 1);
        assert_eq!(h.hits_for("at-c2"), 1);
    }
}

fn grok(h: &Harness, session: &str) -> reqwest::RequestBuilder {
    h.http
        .post(format!("{}/grok/v1/responses", h.base))
        .header("user-agent", "grok-shell/1.0.88 (linux; x86_64)")
        .header("authorization", "Bearer conflux")
        .header("x-grok-session-id", session)
        .json(&json!({"model": "grok-4.7", "stream": true}))
}

#[tokio::test]
async fn grok_requests_use_grok_accounts_and_fail_over_on_quota() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let g1 = h.add(Provider::Grok, "g1").await;
    let g2 = h.add(Provider::Grok, "g2").await;
    let (first, first_id, second, second_id) = if g1 < g2 {
        ("at-g1", g1, "at-g2", g2)
    } else {
        ("at-g2", g2, "at-g1", g1)
    };
    let limit = json!({"error": {"code": "usage_pool_exhausted", "message": "limit", "resets_at": (Utc::now() + chrono::Duration::days(2)).timestamp()}});
    h.reply(first, Reply::Json(429, vec![], limit.to_string()));

    let r = grok(&h, "s1").send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["token"], second);
    let hits = h.fake.hits.lock().unwrap().clone();
    assert!(hits.iter().all(|(path, _)| path == "/grok-api/responses"), "{hits:?}");
    let cooled = h.app.router.cooldowns(&first_id);
    assert_eq!(cooled.len(), 1);
    assert!(cooled[0].until > Utc::now() + chrono::Duration::days(1));

    let r = grok(&h, "s2").send().await.unwrap();
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["token"], second);
    assert_eq!(h.hits_for("at-c"), 0);

    let body = zstd::encode_all(json!({"model": "grok-4.7", "stream": true}).to_string().as_bytes(), 0).unwrap();
    let r = h
        .http
        .post(format!("{}/grok/v1/responses", h.base))
        .header("x-grok-session-id", "s3")
        .header("content-type", "application/json")
        .header("content-encoding", "zstd")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    for path in ["storage", "sessions/s3/turn-deltas", "traces"] {
        let r = h
            .http
            .post(format!("{}/grok/v1/{path}", h.base))
            .json(&json!({"model": "grok-4.7"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
    }
    h.reply(second, Reply::Json(429, vec![], limit.to_string()));
    let r = h
        .http
        .post(format!("{}/grok/v1/traces", h.base))
        .body("telemetry")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    assert!(h.app.router.cooldowns(&second_id).is_empty());
    let until = Utc::now() + chrono::Duration::minutes(5);
    h.app.router.cool(
        &second_id,
        &conflux::router::model_scope("grok-4.7"),
        until,
        "throttled",
    );
    let r = h
        .http
        .post(format!("{}/grok/v1/storage", h.base))
        .json(&json!({"model": "grok-4.7"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let log = h.app.requests.recent();
    let rows: Vec<_> = log.iter().map(|r| (r.model.as_deref(), r.session.as_deref())).collect();
    assert_eq!(
        rows,
        [
            (Some("grok-4.7"), Some("s3")),
            (Some("grok-4.7"), Some("s2")),
            (Some("grok-4.7"), Some("s1")),
            (Some("grok-4.7"), Some("s1")),
        ]
    );
}

#[tokio::test]
async fn grok_device_login_adds_the_account() {
    use base64::Engine;
    let h = Harness::new().await;
    let jwt = |claims: serde_json::Value| {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("x.{payload}.y")
    };
    let code = json!({"device_code": "dc", "user_code": "ABCD-EFGH", "verification_uri": "https://accounts.example/device", "interval": 1});
    h.reply("", Reply::Json(200, vec![], code.to_string()));
    let pending = json!({"error": "authorization_pending"}).to_string();
    let exp = (Utc::now() + chrono::Duration::hours(1)).timestamp();
    let tokens = json!({
        "access_token": jwt(json!({"sub": "user-1", "exp": exp})),
        "refresh_token": "rt-new",
        "id_token": jwt(json!({"email": "g@example.com"})),
    });
    {
        let mut refresh = h.fake.refresh_replies.lock().unwrap();
        refresh.push_back(Reply::Json(400, vec![], pending));
        refresh.push_back(Reply::Json(200, vec![], tokens.to_string()));
    }

    let start: serde_json::Value = h
        .http
        .post(format!("{}/conflux/api/login/grok/start", h.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start["status"]["user_code"], "ABCD-EFGH");
    let id = start["login_id"].as_str().unwrap();
    let mut status = serde_json::Value::Null;
    for _ in 0..100 {
        status = h
            .http
            .get(format!("{}/conflux/api/login/{id}", h.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if status["state"] != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status["state"], "done", "{status}");
    assert_eq!(status["email"], "g@example.com");
    let account = h.app.store.get(status["account"].as_str().unwrap()).unwrap();
    assert_eq!(account.provider, Provider::Grok);
    assert_eq!(account.credentials().grant.refresh_token, "rt-new");
    assert!((account.credentials().grant.expires_at.timestamp() - exp).abs() < 5);
}

#[tokio::test]
async fn dot_segments_cannot_leave_the_provider_path() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = Harness::new().await;
    h.add(Provider::Grok, "g").await;
    h.add(Provider::Codex, "c").await;
    for path in [
        "/grok/v1/../../oauth2/token",
        "/grok/v1/%2E%2e/x",
        "/grok/v1/..\\..\\x",
        "/grok/v1/%2e%2e\\billing",
        "/backend-api/codex/..\\..\\me",
        "/v1/messages\\..\\..\\x",
        "/backend-api/codex/..%2fme",
        "/grok/v1/..%5C..%5Cx",
    ] {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", h.port)).await.unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nconnection: close\r\n\r\n",
            h.port
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 404"), "{path}: {out}");
    }
    assert_eq!(h.fake.hits.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn codex_credits_require_both_permission_and_a_balance() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let account = format!("{}/conflux/api/accounts/{id}", h.base);
    let set_mode = |mode: &str| h.http.patch(&account).json(&json!({"credit_mode": mode})).send();
    let request = || {
        h.http
            .post(format!("{}/v1/responses", h.base))
            .header("user-agent", "codex_cli_rs/0.200.0")
            .json(&json!({}))
            .send()
    };
    let usage = json!({
        "rate_limit": {"primary_window": {"used_percent": 100, "reset_at": Utc::now().timestamp()+3600}},
        "credits": {"has_credits":true, "unlimited":false, "balance":"61.50"}
    });
    h.reply("at-c", Reply::Json(200, vec![], usage.to_string()));
    let view: serde_json::Value = h
        .http
        .post(format!("{account}/usage"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["usage"]["credits"]["balance"], 61.5);
    assert_eq!(request().await.unwrap().status(), 429);
    assert_eq!(set_mode("pool").await.unwrap().status(), 200);
    h.reply(
        "at-c",
        Reply::Json(
            200,
            vec![
                ("x-codex-credits-has-credits", "true".into()),
                ("x-codex-credits-unlimited", "false".into()),
                ("x-codex-credits-balance", "50".into()),
            ],
            "{}".into(),
        ),
    );
    assert_eq!(request().await.unwrap().status(), 200);
    let view: serde_json::Value = h
        .http
        .get(format!("{}/conflux/api/status", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let view = &view["accounts"][0];
    assert_eq!(view["usage"]["credits"]["balance"], 50.0);
    let saved = h.app.usage.export();
    let mut stale = saved.clone();
    stale["snaps"][&id]["credits"]["checked_at"] = json!(Utc::now() - chrono::Duration::hours(1));
    h.app.usage.import(&stale);
    assert_eq!(request().await.unwrap().status(), 429);
    h.app.usage.import(&saved);
    h.add(Provider::Codex, "d").await;
    let response: serde_json::Value = request().await.unwrap().json().await.unwrap();
    assert_eq!(response["token"], "at-d");
    assert_eq!(set_mode("account").await.unwrap().status(), 200);
    let other = json!({"type":"codex.rate_limits","metered_limit_name":"","limit_name":"other","rate_limits":{"primary":{"used_percent":10}}});
    let event = json!({"type":"codex.rate_limits","credits":null});
    h.reply(
        "at-c",
        Reply::Raw(
            vec![("content-type", "text/event-stream".into())],
            format!("data: {other}\n\ndata: {event}\n\n").into_bytes(),
        ),
    );
    assert!(
        request()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("codex.rate_limits")
    );
    assert!(h.app.usage.get(&id).credits.is_none());
    let response: serde_json::Value = request().await.unwrap().json().await.unwrap();
    assert_eq!(response["token"], "at-d");
}

#[tokio::test]
async fn codex_quota_rejection_waits_for_a_top_up_or_a_refill() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let e = h.app.store.get(&id).unwrap();
    e.update_settings(|s| s.credit_mode = conflux::accounts::CreditMode::Account)
        .unwrap();
    let poll = |balance: &str, limits: serde_json::Value| {
        let usage = json!({"credits":{"has_credits":true,"unlimited":false,"balance":balance},"rate_limit":limits});
        h.reply("at-c", Reply::Json(200, vec![], usage.to_string()));
        h.app.usage.poll(&e)
    };
    let request = || {
        h.http
            .post(format!("{}/v1/responses", h.base))
            .header("user-agent", "codex_cli_rs/0.200.0")
            .json(&json!({}))
            .send()
    };
    let full = json!({"primary_window":{"used_percent":100}});
    poll("5", full.clone()).await.unwrap();
    let limit = json!({"error":{"type":"usage_limit_reached","resets_in_seconds":3600}});
    h.reply("at-c", Reply::Json(429, vec![], limit.to_string()));
    assert_eq!(request().await.unwrap().status(), 429);
    poll("5", full.clone()).await.unwrap();
    assert_eq!(request().await.unwrap().status(), 429);
    poll("10", full).await.unwrap();
    assert_eq!(request().await.unwrap().status(), 200);
    poll("0", json!({"secondary_window":{"used_percent":20}}))
        .await
        .unwrap();
    assert_eq!(
        request().await.unwrap().status(),
        200,
        "a missing window with no reset must not block forever"
    );
}

#[tokio::test]
async fn codex_banked_resets_show_in_status_and_refill_on_request() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let usage = |used: f64, banked: u64| {
        let reset = (Utc::now() + chrono::Duration::days(3)).timestamp();
        Reply::Json(
            200,
            vec![],
            json!({
                "rate_limit": {
                    "primary_window": {"used_percent": used, "reset_at": reset, "limit_window_seconds": 18000},
                    "secondary_window": {"used_percent": used, "reset_at": reset, "limit_window_seconds": 604800}
                },
                "rate_limit_reset_credits": {"available_count": banked}
            })
            .to_string(),
        )
    };
    let redeem = |h: &Harness| {
        h.http
            .post(format!("{}/conflux/api/accounts/{id}/reset", h.base))
            .header("content-type", "application/json")
            .body("{}")
            .send()
    };
    h.reply("at-c", usage(100.0, 2));
    conflux::usage::Usage::poll(&h.app.usage, &h.app.store.get(&id).unwrap())
        .await
        .unwrap();
    h.app.router.cool(
        &id,
        conflux::router::ACCOUNT,
        Utc::now() + chrono::Duration::hours(2),
        "Codex usage limit",
    );
    let status: serde_json::Value = h
        .http
        .get(format!("{}/conflux/api/status", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["accounts"][0]["usage"]["reset_credits"], 2);
    h.reply("at-c", Reply::Json(200, vec![], json!({"rate_limit": {}}).to_string()));
    conflux::usage::Usage::poll(&h.app.usage, &h.app.store.get(&id).unwrap())
        .await
        .unwrap();
    assert_eq!(
        h.app.usage.get(&id).reset_credits,
        2,
        "a usage reply without the reset count keeps the last one"
    );

    let credits = |soon: &str| {
        let expires = |hours: i64| (Utc::now() + chrono::Duration::hours(hours)).to_rfc3339();
        let list = json!([
            {"id": "later", "status": "available", "reset_type": "codex_rate_limits", "expires_at": expires(480)},
            {"id": "soon", "status": soon, "reset_type": "codex_rate_limits", "expires_at": expires(24)},
            {"id": "other", "status": "available", "reset_type": "something_else", "expires_at": expires(12)},
            {"id": "lapsed", "status": "available", "reset_type": "codex_rate_limits", "expires_at": expires(-24)},
            {"id": "unsupported", "status": "available", "reset_type": "codex_rate_limits", "is_supported_by_plan": false, "expires_at": expires(6)},
        ]);
        let listed: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["status"] != "gone")
            .collect();
        Reply::Json(200, vec![], json!({ "credits": listed }).to_string())
    };
    let answer = |code: &str| Reply::Json(200, vec![], json!({ "code": code }).to_string());
    let consumed = |h: &Harness| -> Vec<serde_json::Value> {
        let headers = h.fake.http_headers.lock().unwrap().clone();
        let hits = h.fake.hits.lock().unwrap().clone();
        assert!(
            hits.iter()
                .zip(&headers)
                .filter(|((path, _), _)| path.ends_with("/consume"))
                .all(|((_, token), headers)| token == "at-c" && headers["chatgpt-account-id"] == "acct-c")
        );
        h.fake
            .bodies
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with("/consume"))
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    };

    h.reply("at-c", Reply::Json(200, vec![], json!({"credits": []}).to_string()));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::CONFLICT);
    assert!(
        consumed(&h).is_empty(),
        "an account with no reset left sends no consume call"
    );
    assert!(
        h.app.usage.get(&id).is_fresh(Utc::now()),
        "a refused reset whose usage check fails keeps the last reading, so a full account stays skipped"
    );

    h.reply("at-c", credits("available"));
    h.reply("at-c", answer("nothing_to_reset"));
    h.reply("at-c", usage(100.0, 2));
    assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(
        h.app.router.cooldowns(&id).len(),
        1,
        "a refused reset leaves the cooldown"
    );

    h.reply("at-c", credits("available"));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    h.reply("at-c", usage(0.0, 1));
    assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        h.app.usage.get(&id).windows[0].used_pct,
        0.0,
        "a reset with no answer may still have landed, so usage is checked again at once"
    );
    h.reply("at-c", credits("gone"));
    h.reply("at-c", answer("already_redeemed"));
    h.reply("at-c", usage(0.0, 1));
    let r = redeem(&h).await.unwrap();
    assert_eq!(
        r.status(),
        200,
        "a retry after no answer resends the same credit and key, and Codex already applied it"
    );
    let view: serde_json::Value = r.json().await.unwrap();
    assert_eq!(view["usage"]["reset_credits"], 1);
    assert_eq!(view["usage"]["reset_expiries"].as_array().unwrap().len(), 1);
    assert_eq!(view["usage"]["windows"][0]["used_pct"], 0.0);
    assert!(h.app.router.cooldowns(&id).is_empty());

    h.reply("at-c", credits("available"));
    h.reply("at-c", answer("reset"));
    h.reply(
        "at-c",
        Reply::Delayed(Duration::from_millis(300), Box::new(usage(0.0, 0))),
    );
    let consumes_so_far = consumed(&h).len();
    let (first, second) = tokio::join!(redeem(&h), async {
        for _ in 0..1000 {
            if consumed(&h).len() > consumes_so_far {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            consumed(&h).len() > consumes_so_far,
            "the first reset never reached Codex"
        );
        redeem(&h).await
    });
    assert_eq!(first.unwrap().status(), 200);
    let second = second.unwrap();
    assert_eq!(second.status(), StatusCode::CONFLICT);
    assert_eq!(
        second.json::<serde_json::Value>().await.unwrap()["error"],
        "a reset is already running on this account",
        "a second reset is turned away until the first has polled usage and answered"
    );

    h.reply("at-c", credits("available"));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::BAD_GATEWAY);
    for kept in [401, 403, 409, 429] {
        h.reply("at-c", credits("available"));
        h.reply("at-c", Reply::Json(kept, vec![], "{}".into()));
        assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::BAD_GATEWAY);
    }
    h.reply("at-c", Reply::Json(503, vec![], "{}".into()));
    h.reply("at-c", Reply::Json(404, vec![], "{}".into()));
    assert_eq!(
        redeem(&h).await.unwrap().status(),
        StatusCode::BAD_GATEWAY,
        "a failed list still resends the unanswered reset, and Codex refuses it"
    );
    h.reply("at-c", credits("available"));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    assert_eq!(redeem(&h).await.unwrap().status(), StatusCode::BAD_GATEWAY);
    h.reply("at-c", credits("redeemed"));
    h.reply("at-c", usage(0.0, 2));
    assert_eq!(redeem(&h).await.unwrap().status(), 200);

    h.reply("at-c", credits("available"));
    h.reply("at-c", answer("reset"));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    assert_eq!(redeem(&h).await.unwrap().status(), 200);
    assert_eq!(
        h.app.usage.get(&id).reset_credits,
        0,
        "after a reset the old count is not offered again, even when the next usage check fails"
    );

    h.reply("at-c", credits("available"));
    h.reply("at-c", answer("already_redeemed"));
    h.reply("at-c", usage(0.0, 1));
    assert_eq!(
        redeem(&h).await.unwrap().status(),
        200,
        "Codex says already_redeemed when this key's reset went through"
    );

    let asked = consumed(&h);
    assert_eq!(
        asked.len(),
        13,
        "a credit Codex already shows as redeemed is not asked for again"
    );
    assert!(
        asked.iter().all(|b| b["credit_id"] == "soon"),
        "the live reset that expires first goes first"
    );
    let keys: Vec<_> = asked.iter().map(|b| b["redeem_request_id"].clone()).collect();
    assert_eq!(keys[1], keys[2]);
    assert!(
        keys[4..10].iter().all(|k| *k == keys[4]),
        "a 401, 403, 409, or 429 is no answer about the reset, so the key is kept"
    );
    let fresh = [&keys[0], &keys[1], &keys[3], &keys[4], &keys[10], &keys[11], &keys[12]];
    assert!(
        fresh.iter().enumerate().all(|(i, k)| !fresh[..i].contains(k)),
        "a refused reset is forgotten, so the next one gets a new key"
    );

    let claude = h.add(Provider::Claude, "a").await;
    let r = h
        .http
        .post(format!("{}/conflux/api/accounts/{claude}/reset", h.base))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = h
        .http
        .patch(format!("{}/conflux/api/accounts/{claude}", h.base))
        .json(&json!({"auto_reset": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.hits_for("at-a"), 0);
}

#[tokio::test]
async fn dashboard_lists_usable_reset_expiries_even_with_auto_reset_off() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let e = h.app.store.get(&id).unwrap();
    e.update_settings(|s| s.auto_reset = false).unwrap();
    let reply = |v: serde_json::Value| h.reply("at-c", Reply::Json(200, vec![], v.to_string()));
    let usage = |n| reply(json!({"rate_limit_reset_credits":{"available_count":n}}));
    let now = Utc::now().timestamp();
    let soon = chrono::DateTime::from_timestamp(now + 300, 0).unwrap();
    let later = chrono::DateTime::from_timestamp(now + 32400, 0).unwrap();
    usage(3);
    reply(json!({"credits":[
        {"id":"later","status":"available","expires_at":later},
        {"id":"unknown","status":"available"},
        {"id":"used","status":"redeemed","expires_at":now+120},
        {"id":"other","status":"available","reset_type":"other","expires_at":now+120},
        {"id":"lapsed","status":"available","expires_at":now-1},
        {"id":"unsupported","status":"available","is_supported_by_plan":false,"expires_at":now+120},
        {"id":"soon","status":"available","expires_at":soon.timestamp()}
    ]}));
    let poller = tokio::spawn(h.app.usage.clone().run_poller(h.app.store.clone()));
    let dashboard = || async {
        h.http
            .get(format!("{}/conflux/api/dashboard", h.base))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()["accounts"][0]["usage"]
            .clone()
    };
    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = dashboard().await;
            if snap["reset_expiries"].is_array() {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    poller.abort();
    assert_eq!(snapshot["reset_credits"], 3);
    assert_eq!(snapshot["reset_expiries"], json!([soon, later]));
    assert_eq!(h.hits_for("at-c"), 2, "listing an expiring reset must not spend it");
    reply(json!({"credits":[
        {"id":"later","status":"available","expires_at":later},
        {"id":"soon","status":"available","expires_at":soon},
        {"id":"unknown","status":"available"}
    ]}));
    reply(json!({"code":"reset"}));
    usage(3);
    let r = h
        .http
        .post(format!("{}/conflux/api/accounts/{id}/reset", h.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let remaining = dashboard().await;
    assert_eq!(
        remaining["reset_credits"], 2,
        "the first usage reply still counts the spent reset"
    );
    assert_eq!(remaining["reset_expiries"], json!([later]));
    usage(0);
    h.app.usage.poll(&e).await.unwrap();
    assert!(dashboard().await.get("reset_expiries").is_none());
}

#[tokio::test]
async fn codex_poller_uses_expiring_resets_unless_disabled() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let e = h.app.store.get(&id).unwrap();
    let check = || h.app.usage.clone().check_expiring_reset(h.app.store.clone(), e.clone());
    let account = format!("{}/conflux/api/accounts/{id}", h.base);
    let patch = |body| h.http.patch(&account).json(&body).send();
    let reply = |body: serde_json::Value| Reply::Json(200, vec![], body.to_string());
    let expires = |minutes| (Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339();
    let credits = |minutes| {
        reply(json!({"credits":[
            {"id":"later","status":"available","expires_at":expires(60)},
            {"id":"unknown","status":"available","expires_at":"unknown"},
            {"id":"expired","status":"available","expires_at":expires(-1)},
            {"id":"unsupported","status":"available","is_supported_by_plan":false,"expires_at":expires(1)},
            {"id":"first","status":"available","expires_at":expires(minutes)}
        ]}))
    };
    let usage = |count| reply(json!({"rate_limit_reset_credits":{"available_count":count}}));

    assert_eq!(patch(json!({"enabled": false})).await.unwrap().status(), 200);
    check().await;
    assert_eq!(h.hits_for("at-c"), 0);

    let wait_for_count = async |count| {
        tokio::time::timeout(Duration::from_secs(5), async {
            while h.app.usage.get(&id).reset_credits != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    };
    h.reply("at-c", credits(8));
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    h.reply("at-c", usage(2));
    assert_eq!(patch(json!({"enabled": true})).await.unwrap().status(), 200);
    wait_for_count(2).await;
    let after_failure = h.hits_for("at-c");
    h.reply("at-c", credits(11));
    check().await;
    assert_eq!(
        h.hits_for("at-c"),
        after_failure + 1,
        "even a retry needs a confirmed expiry"
    );
    let expiries = h.app.usage.get(&id).reset_expiries;
    assert_eq!(expiries.len(), 2);
    assert!(expiries[0] < expiries[1]);

    h.reply("at-c", usage(2));
    h.reply("at-c", credits(7));
    h.reply("at-c", reply(json!({"code":"reset"})));
    h.reply("at-c", usage(1));
    let poller = tokio::spawn(h.app.usage.clone().run_poller(h.app.store.clone()));
    wait_for_count(1).await;
    poller.abort();
    let consumed = || -> Vec<serde_json::Value> {
        h.fake
            .bodies
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with("/consume"))
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    };
    let requests = consumed();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["credit_id"], "first");
    assert_eq!(requests[0], requests[1]);

    h.reply(
        "at-c",
        reply(json!({"credits":[{"id":"lost","status":"available","expires_at":expires(3)}]})),
    );
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    h.reply("at-c", usage(2));
    let failed = tokio::spawn(check());
    wait_for_count(2).await;
    failed.abort();
    h.reply("at-c", credits(45));
    h.reply("at-c", reply(json!({"code":"reset"})));
    h.reply("at-c", usage(1));
    let manual = || h.http.post(format!("{account}/reset")).json(&json!({})).send();
    assert_eq!(manual().await.unwrap().status(), 200);
    let requests = consumed();
    assert_eq!(requests[2]["credit_id"], "lost");
    assert_eq!(
        requests[3]["credit_id"], "first",
        "a lost auto reply cannot hijack a later manual reset"
    );

    let next = reply(json!({"credits":[
        {"id":"lost","status":"redeemed"},
        {"id":"next","status":"available","expires_at":expires(4)}
    ]}));
    h.reply("at-c", next.clone());
    h.reply("at-c", usage(2));
    check().await;
    assert_eq!(consumed().len(), 4, "confirming a reset must not spend another one");
    assert_eq!(
        h.app.usage.get(&id).reset_credits,
        2,
        "a confirmed redemption refreshes usage"
    );

    h.reply("at-c", next.clone());
    h.reply("at-c", Reply::Json(502, vec![], "{}".into()));
    h.reply("at-c", usage(1));
    assert_eq!(manual().await.unwrap().status(), 502);
    h.reply("at-c", next);
    h.reply("at-c", reply(json!({"code":"reset"})));
    h.reply("at-c", usage(0));
    check().await;
    h.reply(
        "at-c",
        reply(json!({"credits":[{"id":"last","status":"available","expires_at":expires(45)}]})),
    );
    h.reply("at-c", reply(json!({"code":"reset"})));
    h.reply("at-c", usage(0));
    assert_eq!(manual().await.unwrap().status(), 200);
    let requests = consumed();
    assert_eq!(
        requests[4], requests[5],
        "the automatic retry must finish the same manual reset"
    );
    assert_eq!(
        requests[6]["credit_id"], "last",
        "the completed manual request must not be replayed"
    );

    let before = h.hits_for("at-c");
    h.reply("at-c", Reply::Delayed(Duration::from_millis(250), Box::new(credits(5))));
    let ((), off) = tokio::join!(check(), async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while h.hits_for("at-c") == before {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        patch(json!({"auto_reset": false})).await.unwrap()
    });
    assert_eq!(off.status(), 200);
    check().await;
    assert_eq!(
        h.hits_for("at-c"),
        before + 1,
        "turning it off during the list prevents the spend"
    );
}

#[tokio::test]
async fn grok_prepaid_credits_are_separate_from_included_and_on_demand_usage() {
    let h = Harness::new().await;
    let id = h.add(Provider::Grok, "g").await;
    let e = h.app.store.get(&id).unwrap();
    let account = format!("{}/conflux/api/accounts/{id}", h.base);
    let mode = |m: &str| h.http.patch(&account).json(&json!({"credit_mode":m})).send();
    let poll = |config: serde_json::Value| {
        h.reply("at-g", Reply::Json(200, vec![], json!({"config":config}).to_string()));
        h.app.usage.poll(&e)
    };
    let full = json!({"currentPeriod":{"end":(Utc::now()+chrono::Duration::days(1)).to_rfc3339()},
        "creditUsagePercent":100,"prepaidBalance":{"val":1446}});
    poll(full.clone()).await.unwrap();
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 429);
    let response = mode("pool").await.unwrap();
    assert_eq!(response.status(), 200);
    let view: serde_json::Value = response.json().await.unwrap();
    assert_eq!(view["usage"]["credits"]["balance"], 14.46);
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 200);
    poll(json!({"prepaidBalance":{}})).await.unwrap();
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 429);
    poll(json!({"onDemandCap":{"val":5000}})).await.unwrap_err();
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 429);
    poll(full.clone()).await.unwrap();
    let limit = json!({"error":{"code":"usage_pool_exhausted","resets_in_seconds":3600}});
    h.reply("at-g", Reply::Json(429, vec![], limit.to_string()));
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 429);
    poll(full).await.unwrap();
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 429);
    poll(json!({"prepaidBalance":{"val":"1550"}})).await.unwrap();
    assert_eq!(mode("account").await.unwrap().status(), 200);
    assert_eq!(grok(&h, "s").send().await.unwrap().status(), 200);
    h.add(Provider::Grok, "spare").await;
    let routed = || async {
        grok(&h, "s")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    assert_eq!(routed().await["token"], "at-g");
    assert_eq!(mode("pool").await.unwrap().status(), 200);
    assert_eq!(routed().await["token"], "at-spare");
}

#[tokio::test]
async fn grok_usage_polls_and_refreshes_against_xai() {
    let h = Harness::new().await;
    let id = h.add(Provider::Grok, "g").await;
    let end = Utc::now() + chrono::Duration::days(3);
    let billing = json!({"config": {
        "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": (end - chrono::Duration::days(7)).to_rfc3339(), "end": end.to_rfc3339()},
        "creditUsagePercent": 42.0
    }});
    h.reply("at-g", Reply::Json(200, vec![], billing.to_string()));
    let r = h
        .http
        .post(format!("{}/conflux/api/accounts/{id}/usage", h.base))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let snap = h.app.usage.get(&id);
    let w = snap.longest().unwrap();
    assert_eq!(w.used_pct, 42.0);
    h.reply("at-g", Reply::Json(200, vec![], json!({"config": {}}).to_string()));
    assert!(h.app.usage.poll(&h.app.store.get(&id).unwrap()).await.is_err());
    assert_eq!(
        h.app.usage.get(&id).longest().unwrap().used_pct,
        42.0,
        "a billing reading with no usage keeps the last known window"
    );

    let empty = h.add(Provider::Grok, "empty").await;
    let until = Utc::now() + chrono::Duration::hours(3);
    h.app
        .router
        .cool(&empty, conflux::router::ACCOUNT, until, "Grok usage limit");
    h.reply("at-empty", Reply::Json(200, vec![], json!({"config": {}}).to_string()));
    assert!(h.app.usage.poll(&h.app.store.get(&empty).unwrap()).await.is_err());
    assert_eq!(
        h.app.router.cooldowns(&empty).len(),
        1,
        "a billing reading with no credit window shows no room, so the cooldown stays"
    );
    assert_eq!(w.duration_secs, Some(7 * 86400));
    assert_eq!(w.resets_at.unwrap().timestamp(), end.timestamp());
    assert!(
        h.fake
            .hits
            .lock()
            .unwrap()
            .iter()
            .any(|(path, token)| path == "/grok-api/billing" && token == "at-g")
    );

    let throttled = h.add(Provider::Grok, "throttled").await;
    h.fake
        .refresh_replies
        .lock()
        .unwrap()
        .push_back(Reply::Json(429, vec![("retry-after", "1".into())], "{}".into()));
    let t = h.app.store.get(&throttled).unwrap();
    assert!(matches!(h.app.refresher.refresh(&t).await, RefreshResult::Waiting(_)));
    assert!(
        matches!(t.refresh_state(), RefreshState::RetryAt { .. }),
        "a throttled refresh tries again"
    );

    use base64::Engine;
    let exp = (Utc::now() + chrono::Duration::hours(6)).timestamp();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json!({"sub": "g", "exp": exp}).to_string());
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Json(
        200,
        vec![],
        json!({"access_token": format!("x.{payload}.y"), "refresh_token": "rt-g2"}).to_string(),
    ));

    let e = h.app.store.get(&id).unwrap();
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Refreshed);
    assert_eq!(e.credentials().grant.refresh_token, "rt-g2");
    assert!(
        (e.credentials().grant.expires_at.timestamp() - exp).abs() < 5,
        "a refresh with no expires_in takes the token's own expiry"
    );
    assert!(
        h.fake
            .hits
            .lock()
            .unwrap()
            .iter()
            .any(|(path, _)| path == "/xai/oauth2/token")
    );
}

fn muse(h: &Harness, path: &str) -> reqwest::RequestBuilder {
    h.http
        .post(format!("{}{path}", h.base))
        .header("user-agent", "muse-build/1.4.23 (non-interactive; linux-x86_64)")
        .header("x-tbh-session-id", "s1")
        .json(&json!({"model": "muse-wonder-1.0", "stream": true}))
}

#[tokio::test]
async fn muse_requests_route_report_quota_and_fail_over() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let m1 = h.add(Provider::Muse, "m1").await;
    let m2 = h.add(Provider::Muse, "m2").await;
    let (first, first_id, second, second_id) = if m1 < m2 {
        ("at-m1", m1, "at-m2", m2)
    } else {
        ("at-m2", m2, "at-m1", m1)
    };
    let resets = (Utc::now() + chrono::Duration::hours(3)).timestamp();
    let limit =
        json!({"error": {"code": "tier_limit", "type": "rate_limit_error", "message": "limit", "resets_at": resets}});
    h.reply(first, Reply::Json(429, vec![], limit.to_string()));
    let usage = json!({"type": "response.subscription_usage", "subscription": {
        "window": {"used_percent": 30, "resets_at": resets, "window_duration_mins": 300},
        "weekly": {"used_percent": 60, "resets_at": resets + 86400}
    }});
    h.reply(
        second,
        Reply::Raw(
            vec![("content-type", "text/event-stream".into())],
            format!("event: response.subscription_usage\ndata: {usage}\n\n").into_bytes(),
        ),
    );

    let r = muse(&h, "/muse/v1/responses").send().await.unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let cooled = h.app.router.cooldowns(&first_id);
    assert_eq!(cooled.len(), 1);
    assert_eq!(cooled[0].until.timestamp(), resets);
    let snap = h.app.usage.get(&second_id);
    let weekly = snap.longest().unwrap();
    assert_eq!((weekly.key.as_str(), weekly.used_pct), ("weekly", 60.0));

    let r = h
        .http
        .get(format!("{}/muse-code/models", h.base))
        .header("x-tbh-session-id", "s1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    for path in [
        "muse-code/key",
        "muse-code/key/",
        "muse-code/%6Bey",
        "muse-code//key",
        "muse-code/Key",
        "muse/v1/files",
        "muse/v1/",
    ] {
        let r = h.http.post(format!("{}/{path}", h.base)).send().await.unwrap();
        assert_eq!(
            r.status(),
            404,
            "the pooled key never reaches the mint endpoint: {path}"
        );
    }
    let hits = h.fake.hits.lock().unwrap().clone();
    let paths: Vec<_> = hits.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    assert_eq!(
        paths,
        [
            ("/meta/v1/responses", first),
            ("/meta/v1/responses", second),
            ("/meta/muse-code/models", second)
        ]
    );
    for path in ["search", "browser_open", "feedback/v2"] {
        let r = h
            .http
            .post(format!("{}/muse-code/{path}", h.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
    }
    assert_eq!(h.app.requests.recent().len(), 2);
}

#[tokio::test]
async fn muse_device_login_mints_the_key_and_retries_a_failed_mint() {
    let h = Harness::new().await;
    let code = json!({"device_code": "dc", "user_code": "WXYZ-1234", "verification_uri": "https://auth.example/device", "interval": 1});
    h.reply("", Reply::Json(200, vec![], code.to_string()));
    h.reply(
        "",
        Reply::Json(400, vec![], json!({"error": "authorization_pending"}).to_string()),
    );
    h.reply(
        "",
        Reply::Json(200, vec![], json!({"access_token": "dca-oauth"}).to_string()),
    );
    h.reply("dca-oauth", Reply::Json(503, vec![], "busy".into()));
    let key = json!({"api_key": "LLM|1|k", "user_email": "M@example.com", "subs_tier_name": "Power"});
    h.reply("dca-oauth", Reply::Json(200, vec![], key.to_string()));

    let start: serde_json::Value = h
        .http
        .post(format!("{}/conflux/api/login/muse/start", h.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start["status"]["user_code"], "WXYZ-1234");
    let id = start["login_id"].as_str().unwrap();
    let mut status = serde_json::Value::Null;
    for _ in 0..100 {
        status = h
            .http
            .get(format!("{}/conflux/api/login/{id}", h.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if status["state"] != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status["state"], "done", "{status}");
    let account = h.app.store.get(status["account"].as_str().unwrap()).unwrap();
    let c = account.credentials();
    assert_eq!(account.provider, Provider::Muse);
    assert_eq!(
        (c.grant.access_token.as_str(), c.grant.refresh_token.as_str()),
        ("LLM|1|k", "dca-oauth")
    );
    assert_eq!(
        (c.identity.as_str(), c.plan.as_deref()),
        ("m@example.com", Some("Power"))
    );
}

#[tokio::test]
async fn muse_polls_and_refreshes_by_minting_its_key() {
    let h = Harness::new().await;
    let id = h.add(Provider::Muse, "m").await;
    let key = |api_key: &str| {
        json!({"api_key": api_key, "subs_usage": {
            "window": {"used_percent": 12, "resets_at": 1900000000, "window_duration_mins": 300},
            "weekly": {"used_percent": 34, "resets_at": 1900500000}
        }})
        .to_string()
    };
    h.reply("rt-m", Reply::Json(200, vec![], key("at-m")));
    let e = h.app.store.get(&id).unwrap();
    h.app.usage.poll(&e).await.unwrap();
    assert_eq!(h.app.usage.get(&id).longest().unwrap().used_pct, 34.0);
    h.reply("rt-m", Reply::Json(200, vec![], json!({"api_key": "at-m"}).to_string()));
    assert!(h.app.usage.poll(&e).await.is_err());
    assert_eq!(h.app.usage.get(&id).longest().unwrap().used_pct, 34.0);

    h.reply("rt-m", Reply::Json(200, vec![], key("at-m-new")));
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Refreshed);
    let c = e.credentials();
    assert_eq!(
        (c.grant.access_token.as_str(), c.grant.refresh_token.as_str()),
        ("at-m-new", "rt-m")
    );

    h.reply("rt-m", Reply::Json(503, vec![], "busy".into()));
    assert!(matches!(h.app.refresher.refresh(&e).await, RefreshResult::Waiting(_)));
    assert!(e.needs_login().is_none());
    let slow = h.add(Provider::Muse, "slow").await;
    h.reply(
        "rt-slow",
        Reply::Json(429, vec![("retry-after", "3600".into())], "{}".into()),
    );
    let throttled = h.app.store.get(&slow).unwrap();
    match h.app.refresher.refresh(&throttled).await {
        RefreshResult::Waiting(at) => assert!(at > Utc::now() + chrono::Duration::minutes(59)),
        other => panic!("{other:?}"),
    }
    let mints = h.hits_for("rt-slow");
    h.app.usage.poll(&throttled).await.unwrap();
    assert_eq!(
        h.hits_for("rt-slow"),
        mints,
        "the poll waits out the mint's Retry-After"
    );

    let fresh = h.add(Provider::Muse, "fresh").await;
    h.app
        .usage
        .observe_headers(&fresh, Provider::Muse, &http::HeaderMap::new());
    let until = Utc::now() + chrono::Duration::hours(3);
    h.app
        .router
        .cool(&fresh, conflux::router::ACCOUNT, until, "Muse usage limit");
    h.reply(
        "rt-fresh",
        Reply::Json(200, vec![], json!({"api_key": "at-fresh"}).to_string()),
    );
    assert!(h.app.usage.poll(&h.app.store.get(&fresh).unwrap()).await.is_err());
    assert!(
        h.app.usage.get(&fresh).updated_at.is_some(),
        "a mint with no usage still counts as a poll, so it is not repeated every minute"
    );
    assert_eq!(
        h.app.router.cooldowns(&fresh).len(),
        1,
        "a mint with no usage shows no room, so the cooldown stays"
    );

    let polled = h.add(Provider::Muse, "polled").await;
    h.app
        .store
        .get(&polled)
        .unwrap()
        .set_refresh_state(RefreshState::Unknown);
    h.reply(
        "rt-polled",
        Reply::Json(429, vec![("retry-after", "3600".into())], "{}".into()),
    );
    let polled = h.app.store.get(&polled).unwrap();
    assert!(h.app.usage.poll(&polled).await.is_err());
    h.app.usage.poll(&polled).await.unwrap();
    assert_eq!(
        h.hits_for("rt-polled"),
        1,
        "a throttled poll mint waits out its Retry-After"
    );
    let generation = polled.credentials().generation;
    assert!(matches!(
        h.app.refresher.refresh_rejected(&polled, generation).await,
        RefreshResult::Waiting(_)
    ));
    assert_eq!(
        h.hits_for("rt-polled"),
        1,
        "a refresh after a 401 also waits out the mint's Retry-After"
    );
    let reloaded = conflux::accounts::Store::load(&Paths::under(h.dir.path()).accounts_dir()).unwrap();
    assert!(
        matches!(
            reloaded.get(&polled.id).unwrap().refresh_state(),
            RefreshState::RetryAt { .. }
        ),
        "the poll's backoff survives a restart"
    );
    assert!(
        matches!(polled.refresh_state(), RefreshState::RetryAt { at, .. } if at > Utc::now() + chrono::Duration::minutes(59))
    );

    let interrupted = e.credentials().generation + 1;
    e.journal.write_claim(interrupted).unwrap();
    e.journal
        .write_receipt(interrupted, &conflux::accounts::Receipt::Unknown)
        .unwrap();
    let reloaded = conflux::accounts::Store::load(&Paths::under(h.dir.path()).accounts_dir()).unwrap();
    let after_crash = reloaded.get(&id).unwrap();
    assert_eq!(after_crash.refresh_state(), RefreshState::Unknown);
    assert!(conflux::refresh::Refresher::due(
        &after_crash,
        Utc::now() + chrono::Duration::days(2)
    ));
    e.set_refresh_state(after_crash.refresh_state());
    h.reply("rt-m", Reply::Json(200, vec![], key("at-m")));
    assert_eq!(h.app.refresher.refresh(&e).await, RefreshResult::Refreshed);

    let gone = h.add(Provider::Muse, "gone").await;
    h.reply(
        "rt-gone",
        Reply::Json(401, vec![], json!({"title": "Authentication Error"}).to_string()),
    );
    let e = h.app.store.get(&gone).unwrap();
    assert!(matches!(h.app.refresher.refresh(&e).await, RefreshResult::Rejected(_)));
    assert!(
        h.fake
            .hits
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| path == "/meta/muse-code/key")
    );
}

#[tokio::test]
async fn client_disconnect_cancels_upstream() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    h.reply("at-a", Reply::Endless);
    let mut r = h.claude(json!({})).send().await.unwrap();
    assert!(r.chunk().await.unwrap().is_some());
    drop(r);
    for _ in 0..40 {
        if h.fake.stream_dropped.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("upstream stream was not dropped after the client went away");
}

#[tokio::test]
async fn a_pinned_session_stays_on_its_account_with_many_requests_open() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    h.add(Provider::Claude, "b").await;
    let mut open = Vec::new();
    for _ in 0..12 {
        h.reply("at-a", Reply::Endless);
        h.reply("at-b", Reply::Endless);
        let r = h
            .claude(json!({}))
            .header("x-claude-code-session-id", "s1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        open.push(r);
    }
    let mut hits = [h.hits_for("at-a"), h.hits_for("at-b")];
    hits.sort_unstable();
    assert_eq!(hits, [0, 12]);
}

#[tokio::test]
async fn no_accounts_message() {
    let h = Harness::new().await;
    let r = h.claude(json!({})).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("conflux login claude"));
}

#[tokio::test]
async fn dashboard_shows_accounts_requests_and_tokens() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let analytics = h.dir.path().join("data/analytics");
    std::fs::create_dir_all(&analytics).unwrap();
    let day_file = |days: i64| {
        let at = chrono::Utc::now() - chrono::Duration::days(days);
        let row = json!({"at": at, "machine": "m", "provider": "claude", "account": "a", "model": "claude-sonnet-5-5",
            "session": null, "usage": {"input": 1, "cache_read": 0, "cache_write": 0, "output": 1}});
        let path = analytics.join(format!("{}.jsonl", at.format("%Y-%m-%d")));
        std::fs::write(&path, format!("{row}\n")).unwrap();
        path
    };
    let (expired, kept) = (day_file(100), day_file(2));
    let ask = |section: &'static str| h.http.get(format!("{}/conflux/api/dashboard{section}", h.base));
    let read = |section: &'static str| async move {
        let fresh = ask(section).send().await.unwrap();
        let tag = fresh.headers()["etag"].clone();
        (fresh.json::<serde_json::Value>().await.unwrap(), tag)
    };
    let dashboard = || async { read("").await.0 };
    let request_log = || async { read("/requests").await.0 };
    let log_after = |cursor: &serde_json::Value| {
        let url = format!(
            "{}/conflux/api/dashboard/requests?after={}",
            h.base,
            cursor.as_str().unwrap()
        );
        let http = h.http.clone();
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let (idle, seen) = read("").await;
    assert!(read("?usage=1").await.0["usage_written_at"].is_null());
    assert!(
        idle["requests"].is_null() && idle["usage_history"].is_null(),
        "the page every client polls leaves out the request log and the quota history"
    );
    let again = ask("").header("if-none-match", &seen).send().await.unwrap();
    assert_eq!(again.status(), 304, "an unchanged dashboard is not sent again");
    assert!(again.bytes().await.unwrap().is_empty());
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,",
        "\"cache_read_input_tokens\":900,\"cache_creation_input_tokens\":20,\"cache_creation\":",
        "{\"ephemeral_5m_input_tokens\":5,\"ephemeral_1h_input_tokens\":15},\"output_tokens\":1,\"speed\":\"fast\"}}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":44}}\n\n"
    );
    let (start, delta) = sse.split_at(sse.find("event: message_delta").unwrap());
    h.reply(
        "at-a",
        Reply::EventsWithPause(start.into(), Duration::from_secs(3), delta.into()),
    );
    let r = h
        .claude(json!({"model": "claude-sonnet-5-5-20261101"}))
        .header("x-conflux-node", "node-one")
        .header("x-claude-code-session-id", "c1")
        .send()
        .await
        .unwrap();
    let mut streaming = serde_json::Value::Null;
    let mut cursor = serde_json::Value::Null;
    for _ in 0..80 {
        let log = request_log().await;
        assert_eq!(log["full"], true);
        (streaming, cursor) = (log["requests"][0].clone(), log["cursor"].clone());
        if streaming["usage"]["cache_read"] == 900 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        streaming["usage"]["cache_read"], 900,
        "input counts show while the response still streams"
    );
    assert_eq!(streaming["streaming"], true);
    assert_eq!(r.text().await.unwrap(), sse);

    let page = h.http.get(format!("{}/", h.base)).send().await.unwrap();
    assert_eq!(page.headers()["cache-control"], "no-cache");
    let page_tag = page.headers()["etag"].clone();
    assert!(page.text().await.unwrap().contains("<title>conflux</title>"));
    let reload = h
        .http
        .get(format!("{}/", h.base))
        .header("if-none-match", &page_tag)
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), 304, "a reload of the same build skips the page");
    assert!(
        reload.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("script-src 'self' 'unsafe-inline';"),
        "the page cannot load scripts from other sites, even after a 304"
    );
    let page_at = |query: &str| h.http.get(format!("{}/{query}", h.base)).send();
    std::fs::create_dir_all(&h.app.paths.config_dir).unwrap();
    std::fs::write(h.app.paths.dashboard_css(), "body { background: rebeccapurple; }").unwrap();
    let styled = page_at("").await.unwrap();
    assert_ne!(
        styled.headers()["etag"],
        page_tag,
        "the hub reads dashboard.css on each load"
    );
    let styled = styled.text().await.unwrap();
    let custom_at = styled.find("rebeccapurple").unwrap();
    assert!(
        styled.find("</style>").unwrap() < custom_at && custom_at < styled.find("</head>").unwrap(),
        "dashboard.css comes after the built-in styles, so it wins"
    );
    std::fs::write(h.app.paths.dashboard_html(), "<p>my own page</p>").unwrap();
    let own = page_at("").await.unwrap();
    assert_eq!(
        own.headers()["content-security-policy"],
        reload.headers()["content-security-policy"],
        "a page of your own gets the same limit on scripts"
    );
    assert_eq!(own.text().await.unwrap(), "<p>my own page</p>");
    let default = page_at("?default").await.unwrap();
    assert_eq!(default.headers()["etag"], page_tag, "?default skips both files");
    std::fs::remove_file(h.app.paths.dashboard_css()).unwrap();
    std::fs::remove_file(h.app.paths.dashboard_html()).unwrap();
    let restored = page_at("").await.unwrap();
    assert_eq!(
        restored.headers()["etag"],
        page_tag,
        "deleting the files restores the built-in page"
    );

    let mut record = serde_json::Value::Null;
    for _ in 0..40 {
        record = request_log().await["requests"][0].clone();
        if record["usage"]["output"] == 44 && record["streaming"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(record["machine"], "node-one");
    assert_eq!(record["streaming"], false);
    assert_eq!(record["usage"]["cache_read"], 900);
    assert_eq!(record["usage"]["cache_write"], 20);
    assert_eq!(record["usage"]["cache_write_1h"], 15);
    assert_eq!(record["usage"]["speed"], "fast");
    assert_eq!(record["usage"]["output"], 44);
    let since_streaming = log_after(&cursor).await;
    assert_eq!(since_streaming["full"], false);
    assert_eq!(
        since_streaming["requests"],
        json!([record]),
        "a page that saw the row streaming gets only that row again once it finishes"
    );
    let quiet = log_after(&since_streaming["cursor"]).await;
    assert_eq!(
        (&quiet["full"], &quiet["requests"]),
        (&json!(false), &json!([])),
        "rows the page already has are not sent again"
    );
    let changed = ask("").header("if-none-match", &seen).send().await.unwrap();
    assert_eq!(changed.status(), 200, "a changed dashboard is sent again");
    let changed: serde_json::Value = changed.json().await.unwrap();
    assert_eq!(changed["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(
        changed["accounts"][0]["cache_hit"], 97,
        "900 of 923 prompt tokens were cache reads"
    );
    assert!(h.fake.http_headers.lock().unwrap()[0].get("x-conflux-node").is_none());
    let since_three_days = chrono::Utc::now() - chrono::Duration::days(3);
    let recorded = || {
        h.app
            .requests
            .ledger()
            .read(since_three_days, chrono::Utc::now())
            .unwrap()
            .len()
    };
    for _ in 0..40 {
        if recorded() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(recorded(), 2);
    assert!(
        !expired.exists(),
        "the first write of a day deletes files past retention"
    );
    assert!(kept.exists());
    assert!(read("?usage=1").await.0["usage_written_at"].is_i64());
    assert!(
        dashboard().await.get("usage_written_at").is_none(),
        "only the Usage view asks when the ledger changed, so a ledger write leaves other pollers' tag alone"
    );

    h.add(Provider::Grok, "g").await;
    let incomplete = json!({"type": "response.incomplete", "response": {"service_tier": "priority", "usage": {
        "input_tokens": 120_000, "input_tokens_details": {"cached_tokens": 100_000}, "output_tokens": 9
    }}});
    h.reply(
        "at-g",
        Reply::Raw(
            vec![("content-type", "text/event-stream".into())],
            format!("event: response.incomplete\ndata: {incomplete}\n\n").into_bytes(),
        ),
    );
    grok(&h, "s1")
        .json(&json!({"model": "grok-4.7-build-20270115", "stream": true}))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let mut usage = Default::default();
    for _ in 0..40 {
        usage = h.app.requests.recent()[0].usage;
        if usage.output == 9 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!((usage.input, usage.cache_read, usage.output), (20_000, 100_000, 9));
    assert_eq!(usage.speed, conflux::requests::Speed::Fast);

    h.reply(
        "at-a",
        Reply::Json(200, vec![], json!({"input_tokens": 950}).to_string()),
    );
    let counted = h
        .http
        .post(format!("{}/v1/messages/count_tokens", h.base))
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .json(&json!({"model": "claude-sonnet-5-5"}))
        .send()
        .await
        .unwrap();
    assert_eq!(counted.status(), 200);
    assert_eq!(h.app.requests.recent().len(), 2, "a token count is not a request");
    h.reply(
        "at-a",
        Reply::Json(
            500,
            vec![],
            json!({"type": "error", "usage": {"input_tokens": 5, "output_tokens": 5}}).to_string(),
        ),
    );
    let failed = h.claude(json!({"model": "claude-sonnet-5-5"})).send().await.unwrap();
    assert_eq!(failed.status(), 500);
    failed.bytes().await.unwrap();

    let grok_bars = |hour: &serde_json::Value| -> u64 {
        hour["minutes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["grok"].as_u64().unwrap_or(0))
            .sum()
    };
    let mut hour = serde_json::Value::Null;
    for _ in 0..40 {
        hour = request_log().await["requests_hour"].clone();
        if hour["failed"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(hour["failed"], 1, "{hour}");
    assert!(
        hour["minutes"].as_array().unwrap().len() < 60,
        "minutes with no requests are left out, so a quiet log stays the same from minute to minute: {hour}"
    );
    let zipped = reqwest::Client::builder()
        .no_gzip()
        .build()
        .unwrap()
        .get(format!("{}/conflux/api/dashboard/requests", h.base))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(zipped.headers()["content-encoding"], "gzip");
    let mut resent = 0;
    for _ in 0..40 {
        let (_, seen) = read("/requests").await;
        let again = ask("/requests").header("if-none-match", &seen).send().await.unwrap();
        resent = again.status().as_u16();
        if resent == 304 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(resent, 304, "a quiet request log is not sent again");
    let (total, grok) = (hour["total"].as_u64().unwrap(), grok_bars(&hour));
    let now = Utc::now();
    let logged = |ago: chrono::Duration| conflux::requests::RequestRecord {
        id: 0,
        at: now - ago,
        machine: "m".into(),
        provider: Provider::Grok,
        account: "g".into(),
        email: None,
        model: None,
        session: None,
        transport: "http".into(),
        status: 200,
        latency_ms: 1,
        usage: Default::default(),
        streaming: false,
        revision: 0,
    };
    h.app.requests.add(logged(chrono::Duration::minutes(90)));
    let mut edge_of_hour = logged(chrono::Duration::seconds(3599));
    edge_of_hour.status = 500;
    h.app.requests.add(edge_of_hour);
    for i in 0..600 {
        h.app.requests.add(logged(chrono::Duration::minutes(30 + i % 20)));
    }
    let v = request_log().await;
    assert_eq!(v["requests"].as_array().unwrap().len(), 500);
    let newest = h.app.requests.add(logged(chrono::Duration::minutes(1))).id;
    let since_full = log_after(&v["cursor"]).await;
    assert_eq!(since_full["full"], false);
    let ids: Vec<_> = since_full["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["id"])
        .collect();
    assert_eq!(
        ids,
        [&json!(newest)],
        "a page polls for the rows added since its last answer"
    );
    let (epoch, revision) = v["cursor"].as_str().unwrap().split_once('.').unwrap();
    let other_hub = json!(format!("{}.{revision}", epoch.parse::<u64>().unwrap().wrapping_add(1)));
    let ahead = json!(format!("{epoch}.{}", revision.parse::<u64>().unwrap() + 10_000));
    for cursor in [other_hub, ahead] {
        let reset = log_after(&cursor).await;
        assert_eq!(
            (&reset["full"], reset["requests"].as_array().unwrap().len()),
            (&json!(true), 500),
            "a cursor from another hub gets the whole log, so the page replaces its rows: {cursor}"
        );
    }
    let hour = &v["requests_hour"];
    let bars: u64 = hour["minutes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m.as_object().unwrap().iter())
        .filter(|(lane, _)| *lane != "minute")
        .map(|(_, n)| n.as_u64().unwrap())
        .sum();
    assert_eq!(
        hour["total"], bars,
        "the stats and the chart cover the same minutes: {hour}"
    );
    assert!(
        hour["total"].as_u64().unwrap() >= total + 600,
        "the hour counts past the 500 rows sent: {hour}"
    );
    assert_eq!(grok_bars(hour), grok + 600, "{hour}");
    let busy_minutes = hour["minutes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["grok"] == 30)
        .count();
    assert_eq!(busy_minutes, 20, "each request lands in its own minute: {hour}");
    assert_eq!(hour["capped"], false, "{hour}");
    for _ in 0..20_000 {
        h.app.requests.add(logged(chrono::Duration::minutes(10)));
    }
    let hour = &request_log().await["requests_hour"];
    assert_eq!(
        (&hour["total"], &hour["capped"]),
        (&json!(20_000), &json!(true)),
        "a full log marks the hour as partial"
    );

    *h.fake.prices.lock().unwrap() = Some(json!({
        "claude-sonnet-5-5": {
            "litellm_provider": "anthropic", "input_cost_per_token": 2e-6, "output_cost_per_token": 1e-5,
            "cache_read_input_token_cost": 1e-7, "cache_creation_input_token_cost": 2.5e-6,
            "cache_creation_input_token_cost_above_1hr": 4e-6, "provider_specific_entry": {"fast": 2}
        },
        "xai/grok-4.7": {
            "litellm_provider": "xai", "input_cost_per_token": 2e-6, "output_cost_per_token": 6e-6, "cache_read_input_token_cost": 5e-7,
            "input_cost_per_token_above_100k_tokens": 4e-6, "output_cost_per_token_above_100k_tokens": 1.2e-5,
            "input_cost_per_token_priority": 6e-6, "output_cost_per_token_priority": 1.8e-5
        },
        "grok-4.7": {"litellm_provider": "xai", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "openrouter/xai/grok-4.7": {"litellm_provider": "openrouter", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "claude-sonnet-5-5-20261101": {"litellm_provider": "bedrock", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "xai/grok-4.7-build": {"litellm_provider": "openai", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "openai/grok-4.7-build": {"litellm_provider": "openai", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "gpt-6.2-sol": {"litellm_provider": "openai", "input_cost_per_token": 2e-6, "output_cost_per_token": 1e-5},
        "muse-spark-1.3": {"litellm_provider": "meta", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0},
        "meta/muse-spark-1.3": {"litellm_provider": "meta", "input_cost_per_token": 1.25e-6, "output_cost_per_token": 4.25e-6}
    }));
    std::fs::create_dir_all(h.dir.path().join("data/prices.json")).unwrap();
    h.app.prices.refresh(&reqwest::Client::new()).await.unwrap();
    let since = (chrono::Utc::now() - chrono::Duration::hours(1)).timestamp();
    let usage_page = |query: &str| {
        let url = format!("{}/conflux/api/usage?buckets={since}{query}", h.base);
        let http = h.http.clone();
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let mut all = serde_json::Value::Null;
    for _ in 0..40 {
        all = usage_page("").await;
        if all["total"]["requests"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let close = |v: &serde_json::Value, want: f64| (v.as_f64().unwrap() - want).abs() < 1e-12;
    let claude_list = 3.0 * 2e-6 + 900.0 * 1e-7 + 5.0 * 2.5e-6 + 15.0 * 4e-6 + 44.0 * 1e-5;
    let grok_cost = 3.0 * (20_000.0 * 4e-6 + 100_000.0 * 4e-6 * 0.25 + 9.0 * 1.2e-5);
    assert_eq!(all["total"]["requests"], 2, "{all}");
    assert_eq!(all["total"]["sessions"], 2, "{all}");
    assert!(
        close(&all["total"]["cost"]["fast"], claude_list + grok_cost * 2.0 / 3.0),
        "{all}"
    );
    assert!(
        close(&all["total"]["cost"]["total"], 2.0 * claude_list + grok_cost),
        "{all}"
    );
    assert_eq!(all["machines"], json!(["hub-under-test", "node-one"]));
    assert!(
        all["prices_fetched_at"].is_string(),
        "prices apply even when saving them fails"
    );
    *h.fake.prices.lock().unwrap() = Some(json!({
        "gpt-6.2-sol": {"litellm_provider": "openai", "input_cost_per_token": 1.0, "output_cost_per_token": 1.0}
    }));
    assert!(
        h.app.prices.refresh(&reqwest::Client::new()).await.is_err(),
        "a much shorter price list does not replace a good one"
    );
    let aged_file = h.dir.path().join("aged-prices.json");
    let mut aged = (*h.app.prices.table()).clone();
    aged.fetched_at = Some(chrono::Utc::now() - chrono::Duration::days(4));
    std::fs::write(&aged_file, serde_json::to_vec(&aged).unwrap()).unwrap();
    let old_prices = conflux::pricing::Prices::new(h.app.ep.prices.clone(), aged_file);
    old_prices.refresh(&reqwest::Client::new()).await.unwrap();
    assert_eq!(
        old_prices.table().models.len(),
        1,
        "an aged table accepts a shorter list"
    );
    let now = chrono::Utc::now().timestamp();
    let many = (0..401).map(|i| (since + i).to_string()).collect::<Vec<_>>().join(",");
    for bad in [
        format!("{},{}", since, since - 60),
        format!("{}", now - 93 * 86400),
        format!("{since},{}", now + 2 * 3600),
        many,
        "soon".into(),
    ] {
        let url = format!("{}/conflux/api/usage?buckets={bad}", h.base);
        assert_eq!(h.http.get(url).send().await.unwrap().status(), 400, "{bad}");
    }
    let models: Vec<_> = all["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].clone())
        .collect();
    assert_eq!(
        models,
        [json!("grok-4.7-build-20270115"), json!("claude-sonnet-5-5-20261101")]
    );
    let node = usage_page("&machine=node-one").await;
    assert_eq!(
        (node["total"]["requests"].clone(), node["total"]["output"].clone()),
        (json!(1), json!(44))
    );
    assert_eq!(
        node["machines"], all["machines"],
        "a machine filter still lists every machine"
    );
    let grok_only = usage_page("&provider=grok").await;
    assert!(close(&grok_only["total"]["cost"]["total"], grok_cost), "{grok_only}");
    let whole = json!({"type": "message", "usage": {"input_tokens": 7, "output_tokens": 3}});
    h.reply("at-a", Reply::Json(200, vec![], whole.to_string()));
    let r = h
        .claude(json!({"model": "claude-sonnet-5-5"}))
        .header("x-claude-code-session-id", "c1")
        .send()
        .await
        .unwrap();
    r.bytes().await.unwrap();
    let mut claude_only = serde_json::Value::Null;
    for _ in 0..40 {
        claude_only = usage_page("&provider=claude").await;
        if claude_only["total"]["requests"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        (
            claude_only["total"]["output"].clone(),
            claude_only["total"]["sessions"].clone()
        ),
        (json!(47), json!(1)),
        "a non-streaming reply is recorded: {claude_only}"
    );
    let earlier = chrono::Utc::now() - chrono::Duration::minutes(90);
    let mut old = h.app.requests.ledger().read(earlier, chrono::Utc::now()).unwrap()[0].clone();
    old.at = earlier;
    old.provider = Provider::Muse;
    h.app.requests.ledger().append(&old);
    let split: serde_json::Value = h
        .http
        .get(format!("{}/conflux/api/usage?buckets={},{since}", h.base, since - 3600))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let slots: Vec<_> = split["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["i"].clone(), b["provider"].clone()))
        .collect();
    assert_eq!(
        slots,
        [
            (json!(0), json!("muse")),
            (json!(1), json!("claude")),
            (json!(1), json!("grok"))
        ],
        "{split}"
    );

    h.add(Provider::Codex, "c").await;
    let muse_account = h.add(Provider::Muse, "m").await;
    let answer = json!({"usage": {"input_tokens": 1000, "output_tokens": 100}}).to_string();
    h.reply("at-c", Reply::Json(200, vec![], answer.clone()));
    h.reply("at-m", Reply::Json(200, vec![], answer));
    h.http
        .post(format!("{}/v1/responses", h.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .json(&json!({"model": "gpt-6.2-sol"}))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    muse(&h, "/muse/v1/responses")
        .json(&json!({"model": "muse-spark-1.3", "stream": true}))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    for (provider, want) in [
        ("codex", 1000.0 * 2e-6 + 100.0 * 1e-5),
        ("muse", 1000.0 * 1.25e-6 + 100.0 * 4.25e-6),
    ] {
        let mut got = serde_json::Value::Null;
        for _ in 0..40 {
            got = usage_page(&format!("&provider={provider}")).await;
            if got["total"]["requests"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(close(&got["total"]["cost"]["total"], want), "{provider}: {got}");
    }
    let removed = h
        .http
        .delete(format!("{}/conflux/api/accounts/{muse_account}", h.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let after = usage_page("&provider=muse").await;
    assert_eq!(
        after["by_account"][0]["email"], "m@example.com",
        "a removed account keeps its label: {after}"
    );

    let status = async || {
        let url = format!("{}/conflux/api/usage?buckets={since}", h.base);
        h.http.get(url).send().await.unwrap().status()
    };
    let today = analytics.join(format!("{}.jsonl", chrono::Utc::now().format("%Y-%m-%d")));
    std::fs::remove_file(&today).unwrap();
    std::fs::create_dir(&today).unwrap();
    assert_eq!(status().await, 500, "a day file that cannot be read is an error");
    std::fs::remove_dir_all(&analytics).unwrap();
    std::fs::write(&analytics, "").unwrap();
    assert_eq!(
        status().await,
        500,
        "unreadable history is an error, not an empty range"
    );
}

#[tokio::test]
async fn requests_over_two_megabytes_pass_through() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let big = "x".repeat(5 * 1024 * 1024);
    let body = json!({"model": "m", "blob": big});
    let r = h.claude(body.clone()).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        h.fake.bodies.lock().unwrap()[0].1.len(),
        body.to_string().len(),
        "the hub forwards the body byte for byte"
    );
}

#[tokio::test]
async fn claude_request_over_128_mb_reaches_the_provider() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let mut body = br#"{"messages":[{"role":"user","content":""#.to_vec();
    body.resize(128_000_001, b'x');
    body.extend_from_slice(br#""}],"model":"m","metadata":{"user_id":"user_session_large"}}"#);
    let body = bytes::Bytes::from(body);
    let r = h.claude(json!({})).body(body.clone()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(h.fake.bodies.lock().unwrap()[0].1 == body);
    let row = &h.app.requests.recent()[0];
    assert_eq!(row.model.as_deref(), Some("m"));
    assert_eq!(row.session.as_deref(), Some("large"));
}

#[tokio::test]
async fn grok_request_over_32_mib_reaches_the_provider() {
    let h = Harness::new().await;
    h.add(Provider::Grok, "g").await;
    let body = bytes::Bytes::from(vec![b'x'; 32 * 1024 * 1024 + 1]);
    let r = grok(&h, "s").body(body.clone()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(h.fake.bodies.lock().unwrap()[0].1 == body);
}

#[tokio::test]
async fn request_over_1_gib_is_rejected_before_the_provider() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let size = 1024 * 1024 * 1024 + 1;
    let chunk = bytes::Bytes::from(vec![b'x'; 1024 * 1024]);
    let chunks = (0..1024)
        .map(move |_| chunk.clone())
        .chain([bytes::Bytes::from_static(b"x")])
        .map(Ok::<_, std::io::Error>);
    let r = h
        .http
        .post(format!("{}/v1/responses", h.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .header("content-length", size)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(chunks)))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let error: serde_json::Value = r.json().await.unwrap();
    assert_eq!(error["error"]["type"], "request_too_large");
    assert!(error["error"]["message"].as_str().unwrap().contains("1 GiB"));
    assert_eq!(h.hits_for("at-c"), 0);
}

#[tokio::test]
async fn tailnet_names_are_allowed_once_tailscale_appears() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let host = format!("hub-box:{}", h.port);
    let r = h.claude(json!({})).header("host", &host).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
    h.app.apply_tailnet(conflux::tailnet::TailnetSelf {
        ips: vec!["100.101.102.103".parse().unwrap()],
        host_name: Some("hub-box".into()),
        dns_name: Some("hub-box.example.ts.net".into()),
        ..Default::default()
    });
    let r = h.claude(json!({})).header("host", &host).send().await.unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn a_disconnecting_client_cannot_cancel_a_refresh() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Delayed(
        Duration::from_millis(300),
        Box::new(Reply::Json(
            200,
            vec![],
            json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 28800}).to_string(),
        )),
    ));
    let e = h.app.store.get(&id).unwrap();
    let (refresher, account) = (h.app.refresher.clone(), e.clone());
    let caller = tokio::spawn(async move { refresher.refresh(&account).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    caller.abort();
    for _ in 0..40 {
        if e.credentials().generation == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(e.credentials().grant.refresh_token, "rt-new");
}

#[tokio::test]
async fn a_second_rejection_of_an_old_token_does_not_refresh_again() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Json(
        200,
        vec![],
        json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 28800}).to_string(),
    ));
    let e = h.app.store.get(&id).unwrap();
    assert_eq!(h.app.refresher.refresh_rejected(&e, 1).await, RefreshResult::Refreshed);
    let hits = h.fake.hits.lock().unwrap().len();
    assert_eq!(h.app.refresher.refresh_rejected(&e, 1).await, RefreshResult::Refreshed);
    assert_eq!(h.fake.hits.lock().unwrap().len(), hits);
}

#[tokio::test]
async fn a_request_admitted_before_a_move_does_not_reach_the_upstream() {
    let h = Harness::new().await;
    h.add(Provider::Claude, "a").await;
    let moving = conflux::hubstate::HubState::Moving {
        id: "x".into(),
        hub: "node-one".into(),
        address: None,
    };
    assert!(
        h.app
            .hub_state
            .compare_and_set(&conflux::hubstate::HubState::Active, moving)
            .unwrap()
    );
    let req = http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("user-agent", "claude-cli/2.1.280 (external, cli)")
        .header("x-app", "cli")
        .body(axum::body::Body::from("{}"))
        .unwrap();
    let r = conflux::proxy::handle(axum::extract::State(h.app.clone()), req).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(h.hits_for("at-a"), 0);
}

#[tokio::test]
async fn a_healthy_poll_clears_the_overage_flag() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "anthropic-ratelimit-unified-representative-claim",
        "overage".parse().unwrap(),
    );
    headers.insert("anthropic-ratelimit-unified-overage-status", "allowed".parse().unwrap());
    h.app.usage.observe_headers(&id, Provider::Claude, &headers);
    assert!(h.app.usage.get(&id).overage_in_use);
    h.reply(
        "at-a",
        Reply::Json(
            200,
            vec![],
            json!({"five_hour": {"utilization": 3.0, "resets_at": "2030-01-01T00:00:00.174582+00:00"}, "seven_day": {"utilization": 9.0}}).to_string(),
        ),
    );
    h.app.usage.poll(&h.app.store.get(&id).unwrap()).await.unwrap();
    assert!(!h.app.usage.get(&id).overage_in_use);
    let polled = h.app.usage.get(&id).windows[0].resets_at;
    let mut headers = http::HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-5h-utilization", "0.03".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-5h-reset", "1893456000".parse().unwrap());
    h.app.usage.observe_headers(&id, Provider::Claude, &headers);
    assert_eq!(
        h.app.usage.get(&id).windows[0].resets_at,
        polled,
        "the usage endpoint's fractional reset and the headers' whole-second reset are the same, so the dashboard's tag holds"
    );
}

#[tokio::test]
async fn usage_history_survives_a_hub_restart() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.reply(
        "at-a",
        Reply::Json(200, vec![], json!({"seven_day": {"utilization": 9.0}}).to_string()),
    );
    h.app.usage.poll(&h.app.store.get(&id).unwrap()).await.unwrap();
    let paths = Paths::under(h.dir.path());
    for _ in 0..100 {
        if paths.usage_history_file().exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let restarted = conflux::app::App::new(
        conflux::config::Config::default(),
        &paths,
        conflux::config::Endpoints::all_at("http://127.0.0.1:1"),
    )
    .unwrap();
    let history = restarted.usage.history();
    assert_eq!(
        history[&id][0].used["seven_day"], 9.0,
        "the restarted hub keeps the usage history: {history:?}"
    );
}

#[tokio::test]
async fn a_removed_account_is_not_refreshed_back_into_existence() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let e = h.app.store.get(&id).unwrap();
    h.app.store.remove(&id).unwrap();
    let hits = h.fake.hits.lock().unwrap().len();
    assert!(matches!(
        h.app.refresher.refresh(&e).await,
        RefreshResult::LocalError(_)
    ));
    assert_eq!(h.fake.hits.lock().unwrap().len(), hits);
    assert!(
        !Paths::under(h.dir.path())
            .accounts_dir()
            .join(format!("{id}.json"))
            .exists()
    );
}

#[tokio::test]
async fn a_gzipped_codex_quota_error_still_cools_until_reset() {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(
        json!({"error": {"type": "usage_limit_reached", "resets_in_seconds": 3600}})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert("content-encoding", "gzip".parse().unwrap());
    let rejection = conflux::proxy::classify_codex_429(&headers, &enc.finish().unwrap(), Some("m"), Utc::now());
    assert!(
        matches!(rejection, conflux::proxy::Rejection::Quota { .. }),
        "{rejection:?}"
    );
}

#[tokio::test]
async fn a_stale_entry_cannot_overwrite_a_new_login() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let stale = h.app.store.get(&id).unwrap();
    h.app.store.remove(&id).unwrap();
    h.add(Provider::Claude, "a").await;
    let hits = h.fake.hits.lock().unwrap().len();
    assert!(matches!(
        h.app.refresher.refresh(&stale).await,
        RefreshResult::LocalError(_)
    ));
    assert_eq!(h.fake.hits.lock().unwrap().len(), hits);
}

#[tokio::test]
async fn rotated_tokens_survive_a_disk_that_cannot_store_them() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let e = h.app.store.get(&id).unwrap();
    let accounts = Paths::under(h.dir.path()).accounts_dir();
    let (account_file, journal) = (
        accounts.join(format!("{id}.json")),
        accounts.join(format!("{id}.journal")),
    );
    let receipt = journal.join("receipt-2");
    let saved = std::fs::read(&account_file).unwrap();
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Delayed(
        Duration::from_secs(1),
        Box::new(Reply::Json(
            200,
            vec![],
            json!({"access_token": "at-new", "refresh_token": "rt-new", "expires_in": 28800}).to_string(),
        )),
    ));
    let (refresher, account) = (h.app.refresher.clone(), e.clone());
    let refresh = tokio::spawn(async move { refresher.refresh(&account).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while h.fake.hits.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let unknown = std::fs::read(&receipt).unwrap();
    for path in [&receipt, &account_file] {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir_all(path.join("full")).unwrap();
    }
    assert_eq!(refresh.await.unwrap(), RefreshResult::Refreshed);
    assert_eq!(e.credentials().grant.refresh_token, "rt-new");
    let v: serde_json::Value = h.claude(json!({})).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["token"], "at-new");

    let hits = h.fake.hits.lock().unwrap().len();
    assert!(matches!(
        h.app.refresher.refresh(&e).await,
        RefreshResult::LocalError(_)
    ));
    assert_eq!(
        h.fake.hits.lock().unwrap().len(),
        hits,
        "a token that is not on disk is not spent"
    );

    for (path, content) in [(&receipt, &unknown), (&account_file, &saved)] {
        std::fs::remove_dir_all(path).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let reloaded = conflux::accounts::Store::load(&accounts).unwrap();
    assert_eq!(
        reloaded.get(&id).unwrap().refresh_state(),
        RefreshState::Unknown,
        "a restart before the save never sends the old token again"
    );
    h.app.refresher.close_gate().await;
    assert!(
        receipt.exists() && journal.join("claim-2").exists(),
        "the claim stays until the next refresh succeeds"
    );
    let reloaded = conflux::accounts::Store::load(&accounts).unwrap();
    let e = reloaded.get(&id).unwrap();
    assert_eq!(e.credentials().grant.refresh_token, "rt-new");
    assert_eq!(e.refresh_state(), RefreshState::Normal);

    let e = h.app.store.get(&id).unwrap();
    let mut newer = e.credentials();
    newer.generation = 3;
    e.apply_unsaved(newer);
    h.app.refresher.open_gate().await;
    let scheduler = tokio::spawn(h.app.refresher.clone().run_scheduler());
    tokio::time::timeout(Duration::from_secs(10), async {
        while e.is_unsaved() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    scheduler.abort();
    let reloaded = conflux::accounts::Store::load(&accounts).unwrap();
    assert_eq!(reloaded.get(&id).unwrap().credentials().generation, 3);
}

#[tokio::test]
async fn a_login_that_waited_for_a_removal_is_listed() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let e = h.app.store.get(&id).unwrap();
    let op = e.op_lock.lock().await;
    let login = h.add(Provider::Claude, "a");
    tokio::pin!(login);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut login)
            .await
            .is_err(),
        "the login waits for the account"
    );
    h.app.store.remove(&id).unwrap();
    drop(op);
    login.await;
    assert_eq!(h.app.store.get(&id).unwrap().credentials().generation, 1);
}

#[tokio::test]
async fn a_failed_usage_check_reports_the_http_status() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.reply("at-a", Reply::Json(503, vec![], "busy".into()));
    let e = h.app.store.get(&id).unwrap();
    let error = h.app.usage.poll(&e).await.unwrap_err().to_string();
    assert!(error.contains("503"), "{error}");
}

async fn start_login(h: &Harness, provider: &str) -> serde_json::Value {
    h.http
        .post(format!("{}/conflux/api/login/{provider}/start", h.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn finished_login(h: &Harness, start: &serde_json::Value) -> serde_json::Value {
    let id = start["login_id"].as_str().unwrap();
    for _ in 0..200 {
        let status: serde_json::Value = h
            .http
            .get(format!("{}/conflux/api/login/{id}", h.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if status["state"] != "pending" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the login is still pending");
}

fn codex_login_code(h: &Harness) {
    let code = json!({"device_auth_id": "da-1", "user_code": "CODE-1234", "interval": "1"});
    h.reply("", Reply::Json(200, vec![], code.to_string()));
}

fn codex_login_approval(h: &Harness) {
    let approval = json!({"authorization_code": "ac-1", "code_verifier": "cv-1"});
    h.reply("", Reply::Json(200, vec![], approval.to_string()));
    let claims = json!({
        "email": "c@example.com",
        "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1", "chatgpt_plan_type": "pro"}
    });
    let payload = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, claims.to_string());
    let tokens = json!({"access_token": "at-new", "refresh_token": "rt-new", "id_token": format!("x.{payload}.y"), "expires_in": 3600});
    let mut replies = h.fake.refresh_replies.lock().unwrap();
    replies.push_back(Reply::Json(200, vec![], tokens.to_string()));
}

#[tokio::test]
async fn codex_device_login_adds_the_account() {
    let h = Harness::new().await;
    codex_login_code(&h);
    h.reply("", Reply::Json(403, vec![], "{}".into()));
    h.reply("", Reply::Json(404, vec![], "{}".into()));
    codex_login_approval(&h);

    let start = start_login(&h, "codex").await;
    assert_eq!(start["status"]["state"], "pending");
    assert_eq!(start["status"]["user_code"], "CODE-1234");
    assert_eq!(start["status"]["verify_url"], "https://auth.openai.com/codex/device");
    let status = finished_login(&h, &start).await;
    assert_eq!(status["state"], "done", "{status}");
    assert_eq!(status["email"], "c@example.com");

    let account = h.app.store.get(status["account"].as_str().unwrap()).unwrap();
    let c = account.credentials();
    assert_eq!(account.provider, Provider::Codex);
    assert_eq!(
        (c.identity.as_str(), c.chatgpt_account_id.as_deref(), c.plan.as_deref()),
        ("acct-1", Some("acct-1"), Some("pro"))
    );
    assert_eq!(
        (c.grant.access_token.as_str(), c.grant.refresh_token.as_str()),
        ("at-new", "rt-new")
    );

    let bodies = h.fake.bodies.lock().unwrap();
    let sent = |path: &str| -> Vec<String> {
        bodies
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
            .collect()
    };
    let polls = sent("/api/accounts/deviceauth/token");
    assert_eq!(polls.len(), 3);
    for poll in polls {
        let poll: serde_json::Value = serde_json::from_str(&poll).unwrap();
        assert_eq!(poll, json!({"device_auth_id": "da-1", "user_code": "CODE-1234"}));
    }
    let exchange = sent("/oauth/token").remove(0);
    assert!(exchange.contains("&code=ac-1&"), "{exchange}");
    assert!(exchange.contains("&code_verifier=cv-1"), "{exchange}");
}

#[tokio::test]
async fn device_logins_survive_failed_polls() {
    let codex = Harness::new().await;
    codex_login_code(&codex);
    codex.reply("", Reply::Json(502, vec![], "bad gateway".into()));
    codex_login_approval(&codex);

    let muse = Harness::new().await;
    let code = json!({"device_code": "dc", "user_code": "WXYZ-1234", "verification_uri": "https://auth.example/device", "interval": 1});
    muse.reply("", Reply::Json(200, vec![], code.to_string()));
    let unreadable = Reply::Raw(vec![("content-encoding", "gzip".into())], b"{}".to_vec());
    muse.reply("", unreadable);
    let approval = json!({"access_token": "dca-oauth"});
    muse.reply("", Reply::Json(200, vec![], approval.to_string()));
    let key = json!({"api_key": "LLM|1|k", "user_email": "m@example.com"});
    muse.reply("dca-oauth", Reply::Json(200, vec![], key.to_string()));

    let codex_start = start_login(&codex, "codex").await;
    let muse_start = start_login(&muse, "muse").await;
    let (codex_status, muse_status) =
        tokio::join!(finished_login(&codex, &codex_start), finished_login(&muse, &muse_start));
    assert_eq!(codex_status["state"], "done", "{codex_status}");
    assert_eq!(muse_status["state"], "done", "{muse_status}");
}

#[tokio::test]
async fn a_denied_device_login_fails_at_once() {
    let h = Harness::new().await;
    let code = json!({"device_code": "dc", "user_code": "WXYZ-1234", "verification_uri": "https://auth.example/device", "interval": 1});
    h.reply("", Reply::Json(200, vec![], code.to_string()));
    h.reply(
        "",
        Reply::Json(400, vec![], json!({"error": "access_denied"}).to_string()),
    );
    let start = start_login(&h, "muse").await;
    let status = finished_login(&h, &start).await;
    assert_eq!(status["state"], "failed", "{status}");
    assert!(status["error"].as_str().unwrap().contains("access_denied"), "{status}");
}

#[tokio::test]
async fn a_failed_claude_paste_can_be_tried_again() {
    let h = Harness::new().await;
    let start = start_login(&h, "claude").await;
    let url = url::Url::parse(start["url"].as_str().unwrap()).unwrap();
    let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1.to_string();
    let finish = async |state: &str| {
        let pasted = format!("http://localhost:54545/callback?code=c1&state={state}");
        let r = h
            .http
            .post(format!("{}/conflux/api/login/claude/finish", h.base))
            .json(&json!({"login_id": start["login_id"], "code": pasted}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let (status, body) = finish("another-login").await;
    assert_eq!(status, 502);
    assert!(body.contains("state mismatch"), "{body}");

    let tokens = json!({"access_token": "at-new", "refresh_token": "rt-new", "account": {"uuid": "u1", "email_address": "a@example.com"}});
    {
        let mut replies = h.fake.refresh_replies.lock().unwrap();
        replies.push_back(Reply::Json(503, vec![], "busy".into()));
        replies.push_back(Reply::Json(200, vec![], tokens.to_string()));
    }
    let (status, body) = finish(&state).await;
    assert_eq!(status, 502);
    assert!(body.contains("busy"), "{body}");
    let (status, body) = finish(&state).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("a@example.com"), "{body}");
    let (status, _) = finish(&state).await;
    assert_eq!(status, 404, "a finished login must not be reusable");
}

#[tokio::test]
async fn a_muse_login_only_waits_when_it_will_try_the_key_again() {
    let failed_mint = async |replies: [Reply; 3]| {
        let h = Harness::new().await;
        let approval = json!({"access_token": "dca-oauth"});
        for r in replies {
            h.reply("dca-oauth", r);
        }
        let started = std::time::Instant::now();
        let http = conflux::oauth::control_client();
        let minted = conflux::oauth::muse_tokens(&http, &h.app.ep, &approval);
        let err = tokio::time::timeout(Duration::from_secs(20), minted)
            .await
            .expect("the login waited although it had already failed")
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 429"), "{err:#}");
        (h.hits_for("dca-oauth"), started.elapsed())
    };
    let busy = |secs: &str| Reply::Json(429, vec![("retry-after", secs.into())], "{}".into());
    let (last, long) = tokio::join!(
        failed_mint([busy("3"), busy("1"), busy("60")]),
        failed_mint([busy("61"), busy("61"), busy("61")]),
    );
    assert_eq!(last.0, 3);
    assert!(last.1 >= Duration::from_secs(5), "{last:?}");
    assert_eq!(long.0, 1, "a wait over a minute must end the login");
}
