mod common;

use std::time::Duration;

use chrono::Utc;
use common::{Harness, Reply, WsScript};
use conflux::accounts::Provider;
use conflux::requests::Speed;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(h: &Harness, extra: &[(&str, &str)]) -> Result<Client, tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", h.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    for (k, v) in extra {
        req.headers_mut()
            .insert(http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req).await.map(|(ws, _)| ws)
}

async fn next_json(ws: &mut Client) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.ok()?? {
            Ok(Message::Text(t)) => return serde_json::from_str(t.as_str()).ok(),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

fn create(model: &str) -> Message {
    Message::Text(
        json!({"type": "response.create", "model": model, "input": []})
            .to_string()
            .into(),
    )
}

#[tokio::test]
async fn relays_frames_with_account_auth_and_beta() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let mut ws = open(&h, &[]).await.unwrap();
    let keyed = |model: &str, key: &str| {
        let frame = json!({"type": "response.create", "model": model, "prompt_cache_key": key, "input": []});
        Message::Text(frame.to_string().into())
    };
    let dashboard_tag = || async {
        let r = h
            .http
            .get(format!("{}/conflux/api/dashboard", h.base))
            .send()
            .await
            .unwrap();
        r.headers()["etag"].clone()
    };
    let nested_key = json!({"type": "response.create", "response": {"model": "gpt-6.1-sol", "prompt_cache_key": "k1"}});
    ws.send(Message::Text(nested_key.to_string().into())).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "codex.rate_limits");
    let done = next_json(&mut ws).await.unwrap();
    assert_eq!(done["response"]["token"], "at-c");
    let mut tags = vec![dashboard_tag().await];

    ws.send(keyed("gpt-6.2-sol", "k2")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["response"]["id"], "resp_at-c_2");
    while next_json(&mut ws).await.unwrap()["type"] != "response.completed" {}
    tags.push(dashboard_tag().await);
    let nested = json!({"type": "response.create", "model": 5, "response": {"model": "gpt-6.2-astra"}});
    ws.send(Message::Binary(nested.to_string().into_bytes().into()))
        .await
        .unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["response"]["id"], "resp_at-c_3");
    while next_json(&mut ws).await.unwrap()["type"] != "response.completed" {}
    tags.push(dashboard_tag().await);
    assert!(
        tags.windows(2).any(|pair| pair[0] == pair[1]),
        "turns that leave the quota alone keep the dashboard's tag, so pollers get a 304: {tags:?}"
    );
    let now = chrono::Utc::now();
    let kept: Vec<_> = h
        .app
        .requests
        .ledger()
        .read(now - chrono::Duration::hours(1), now)
        .unwrap()
        .into_iter()
        .map(|r| (r.model.unwrap_or_default(), r.session.unwrap_or_default()))
        .collect();
    let expected = [("gpt-6.1-sol", "k1"), ("gpt-6.2-sol", "k2"), ("gpt-6.2-astra", "k2")];
    assert_eq!(
        kept,
        expected.map(|(m, k)| (m.to_string(), k.to_string())),
        "every turn on one socket is recorded with its own session"
    );
    let models: Vec<_> = h.app.requests.recent().into_iter().map(|r| r.model).collect();
    assert_eq!(
        models,
        [
            Some("gpt-6.2-astra".into()),
            Some("gpt-6.2-sol".into()),
            Some("gpt-6.1-sol".into())
        ]
    );

    let headers = h.fake.ws_headers.lock().unwrap()[0].clone();
    assert_eq!(
        headers.get("openai-beta").unwrap(),
        conflux::ws::RESPONSES_WEBSOCKETS_BETA
    );
    assert_eq!(headers.get("chatgpt-account-id").unwrap(), "acct-c");
    assert!(headers.get("origin").is_none());

    let snap = h.app.usage.get(&id);
    assert_eq!(snap.windows[0].used_pct, 33.0);
    let report = |after: &'static str| {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-codex-primary-used-percent", http::HeaderValue::from_static("33"));
        headers.insert(
            "x-codex-primary-reset-after-seconds",
            http::HeaderValue::from_static(after),
        );
        h.app.usage.observe_headers(&id, Provider::Codex, &headers);
        h.app.usage.get(&id).windows[0].resets_at.unwrap()
    };
    let known = snap.windows[0].resets_at.unwrap();
    assert_eq!(
        report("101"),
        known,
        "a second of drift in the countdown keeps the known reset"
    );
    assert!(
        report("7200") > known + chrono::Duration::hours(1),
        "a new window replaces it"
    );
    report("0");
    assert!(
        report("5") > chrono::Utc::now(),
        "a reset that already passed gives way to a new one even when they are close"
    );
    assert!(
        report("0") <= chrono::Utc::now(),
        "a reset that is due now replaces a future one even when they are close"
    );

    let mut ws = open(&h, &[("session_id", "s1")]).await.unwrap();
    for key in ["k3", "k4"] {
        ws.send(keyed("gpt-6.2-sol", key)).await.unwrap();
        while next_json(&mut ws).await.unwrap()["type"] != "response.completed" {}
    }
    let now = chrono::Utc::now();
    let rows = h
        .app
        .requests
        .ledger()
        .read(now - chrono::Duration::hours(1), now)
        .unwrap();
    assert_eq!(
        rows.last().unwrap().session.as_deref(),
        Some("s1"),
        "a handshake session header outranks the cache key"
    );
}

#[tokio::test]
async fn keeps_a_client_websocket_beta() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let mut ws = open(&h, &[("openai-beta", "responses_websockets=2099-01-01")])
        .await
        .unwrap();
    ws.send(create("m")).await.unwrap();
    next_json(&mut ws).await.unwrap();
    let headers = h.fake.ws_headers.lock().unwrap()[0].clone();
    assert_eq!(headers.get("openai-beta").unwrap(), "responses_websockets=2099-01-01");
}

#[tokio::test]
async fn open_socket_stops_before_spending_unapproved_or_depleted_credits() {
    for (mode, turns) in [("off", 1), ("account", 2), ("pool", 1)] {
        let h = Harness::new().await;
        let id = h.add(Provider::Codex, "c").await;
        h.http
            .patch(format!("{}/conflux/api/accounts/{id}", h.base))
            .json(&json!({"credit_mode":mode}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        h.ws_script("at-c", WsScript::CreditBalance);
        let mut ws = open(&h, &[]).await.unwrap();
        for _ in 0..turns {
            ws.send(create("gpt-6.1-sol")).await.unwrap();
            assert_eq!(next_json(&mut ws).await.unwrap()["type"], "codex.rate_limits");
            assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.completed");
        }
        if mode == "pool" {
            h.add(Provider::Codex, "d").await;
            ws.send(create("gpt-6.1-sol")).await.unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap();
            assert!(matches!(frame, Some(Ok(Message::Close(_)))));
        } else {
            let next = if mode == "off" {
                Message::Text(json!({"type":"response.append","input":[]}).to_string().into())
            } else {
                create("gpt-6.1-sol")
            };
            ws.send(next).await.unwrap();
            assert_eq!(next_json(&mut ws).await.unwrap()["status"], 429);
        }
    }
}

#[tokio::test]
async fn handshake_quota_rejection_fails_over() {
    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, first_id, second) = if a < b {
        ("at-a", &a, "at-b")
    } else {
        ("at-b", &b, "at-a")
    };
    h.ws_script(first, WsScript::RejectHandshake429(600));
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    next_json(&mut ws).await.unwrap();
    next_json(&mut ws).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["response"]["token"], second);
    assert_eq!(h.app.router.cooldowns(first_id).len(), 1);

    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, first_id, second) = if a < b {
        ("at-a", a, "at-b")
    } else {
        ("at-b", b, "at-a")
    };
    h.app
        .store
        .get(&first_id)
        .unwrap()
        .update_settings(|s| s.credit_mode = conflux::accounts::CreditMode::Pool)
        .unwrap();
    h.ws_script(first, WsScript::CreditsAtHandshake);
    h.ws_script(second, WsScript::RejectHandshake429(600));
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(h.hits_for(second), 1, "try included quota before credits");
    assert_eq!(
        h.hits_for(first),
        2,
        "retry with credits after the other handshake fails"
    );

    for (secs_a, secs_b) in [(600, 3600), (3600, 600)] {
        let h = Harness::new().await;
        h.add(Provider::Codex, "a").await;
        h.add(Provider::Codex, "b").await;
        h.ws_script("at-a", WsScript::RejectHandshake429(secs_a));
        h.ws_script("at-b", WsScript::RejectHandshake429(secs_b));
        let mut ws = open(&h, &[]).await.unwrap();
        ws.send(create("m")).await.unwrap();
        let err = next_json(&mut ws).await.unwrap();
        assert_eq!(err["status"], 429);
        let resets_in = err["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
        assert!((1190..=1201).contains(&resets_in), "{err}");
        assert_eq!(h.fake.ws_headers.lock().unwrap().len(), 2, "both accounts were tried");
    }

    let h = Harness::new().await;
    h.add(Provider::Codex, "a").await;
    h.add(Provider::Codex, "b").await;
    let billing = 8 * 86400;
    h.ws_script("at-a", WsScript::RejectHandshake429(billing));
    h.ws_script("at-b", WsScript::RejectHandshake429(billing));
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    let err = next_json(&mut ws).await.unwrap();
    assert_eq!(
        err["error"]["resets_in_seconds"], billing,
        "with no known pool reset the upstream frame passes through"
    );
}

#[tokio::test]
async fn handshake_401_with_a_failed_refresh_reports_the_401() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "a").await;
    h.ws_script("at-a", WsScript::RejectHandshake401);
    h.fake
        .refresh_replies
        .lock()
        .unwrap()
        .push_back(Reply::Json(503, vec![], "busy".into()));
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    let frame = next_json(&mut ws).await.unwrap();
    assert_eq!(frame["status"], 401);
    assert_eq!(frame["error"]["message"], "token revoked");
}

#[tokio::test]
async fn a_handshake_401_does_not_hide_the_pool_reset_in_either_order() {
    for quota_first in [true, false] {
        let h = Harness::new().await;
        let a = h.add(Provider::Codex, "a").await;
        let b = h.add(Provider::Codex, "b").await;
        let (first, second) = if a < b { ("at-a", "at-b") } else { ("at-b", "at-a") };
        let (quota, revoked) = if quota_first { (first, second) } else { (second, first) };
        h.ws_script(quota, WsScript::RejectHandshake429(600));
        h.ws_script(revoked, WsScript::RejectHandshake401);
        h.fake
            .refresh_replies
            .lock()
            .unwrap()
            .push_back(Reply::Json(503, vec![], "busy".into()));
        let mut ws = open(&h, &[]).await.unwrap();
        ws.send(create("m")).await.unwrap();
        let frame = next_json(&mut ws).await.unwrap();
        assert_eq!(frame["status"], 429, "{frame}");
        let resets_in = frame["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
        assert!((1190..=1201).contains(&resets_in), "{frame}");
        assert_eq!(h.fake.ws_headers.lock().unwrap().len(), 2, "both accounts were tried");
    }
}

#[tokio::test]
async fn a_second_handshake_401_after_a_refresh_moves_to_the_next_account() {
    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, first_id, second) = if a < b {
        ("at-a", &a, "at-b")
    } else {
        ("at-b", &b, "at-a")
    };
    h.ws_script(first, WsScript::RejectHandshake401);
    h.ws_script("renewed", WsScript::RejectHandshake401);
    h.fake.refresh_replies.lock().unwrap().push_back(Reply::Json(
        200,
        vec![],
        json!({"access_token": "renewed", "refresh_token": "next", "expires_in": 3600}).to_string(),
    ));
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    next_json(&mut ws).await.unwrap();
    next_json(&mut ws).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["response"]["token"], second);
    assert_eq!(h.app.router.cooldowns(first_id).len(), 1);
    let sent: Vec<String> = h
        .fake
        .ws_headers
        .lock()
        .unwrap()
        .iter()
        .map(|headers| headers["authorization"].to_str().unwrap().replace("Bearer ", ""))
        .collect();
    assert_eq!(sent, [first, "renewed", second]);
}

#[tokio::test]
async fn quota_error_mid_socket_moves_codex_on_or_says_when_to_resume() {
    async fn finish_turn(ws: &mut Client) {
        ws.send(create("m")).await.unwrap();
        while next_json(ws).await.unwrap()["type"] != "response.completed" {}
    }
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    h.ws_script("at-c", WsScript::Normal);
    h.ws_script("at-c", WsScript::QuotaMidStream);
    let mut idle = open(&h, &[]).await.unwrap();
    finish_turn(&mut idle).await;

    let throttle = json!({"error": {"type": "rate_limit_exceeded"}}).to_string();
    h.reply("at-c", Reply::Json(429, vec![("retry-after", "1".into())], throttle));
    let r = h
        .http
        .post(format!("{}/v1/responses", h.base))
        .header("user-agent", "codex_cli_rs/0.200.0")
        .header("content-encoding", "zstd")
        .body("compressed")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    finish_turn(&mut idle).await;

    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    let err = next_json(&mut ws).await.unwrap();
    assert_eq!(err["status"], 429);
    assert_eq!(err["error"]["type"], "usage_limit_reached");
    assert!(
        (590..=601).contains(&err["error"]["resets_in_seconds"].as_i64().unwrap()),
        "{err}"
    );
    let resets_in = err["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
    assert!((590..=601).contains(&resets_in), "{err}");
    assert!(
        next_json(&mut ws).await.is_none(),
        "socket closes after the quota error"
    );
    assert_eq!(h.app.router.cooldowns(&id).len(), 1);
    let closed = tokio::time::timeout(Duration::from_secs(5), idle.next()).await;
    assert!(
        matches!(closed, Ok(Some(Ok(Message::Close(_))) | None)),
        "an idle socket on the same account closes too"
    );

    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, second) = if a < b { ("at-a", "at-b") } else { ("at-b", "at-a") };
    h.ws_script(first, WsScript::QuotaAfterError);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut ws).await.unwrap()["status"], 500);
    ws.send(create("m")).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
    assert!(
        matches!(closed, Ok(Some(Ok(Message::Close(_))) | None)),
        "another account has room, so the socket closes and Codex retries: {closed:?}"
    );
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    next_json(&mut ws).await.unwrap();
    next_json(&mut ws).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["response"]["token"], second);

    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, sooner) = if a < b { ("at-a", b) } else { ("at-b", a) };
    h.app.router.cool(
        &sooner,
        conflux::router::ACCOUNT,
        Utc::now() + chrono::Duration::seconds(300),
        "Codex usage limit",
    );
    h.ws_script(first, WsScript::QuotaMidStream);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    let err = next_json(&mut ws).await.unwrap();
    let resets_in = err["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
    assert!(
        (290..=301).contains(&resets_in),
        "the other account frees up first: {err}"
    );

    for script in [
        WsScript::QuotaAfterCreated,
        WsScript::QuotaFailedAfterCreated,
        WsScript::QuotaAfterInterrupt,
    ] {
        for room in [true, false] {
            let h = Harness::new().await;
            let a = h.add(Provider::Codex, "a").await;
            let b = h.add(Provider::Codex, "b").await;
            let (first, other) = if a < b { ("at-a", b) } else { ("at-b", a) };
            if !room {
                h.app.router.cool(
                    &other,
                    conflux::router::ACCOUNT,
                    Utc::now() + chrono::Duration::seconds(300),
                    "Codex usage limit",
                );
            }
            h.ws_script(first, script);
            let mut ws = open(&h, &[]).await.unwrap();
            ws.send(create("m")).await.unwrap();
            assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
            if matches!(script, WsScript::QuotaAfterInterrupt) {
                ws.send(Message::Text(json!({"type": "response.interrupt"}).to_string().into()))
                    .await
                    .unwrap();
            }
            let err = next_json(&mut ws).await.unwrap();
            assert_eq!(err["status"], 429, "a started turn ends instead of replaying: {err}");
            let resets_in = err["error"]["resets_at"].as_i64().unwrap() - Utc::now().timestamp();
            assert_eq!(err["error"]["type"], "usage_limit_reached", "{err}");
            let expected = if room { 50..=61 } else { 290..=301 };
            assert!(expected.contains(&resets_in), "room {room}: {err}");
            let closed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
            assert!(matches!(closed, Ok(Some(Ok(Message::Close(_))) | None)), "{closed:?}");
        }
    }

    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    h.ws_script("at-c", WsScript::QuotaAfterFullWindow);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "codex.rate_limits");
    let err = next_json(&mut ws).await.unwrap();
    assert_eq!(
        err["status"], 429,
        "with no known reset a started turn still ends: {err}"
    );
    assert!(err["error"].get("resets_at").is_none(), "{err}");

    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    h.ws_script("at-c", WsScript::QuotaWithFullWindow);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "codex.rate_limits");
    let err = next_json(&mut ws).await.unwrap();
    assert_eq!(
        err["error"]["message"], "limit",
        "with no known reset and nothing streamed the upstream frame passes through"
    );
}

#[tokio::test]
async fn an_account_that_refuses_audio_hands_the_session_to_one_that_accepts_it() {
    async fn turn(h: &Harness, session: &[(&str, &str)]) -> Vec<Value> {
        let mut ws = open(h, session).await.unwrap();
        ws.send(create("m")).await.unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = next_json(&mut ws).await {
            let last = matches!(frame["type"].as_str(), Some("response.completed" | "error"));
            frames.push(frame);
            if last {
                break;
            }
        }
        frames
    }
    let session = [("session_id", "voice")];
    let refusal = common::audio_refusal(Some(400));

    let h = Harness::new().await;
    let a = h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let (first, second) = if a < b { ("at-a", "at-b") } else { ("at-b", "at-a") };
    h.ws_script(first, WsScript::RefuseAudio);
    assert!(
        turn(&h, &session).await.is_empty(),
        "another account may accept the audio, so the socket closes and Codex retries"
    );
    let answered = turn(&h, &session).await;
    assert_eq!(answered.last().unwrap()["response"]["token"], second);
    assert_eq!((h.hits_for(first), h.hits_for(second)), (1, 1));
    assert_eq!(turn(&h, &session).await.last().unwrap()["response"]["token"], second);
    assert_eq!(
        h.hits_for(first),
        1,
        "the session stays on the account that accepted it"
    );

    let h = Harness::new().await;
    h.add(Provider::Codex, "a").await;
    h.add(Provider::Codex, "b").await;
    h.ws_script("at-a", WsScript::RefuseAudio);
    h.ws_script("at-b", WsScript::RefuseAudio);
    assert!(turn(&h, &session).await.is_empty());
    assert_eq!(
        turn(&h, &session).await,
        std::slice::from_ref(&refusal),
        "every account refused, so Codex gets the provider's own error"
    );
    assert_eq!((h.hits_for("at-a"), h.hits_for("at-b")), (1, 1));

    let h = Harness::new().await;
    h.add(Provider::Codex, "a").await;
    h.add(Provider::Codex, "b").await;
    h.ws_script("at-a", WsScript::RefuseAudio);
    h.ws_script("at-b", WsScript::RefuseAudio);
    assert_eq!(
        turn(&h, &[]).await,
        std::slice::from_ref(&refusal),
        "without a session there is nothing to move"
    );

    let h = Harness::new().await;
    h.add(Provider::Codex, "a").await;
    let b = h.add(Provider::Codex, "b").await;
    let usage = json!({
        "rate_limit": {"primary_window": {"used_percent": 100, "reset_at": Utc::now().timestamp() + 3600}},
        "credits": {"has_credits": true, "unlimited": false, "balance": "61.50"}
    });
    let account = format!("{}/conflux/api/accounts/{b}", h.base);
    let fill_b = || async {
        h.reply("at-b", Reply::Json(200, vec![], usage.to_string()));
        let poll = h.http.post(format!("{account}/usage")).json(&json!({}));
        assert_eq!(poll.send().await.unwrap().status(), 200);
    };
    fill_b().await;
    let pool = h.http.patch(&account).json(&json!({"credit_mode": "pool"}));
    assert_eq!(pool.send().await.unwrap().status(), 200);
    for _ in 0..3 {
        h.ws_script("at-a", WsScript::RefuseAudio);
    }
    assert!(turn(&h, &session).await.is_empty());
    for _ in 0..2 {
        assert_eq!(
            turn(&h, &session).await.last().unwrap()["response"]["token"],
            "at-b",
            "the session stays on pool credits while the account with quota refuses it"
        );
    }

    fill_b().await;
    h.ws_script("at-b", WsScript::RefuseAudio);
    assert_eq!(turn(&h, &session).await, std::slice::from_ref(&refusal));
    h.fake.ws_by_token.lock().unwrap().clear();
    assert_eq!(
        turn(&h, &session).await.last().unwrap()["response"]["token"],
        "at-a",
        "once both have refused, the account with quota comes before pool credits again"
    );

    let h = Harness::new().await;
    h.add(Provider::Codex, "only").await;
    h.ws_script("at-only", WsScript::RefuseAudio);
    assert_eq!(turn(&h, &session).await, [refusal]);
}

#[tokio::test]
async fn a_draining_hub_closes_the_socket_only_after_the_turn_ends() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    h.ws_script("at-c", WsScript::SlowTurn);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    h.app.lifecycle.begin_drain();
    assert_eq!(
        next_json(&mut ws).await.unwrap()["type"],
        "response.completed",
        "the running turn finishes"
    );
    assert!(next_json(&mut ws).await.is_none(), "the idle socket closes");
    let now = chrono::Utc::now();
    let rows = h
        .app
        .requests
        .ledger()
        .read(now - chrono::Duration::hours(1), now)
        .unwrap();
    assert_eq!(rows.len(), 1, "a turn that ends during a drain is recorded");
    assert_eq!(rows[0].usage.output, 7);
}

#[tokio::test]
async fn the_row_is_logged_when_the_upstream_starts_answering() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    h.ws_script("at-c", WsScript::SlowTurn);
    let mut ws = open(&h, &[]).await.unwrap();
    let warmup = json!({"type": "response.create", "model": "m", "generate": false});
    ws.send(Message::Text(warmup.to_string().into())).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert!(h.app.requests.recent().is_empty(), "warmups never appear as streaming");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.completed");

    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    let rows = h.app.requests.recent();
    assert_eq!(rows.len(), 1, "the row is logged before the turn ends");
    assert_eq!(rows[0].transport, "ws");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.completed");
    assert_eq!(h.app.requests.recent()[0].usage.output, 7);

    ws.send(Message::Binary(warmup.to_string().into_bytes().into()))
        .await
        .unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.completed");
    assert_eq!(h.app.requests.recent().len(), 1, "a later warmup is also skipped");

    h.ws_script("at-c", WsScript::FailedTurn);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.failed");
    let usage = h.app.requests.recent()[0].usage;
    assert_eq!((usage.input, usage.cache_read, usage.output), (10, 40, 3));
    assert_eq!(usage.speed, Speed::Fast);

    h.ws_script("at-c", WsScript::ErroredTurn);
    let mut errored = open(&h, &[]).await.unwrap();
    errored.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut errored).await.unwrap()["type"], "response.created");
    assert_eq!(next_json(&mut errored).await.unwrap()["type"], "error");
    assert!(
        !h.app.requests.recent()[0].streaming,
        "a turn that ends in an error stops showing as streaming while the socket stays open"
    );
    errored.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut errored).await.unwrap()["type"], "response.completed");
    assert_eq!(
        h.app.requests.recent()[0].usage.output,
        5,
        "a response that completes after an error frame keeps its usage"
    );

    h.ws_script("at-c", WsScript::RestartedTurn);
    let mut restarted = open(&h, &[]).await.unwrap();
    restarted.send(create("m")).await.unwrap();
    for kind in ["response.created", "response.created", "response.completed"] {
        assert_eq!(next_json(&mut restarted).await.unwrap()["type"], kind);
    }
    assert!(
        h.app.requests.recent().iter().all(|r| !r.streaming),
        "a turn replaced by a new response stops showing as streaming"
    );
    let now = chrono::Utc::now();
    let kept: Vec<_> = h
        .app
        .requests
        .ledger()
        .read(now - chrono::Duration::hours(1), now)
        .unwrap()
        .into_iter()
        .map(|r| (r.usage.output, r.usage.speed))
        .collect();
    assert_eq!(kept, [(7, Speed::Standard), (3, Speed::Fast), (5, Speed::Standard)]);

    h.ws_script("at-c", WsScript::CutTurn);
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "response.created");
    assert!(next_json(&mut ws).await.is_none(), "the upstream hangs up mid-turn");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let now = chrono::Utc::now();
    let rows = h
        .app
        .requests
        .ledger()
        .read(now - chrono::Duration::hours(1), now)
        .unwrap();
    assert_eq!(rows.len(), 3, "a turn cut off before it ends records nothing");
    assert!(
        h.app.requests.recent().iter().all(|r| !r.streaming),
        "a cut turn stops showing as streaming"
    );
}

#[tokio::test]
async fn no_accounts_sends_an_error_frame() {
    let h = Harness::new().await;
    let mut ws = open(&h, &[]).await.unwrap();
    ws.send(create("m")).await.unwrap();
    let err = next_json(&mut ws).await.unwrap();
    assert_eq!(err["type"], "error");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("conflux login codex")
    );
}

#[tokio::test]
async fn browser_websocket_is_rejected() {
    let h = Harness::new().await;
    h.add(Provider::Codex, "c").await;
    let r = open(&h, &[("origin", "https://evil.example")]).await;
    assert!(r.is_err());
    assert_eq!(h.hits_for("at-c"), 0);
}
