use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::accounts::{AccountEntry, Provider};
use crate::fsutil;
use crate::usage::Usage;

const SPEND_LIMIT: Duration = Duration::from_secs(25);
const RETRY_FOR: chrono::Duration = chrono::Duration::minutes(10);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LimitReset {
    pub id: String,
    pub label: String,
    pub left: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
}

#[derive(Debug)]
pub struct Spent {
    pub used: bool,
    pub message: String,
}

pub enum SpendError {
    Refused(String),
    Busy,
    NotSent(&'static str),
    Upstream(String),
    Unconfirmed {
        who: &'static str,
        label: String,
        left: u64,
        note: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Seen {
    left: u64,
    unconfirmed: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Attempt {
    reset: String,
    request_id: String,
    left: u64,
    at: DateTime<Utc>,
}

fn attempt_path(e: &AccountEntry, reset: &str) -> PathBuf {
    let digest = Sha256::digest(reset.as_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    e.journal.dir().join(format!("spend-{name}.json"))
}

fn attempts(e: &AccountEntry) -> Vec<(PathBuf, Attempt)> {
    let Ok(entries) = std::fs::read_dir(e.journal.dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("spend-"))
        })
        .filter_map(|path| match fsutil::read_json::<Attempt>(&path) {
            Ok(Some(attempt)) => Some((path, attempt)),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(account = %e.id, "unreadable reset attempt {}: {err:#}", path.display());
                None
            }
        })
        .collect()
}

fn clear_attempt(e: &AccountEntry, path: &std::path::Path) {
    if let Err(err) = fsutil::remove_durable(path) {
        tracing::warn!(account = %e.id, "could not remove a settled reset attempt: {err:#}");
    }
}

pub(crate) fn removal_blocker(e: &AccountEntry) -> Option<String> {
    let dir = e.journal.dir();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return dir.exists().then(|| {
            format!(
                "conflux could not read {}, which may hold a reset attempt",
                dir.display()
            )
        });
    };
    let now = Utc::now();
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_name().to_string_lossy().starts_with("spend-") {
            continue;
        }
        match fsutil::read_json::<Attempt>(&entry.path()) {
            Ok(Some(a)) if now - a.at >= RETRY_FOR => {}
            Ok(None) => {}
            Ok(Some(_)) => {
                return Some(
                    "it has a limit reset that is not confirmed yet. Use it again to settle it, or wait until 10 minutes after the first try".into(),
                );
            }
            Err(_) => {
                return Some(format!(
                    "conflux cannot read the reset attempt {}. Check the account's usage, then remove that file",
                    entry.path().display()
                ));
            }
        }
    }
    None
}

pub(crate) fn has_attempt(e: &AccountEntry, reset: &str) -> bool {
    attempt_path(e, reset).exists()
}

pub(crate) fn match_attempts(e: &AccountEntry, resets: &mut [LimitReset], listed: bool) {
    let now = Utc::now();
    for (path, attempt) in attempts(e) {
        let reset = resets.iter_mut().find(|r| r.id == attempt.reset);
        let settled = match &reset {
            Some(r) => r.left < attempt.left,
            None => listed,
        };
        if settled || now - attempt.at >= RETRY_FOR {
            clear_attempt(e, &path);
        } else if let Some(r) = reset {
            r.unconfirmed = true;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Sends {
    done: u64,
    pub(crate) running: bool,
}

#[derive(Default)]
pub(crate) struct Spends {
    busy: bool,
    pub(crate) sends: Sends,
}

pub(crate) struct SpendSlot<'a> {
    usage: &'a Usage,
    account: String,
    sending: bool,
    _gate: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl SpendSlot<'_> {
    pub(crate) fn sending(&mut self) {
        self.sending = true;
        let mut spends = self.usage.spends.lock().unwrap();
        spends.entry(self.account.clone()).or_default().sends.running = true;
    }
}

impl Drop for SpendSlot<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.usage.spends.lock().unwrap().get_mut(&self.account) {
            if self.sending {
                state.sends.running = false;
                state.sends.done += 1;
            }
            state.busy = false;
        }
    }
}

struct Target {
    url: String,
    who: &'static str,
}

pub(crate) fn claude_grant_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn time(raw: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn limit_name(limit: &str) -> &'static str {
    match limit {
        "five_hour" => "5-hour limit",
        "seven_day_opus" => "weekly Opus limit",
        "seven_day_sonnet" => "weekly Sonnet limit",
        _ => "weekly limit",
    }
}

fn why_claude_grant_waits(grant: &Value, status: &Value) -> String {
    if grant["paused"].as_bool() == Some(true) {
        return "paused".into();
    }
    let blocking = grant["blocking"].as_array().and_then(|b| b.first()?.as_str());
    let reason = grant["unavailable_reason"].as_str().or_else(|| {
        if !status["cooldown_until"].is_null() {
            Some("cooldown")
        } else {
            blocking.map(|_| "blocked")
        }
    });
    let blocked_by = |limit: &str| format!("blocked while the {} is reached", limit_name(limit));
    match reason {
        Some("cooldown") => "cooling down after a recent reset, try again in a minute".into(),
        Some("blocked") => blocked_by(blocking.unwrap_or("seven_day")),
        Some("blocked_five_hour") => blocked_by("five_hour"),
        Some("blocked_seven_day") => blocked_by("seven_day"),
        Some("blocked_opus") => blocked_by("seven_day_opus"),
        Some("blocked_sonnet") => blocked_by("seven_day_sonnet"),
        Some("blocked_other") => "blocked by another limit".into(),
        Some("cannot_clear") => "unable to clear the limit the account is at".into(),
        Some("needs_limit") => "usable only once the account reaches a limit it clears".into(),
        None if grant["use_requires_limit"].as_bool() != Some(false) => {
            "usable only once the account reaches a limit it clears".into()
        }
        _ => "not available right now".into(),
    }
}

pub fn from_claude_usage(status: &Value) -> Vec<LimitReset> {
    if status["eligible"].as_bool() != Some(true) {
        return Vec::new();
    }
    let grants = status["grants"].as_array().into_iter().flatten();
    grants
        .filter_map(|g| {
            let id = g["id"].as_str().filter(|id| claude_grant_id(id))?;
            let left = g["resets_left"].as_u64().filter(|n| *n > 0)?;
            let label = g["label"].as_str().map(str::trim).filter(|l| !l.is_empty());
            let label = label.map(String::from).unwrap_or_else(|| match g["type"].as_str() {
                Some("session") => "Session reset".into(),
                Some("weekly") => "Weekly reset".into(),
                _ => "Limit reset".into(),
            });
            Some(LimitReset {
                id: id.into(),
                label,
                left,
                expires_at: time(&g["ends_at"]),
                blocked: (g["paused"].as_bool() == Some(true) || g["usable_now"].as_bool() != Some(true))
                    .then(|| why_claude_grant_waits(g, status)),
                unconfirmed: false,
            })
        })
        .collect()
}

pub fn from_codex_credits(v: &Value) -> Option<Vec<LimitReset>> {
    let rows = v["credits"].as_array()?;
    let whole = |c: &Value| c["id"].as_str().is_some_and(|id| !id.is_empty()) && c["status"].is_string();
    if !rows.iter().all(whole) {
        return None;
    }
    let mut resets: Vec<LimitReset> = rows
        .iter()
        .filter(|c| c["status"].as_str() == Some("available"))
        .filter_map(|c| {
            let id = c["id"].as_str().filter(|id| !id.is_empty())?;
            let title = c["title"].as_str().map(str::trim).filter(|t| !t.is_empty());
            Some(LimitReset {
                id: id.into(),
                label: title.unwrap_or("Reset credit").into(),
                left: 1,
                expires_at: time(&c["expires_at"]),
                blocked: None,
                unconfirmed: false,
            })
        })
        .collect();
    resets.sort_by(|a, b| {
        let soonest = |r: &LimitReset| r.expires_at.unwrap_or(DateTime::<Utc>::MAX_UTC);
        (soonest(a), &a.id).cmp(&(soonest(b), &b.id))
    });
    Some(resets)
}

fn claude_spent(v: &Value, label: &str, retry: bool) -> Option<Spent> {
    let because = v["reason"]
        .as_str()
        .map(|r| format!(" ({})", r.replace('_', " ")))
        .unwrap_or_default();
    let result = v["result"].as_str()?;
    let used = result == "reset" || (retry && result == "already_used");
    let message = match result {
        "reset" => {
            let mut cleared: Vec<&str> = Vec::new();
            for name in v["cleared"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if !cleared.contains(&limit_name(name)) {
                    cleared.push(limit_name(name));
                }
            }
            let cleared = match cleared.is_empty() {
                true => String::new(),
                false => format!(" It cleared the {}.", cleared.join(" and ")),
            };
            let left = v["resets_left"]
                .as_u64()
                .map(|n| format!(" {n} left."))
                .unwrap_or_default();
            format!("Used the {label}.{cleared}{left}")
        }
        "already_used" if retry => format!("Anthropic says the earlier request used the {label}."),
        "already_used" => format!("Anthropic says the {label} was already used{because}."),
        "not_limited" => {
            format!("Anthropic kept the {label}, because the account is not at a limit it clears{because}.")
        }
        "cooldown" => {
            format!("Anthropic kept the {label}, because a reset was used moments ago. Try again in a minute.")
        }
        "ineligible" => format!("Anthropic says this account cannot use limit resets{because}."),
        _ => return None,
    };
    Some(Spent { used, message })
}

fn codex_spent(v: &Value, label: &str, retry: bool) -> Option<Spent> {
    let code = v["code"].as_str()?;
    let message = match code {
        "reset" => match v["windows_reset"].as_i64() {
            Some(1) => format!("Used the {label}. It reset 1 usage limit."),
            Some(n) if n > 1 => format!("Used the {label}. It reset {n} usage limits."),
            _ => format!("Used the {label}."),
        },
        "already_redeemed" if retry => format!("OpenAI says the earlier request used the {label}."),
        "already_redeemed" => format!("OpenAI says the {label} was already used."),
        "nothing_to_reset" => format!("OpenAI kept the {label}, because the account has no usage to reset."),
        "no_credit" => "OpenAI says this account has no reset credit left.".into(),
        _ => return None,
    };
    Some(Spent {
        used: code == "reset" || (retry && code == "already_redeemed"),
        message,
    })
}

impl Usage {
    pub(crate) async fn codex_credits(&self, e: &AccountEntry) -> anyhow::Result<Vec<LimitReset>> {
        let url = format!("{}/wham/rate-limit-reset-credits", self.ep.chatgpt_backend);
        let resp = self.signed(reqwest::Method::GET, url, e).send().await?;
        let v: Value = resp.error_for_status()?.json().await?;
        from_codex_credits(&v).ok_or_else(|| anyhow::anyhow!("the answer has no credit list"))
    }

    pub(crate) async fn start_spend(&self, account: &str) -> Result<SpendSlot<'_>, SpendError> {
        let gate = self.spend_gate.read().await;
        if self.is_paused() {
            return Err(SpendError::Refused(
                "the hub is handing off to a new process. Try again in a minute.".into(),
            ));
        }
        let mut spends = self.spends.lock().unwrap();
        let state = spends.entry(account.to_string()).or_default();
        if state.busy {
            return Err(SpendError::Busy);
        }
        state.busy = true;
        drop(spends);
        Ok(SpendSlot {
            usage: self,
            account: account.to_string(),
            sending: false,
            _gate: gate,
        })
    }

    fn spend_target(&self, e: &AccountEntry) -> Result<Target, SpendError> {
        match e.provider {
            Provider::Claude => {
                let identity = e.credentials().identity;
                let org = identity
                    .split_once(':')
                    .and_then(|(_, org)| uuid::Uuid::parse_str(org).ok())
                    .ok_or_else(|| {
                        SpendError::Refused(
                            "conflux does not know this account's organization. Log in to it again with `conflux login claude`."
                                .into(),
                        )
                    })?;
                Ok(Target {
                    url: format!("{}/api/organizations/{org}/reset_rate_limits", self.ep.anthropic_api),
                    who: "Anthropic",
                })
            }
            Provider::Codex => Ok(Target {
                url: format!("{}/wham/rate-limit-reset-credits/consume", self.ep.chatgpt_backend),
                who: "OpenAI",
            }),
            Provider::Grok | Provider::Muse => Err(SpendError::Refused(format!(
                "{} accounts have no limit resets",
                e.provider.display_name()
            ))),
        }
    }

    fn mark_unconfirmed(&self, account: &str, reset: &str, unconfirmed: bool) {
        let mut snaps = self.snaps_mut();
        let listed = snaps.get_mut(account).into_iter().flat_map(|s| s.resets.iter_mut());
        for r in listed.filter(|r| r.id == reset) {
            r.unconfirmed = unconfirmed;
        }
    }

    pub async fn spend_reset(
        &self,
        e: &AccountEntry,
        id: &str,
        seen: Option<Seen>,
        still_listed: impl FnOnce() -> bool,
    ) -> Result<Spent, SpendError> {
        let target = self.spend_target(e)?;
        let mut slot = self.start_spend(&e.id).await?;
        let _account = e.op_lock.lock().await;
        if !still_listed() {
            return Err(SpendError::Refused(format!("{} was removed", e.id)));
        }
        let Some(reset) = self.get(&e.id).resets.into_iter().find(|r| r.id == id) else {
            return Err(SpendError::Refused(format!(
                "{} has no reset {id}. Run `conflux reset {}` to list its resets.",
                e.id, e.id
            )));
        };
        let path = attempt_path(e, &reset.id);
        let earlier = fsutil::read_json::<Attempt>(&path).map_err(|err| {
            SpendError::Refused(format!(
                "conflux could not read the earlier try at {}, so it sent nothing: {err:#}",
                path.display()
            ))
        })?;
        if let Some(old) = earlier.as_ref().filter(|a| Utc::now() - a.at >= RETRY_FOR) {
            if !self.get(&e.id).polled_at.is_some_and(|t| t > old.at) {
                return Err(SpendError::Refused(format!(
                    "The earlier try for the {} is more than 10 minutes old, and conflux has not read its count since, so it sent nothing. Check the account's usage, then try again.",
                    reset.label
                )));
            }
            clear_attempt(e, &path);
            self.mark_unconfirmed(&e.id, &reset.id, false);
            return Err(SpendError::Refused(format!(
                "The earlier try for the {} is more than 10 minutes old, so conflux no longer repeats it and sent nothing. Check the count, then use the reset again.",
                reset.label
            )));
        }
        let retry = earlier.is_some();
        if reset.unconfirmed && !retry {
            return Err(SpendError::Refused(format!(
                "The {} was marked not confirmed, but its earlier try has since settled, so conflux sent nothing. Check the account's usage, then use it again.",
                reset.label
            )));
        }
        if seen.is_some_and(|s| s.left != reset.left || s.unconfirmed != retry) {
            return Err(SpendError::Refused(format!(
                "The {} changed since you looked, so conflux sent nothing. Check it, then use it again.",
                reset.label
            )));
        }
        let attempt = earlier.unwrap_or_else(|| Attempt {
            reset: reset.id.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            left: reset.left,
            at: Utc::now(),
        });
        let saved =
            fsutil::ensure_private_dir(e.journal.dir()).and_then(|()| fsutil::write_json_durable(&path, &attempt));
        if let Err(err) = saved {
            return Err(SpendError::Refused(format!(
                "conflux could not save the reset attempt, so it sent nothing: {err:#}"
            )));
        }
        slot.sending();
        match self.send_spend(e, &target, &attempt, retry, &reset.label).await {
            Ok(spent) if spent.used => {
                clear_attempt(e, &path);
                self.forget_resets(&e.id);
                Ok(spent)
            }
            Err(unconfirmed @ SpendError::Unconfirmed { .. }) => {
                self.mark_unconfirmed(&e.id, &reset.id, true);
                Err(unconfirmed)
            }
            answer if retry => {
                let note = match answer {
                    Ok(spent) => spent.message,
                    Err(SpendError::Upstream(why) | SpendError::Refused(why)) => why,
                    Err(SpendError::NotSent(who)) => format!("conflux could not reach {who} for the retry."),
                    Err(_) => String::new(),
                };
                self.mark_unconfirmed(&e.id, &reset.id, true);
                Err(SpendError::Unconfirmed {
                    who: target.who,
                    label: reset.label.clone(),
                    left: attempt.left,
                    note: Some(note).filter(|n| !n.is_empty()),
                })
            }
            answer => {
                clear_attempt(e, &path);
                answer
            }
        }
    }

    async fn send_spend(
        &self,
        e: &AccountEntry,
        target: &Target,
        attempt: &Attempt,
        retry: bool,
        label: &str,
    ) -> Result<Spent, SpendError> {
        let who = target.who;
        let unconfirmed = |why: String| {
            tracing::warn!(account = %e.id, "a limit reset was sent, but its outcome is unknown: {why}");
            SpendError::Unconfirmed {
                who,
                label: label.to_string(),
                left: attempt.left,
                note: None,
            }
        };
        let body = match e.provider {
            Provider::Claude => {
                json!({ "program": "cedar_ember", "grant_id": attempt.reset, "request_id": attempt.request_id })
            }
            _ => json!({ "redeem_request_id": attempt.request_id, "credit_id": attempt.reset }),
        };
        let resp = self
            .signed_on(&self.spend_http, reqwest::Method::POST, target.url.clone(), e)
            .json(&body)
            .timeout(SPEND_LIMIT)
            .send()
            .await
            .map_err(|err| match err.is_connect() {
                true => SpendError::NotSent(who),
                false => unconfirmed(err.to_string()),
            })?;
        match resp.status().as_u16() {
            200..300 => {}
            429 => {
                return Err(SpendError::Upstream(format!(
                    "{who} is rate limiting reset requests. Try again later."
                )));
            }
            401 | 403 => {
                return Err(SpendError::Upstream(format!(
                    "{who} refused this account's login. Log in to it again with `conflux login {}`.",
                    e.provider.as_str()
                )));
            }
            400..500 => {
                return Err(SpendError::Upstream(format!(
                    "{who} refused the request with HTTP {}.",
                    resp.status()
                )));
            }
            _ => return Err(unconfirmed(format!("HTTP {}", resp.status()))),
        }
        let v: Value = resp.json().await.map_err(|err| unconfirmed(err.to_string()))?;
        let spent = match e.provider {
            Provider::Claude => claude_spent(&v, label, retry),
            _ => codex_spent(&v, label, retry),
        };
        spent.ok_or_else(|| unconfirmed(format!("unknown answer {v}")))
    }
}
