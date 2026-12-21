mod common;

use chrono::{Duration, Utc};
use common::{Harness, Reply};
use conflux::accounts::Provider;
use conflux::keeprolling::{Attempts, check};
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

fn limits(five_hour: Option<(f64, Duration)>, weekly: f64) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("anthropic-ratelimit-unified-7d-utilization", weekly.to_string()),
        (
            "anthropic-ratelimit-unified-7d-reset",
            (Utc::now() + Duration::days(3)).timestamp().to_string(),
        ),
    ];
    if let Some((used, reset_in)) = five_hour {
        h.push(("anthropic-ratelimit-unified-5h-utilization", used.to_string()));
        h.push((
            "anthropic-ratelimit-unified-5h-reset",
            (Utc::now() + reset_in).timestamp().to_string(),
        ));
    }
    h
}

fn seen(h: &Harness, id: &str, headers: Vec<(&'static str, String)>) {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        map.insert(k, HeaderValue::from_str(&v).unwrap());
    }
    h.app.usage.observe_headers(id, Provider::Claude, &map);
}

async fn tick(h: &Harness) -> usize {
    let before = h.hits_for("at-a");
    check(&h.app, &mut Attempts::new()).await;
    h.hits_for("at-a") - before
}

fn last_ping(h: &Harness) -> (HeaderMap, Value) {
    let headers = h.fake.http_headers.lock().unwrap().last().unwrap().clone();
    let (path, body) = h.fake.bodies.lock().unwrap().last().unwrap().clone();
    assert_eq!(path, "/v1/messages");
    (headers, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn starts_the_next_five_hour_window_after_a_reset() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let codex = h.add(Provider::Codex, "c").await;
    let patch = |id: &str, body: Value| {
        h.http
            .patch(format!("{}/conflux/api/accounts/{id}", h.base))
            .json(&body)
            .send()
    };
    let reset_a_minute_ago = Some((0.4, -Duration::minutes(1)));
    seen(&h, &id, limits(reset_a_minute_ago, 0.3));

    assert_eq!(tick(&h).await, 0, "off by default");
    let r = patch(&codex, json!({"keep_rolling": true})).await.unwrap();
    assert_eq!(r.status(), 400, "only Claude accounts");
    let r = patch(&id, json!({"keep_rolling": true})).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["keep_rolling"], true);

    let proxied = h.claude(json!({"model": "claude-haiku-5-5"})).send().await.unwrap();
    assert_eq!(proxied.status(), 200);
    h.reply(
        "at-a",
        Reply::Json(200, limits(Some((0.01, Duration::hours(5))), 0.3), "{}".into()),
    );
    assert_eq!(tick(&h).await, 1);
    let (headers, body) = last_ping(&h);
    assert_eq!(headers["authorization"], "Bearer at-a");
    assert_eq!(headers["x-app"], "cli");
    assert!(headers["user-agent"].to_str().unwrap().starts_with("claude-cli/"));
    assert!(headers["anthropic-beta"].to_str().unwrap().contains("oauth-2025-04-20"));
    assert_eq!(
        body["model"], "claude-haiku-5-5",
        "uses the Haiku that Claude Code uses"
    );
    assert_eq!(body["max_tokens"], 1);
    let five = h
        .app
        .usage
        .get(&id)
        .windows
        .into_iter()
        .find(|w| w.key == "five_hour")
        .unwrap();
    assert!(five.resets_at.unwrap() > Utc::now() + Duration::hours(4));
    assert_eq!(tick(&h).await, 0, "the new window is running");

    seen(&h, &id, limits(Some((0.2, Duration::seconds(-5))), 0.3));
    assert_eq!(tick(&h).await, 0, "waits a little past the reset");

    seen(&h, &id, limits(reset_a_minute_ago, 0.3));
    h.reply("at-a", Reply::Json(500, vec![], "{}".into()));
    let mut attempts = Attempts::new();
    check(&h.app, &mut attempts).await;
    check(&h.app, &mut attempts).await;
    assert_eq!(h.hits_for("at-a"), 3, "a failure waits before the next try");

    seen(
        &h,
        &id,
        vec![("anthropic-ratelimit-unified-5h-utilization", "0".into())],
    );
    assert_eq!(tick(&h).await, 1, "a window that never started is idle too");

    seen(&h, &id, limits(reset_a_minute_ago, 1.0));
    assert_eq!(tick(&h).await, 0, "never pings at the weekly limit");

    seen(&h, &id, limits(reset_a_minute_ago, 0.3));
    assert_eq!(patch(&id, json!({"enabled": false})).await.unwrap().status(), 200);
    assert_eq!(tick(&h).await, 0, "skips disabled accounts");
    assert_eq!(patch(&id, json!({"enabled": true})).await.unwrap().status(), 200);

    let reset = (Utc::now() + Duration::hours(2)).timestamp().to_string();
    h.reply(
        "at-a",
        Reply::Json(
            429,
            vec![
                ("anthropic-ratelimit-unified-status", "rejected".into()),
                ("anthropic-ratelimit-unified-7d-status", "rejected".into()),
                ("anthropic-ratelimit-unified-7d-reset", reset),
            ],
            "{}".into(),
        ),
    );
    assert_eq!(tick(&h).await, 1);
    assert!(
        h.app.router.blocked_account_wide(&id),
        "a quota answer cools the account"
    );
    assert_eq!(tick(&h).await, 0, "and stops the pings");
}
