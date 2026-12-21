use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;

use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::proxy::Rejection;
use crate::router;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const AFTER_RESET: TimeDelta = TimeDelta::seconds(30);
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(15);
const FALLBACK_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

pub type Attempts = HashMap<String, DateTime<Utc>>;

pub async fn run(app: Arc<App>) {
    let mut attempts = Attempts::new();
    loop {
        check(&app, &mut attempts).await;
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

pub async fn check(app: &App, attempts: &mut Attempts) {
    for e in app.store.all() {
        let now = Utc::now();
        if !idle(app, &e, now) || attempts.get(&e.id).is_some_and(|t| now - *t < RETRY_AFTER) {
            continue;
        }
        attempts.insert(e.id.clone(), now);
        match start_window(app, &e).await {
            Ok(()) => tracing::info!(account = %e.id, "started the next five-hour window"),
            Err(err) => tracing::warn!(account = %e.id, "could not start the next five-hour window: {err:#}"),
        }
    }
}

fn idle(app: &App, e: &AccountEntry, now: DateTime<Utc>) -> bool {
    let settings = e.settings();
    if e.provider != Provider::Claude
        || !settings.keep_rolling
        || !settings.enabled
        || e.credentials().generation == 0
        || e.needs_login().is_some()
        || !app.accepting_requests()
        || app.usage.is_paused()
        || app.router.blocked_account_wide(&e.id)
    {
        return false;
    }
    let snap = app.usage.get(&e.id);
    if snap.exhausted(now) || snap.overage_in_use {
        return false;
    }
    snap.shared_windows()
        .find(|w| w.key == "five_hour")
        .is_some_and(|w| match w.resets_at {
            Some(reset) => now - reset >= AFTER_RESET,
            None => w.used_pct == 0.0 && snap.is_fresh(now),
        })
}

fn model(app: &App) -> String {
    app.requests
        .recent()
        .into_iter()
        .filter(|r| r.provider == Provider::Claude && r.status < 400)
        .filter_map(|r| r.model)
        .find(|m| m.contains("haiku"))
        .unwrap_or_else(|| FALLBACK_MODEL.into())
}

async fn start_window(app: &App, e: &AccountEntry) -> anyhow::Result<()> {
    let mut headers = http::HeaderMap::new();
    headers.insert("anthropic-version", http::HeaderValue::from_static("2023-06-01"));
    headers.insert(
        "user-agent",
        http::HeaderValue::from_static("claude-cli/2.1.273 (external, cli)"),
    );
    headers.insert("x-app", http::HeaderValue::from_static("cli"));
    crate::proxy::apply_account_auth(Provider::Claude, e, &mut headers);
    let resp = app
        .proxy_http
        .post(format!("{}/v1/messages", app.ep.anthropic_api))
        .headers(headers)
        .timeout(Duration::from_secs(60))
        .json(&json!({
            "model": model(app),
            "max_tokens": 1,
            "system": [{"type": "text", "text": CLAUDE_CODE_SYSTEM}],
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await?;
    app.usage.observe_headers(&e.id, Provider::Claude, resp.headers());
    let status = resp.status();
    if status == http::StatusCode::TOO_MANY_REQUESTS {
        match crate::proxy::classify_claude_429(resp.headers(), None, Utc::now()) {
            Rejection::Quota { scope, until, reason } => app.router.cool(&e.id, &scope, until, &reason),
            Rejection::Short { scope, until } => app.router.cool(&e.id, &scope, until, router::SHORT_THROTTLE),
        }
    }
    if !status.is_success() {
        anyhow::bail!("Claude answered with HTTP {status}");
    }
    Ok(())
}
