use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider};
use crate::app::App;
use crate::proxy::{self, Rejection};
use crate::refresh::RefreshResult;
use crate::router;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const FIVE_HOURS: TimeDelta = TimeDelta::hours(5);
const AFTER_RESET: TimeDelta = TimeDelta::seconds(30);
const FLOATING_SLACK: TimeDelta = TimeDelta::minutes(2);
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(15);
const MAX_RETRY_AFTER: TimeDelta = TimeDelta::hours(4);
const MODELS_FROM: TimeDelta = TimeDelta::days(7);
const MAX_ANSWER: usize = 1024 * 1024;
const CLAUDE_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const PROMPT: &str = "Reply with one word.";

pub fn supported(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex | Provider::Muse)
}

#[derive(Default)]
pub struct State(HashMap<String, Tries>);

impl State {
    pub fn next_try(&self, account: &str) -> Option<DateTime<Utc>> {
        self.0.get(account).and_then(|t| t.not_before)
    }
}

#[derive(Default)]
struct Tries {
    not_before: Option<DateTime<Utc>>,
    failures: u32,
    model: Option<String>,
}

pub async fn run(app: Arc<App>) {
    let mut state = State::default();
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        check(&app, &mut state).await;
    }
}

pub async fn check(app: &App, state: &mut State) {
    for e in app.store.all() {
        let now = Utc::now();
        let tries = state.0.entry(e.id.clone()).or_default();
        if tries.not_before.is_some_and(|t| now < t) || !idle(app, &e, now) {
            continue;
        }
        let Some(model) = model(app, &e, tries.model.as_deref(), now).await else {
            continue;
        };
        match start_window(app, &e, &model).await {
            Ok(()) => {
                tracing::info!(account = %e.id, %model, "started the next five-hour window");
                let reset = five_hour_window(app, &e.id).and_then(|(_, reset)| reset);
                tries.not_before = Some(reset.filter(|r| *r > now).unwrap_or(now + FIVE_HOURS));
                tries.failures = 0;
                tries.model = Some(model);
            }
            Err(err) => {
                let wait = (RETRY_AFTER * 2i32.pow(tries.failures.min(8))).min(MAX_RETRY_AFTER);
                tries.not_before = Some(now + wait);
                tries.failures += 1;
                tracing::warn!(
                    account = %e.id, %model, retry_in_minutes = wait.num_minutes(),
                    "could not start the next five-hour window: {err:#}"
                );
            }
        }
    }
}

fn five_hour_window(app: &App, id: &str) -> Option<(f64, Option<DateTime<Utc>>)> {
    app.usage
        .get(id)
        .shared_windows()
        .find(|w| w.duration_secs == Some(FIVE_HOURS.num_seconds()))
        .map(|w| (w.used_pct, w.resets_at))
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
    let floating = |reset: DateTime<Utc>| {
        snap.updated_at
            .is_some_and(|seen| reset - seen >= FIVE_HOURS - FLOATING_SLACK)
    };
    match five_hour_window(app, &e.id) {
        Some((used, Some(reset))) => now - reset >= AFTER_RESET || (used == 0.0 && floating(reset)),
        Some((used, None)) => used == 0.0,
        None => false,
    }
}

async fn model(app: &App, e: &AccountEntry, worked: Option<&str>, now: DateTime<Utc>) -> Option<String> {
    let ledger = app.requests.ledger();
    let rows = tokio::task::spawn_blocking(move || ledger.read(now - MODELS_FROM, now))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let used = rows.iter().rev().filter(|r| r.provider == e.provider);
    let own = used
        .clone()
        .filter(|r| r.account == e.id)
        .filter_map(|r| r.model.as_deref());
    let any = used.filter_map(|r| r.model.as_deref());
    let fallback = (e.provider == Provider::Claude).then_some(CLAUDE_MODEL);
    own.chain(worked)
        .chain(any)
        .filter(|m| e.provider != Provider::Claude || m.contains("haiku"))
        .chain(fallback)
        .find(|m| usable(app, e, m, now))
        .map(str::to_string)
}

fn usable(app: &App, e: &AccountEntry, model: &str, now: DateTime<Utc>) -> bool {
    let scope = router::model_scope(model);
    let cooling = app
        .router
        .cooldowns(&e.id)
        .iter()
        .any(|c| c.scope == scope || c.scope == router::ACCOUNT);
    let full = app
        .usage
        .get(&e.id)
        .model_window(model)
        .is_some_and(|w| w.used_pct >= 100.0 && w.resets_at.is_none_or(|r| r > now));
    !cooling && !full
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
    let mut refreshed = false;
    let resp = loop {
        let generation = e.credentials().generation;
        let (url, headers, body) = request(app, e, model)?;
        let resp = app
            .proxy_http
            .post(url)
            .headers(headers)
            .timeout(Duration::from_secs(60))
            .json(&body)
            .send()
            .await?;
        if resp.status() == StatusCode::UNAUTHORIZED
            && !refreshed
            && matches!(
                app.refresher.refresh_rejected(e, generation).await,
                RefreshResult::Refreshed
            )
        {
            refreshed = true;
            continue;
        }
        break resp;
    };
    app.usage.observe_headers(&e.id, e.provider, resp.headers());
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await?;
    let body = crate::requests::decompressed(
        headers.get("content-encoding").and_then(|v| v.to_str().ok()),
        &bytes,
        MAX_ANSWER,
    );
    let snippet = || String::from_utf8_lossy(&body[..body.len().min(300)]).into_owned();
    let name = e.provider.display_name();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let now = Utc::now();
        match e.provider {
            Provider::Claude => proxy::classify_claude_429(&headers, Some(model), now),
            _ => proxy::classify_responses_429(e.provider, &headers, &bytes, Some(model), now),
        }
        .cool(app, &e.id);
    }
    if !status.is_success() {
        anyhow::bail!("{name} answered with HTTP {status}: {}", snippet());
    }
    for line in body.split(|b| *b == b'\n') {
        let Some(data) = line.strip_prefix(b"data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_slice::<Value>(data.trim_ascii()) else {
            continue;
        };
        app.usage.observe_event(&e.id, e.provider, &event);
        if matches!(event["type"].as_str(), Some("error" | "response.failed")) {
            anyhow::bail!("{name} failed the request: {}", snippet());
        }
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
