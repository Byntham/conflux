use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::proxy::{self, Rejection};
use crate::requests::{BodyScanner, ResponseTap};
use crate::router;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const FIVE_HOURS: i64 = 5 * 3600;
const AFTER_RESET: TimeDelta = TimeDelta::seconds(30);
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(15);
const CLAUDE_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const PROMPT: &str = "Reply with one word.";

pub fn supported(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex | Provider::Muse)
}

pub type NotBefore = HashMap<String, DateTime<Utc>>;

pub async fn run(app: Arc<App>) {
    let mut not_before = NotBefore::new();
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        check(&app, &mut not_before).await;
    }
}

pub async fn check(app: &App, not_before: &mut NotBefore) {
    for e in app.store.all() {
        let now = Utc::now();
        if not_before.get(&e.id).is_some_and(|t| now < *t) || !idle(app, &e, now) {
            continue;
        }
        let Some(model) = model(app, &e, now) else {
            continue;
        };
        let next = match start_window(app, &e, &model).await {
            Ok(()) => {
                tracing::info!(account = %e.id, %model, "started the next five-hour window");
                now + TimeDelta::seconds(FIVE_HOURS)
            }
            Err(err) => {
                tracing::warn!(account = %e.id, %model, "could not start the next five-hour window: {err:#}");
                now + RETRY_AFTER
            }
        };
        not_before.insert(e.id.clone(), next);
    }
}

fn idle(app: &App, e: &Arc<AccountEntry>, now: DateTime<Utc>) -> bool {
    let settings = e.settings();
    if !supported(e.provider)
        || !settings.keep_rolling
        || !settings.enabled
        || e.credentials().generation == 0
        || e.needs_login().is_some()
        || !app.accepting_requests()
        || app.usage.is_paused()
        || app.router.blocked_account_wide(&e.id)
        || !app.store.get(&e.id).is_some_and(|current| Arc::ptr_eq(&current, e))
    {
        return false;
    }
    let snap = app.usage.get(&e.id);
    if !snap.is_fresh(now) || snap.exhausted(now) || snap.overage_in_use {
        return false;
    }
    match snap.shared_windows().find(|w| w.duration_secs == Some(FIVE_HOURS)) {
        Some(w) => match w.resets_at {
            Some(reset) => now - reset >= AFTER_RESET,
            None => w.used_pct == 0.0,
        },
        None => e.provider == Provider::Claude && snap.polled_at.is_some() && snap.longest().is_some(),
    }
}

fn model(app: &App, e: &AccountEntry, now: DateTime<Utc>) -> Option<String> {
    let mut used = app
        .requests
        .recent()
        .into_iter()
        .filter(|r| r.provider == e.provider && r.status < 400)
        .filter_map(|r| r.model);
    let model = match e.provider {
        Provider::Claude => used
            .find(|m| m.contains("haiku"))
            .unwrap_or_else(|| CLAUDE_MODEL.into()),
        _ => used.next()?,
    };
    let scope = router::model_scope(&model);
    let cooling = app.router.cooldowns(&e.id).iter().any(|c| c.scope == scope);
    let full = app
        .usage
        .get(&e.id)
        .model_window(&model)
        .is_some_and(|w| w.used_pct >= 100.0 && w.resets_at.is_none_or(|r| r > now));
    (!cooling && !full).then_some(model)
}

fn request(app: &App, e: &AccountEntry, model: &str) -> anyhow::Result<(String, HeaderMap, Value)> {
    let mut h = HeaderMap::new();
    let (url, body) = match e.provider {
        Provider::Claude => {
            h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            h.insert(
                "user-agent",
                HeaderValue::from_static("claude-cli/2.1.273 (external, cli)"),
            );
            h.insert("x-app", HeaderValue::from_static("cli"));
            let body = json!({
                "model": model,
                "max_tokens": 1,
                "system": [{"type": "text", "text": CLAUDE_CODE_SYSTEM}],
                "messages": [{"role": "user", "content": PROMPT}],
            });
            (format!("{}/v1/messages", app.ep.anthropic_api), body)
        }
        Provider::Codex => {
            h.insert("user-agent", HeaderValue::from_static("codex_cli_rs/0.200.0"));
            h.insert("originator", HeaderValue::from_static("codex_cli_rs"));
            h.insert("accept", HeaderValue::from_static("text/event-stream"));
            let body = json!({
                "model": model,
                "instructions": PROMPT,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "reasoning": {"effort": "low"},
                "store": false,
                "stream": true,
            });
            (format!("{}/responses", app.ep.codex_api), body)
        }
        Provider::Muse => {
            h.insert(
                "user-agent",
                HeaderValue::from_static("muse-build/1.4.23 (non-interactive; linux-x86_64)"),
            );
            h.insert("accept", HeaderValue::from_static("text/event-stream"));
            let body = json!({
                "model": model,
                "instructions": PROMPT,
                "input": "hi",
                "stream": true,
            });
            (format!("{}/v1/responses", app.ep.meta_api), body)
        }
        Provider::Grok => anyhow::bail!("Grok has no five-hour window"),
    };
    proxy::apply_account_auth(e.provider, e, &mut h);
    Ok((url, h, body))
}

async fn start_window(app: &App, e: &Arc<AccountEntry>, model: &str) -> anyhow::Result<()> {
    let (url, headers, body) = request(app, e, model)?;
    let generation = e.credentials().generation;
    let resp = app
        .proxy_http
        .post(url)
        .headers(headers)
        .timeout(Duration::from_secs(60))
        .json(&body)
        .send()
        .await?;
    app.usage.observe_headers(&e.id, e.provider, resp.headers());
    let status = resp.status();
    let headers = resp.headers().clone();
    if !status.is_success() {
        let bytes = resp.bytes().await.unwrap_or_default();
        let now = Utc::now();
        match status {
            StatusCode::UNAUTHORIZED => {
                app.refresher.refresh_rejected(e, generation).await;
            }
            StatusCode::TOO_MANY_REQUESTS => match e.provider {
                Provider::Claude => proxy::classify_claude_429(&headers, Some(model), now),
                _ => proxy::classify_responses_429(e.provider, &headers, &bytes, Some(model), now),
            }
            .cool(app, &e.id),
            _ => {}
        }
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into_owned();
        anyhow::bail!("{} answered with HTTP {status}: {text}", e.provider.display_name());
    }
    let scanner = BodyScanner::new(
        headers.get("content-encoding").and_then(|v| v.to_str().ok()),
        headers.get("content-type").and_then(|v| v.to_str().ok()),
    );
    let mut tap = ResponseTap::new(scanner, e.provider, None, app.requests.clone())
        .watching_quota(app.usage.clone(), e.id.clone());
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        tap.feed(&chunk?);
    }
    Ok(())
}

impl Rejection {
    fn cool(self, app: &App, account: &str) {
        match self {
            Rejection::Quota { scope, until, reason } => app.router.cool(account, &scope, until, &reason),
            Rejection::Short { scope, until } => app.router.cool(account, &scope, until, router::SHORT_THROTTLE),
        }
    }
}
