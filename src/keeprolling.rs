use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider};
use crate::analytics::Row;
use crate::app::App;
use crate::proxy::{self, Rejection};
use crate::refresh::RefreshResult;
use crate::router;
use crate::usage::{Snapshot, Window};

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
    refused: HashSet<String>,
    waiting_for_model: bool,
    last_reset: Option<DateTime<Utc>>,
    probed: bool,
    early: Option<DateTime<Utc>>,
    entry: Weak<AccountEntry>,
}

impl Tries {
    fn lapsed(&self, now: DateTime<Utc>) -> bool {
        self.last_reset.map_or(!self.probed, |reset| now > reset)
    }
}

impl Tries {
    fn back_off(&mut self, now: DateTime<Utc>) -> TimeDelta {
        let wait = (RETRY_AFTER * 2i32.pow(self.failures.min(8))).min(MAX_RETRY_AFTER);
        self.not_before = Some(now + wait);
        self.failures += 1;
        wait
    }
}

#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub async fn run(app: Arc<App>) {
    let mut state = State::default();
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        check(&app, &mut state).await;
    }
}

pub async fn check(app: &App, state: &mut State) {
    let mut rows = None;
    let accounts = app.store.all();
    state.0.retain(|id, _| accounts.iter().any(|e| e.id == *id));
    for e in accounts {
        let now = Utc::now();
        let tries = state.0.entry(e.id.clone()).or_default();
        if !Weak::ptr_eq(&tries.entry, &Arc::downgrade(&e)) {
            *tries = Tries {
                entry: Arc::downgrade(&e),
                ..Tries::default()
            };
        }
        let snap = app.usage.get(&e.id);
        if let Some(w) = five_hour(&snap) {
            if w.used_pct > 0.0 && w.resets_at.is_some_and(|r| r > now) {
                tries.failures = 0;
            }
            tries.last_reset = w.resets_at.or(tries.last_reset);
        }
        if tries.not_before.is_some_and(|t| now < t) || !idle(app, &e, &snap, tries.lapsed(now), now) {
            continue;
        }
        if rows.is_none() {
            rows = Some(ledger(app, now).await);
        }
        let Some(model) = model(app, &e, tries, rows.as_deref().unwrap_or_default(), now) else {
            if !tries.refused.is_empty() {
                tries.refused.clear();
                let wait = tries.back_off(now);
                tracing::warn!(
                    account = %e.id, retry_in_minutes = wait.num_minutes(),
                    "every model keep-rolling knows was refused or is cooling down"
                );
            } else {
                if !std::mem::replace(&mut tries.waiting_for_model, true) {
                    tracing::info!(
                        account = %e.id,
                        "keep-rolling has no model to use: none served in the past week, or all are cooling down"
                    );
                }
                tries.not_before = Some(now + RETRY_AFTER);
            }
            continue;
        };
        tries.waiting_for_model = false;
        if !idle(app, &e, &app.usage.get(&e.id), tries.lapsed(Utc::now()), Utc::now()) {
            continue;
        }
        match start_window(app, &e, &model).await {
            Ok(()) => {
                tracing::info!(account = %e.id, %model, "started the next five-hour window");
                let reset = five_hour(&app.usage.get(&e.id)).and_then(|w| w.resets_at);
                if reset.is_none() {
                    tries.last_reset = None;
                }
                tries.probed = true;
                tries.not_before = Some(match reset {
                    Some(reset) if reset > now => reset,
                    Some(reset) if tries.early != Some(reset) => {
                        tries.early = Some(reset);
                        now + RETRY_AFTER
                    }
                    _ => now + FIVE_HOURS,
                });
                tries.failures = 0;
                tries.refused.clear();
                tries.model = Some(model);
            }
            Err(err) if err.is::<Refused>() => {
                tracing::warn!(account = %e.id, %model, "the next five-hour window needs another model: {err:#}");
                tries.refused.insert(model);
            }
            Err(err) => {
                let wait = tries.back_off(now);
                tracing::warn!(
                    account = %e.id, %model, retry_in_minutes = wait.num_minutes(),
                    "could not start the next five-hour window: {err:#}"
                );
            }
        }
    }
}

fn five_hour(snap: &Snapshot) -> Option<&Window> {
    snap.shared_windows()
        .find(|w| w.duration_secs == Some(FIVE_HOURS.num_seconds()))
}

fn idle(app: &App, e: &Arc<AccountEntry>, snap: &Snapshot, lapsed: bool, now: DateTime<Utc>) -> bool {
    let settings = e.settings();
    if !supported(e.provider)
        || !settings.keep_rolling
        || !settings.enabled
        || e.credentials().generation == 0
        || e.needs_login().is_some()
        || !app.accepting_requests()
        || app.usage.is_paused()
        || app.router.blocked_account_wide(&e.id)
        || app.router.cooldowns(&e.id).iter().any(|c| c.scope == router::ACCOUNT)
        || !app.store.get(&e.id).is_some_and(|current| Arc::ptr_eq(&current, e))
        || !snap.is_fresh(now)
        || snap.exhausted(now - AFTER_RESET)
        || snap.overage_in_use
    {
        return false;
    }
    let polled = snap.updated_at.filter(|seen| snap.polled_at == Some(*seen));
    match five_hour(snap) {
        Some(Window {
            used_pct,
            resets_at: Some(reset),
            ..
        }) => {
            now - *reset >= AFTER_RESET
                || (*used_pct == 0.0 && polled.is_some_and(|seen| *reset - seen >= FIVE_HOURS - FLOATING_SLACK))
        }
        Some(w) => w.used_pct == 0.0,
        None => lapsed,
    }
}

async fn ledger(app: &App, now: DateTime<Utc>) -> Vec<Row> {
    let ledger = app.requests.ledger();
    tokio::task::spawn_blocking(move || ledger.read(now - MODELS_FROM, now))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

fn model(app: &App, e: &AccountEntry, tries: &Tries, rows: &[Row], now: DateTime<Utc>) -> Option<String> {
    let used = rows.iter().rev().filter(|r| r.provider == e.provider);
    let own = used
        .clone()
        .filter(|r| r.account == e.id)
        .filter_map(|r| r.model.as_deref());
    let any = used.filter_map(|r| r.model.as_deref());
    let fallback = (e.provider == Provider::Claude).then_some(CLAUDE_MODEL);
    let mut seen = HashSet::new();
    own.chain(tries.model.as_deref())
        .chain(any)
        .filter(|m| e.provider != Provider::Claude || m.contains("haiku"))
        .chain(fallback)
        .filter(|m| seen.insert(*m) && !tries.refused.contains(*m))
        .find(|m| usable(app, e, m, now))
        .map(str::to_string)
}

fn usable(app: &App, e: &AccountEntry, model: &str, now: DateTime<Utc>) -> bool {
    let scope = router::model_scope(model);
    let cooling = app.router.cooldowns(&e.id).iter().any(|c| c.scope == scope);
    let full = app
        .usage
        .get(&e.id)
        .model_window(model)
        .is_some_and(|w| w.used_pct >= 100.0 && w.resets_at.is_none_or(|r| r > now - AFTER_RESET));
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

fn snippet(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into_owned()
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
    let status = resp.status();
    if !matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
        app.usage.observe_headers(&e.id, e.provider, resp.headers());
    }
    let headers = resp.headers().clone();
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        bytes.extend_from_slice(&chunk[..chunk.len().min(MAX_ANSWER - bytes.len())]);
        if bytes.len() == MAX_ANSWER {
            break;
        }
    }
    let body = crate::requests::decompressed(
        headers.get("content-encoding").and_then(|v| v.to_str().ok()),
        &bytes,
        MAX_ANSWER,
    );
    let name = e.provider.display_name();
    let now = Utc::now();
    if status == StatusCode::TOO_MANY_REQUESTS {
        match e.provider {
            Provider::Claude => proxy::classify_claude_429(&headers, Some(model), now),
            _ => proxy::classify_responses_429(e.provider, &headers, &bytes, Some(model), now),
        }
        .cool(app, &e.id);
    }
    let failure = format!("{name} answered with HTTP {status}: {}", snippet(&body));
    match status {
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => {
            return Err(Refused(failure).into());
        }
        s if !s.is_success() => anyhow::bail!(failure),
        _ => {}
    }
    if e.provider == Provider::Claude {
        let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
        if answer["type"] != "message" {
            anyhow::bail!("{name} did not answer: {}", snippet(&body));
        }
        return Ok(());
    }
    let mut finished = false;
    for line in body.split(|b| *b == b'\n') {
        let Some(data) = line.strip_prefix(b"data:").map(<[u8]>::trim_ascii) else {
            continue;
        };
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            continue;
        };
        app.usage.observe_event(&e.id, e.provider, &event);
        match event["type"].as_str() {
            Some("response.completed" | "response.incomplete") => finished = true,
            Some("error" | "response.failed" | "response.cancelled") => {
                if let rejection @ Rejection::Quota { .. } =
                    proxy::classify_responses_429(e.provider, &HeaderMap::new(), data, Some(model), now)
                {
                    rejection.cool(app, &e.id);
                }
                anyhow::bail!("{name} failed the request: {}", snippet(data));
            }
            _ => {}
        }
    }
    if !finished {
        anyhow::bail!("{name} ended the answer early: {}", snippet(&body));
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
