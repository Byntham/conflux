mod common;

use chrono::{Duration, Utc};
use common::{Harness, Reply};
use conflux::accounts::Provider;
use conflux::analytics::Row;
use conflux::keeprolling::{State, check};
use conflux::requests::TokenUsage;
use conflux::router;
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

type Headers = Vec<(&'static str, String)>;

fn at(offset: Duration) -> String {
    (Utc::now() + offset).timestamp().to_string()
}

fn claude_limits(five_hour: Option<(f64, Duration)>, weekly: f64) -> Headers {
    let mut h = vec![
        ("anthropic-ratelimit-unified-7d-utilization", weekly.to_string()),
        ("anthropic-ratelimit-unified-7d-reset", at(Duration::days(3))),
    ];
    if let Some((used, reset_in)) = five_hour {
        h.push(("anthropic-ratelimit-unified-5h-utilization", used.to_string()));
        h.push(("anthropic-ratelimit-unified-5h-reset", at(reset_in)));
    }
    h
}

fn codex_limits(used: u32, reset_in: Duration) -> Headers {
    vec![
        ("x-codex-primary-used-percent", used.to_string()),
        ("x-codex-primary-window-minutes", "300".into()),
        ("x-codex-primary-reset-at", at(reset_in)),
        ("x-codex-secondary-used-percent", "10".into()),
        ("x-codex-secondary-window-minutes", "10080".into()),
        ("x-codex-secondary-reset-at", at(Duration::days(3))),
    ]
}

fn seen(h: &Harness, id: &str, provider: Provider, headers: Headers) {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        map.insert(k, HeaderValue::from_str(&v).unwrap());
    }
    h.app.usage.observe_headers(id, provider, &map);
}

fn served(h: &Harness, provider: Provider, account: &str, model: &str) {
    h.app.requests.ledger().append(&Row {
        at: Utc::now(),
        machine: "studio".into(),
        provider,
        account: account.into(),
        email: None,
        model: Some(model.into()),
        session: None,
        usage: TokenUsage {
            output: 5,
            ..TokenUsage::default()
        },
    });
}

async fn tick(h: &Harness, token: &str) -> usize {
    let before = h.hits_for(token);
    check(&h.app, &mut State::default()).await;
    h.hits_for(token) - before
}

fn last_request(h: &Harness) -> (String, HeaderMap, Value) {
    let headers = h.fake.http_headers.lock().unwrap().last().unwrap().clone();
    let (path, body) = h.fake.bodies.lock().unwrap().last().unwrap().clone();
    (path, headers, serde_json::from_slice(&body).unwrap())
}

fn five_hour_reset(h: &Harness, id: &str) -> chrono::DateTime<Utc> {
    let snap = h.app.usage.get(id);
    let w = snap.windows.iter().find(|w| w.duration_secs == Some(5 * 3600)).unwrap();
    w.resets_at.unwrap()
}

async fn turn_on(h: &Harness, id: &str) -> reqwest::Response {
    h.http
        .patch(format!("{}/conflux/api/accounts/{id}", h.base))
        .json(&json!({"keep_rolling": true}))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn claude_starts_the_next_window_after_a_reset() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let grok = h.add(Provider::Grok, "g").await;
    let reset_a_minute_ago = Some((0.4, -Duration::minutes(1)));
    let idle = || seen(&h, &id, Provider::Claude, claude_limits(reset_a_minute_ago, 0.3));
    idle();

    assert_eq!(tick(&h, "at-a").await, 0, "off by default");
    assert_eq!(turn_on(&h, &grok).await.status(), 400, "Grok has no five-hour window");
    let r = turn_on(&h, &id).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["keep_rolling"], true);

    served(&h, Provider::Claude, "claude-other", "claude-haiku-5-5");
    served(&h, Provider::Claude, &id, "claude-sonnet-5-5");
    let started = claude_limits(Some((0.01, Duration::hours(5))), 0.3);
    h.reply("at-a", Reply::Json(200, started, "{}".into()));
    assert_eq!(tick(&h, "at-a").await, 1);
    let (path, headers, body) = last_request(&h);
    assert_eq!(path, "/v1/messages");
    assert_eq!(headers["authorization"], "Bearer at-a");
    assert_eq!(headers["x-app"], "cli");
    assert!(headers["user-agent"].to_str().unwrap().starts_with("claude-cli/"));
    assert!(headers["anthropic-beta"].to_str().unwrap().contains("oauth-2025-04-20"));
    assert_eq!(
        body["model"], "claude-haiku-5-5",
        "uses the Haiku that Claude Code uses"
    );
    assert_eq!(body["max_tokens"], 1);
    assert!(five_hour_reset(&h, &id) > Utc::now() + Duration::hours(4));
    assert_eq!(tick(&h, "at-a").await, 0, "the new window is running");

    seen(
        &h,
        &id,
        Provider::Claude,
        claude_limits(Some((0.2, -Duration::seconds(5))), 0.3),
    );
    assert_eq!(tick(&h, "at-a").await, 0, "waits a little past the reset");

    idle();
    let mut state = State::default();
    check(&h.app, &mut state).await;
    idle();
    check(&h.app, &mut state).await;
    assert_eq!(h.hits_for("at-a"), 2, "a success holds off until the next reset");
    let until = state.next_try(&id).unwrap() - Utc::now();
    assert!(until > Duration::minutes(299), "five hours when no reset was reported");
    idle();
    let hourly = claude_limits(Some((0.01, Duration::hours(4))), 0.3);
    h.reply("at-a", Reply::Json(200, hourly, "{}".into()));
    let mut state = State::default();
    check(&h.app, &mut state).await;
    assert_eq!(
        state.next_try(&id),
        Some(five_hour_reset(&h, &id)),
        "or until the reported reset"
    );
    idle();
    h.reply("at-a", Reply::Json(500, vec![], "{}".into()));
    let mut state = State::default();
    check(&h.app, &mut state).await;
    check(&h.app, &mut state).await;
    assert_eq!(h.hits_for("at-a"), 4, "a failure waits before the next try");
    assert!(state.next_try(&id).unwrap() - Utc::now() <= Duration::minutes(15));

    seen(
        &h,
        &id,
        Provider::Claude,
        vec![("anthropic-ratelimit-unified-5h-utilization", "0".into())],
    );
    assert_eq!(tick(&h, "at-a").await, 1, "a window that never started is idle too");

    idle();
    h.app.usage.invalidate(&id);
    assert_eq!(tick(&h, "at-a").await, 0, "acts only on fresh usage");
    seen(&h, &id, Provider::Claude, claude_limits(reset_a_minute_ago, 1.0));
    assert_eq!(tick(&h, "at-a").await, 0, "never at the weekly limit");

    idle();
    h.app.router.cool(
        &id,
        router::ACCOUNT,
        Utc::now() + Duration::seconds(30),
        router::SHORT_THROTTLE,
    );
    assert_eq!(tick(&h, "at-a").await, 0, "respects a throttle on the whole account");
    h.app.router.clear(&id);

    h.reply("at-a", Reply::Json(429, vec![], "{}".into()));
    assert_eq!(tick(&h, "at-a").await, 1);
    assert!(
        !h.app.router.blocked_account_wide(&id),
        "a Haiku throttle leaves other models alone"
    );
    assert_eq!(
        tick(&h, "at-a").await,
        1,
        "and the next try falls back to another Haiku"
    );
    assert_eq!(last_request(&h).2["model"], "claude-haiku-4-5");
    h.app.router.clear(&id);

    h.reply(
        "at-a",
        Reply::Json(
            429,
            vec![
                ("anthropic-ratelimit-unified-status", "rejected".into()),
                ("anthropic-ratelimit-unified-7d-status", "rejected".into()),
                ("anthropic-ratelimit-unified-7d-reset", at(Duration::hours(2))),
            ],
            "{}".into(),
        ),
    );
    assert_eq!(tick(&h, "at-a").await, 1);
    assert!(h.app.router.blocked_account_wide(&id), "a plan limit cools the account");
    assert_eq!(tick(&h, "at-a").await, 0, "and stops the pings");

    let weekly_only = h.add(Provider::Claude, "b").await;
    assert_eq!(turn_on(&h, &weekly_only).await.status(), 200);
    seen(&h, &weekly_only, Provider::Claude, claude_limits(None, 0.3));
    assert_eq!(tick(&h, "at-b").await, 0, "a plan without a five-hour window");
}

#[tokio::test]
async fn codex_and_muse_start_the_next_window_with_their_last_model() {
    let h = Harness::new().await;
    let codex = h.add(Provider::Codex, "c").await;
    let muse = h.add(Provider::Muse, "m").await;
    assert_eq!(turn_on(&h, &codex).await.status(), 200);
    assert_eq!(turn_on(&h, &muse).await.status(), 200);

    seen(&h, &codex, Provider::Codex, codex_limits(40, -Duration::minutes(1)));
    assert_eq!(tick(&h, "at-c").await, 0, "needs a model Codex accepted");
    served(&h, Provider::Codex, &codex, "gpt-6.1-sol");
    served(&h, Provider::Codex, "codex-other", "gpt-6.3-astra");
    h.reply(
        "at-c",
        Reply::Json(200, codex_limits(1, Duration::hours(5)), "{}".into()),
    );
    assert_eq!(tick(&h, "at-c").await, 1);
    let (path, headers, body) = last_request(&h);
    assert_eq!(path, "/backend-api/codex/responses");
    assert_eq!(headers["authorization"], "Bearer at-c");
    assert_eq!(headers["chatgpt-account-id"], "acct-c");
    assert_eq!(body["model"], "gpt-6.1-sol", "prefers the account's own model");
    assert_eq!(body["reasoning"]["effort"], "low");
    assert!(five_hour_reset(&h, &codex) > Utc::now() + Duration::hours(4));
    assert_eq!(tick(&h, "at-c").await, 0);

    seen(&h, &codex, Provider::Codex, codex_limits(0, Duration::hours(5)));
    let failed = json!({"type": "response.failed", "response": {"error": {"code": "server_error"}}});
    h.reply(
        "at-c",
        Reply::Raw(
            vec![("content-type", "text/event-stream".into())],
            format!("event: response.failed\ndata: {failed}\n\n").into_bytes(),
        ),
    );
    let mut state = State::default();
    check(&h.app, &mut state).await;
    check(&h.app, &mut state).await;
    assert_eq!(
        h.hits_for("at-c"),
        2,
        "an unstarted window that keeps its full length is idle"
    );
    assert!(
        state.next_try(&codex).unwrap() - Utc::now() <= Duration::minutes(15),
        "a failed stream is a failure"
    );

    let window = |resets_at: Duration| {
        json!({"type": "response.subscription_usage", "subscription": {
            "window": {"used_percent": 30, "resets_at": at(resets_at).parse::<i64>().unwrap(), "window_duration_mins": 300},
            "weekly": {"used_percent": 60, "resets_at": at(Duration::days(3)).parse::<i64>().unwrap()}
        }})
    };
    h.app
        .usage
        .observe_event(&muse, Provider::Muse, &window(-Duration::minutes(1)));
    served(&h, Provider::Muse, &muse, "muse-wonder-1.0");
    let events = format!(
        "event: response.subscription_usage\ndata: {}\n\n",
        window(Duration::hours(5))
    );
    h.reply(
        "at-m",
        Reply::Raw(vec![("content-type", "text/event-stream".into())], events.into_bytes()),
    );
    assert_eq!(tick(&h, "at-m").await, 1);
    let (path, headers, body) = last_request(&h);
    assert_eq!(path, "/meta/v1/responses");
    assert_eq!(headers["authorization"], "Bearer at-m");
    assert_eq!(body["model"], "muse-wonder-1.0");
    assert!(
        five_hour_reset(&h, &muse) > Utc::now() + Duration::hours(4),
        "reads the new window from the stream"
    );
}
