use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, TimeZone, Timelike, Utc};
use http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, CreditMode, Provider, Receipt, RefreshState, Settings, Store};
use crate::config::Endpoints;
use crate::fsutil;

pub const STALE_AFTER: chrono::Duration = chrono::Duration::minutes(30);
const HISTORY_KEPT: chrono::Duration = chrono::Duration::days(7);
const HISTORY_STEP: chrono::Duration = chrono::Duration::minutes(15);
const POLL_EVERY: Duration = Duration::from_secs(5 * 60);
const AUTO_RESET_WINDOW: TimeDelta = TimeDelta::minutes(10);
const CODEX_APPLIES_A_RESET_WITHIN: Duration = Duration::from_secs(30);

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

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Credits {
    pub balance: f64,
    pub checked_at: DateTime<Utc>,
}

impl Credits {
    fn grok(wallet: &Value, now: DateTime<Utc>) -> Option<Self> {
        let cents = if wallet.as_object()?.is_empty() {
            0
        } else {
            let val = &wallet["val"];
            val.as_i64().or_else(|| val.as_str()?.parse().ok())?
        };
        (0..=9_007_199_254_740_991).contains(&cents).then_some(Self {
            balance: cents as f64 / 100.0,
            checked_at: now,
        })
    }

    fn from_json(v: &Value, now: DateTime<Utc>) -> Option<Self> {
        let balance = &v["balance"];
        Self::read(
            v["has_credits"].as_bool(),
            v["unlimited"].as_bool(),
            balance.as_f64().or_else(|| balance.as_str()?.parse().ok()),
            now,
        )
    }

    fn read(
        has_credits: Option<bool>,
        unlimited: Option<bool>,
        balance: Option<f64>,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        let balance = match (has_credits, unlimited) {
            (Some(false), _) => 0.0,
            (Some(true), Some(false)) => balance.filter(|v| v.is_finite() && *v >= 0.0)?,
            _ => return None,
        };
        Some(Self {
            balance,
            checked_at: now,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtraUsage {
    pub enabled: bool,
    pub spent: Option<String>,
    pub monthly_limit: Option<String>,
    pub checked_at: DateTime<Utc>,
}

impl ExtraUsage {
    fn claude(v: &Value, now: DateTime<Utc>) -> Option<Self> {
        let enabled = v["is_enabled"].as_bool()?;
        let amount = |field: &str| {
            let minor = v[field].as_f64().filter(|n| *n >= 0.0)?;
            let currency = v["currency"].as_str()?.to_ascii_uppercase();
            let decimals = match &v["decimal_places"] {
                Value::Null => match currency.as_str() {
                    "USD" | "EUR" | "GBP" | "CAD" | "AUD" | "INR" => 2,
                    "JPY" | "KRW" => 0,
                    _ => return None,
                },
                n => n.as_u64().filter(|n| *n <= 6)? as usize,
            };
            if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
                return None;
            }
            let value = minor / 10f64.powi(decimals as i32);
            Some(format!("{currency} {value:.decimals$}"))
        };
        Some(Self {
            enabled,
            spent: if !enabled && v["used_credits"].as_f64() == Some(0.0) {
                None
            } else {
                amount("used_credits")
            },
            monthly_limit: amount("monthly_limit"),
            checked_at: now,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub windows: Vec<Window>,
    pub overage_in_use: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reset_credits: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_expiries: Vec<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<Credits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<ExtraUsage>,
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub polled_at: Option<DateTime<Utc>>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Snapshot {
    pub fn allows_overage(&self, provider: Provider, settings: &Settings) -> bool {
        match provider {
            Provider::Codex | Provider::Grok => {
                settings.credit_mode != CreditMode::Off && self.credits.is_some_and(|c| c.balance > 0.0)
            }
            Provider::Claude => settings.allow_overage,
            Provider::Muse => false,
        }
    }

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
            .any(|w| w.used_pct >= 100.0 && w.resets_at.map_or_else(|| self.is_fresh(now), |r| r > now))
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
    let flag = |name| match header(h, name)?.to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    };
    if h.contains_key("x-codex-credits-has-credits")
        || h.contains_key("x-codex-credits-balance")
        || h.contains_key("x-codex-credits-unlimited")
    {
        s.credits = Credits::read(
            flag("x-codex-credits-has-credits"),
            flag("x-codex-credits-unlimited"),
            header(h, "x-codex-credits-balance").and_then(|v| v.parse().ok()),
            now,
        );
    }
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
    let mut s = Snapshot::default();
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
    s.extra_usage = ExtraUsage::claude(&v["extra_usage"], now);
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
    s.credits = Credits::from_json(&v["credits"], now);
    s.reset_credits = v["rate_limit_reset_credits"]["available_count"].as_u64().unwrap_or(0);
    s.updated_at = Some(now);
    s.polled_at = Some(now);
    s
}

pub fn parse_grok_usage(v: &Value, now: DateTime<Utc>) -> Snapshot {
    let mut s = Snapshot::default();
    let c = &v["config"];
    s.credits = Credits::grok(&c["prepaidBalance"], now);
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

async fn codex_answer(req: reqwest::RequestBuilder) -> anyhow::Result<Value> {
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("Codex answered with HTTP {status}");
    }
    Ok(resp.json().await?)
}

fn available_resets(credits: &[Value], now: DateTime<Utc>) -> impl Iterator<Item = (&str, Option<DateTime<Utc>>)> {
    credits
        .iter()
        .filter(|c| c["status"] == "available")
        .filter(|c| c["reset_type"].as_str().is_none_or(|t| t == "codex_rate_limits"))
        .filter(|c| c["is_supported_by_plan"] != false)
        .filter_map(move |c| {
            let expires = match &c["expires_at"] {
                Value::String(raw) => parse_reset(raw),
                Value::Number(n) => parse_reset(&n.to_string()),
                _ => None,
            };
            let id = c["id"].as_str().filter(|id| !id.trim().is_empty())?;
            expires.is_none_or(|t| t > now).then_some((id, expires))
        })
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
    resets: Mutex<HashMap<String, Arc<tokio::sync::Mutex<PendingResets>>>>,
    http: reqwest::Client,
    ep: Endpoints,
}

pub enum ResetOutcome {
    Reset,
    Busy,
    NoCredit,
    NothingToReset,
}

#[derive(Default)]
struct PendingResets {
    manual: Option<UnansweredReset>,
    automatic: Option<UnansweredReset>,
}

struct UnansweredReset {
    credit_id: String,
    request_id: String,
    expires_at: Option<DateTime<Utc>>,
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
            resets: Mutex::default(),
            http,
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
        json!({
            "snaps": *self.snaps.read().unwrap(),
            "history": *self.history.read().unwrap(),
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
        let mut snap = self.snaps.read().unwrap().get(id).cloned().unwrap_or_default();
        let now = Utc::now();
        snap.credits = snap.credits.filter(|c| now - c.checked_at < STALE_AFTER);
        snap.extra_usage = snap.extra_usage.filter(|x| now - x.checked_at < STALE_AFTER);
        snap
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn invalidate(&self, id: &str) {
        if let Some(s) = self.snaps.write().unwrap().get_mut(id) {
            s.updated_at = None;
        }
    }

    fn observe(&self, id: &str, apply: impl FnOnce(&mut Snapshot, DateTime<Utc>) -> bool) {
        let now = Utc::now();
        let mut snaps = self.snaps.write().unwrap();
        let s = snaps.entry(id.to_string()).or_default();
        if apply(s, now) {
            let s = s.clone();
            drop(snaps);
            self.record(id, s.shared_windows(), now);
        }
    }

    pub fn observe_headers(&self, id: &str, provider: Provider, h: &HeaderMap) {
        self.observe(id, |s, now| match provider {
            Provider::Claude => apply_claude_headers(s, h, now),
            Provider::Codex => apply_codex_headers(s, h, now),
            Provider::Grok | Provider::Muse => false,
        });
    }

    pub fn observe_event(&self, id: &str, provider: Provider, v: &Value) {
        match (provider, v["type"].as_str()) {
            (Provider::Codex, Some("codex.rate_limits")) => {
                if ["metered_limit_name", "limit_name", "limit_id"]
                    .iter()
                    .filter_map(|key| v[*key].as_str().map(str::trim))
                    .any(|name| !name.is_empty() && !name.eq_ignore_ascii_case("codex"))
                {
                    return;
                }
                let h = crate::ws::rate_limit_headers(v);
                self.observe(id, |s, now| {
                    if let Some(credits) = v.get("credits") {
                        s.credits = Credits::from_json(credits, now);
                    }
                    apply_codex_headers(s, &h, now)
                });
            }
            (Provider::Muse, Some("response.subscription_usage")) => {
                self.observe(id, |s, now| apply_muse_subscription(s, &v["subscription"], now));
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub fn set(&self, id: &str, s: Snapshot) {
        self.snaps.write().unwrap().insert(id.to_string(), s);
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
        let creds = e.credentials();
        let token = &creds.grant.access_token;
        let req = match e.provider {
            Provider::Claude => self
                .http
                .get(format!("{}/api/oauth/usage", self.ep.anthropic_api))
                .header("anthropic-beta", "oauth-2025-04-20")
                .header("User-Agent", "claude-code/2.1.273")
                .bearer_auth(token),
            Provider::Codex => self.codex_request(reqwest::Method::GET, "wham/usage", e),
            Provider::Grok => self
                .http
                .get(format!("{}/billing?format=credits", self.ep.grok_api))
                .header("x-xai-token-auth", "xai-grok-cli")
                .bearer_auth(token),
            Provider::Muse => crate::oauth::muse_mint(&self.http, &self.ep, &creds.grant.refresh_token),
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
        if !status.is_success() {
            anyhow::bail!("usage endpoint returned HTTP {status}");
        }
        let body: Value = resp.json().await?;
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
            } else if e.provider == Provider::Grok {
                slot.credits = snap.credits;
            }
            if slot.credits.is_some() {
                return Ok(());
            }
            anyhow::bail!("the {} usage response has no usage", e.provider.display_name());
        }
        let mut snaps = self.snaps.write().unwrap();
        if let Some(old) = snaps.get_mut(&e.id) {
            if e.provider == Provider::Codex {
                for w in old
                    .shared_windows()
                    .filter(|w| w.used_pct >= 100.0 && w.resets_at.is_some_and(|r| r > now))
                {
                    if !snap.windows.iter().any(|new| new.key == w.key) {
                        snap.windows.push(w.clone());
                    }
                }
            }
            snap.overage_in_use = old.overage_in_use && snap.exhausted(now);
            if body["rate_limit_reset_credits"]["available_count"].is_null() {
                snap.reset_credits = old.reset_credits;
            }
            if snap.reset_credits == old.reset_credits {
                snap.reset_expiries = std::mem::take(&mut old.reset_expiries);
            }
        }
        let windows = snap.windows.clone();
        snaps.insert(e.id.clone(), snap);
        drop(snaps);
        self.record(&e.id, windows.iter(), now);
        Ok(())
    }

    fn codex_request(&self, method: reqwest::Method, path: &str, e: &AccountEntry) -> reqwest::RequestBuilder {
        let creds = e.credentials();
        let mut r = self
            .http
            .request(method, format!("{}/{path}", self.ep.chatgpt_backend))
            .header("OpenAI-Beta", "codex-1")
            .header("Originator", "codex_cli_rs")
            .timeout(Duration::from_secs(30))
            .bearer_auth(&creds.grant.access_token);
        if let Some(acct) = &creds.chatgpt_account_id {
            r = r.header("Chatgpt-Account-Id", acct);
        }
        r
    }

    async fn list_resets(&self, e: &AccountEntry) -> anyhow::Result<Vec<Value>> {
        let started = Utc::now();
        let v = codex_answer(self.codex_request(reqwest::Method::GET, "wham/rate-limit-reset-credits", e)).await?;
        let credits = v["credits"].as_array().cloned().unwrap_or_default();
        self.cache_reset_expiries(e, &credits, None, started);
        Ok(credits)
    }

    fn cache_reset_expiries(&self, e: &AccountEntry, credits: &[Value], spent: Option<&str>, started: DateTime<Utc>) {
        let mut expiries = Vec::new();
        let mut listed = 0;
        let mut includes_spent = false;
        for (id, expires) in available_resets(credits, Utc::now()) {
            listed += 1;
            if Some(id) == spent {
                includes_spent = true;
            } else {
                expiries.extend(expires);
            }
        }
        expiries.sort_unstable();
        if let Some(s) = self.snaps.write().unwrap().get_mut(&e.id)
            && s.polled_at.is_none_or(|at| at <= started)
        {
            if includes_spent && s.reset_credits == listed {
                s.reset_credits -= 1;
            }
            expiries.truncate(s.reset_credits as usize);
            s.reset_expiries = expiries;
        }
    }

    pub async fn poll_reset_expiries(&self, e: &AccountEntry) {
        if e.provider != Provider::Codex || self.get(&e.id).reset_credits == 0 || self.paused.load(Ordering::SeqCst) {
            return;
        }
        if let Err(err) = self.list_resets(e).await {
            tracing::warn!(account = %e.id, "could not list Codex reset expiries: {err}");
        }
    }

    pub async fn redeem_codex_reset(self: &Arc<Self>, e: &Arc<AccountEntry>) -> anyhow::Result<ResetOutcome> {
        self.redeem_reset(e, None).await
    }

    fn auto_reset_enabled(&self, store: &Store, e: &Arc<AccountEntry>) -> bool {
        let settings = e.settings();
        e.provider == Provider::Codex
            && settings.auto_reset
            && settings.enabled
            && !self.paused.load(Ordering::SeqCst)
            && e.needs_login().is_none()
            && store.get(&e.id).is_some_and(|current| Arc::ptr_eq(&current, e))
    }

    pub async fn check_expiring_reset(self: Arc<Self>, store: Arc<Store>, e: Arc<AccountEntry>) {
        for attempt in 0..2 {
            if attempt == 1 {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            if !self.auto_reset_enabled(&store, &e) {
                return;
            }
            match self.redeem_reset(&e, Some(&store)).await {
                Err(err) => tracing::warn!(account = %e.id, "automatic Codex reset failed: {err}"),
                Ok(ResetOutcome::Reset) => {
                    tracing::info!(account = %e.id, "used an expiring Codex reset");
                    return;
                }
                Ok(_) => return,
            }
        }
    }

    async fn redeem_reset(
        self: &Arc<Self>,
        e: &Arc<AccountEntry>,
        auto: Option<&Store>,
    ) -> anyhow::Result<ResetOutcome> {
        let slot = self.resets.lock().unwrap().entry(e.id.clone()).or_default().clone();
        let Ok(mut pending) = slot.try_lock_owned() else {
            return Ok(ResetOutcome::Busy);
        };
        let credits = match self.list_resets(e).await {
            Ok(credits) => credits,
            Err(err) if auto.is_none() && pending.manual.is_some() => {
                tracing::warn!(account = %e.id, "could not list Codex resets, so the unanswered one is sent again: {err}");
                Vec::new()
            }
            Err(err) => {
                if auto.is_none() {
                    self.poll_after_reset(e).await;
                }
                return Err(err);
            }
        };
        let PendingResets { manual, automatic } = &mut *pending;
        let (unanswered, other) = if auto.is_some() {
            (automatic, manual)
        } else {
            (manual, automatic)
        };
        let mut spent = None;
        let outcome = if let Some(u) = unanswered.as_ref()
            && credits
                .iter()
                .any(|c| c["id"] == u.credit_id && c["status"] == "redeemed")
        {
            *unanswered = None;
            Ok(ResetOutcome::Reset)
        } else {
            let now = Utc::now();
            let soonest = available_resets(&credits, now)
                .min_by_key(|(id, expires)| (expires.unwrap_or(DateTime::<Utc>::MAX_UTC), *id));
            if let Some(store) = auto {
                let Some((id, Some(expires))) = soonest else {
                    return Ok(ResetOutcome::NoCredit);
                };
                if expires - now > AUTO_RESET_WINDOW || !self.auto_reset_enabled(store, e) {
                    return Ok(ResetOutcome::NoCredit);
                }
                if let Some(previous) = unanswered.as_ref().filter(|u| u.credit_id != id) {
                    if previous.expires_at.is_some_and(|t| t > now) {
                        return Ok(ResetOutcome::Busy);
                    }
                    *unanswered = None;
                }
            }
            if unanswered.is_none()
                && let Some((id, _)) = soonest
                && other.as_ref().is_some_and(|u| u.credit_id == id)
            {
                *unanswered = other.take();
            }
            spent = unanswered
                .as_ref()
                .map(|u| u.credit_id.clone())
                .or_else(|| soonest.map(|(id, _)| id.to_owned()));
            self.consume_reset(e, unanswered, soonest).await
        };
        if matches!(outcome, Ok(ResetOutcome::Reset))
            && let Some(s) = self.snaps.write().unwrap().get_mut(&e.id)
        {
            s.reset_credits = 0;
            s.reset_expiries.clear();
        }
        if matches!(outcome, Ok(ResetOutcome::Reset)) || unanswered.is_some() {
            let (usage, e) = (self.clone(), e.clone());
            tokio::spawn(async move {
                tokio::time::sleep(CODEX_APPLIES_A_RESET_WITHIN).await;
                usage.poll_after_reset(&e).await;
                usage.poll_reset_expiries(&e).await;
            });
        }
        self.poll_after_reset(e).await;
        if matches!(outcome, Ok(ResetOutcome::Reset)) {
            self.cache_reset_expiries(e, &credits, spent.as_deref(), Utc::now());
        }
        outcome
    }

    async fn poll_after_reset(&self, e: &AccountEntry) {
        if let Err(err) = self.poll(e).await {
            tracing::warn!(account = %e.id, "usage poll after a banked reset failed: {err}");
        }
    }

    async fn consume_reset(
        &self,
        e: &AccountEntry,
        unanswered: &mut Option<UnansweredReset>,
        credit: Option<(&str, Option<DateTime<Utc>>)>,
    ) -> anyhow::Result<ResetOutcome> {
        let attempt = if let Some(attempt) = unanswered {
            if let Some((id, Some(expires))) = credit
                && id == attempt.credit_id
            {
                attempt.expires_at = Some(expires);
            }
            tracing::info!(account = %e.id, credit = %attempt.credit_id, "sending a reset that got no answer again");
            attempt
        } else {
            let Some((id, expires_at)) = credit else {
                return Ok(ResetOutcome::NoCredit);
            };
            unanswered.insert(UnansweredReset {
                credit_id: id.to_string(),
                request_id: uuid::Uuid::new_v4().to_string(),
                expires_at,
            })
        };
        let resp = self
            .codex_request(reqwest::Method::POST, "wham/rate-limit-reset-credits/consume", e)
            .json(&json!({ "redeem_request_id": attempt.request_id, "credit_id": attempt.credit_id }))
            .send()
            .await?;
        let status = resp.status();
        let still_pending = [
            http::StatusCode::UNAUTHORIZED,
            http::StatusCode::FORBIDDEN,
            http::StatusCode::CONFLICT,
            http::StatusCode::TOO_MANY_REQUESTS,
        ];
        if status.is_client_error() && !still_pending.contains(&status) {
            *unanswered = None;
            anyhow::bail!("Codex refused the reset with HTTP {status}");
        }
        if !status.is_success() {
            anyhow::bail!("Codex answered the reset with HTTP {status}");
        }
        let done: Value = resp.json().await?;
        let outcome = match done["code"].as_str() {
            Some("reset") => ResetOutcome::Reset,
            Some("nothing_to_reset") => ResetOutcome::NothingToReset,
            Some("no_credit") => ResetOutcome::NoCredit,
            Some("already_redeemed") => ResetOutcome::Reset,
            other => anyhow::bail!("Codex answered the reset with {other:?}"),
        };
        *unanswered = None;
        Ok(outcome)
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
                if !round_due && self.get(&e.id).updated_at.is_some() {
                    continue;
                }
                let poll = self.poll(&e).await;
                if let Err(err) = &poll {
                    tracing::warn!(account = %e.id, "usage poll failed: {err}");
                }
                if e.provider == Provider::Codex && self.get(&e.id).reset_credits > 0 {
                    if round_due && self.auto_reset_enabled(&store, &e) {
                        tokio::spawn(self.clone().check_expiring_reset(store.clone(), e));
                    } else if poll.is_ok() {
                        let usage = self.clone();
                        tokio::spawn(async move { usage.poll_reset_expiries(&e).await });
                    }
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

        let no_currency = json!({"extra_usage": {"is_enabled":true,"used_credits": 1250, "monthly_limit": null}});
        let extra = parse_claude_usage(&no_currency, now).extra_usage.unwrap();
        assert!(extra.enabled && extra.spent.is_none() && extra.monthly_limit.is_none());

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
