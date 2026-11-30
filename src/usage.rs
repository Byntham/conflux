use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, TimeZone, Timelike, Utc};
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider, Receipt, RefreshState, Store};
use crate::config::Endpoints;
use crate::fsutil;

pub const STALE_AFTER: chrono::Duration = chrono::Duration::minutes(30);
const HISTORY_KEPT: chrono::Duration = chrono::Duration::days(7);
const HISTORY_STEP: chrono::Duration = chrono::Duration::minutes(15);
const POLL_EVERY: Duration = Duration::from_secs(5 * 60);
const UNSETTLED_FOR: chrono::Duration = chrono::Duration::minutes(10);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Sample {
    pub at: DateTime<Utc>,
    pub used: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Window {
    pub key: String,
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub duration_secs: Option<i64>,
    pub model_scope: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unsettled {
    pub account: String,
    pub reset: String,
    pub left: u64,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub windows: Vec<Window>,
    pub overage_in_use: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resets: Vec<crate::resets::LimitReset>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resets_unread: bool,
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub polled_at: Option<DateTime<Utc>>,
}

impl Snapshot {
    pub fn is_fresh(&self, now: DateTime<Utc>) -> bool {
        self.updated_at.is_some_and(|t| now - t < STALE_AFTER)
    }

    fn upsert(&mut self, w: Window) {
        match self.windows.iter_mut().find(|x| x.key == w.key) {
            Some(x) => *x = w,
            None => self.windows.push(w),
        }
    }

    pub fn shared_windows(&self) -> impl Iterator<Item = &Window> {
        self.windows.iter().filter(|w| w.model_scope.is_none())
    }

    pub fn model_window(&self, model: &str) -> Option<&Window> {
        let words = |s: &str| -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(String::from)
                .collect()
        };
        let model = words(model);
        let names_model = |name: Vec<String>| {
            name.iter().any(|w| w != "claude" && w.chars().all(char::is_alphabetic))
                && model.windows(name.len()).any(|run| run == name.as_slice())
        };
        self.windows
            .iter()
            .filter(|w| w.model_scope.as_deref().map(words).is_some_and(names_model))
            .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
    }

    pub fn longest(&self) -> Option<&Window> {
        self.shared_windows().max_by_key(|w| w.duration_secs.unwrap_or(0))
    }

    pub fn exhausted(&self, now: DateTime<Utc>) -> bool {
        self.shared_windows()
            .any(|w| w.used_pct >= 100.0 && w.resets_at.is_none_or(|r| r > now))
    }
}

fn parse_reset(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<f64>() {
        let secs = if n > 1e12 { n / 1000.0 } else { n };
        return Utc.timestamp_opt(secs as i64, 0).single();
    }
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .and_then(|d| d.with_timezone(&Utc).with_nanosecond(0))
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn apply_claude_headers(s: &mut Snapshot, h: &HeaderMap, now: DateTime<Utc>) -> bool {
    let mut touched = false;
    for (tag, key, dur) in [("5h", "five_hour", 5 * 3600), ("7d", "seven_day", 7 * 86400)] {
        let util =
            header(h, &format!("anthropic-ratelimit-unified-{tag}-utilization")).and_then(|v| v.parse::<f64>().ok());
        let reset = header(h, &format!("anthropic-ratelimit-unified-{tag}-reset")).and_then(parse_reset);
        if let Some(u) = util {
            s.upsert(Window {
                key: key.into(),
                used_pct: (u * 100.0).clamp(0.0, 100.0),
                resets_at: reset,
                duration_secs: Some(dur),
                model_scope: None,
            });
            touched = true;
        }
    }
    let claim = header(h, "anthropic-ratelimit-unified-representative-claim")
        .unwrap_or("")
        .to_lowercase();
    let overage = header(h, "anthropic-ratelimit-unified-overage-status")
        .unwrap_or("")
        .to_lowercase();
    if !claim.is_empty() || !overage.is_empty() {
        s.overage_in_use = claim.contains("overage") && (overage == "allowed" || overage == "allowed_warning");
        touched = true;
    }
    if touched {
        s.updated_at = Some(now);
    }
    touched
}

pub fn apply_codex_headers(s: &mut Snapshot, h: &HeaderMap, now: DateTime<Utc>) -> bool {
    let mut touched = false;
    for key in ["primary", "secondary"] {
        let Some(used) = header(h, &format!("x-codex-{key}-used-percent")).and_then(|v| v.parse::<f64>().ok()) else {
            continue;
        };
        let minutes = header(h, &format!("x-codex-{key}-window-minutes")).and_then(|v| v.parse::<i64>().ok());
        let known = s.windows.iter().find(|w| w.key == key).and_then(|w| w.resets_at);
        let reset = header(h, &format!("x-codex-{key}-reset-at"))
            .and_then(parse_reset)
            .or_else(|| {
                header(h, &format!("x-codex-{key}-reset-after-seconds"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .map(|secs| now + TimeDelta::seconds(secs))
                    .map(|at| {
                        known
                            .filter(|k| *k > now && at > now && (*k - at).abs() < TimeDelta::seconds(10))
                            .unwrap_or(at)
                    })
            });
        s.upsert(Window {
            key: key.into(),
            used_pct: used.clamp(0.0, 100.0),
            resets_at: reset,
            duration_secs: minutes.map(|m| m * 60),
            model_scope: None,
        });
        touched = true;
    }
    if touched {
        s.updated_at = Some(now);
    }
    touched
}

pub fn parse_claude_usage(v: &Value, now: DateTime<Utc>) -> Snapshot {
    let mut s = Snapshot {
        resets: crate::resets::from_claude_usage(&v["cedar_ember"]),
        ..Snapshot::default()
    };
    for (key, dur) in [("five_hour", 5 * 3600), ("seven_day", 7 * 86400)] {
        let w = &v[key];
        if let Some(u) = w["utilization"].as_f64() {
            s.upsert(Window {
                key: key.into(),
                used_pct: u.clamp(0.0, 100.0),
                resets_at: w["resets_at"].as_str().and_then(parse_reset),
                duration_secs: Some(dur),
                model_scope: None,
            });
        }
    }
    if let Some(limits) = v["limits"].as_array() {
        for l in limits {
            if l["kind"].as_str() != Some("weekly_scoped") {
                continue;
            }
            let (Some(name), Some(p)) = (l["scope"]["model"]["display_name"].as_str(), l["percent"].as_f64()) else {
                continue;
            };
            s.upsert(Window {
                key: format!("weekly:{name}"),
                used_pct: p.clamp(0.0, 100.0),
                resets_at: l["resets_at"].as_str().and_then(parse_reset),
                duration_secs: Some(7 * 86400),
                model_scope: Some(name.to_string()),
            });
        }
    }
    s.updated_at = Some(now);
    s.polled_at = Some(now);
    s
}

pub fn parse_codex_usage(v: &Value, now: DateTime<Utc>) -> Snapshot {
    let mut s = Snapshot::default();
    for (key, field) in [("primary", "primary_window"), ("secondary", "secondary_window")] {
        let w = &v["rate_limit"][field];
        if let Some(u) = w["used_percent"].as_f64() {
            s.upsert(Window {
                key: key.into(),
                used_pct: u.clamp(0.0, 100.0),
                resets_at: w["reset_at"]
                    .as_f64()
                    .and_then(|n| Utc.timestamp_opt(n as i64, 0).single()),
                duration_secs: w["limit_window_seconds"].as_i64(),
                model_scope: None,
            });
        }
    }
    s.updated_at = Some(now);
    s.polled_at = Some(now);
    s
}

pub fn parse_grok_usage(v: &Value, now: DateTime<Utc>) -> Snapshot {
    let mut s = Snapshot::default();
    let c = &v["config"];
    if let Some(u) = c["creditUsagePercent"].as_f64() {
        let period = &c["currentPeriod"];
        let start = period["start"].as_str().and_then(parse_reset);
        let end = period["end"].as_str().and_then(parse_reset);
        s.upsert(Window {
            key: "credits".into(),
            used_pct: u.clamp(0.0, 100.0),
            resets_at: end,
            duration_secs: start.zip(end).map(|(a, b)| (b - a).num_seconds()),
            model_scope: None,
        });
    }
    s.updated_at = Some(now);
    s.polled_at = Some(now);
    s
}

fn apply_muse_subscription(s: &mut Snapshot, sub: &Value, now: DateTime<Utc>) -> bool {
    let mut touched = false;
    for (key, default_secs) in [("window", 5 * 3600), ("weekly", 7 * 86400)] {
        let w = &sub[key];
        let Some(u) = w["used_percent"].as_f64() else {
            continue;
        };
        s.upsert(Window {
            key: key.into(),
            used_pct: u.clamp(0.0, 100.0),
            resets_at: w["resets_at"]
                .as_f64()
                .and_then(|n| Utc.timestamp_opt(n as i64, 0).single()),
            duration_secs: Some(
                w["window_duration_mins"]
                    .as_i64()
                    .map(|m| m * 60)
                    .unwrap_or(default_secs),
            ),
            model_scope: None,
        });
        touched = true;
    }
    if touched {
        s.updated_at = Some(now);
    }
    touched
}

pub fn parse_muse_usage(v: &Value, now: DateTime<Utc>) -> Snapshot {
    let mut s = Snapshot::default();
    apply_muse_subscription(&mut s, &v["subs_usage"], now);
    s.updated_at = Some(now);
    s.polled_at = Some(now);
    s
}

type History = HashMap<String, Vec<Sample>>;

struct HistoryFile {
    path: PathBuf,
    writing: Mutex<()>,
}

pub struct Usage {
    snaps: RwLock<HashMap<String, Snapshot>>,
    history: Arc<RwLock<History>>,
    history_file: Option<Arc<HistoryFile>>,
    paused: AtomicBool,
    pub(crate) spending: Mutex<HashSet<String>>,
    spends: Mutex<HashMap<String, u64>>,
    pub(crate) unsettled: Mutex<Vec<Unsettled>>,
    http: reqwest::Client,
    pub(crate) spend_http: reqwest::Client,
    pub(crate) ep: Endpoints,
}

impl Usage {
    pub fn new(ep: Endpoints, http: reqwest::Client, history_file: Option<PathBuf>) -> Self {
        let history = history_file
            .as_deref()
            .and_then(|path| {
                fsutil::read_json(path)
                    .inspect_err(|err| tracing::warn!("usage history not loaded: {err:#}"))
                    .ok()
                    .flatten()
            })
            .unwrap_or_default();
        Self {
            snaps: RwLock::default(),
            history: Arc::new(RwLock::new(history)),
            history_file: history_file.map(|path| {
                Arc::new(HistoryFile {
                    path,
                    writing: Mutex::default(),
                })
            }),
            paused: AtomicBool::new(false),
            spending: Mutex::default(),
            spends: Mutex::default(),
            unsettled: Mutex::default(),
            http,
            spend_http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .expect("build the reset client"),
            ep,
        }
    }

    fn save_history(&self) {
        let Some(file) = self
            .history_file
            .clone()
            .filter(|_| !self.paused.load(Ordering::SeqCst))
        else {
            return;
        };
        let history = self.history.clone();
        tokio::task::spawn_blocking(move || {
            let _writing = file.writing.lock().unwrap();
            let snapshot = history.read().unwrap().clone();
            if let Err(err) = fsutil::write_json_durable(&file.path, &snapshot) {
                tracing::warn!("usage history not saved: {err:#}");
            }
        });
    }

    pub fn export(&self) -> Value {
        let held = self.snaps.read().unwrap();
        let mut snaps = held.clone();
        for id in self.spending.lock().unwrap().iter() {
            if let Some(s) = snaps.get_mut(id) {
                s.resets.clear();
            }
        }
        drop(held);
        json!({
            "snaps": snaps,
            "history": *self.history.read().unwrap(),
            "unsettled": *self.unsettled.lock().unwrap(),
        })
    }

    pub fn import(&self, state: &Value) {
        if let Ok(snaps) = serde_json::from_value(state["snaps"].clone()) {
            *self.snaps.write().unwrap() = snaps;
        }
        if let Ok(history) = serde_json::from_value(state["history"].clone()) {
            *self.history.write().unwrap() = history;
            self.save_history();
        }
        if let Ok(unsettled) = serde_json::from_value(state["unsettled"].clone()) {
            *self.unsettled.lock().unwrap() = unsettled;
        }
    }

    pub fn history(&self) -> History {
        self.history.read().unwrap().clone()
    }

    fn record<'a>(&self, id: &str, windows: impl Iterator<Item = &'a Window>, now: DateTime<Utc>) {
        let used: BTreeMap<String, f64> = windows.map(|w| (w.key.clone(), w.used_pct)).collect();
        if used.is_empty() {
            return;
        }
        let mut history = self.history.write().unwrap();
        let samples = history.entry(id.to_string()).or_default();
        if let Some(last) = samples.last_mut().filter(|last| now - last.at < HISTORY_STEP) {
            for (key, pct) in used {
                last.used.entry(key).or_insert(pct);
            }
            return;
        }
        samples.push(Sample { at: now, used });
        history.retain(|_, samples| {
            samples.retain(|x| now - x.at < HISTORY_KEPT);
            !samples.is_empty()
        });
        drop(history);
        self.save_history();
    }

    pub fn get(&self, id: &str) -> Snapshot {
        self.snaps.read().unwrap().get(id).cloned().unwrap_or_default()
    }

    pub async fn finish_spends(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.spending.lock().unwrap().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn invalidate(&self, id: &str) {
        if let Some(s) = self.snaps.write().unwrap().get_mut(id) {
            s.updated_at = None;
        }
    }

    pub(crate) fn forget_resets(&self, id: &str) {
        let mut snaps = self.snaps.write().unwrap();
        *self.spends.lock().unwrap().entry(id.to_string()).or_default() += 1;
        if let Some(s) = snaps.get_mut(id) {
            s.resets.clear();
        }
    }

    fn hide_unsettled(&self, id: &str, snap: &mut Snapshot) {
        let now = Utc::now();
        self.unsettled.lock().unwrap().retain(|u| {
            if u.account != id {
                return now - u.at < UNSETTLED_FOR;
            }
            let listed = snap.resets.iter().position(|r| r.id == u.reset);
            let went_down = listed.is_some_and(|i| snap.resets[i].left < u.left);
            if went_down || now - u.at >= UNSETTLED_FOR {
                return false;
            }
            if let Some(i) = listed {
                snap.resets.remove(i);
            }
            true
        });
    }

    fn spends_of(&self, id: &str) -> (u64, bool) {
        let spends = self.spends.lock().unwrap().get(id).copied().unwrap_or(0);
        (spends, self.spending.lock().unwrap().contains(id))
    }

    pub fn observe_headers(&self, id: &str, provider: Provider, h: &HeaderMap) {
        let now = Utc::now();
        let mut snaps = self.snaps.write().unwrap();
        let s = snaps.entry(id.to_string()).or_default();
        let touched = match provider {
            Provider::Claude => apply_claude_headers(s, h, now),
            Provider::Codex => apply_codex_headers(s, h, now),
            Provider::Grok | Provider::Muse => false,
        };
        let s = s.clone();
        drop(snaps);
        if touched {
            self.record(id, s.shared_windows(), now);
        }
    }

    pub fn observe_muse_event(&self, id: &str, v: &Value) {
        if v["type"].as_str() != Some("response.subscription_usage") {
            return;
        }
        let now = Utc::now();
        let mut snaps = self.snaps.write().unwrap();
        let s = snaps.entry(id.to_string()).or_default();
        let touched = apply_muse_subscription(s, &v["subscription"], now);
        let s = s.clone();
        drop(snaps);
        if touched {
            self.record(id, s.shared_windows(), now);
        }
    }

    #[cfg(test)]
    pub fn set(&self, id: &str, s: Snapshot) {
        self.snaps.write().unwrap().insert(id.to_string(), s);
    }

    pub(crate) fn signed(&self, method: reqwest::Method, url: String, e: &AccountEntry) -> reqwest::RequestBuilder {
        self.signed_on(&self.http, method, url, e)
    }

    pub(crate) fn signed_on(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        url: String,
        e: &AccountEntry,
    ) -> reqwest::RequestBuilder {
        let creds = e.credentials();
        let req = http.request(method, url).bearer_auth(&creds.grant.access_token);
        match e.provider {
            Provider::Claude => req
                .header("anthropic-beta", "oauth-2025-04-20")
                .header("User-Agent", "claude-code/2.1.273"),
            Provider::Codex => {
                let req = req
                    .header("OpenAI-Beta", "codex-1")
                    .header("Originator", "codex_cli_rs");
                match &creds.chatgpt_account_id {
                    Some(acct) => req.header("Chatgpt-Account-Id", acct),
                    None => req,
                }
            }
            Provider::Grok => req.header("x-xai-token-auth", "xai-grok-cli"),
            Provider::Muse => req,
        }
    }

    pub async fn poll(&self, e: &AccountEntry) -> anyhow::Result<()> {
        let _mint = match e.provider {
            Provider::Muse => Some(e.op_lock.lock().await),
            _ => None,
        };
        if let (Provider::Muse, RefreshState::RetryAt { at, .. }) = (e.provider, e.refresh_state())
            && at > Utc::now()
        {
            return Ok(());
        }
        let spends_before = self.spends_of(&e.id);
        let req = match e.provider {
            Provider::Claude => self.signed(
                reqwest::Method::GET,
                format!("{}/api/oauth/usage?cedar_ember=1&skip_spend=1", self.ep.anthropic_api),
                e,
            ),
            Provider::Codex => self.signed(
                reqwest::Method::GET,
                format!("{}/wham/usage", self.ep.chatgpt_backend),
                e,
            ),
            Provider::Grok => self.signed(
                reqwest::Method::GET,
                format!("{}/billing?format=credits", self.ep.grok_api),
                e,
            ),
            Provider::Muse => crate::oauth::muse_mint(&self.http, &self.ep, &e.credentials().grant.refresh_token),
        };
        let resp = req.send().await?;
        let status = resp.status();
        if e.provider == Provider::Muse && status == http::StatusCode::TOO_MANY_REQUESTS {
            let wait = header(resp.headers(), "retry-after")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0)
                .clamp(120, 24 * 3600);
            let at = Utc::now() + chrono::Duration::seconds(wait);
            let later = match e.refresh_state() {
                RefreshState::Rejected(_) => false,
                RefreshState::RetryAt { at: current, .. } => at > current,
                _ => true,
            };
            if later {
                let n = e.credentials().generation + 1;
                if let Err(err) = e.journal.write_receipt(
                    n,
                    &Receipt::Retry {
                        next_at: at,
                        retries: 0,
                    },
                ) {
                    tracing::warn!(account = %e.id, "could not save the mint backoff: {err:#}");
                }
                e.set_refresh_state(RefreshState::RetryAt { at, retries: 0 });
            }
            anyhow::bail!("the Muse mint is throttled for {wait}s");
        }
        let body: Value = resp.json().await?;
        if !status.is_success() {
            anyhow::bail!("usage endpoint returned HTTP {status}");
        }
        let now = Utc::now();
        let mut snap = match e.provider {
            Provider::Claude => parse_claude_usage(&body, now),
            Provider::Codex => parse_codex_usage(&body, now),
            Provider::Grok => parse_grok_usage(&body, now),
            Provider::Muse => parse_muse_usage(&body, now),
        };
        if snap.windows.is_empty() && matches!(e.provider, Provider::Grok | Provider::Muse) {
            let mut snaps = self.snaps.write().unwrap();
            let slot = snaps.entry(e.id.clone()).or_default();
            if slot.windows.is_empty() {
                *slot = snap;
            }
            anyhow::bail!("the {} usage response has no usage", e.provider.display_name());
        }
        if e.provider == Provider::Codex && body["rate_limit_reset_credits"]["available_count"].as_i64() > Some(0) {
            match self.codex_credits(e).await {
                Ok(resets) => snap.resets = resets,
                Err(err) => {
                    tracing::warn!(account = %e.id, "the reset credits were not read: {err:#}");
                    snap.resets_unread = true;
                }
            }
        }
        if let Some(old) = self.snaps.read().unwrap().get(&e.id) {
            snap.overage_in_use = old.overage_in_use && snap.exhausted(now);
        }
        let mut snaps = self.snaps.write().unwrap();
        let spends_after = self.spends_of(&e.id);
        if spends_after != spends_before || spends_after.1 {
            anyhow::bail!("a limit reset ran during the usage poll, so its reading is out of date");
        }
        self.hide_unsettled(&e.id, &mut snap);
        snaps.insert(e.id.clone(), snap.clone());
        drop(snaps);
        self.record(&e.id, snap.windows.iter(), now);
        Ok(())
    }

    pub async fn run_poller(self: Arc<Self>, store: Arc<Store>) {
        let mut last_round: Option<Instant> = None;
        loop {
            let paused = self.paused.load(Ordering::SeqCst);
            let round_due = !paused && last_round.is_none_or(|t| t.elapsed() >= POLL_EVERY);
            for e in store.all().into_iter().filter(|_| !paused) {
                if e.credentials().generation == 0 || e.needs_login().is_some() {
                    continue;
                }
                if (round_due || self.get(&e.id).updated_at.is_none())
                    && let Err(err) = self.poll(&e).await
                {
                    tracing::warn!(account = %e.id, "usage poll failed: {err}");
                }
            }
            if round_due {
                last_round = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn claude_headers() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-unified-5h-utilization",
            HeaderValue::from_static("0.42"),
        );
        h.insert(
            "anthropic-ratelimit-unified-5h-reset",
            HeaderValue::from_static("1900000000"),
        );
        h.insert(
            "anthropic-ratelimit-unified-7d-utilization",
            HeaderValue::from_static("1.0"),
        );
        let mut s = Snapshot::default();
        assert!(apply_claude_headers(&mut s, &h, Utc::now()));
        let five = s.windows.iter().find(|w| w.key == "five_hour").unwrap();
        assert!((five.used_pct - 42.0).abs() < 1e-9);
        assert_eq!(five.resets_at.unwrap().timestamp(), 1_900_000_000);
        assert_eq!(s.longest().unwrap().key, "seven_day");
        assert!(s.exhausted(Utc::now()));
    }

    #[test]
    fn codex_headers() {
        let mut h = HeaderMap::new();
        h.insert("x-codex-primary-used-percent", HeaderValue::from_static("12.5"));
        h.insert("x-codex-primary-window-minutes", HeaderValue::from_static("300"));
        h.insert("x-codex-primary-reset-after-seconds", HeaderValue::from_static("60"));
        h.insert("x-codex-secondary-used-percent", HeaderValue::from_static("80"));
        h.insert("x-codex-secondary-window-minutes", HeaderValue::from_static("10080"));
        let mut s = Snapshot::default();
        apply_codex_headers(&mut s, &h, Utc::now());
        assert_eq!(s.longest().unwrap().key, "secondary");
        assert!(!s.exhausted(Utc::now()));
    }

    #[test]
    fn usage_endpoints() {
        let now = Utc::now();
        let c = serde_json::json!({
            "five_hour": {"utilization": 10.0, "resets_at": "2030-01-01T00:00:00Z"},
            "seven_day": {"utilization": 55.0, "resets_at": "2030-01-05T00:00:00Z"},
            "limits": [{"kind": "weekly_scoped", "percent": 90.0, "resets_at": "2030-01-05T00:00:00Z",
                        "scope": {"model": {"display_name": "Fable"}}}],
            "extra_usage": {"is_enabled": false}
        });
        let s = parse_claude_usage(&c, now);
        assert_eq!(s.windows.len(), 3);
        assert_eq!(s.shared_windows().count(), 2);

        let x = serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 5, "reset_at": 1900000000, "limit_window_seconds": 18000},
            "secondary_window": {"used_percent": 70, "reset_at": 1900500000, "limit_window_seconds": 604800}
        }});
        let s = parse_codex_usage(&x, now);
        assert_eq!(s.longest().unwrap().duration_secs, Some(604800));
    }

    #[test]
    fn model_windows_match_whole_names_in_order() {
        let windows = |name: &str| Snapshot {
            windows: vec![Window {
                key: format!("weekly:{name}"),
                used_pct: 0.0,
                resets_at: None,
                duration_secs: None,
                model_scope: Some(name.into()),
            }],
            ..Snapshot::default()
        };
        for (name, model, matches) in [
            ("Fable", "claude-fable-5-1", true),
            ("Claude Fable 5.1", "claude-fable-5-1", true),
            ("Sonnet 4", "claude-sonnet-4-5", true),
            ("Sonnet 5", "claude-sonnet-4-5", false),
            ("Opus", "claude-fable-5-1", false),
            ("Claude", "claude-fable-5-1", false),
            ("5.1", "claude-fable-5-1", false),
            ("", "claude-fable-5-1", false),
        ] {
            assert_eq!(
                windows(name).model_window(model).is_some(),
                matches,
                "{name} vs {model}"
            );
        }
    }
}
