use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, Provider};
use crate::usage::Usage;

const SPEND_LIMIT: Duration = Duration::from_secs(25);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LimitReset {
    pub id: String,
    pub label: String,
    pub left: u64,
    pub expires_at: Option<DateTime<Utc>>,
    pub blocked: Option<String>,
}

#[derive(Debug)]
pub struct Spent {
    pub used: bool,
    pub message: String,
}

pub enum SpendError {
    Refused(String),
    Busy,
    Upstream(String),
    Unconfirmed {
        who: &'static str,
        label: String,
        left: u64,
    },
}

struct Spending<'a> {
    usage: &'a Usage,
    account: String,
}

impl Drop for Spending<'_> {
    fn drop(&mut self) {
        self.usage.forget_resets(&self.account);
        self.usage.spending.lock().unwrap().remove(&self.account);
    }
}

fn claude_grant_id(id: &str) -> bool {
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
        .filter(|g| g["paused"].as_bool() != Some(true))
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
                blocked: (g["usable_now"].as_bool() != Some(true)).then(|| why_claude_grant_waits(g, status)),
            })
        })
        .collect()
}

pub fn from_codex_credits(v: &Value) -> Option<Vec<LimitReset>> {
    let mut credits: Vec<(&str, String, Option<DateTime<Utc>>)> = v["credits"]
        .as_array()?
        .iter()
        .filter(|c| c["status"].as_str() == Some("available"))
        .filter_map(|c| {
            let id = c["id"].as_str().filter(|id| !id.is_empty())?;
            let title = c["title"].as_str().map(str::trim).filter(|t| !t.is_empty());
            Some((id, title.unwrap_or("Reset credit").to_string(), time(&c["expires_at"])))
        })
        .collect();
    credits.sort_by_key(|(id, _, expires)| (expires.unwrap_or(DateTime::<Utc>::MAX_UTC), *id));
    let mut resets: Vec<LimitReset> = Vec::new();
    for (id, label, expires_at) in credits {
        match resets.iter_mut().find(|r| r.label == label) {
            Some(r) => r.left += 1,
            None => resets.push(LimitReset {
                id: id.into(),
                label,
                left: 1,
                expires_at,
                blocked: None,
            }),
        }
    }
    Some(resets)
}

fn claude_spent(v: &Value, label: &str) -> Option<Spent> {
    let because = v["reason"]
        .as_str()
        .map(|r| format!(" ({})", r.replace('_', " ")))
        .unwrap_or_default();
    let result = v["result"].as_str()?;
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
    Some(Spent {
        used: result == "reset",
        message,
    })
}

fn codex_spent(v: &Value, label: &str) -> Option<Spent> {
    let code = v["code"].as_str()?;
    let message = match code {
        "reset" => match v["windows_reset"].as_i64() {
            Some(1) => format!("Used the {label}. It reset 1 usage limit."),
            Some(n) if n > 1 => format!("Used the {label}. It reset {n} usage limits."),
            _ => format!("Used the {label}."),
        },
        "nothing_to_reset" => format!("OpenAI kept the {label}, because the account has no usage to reset."),
        "no_credit" => "OpenAI says this account has no reset credit left.".into(),
        "already_redeemed" => format!("OpenAI says the {label} was already used."),
        _ => return None,
    };
    Some(Spent {
        used: code == "reset",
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

    fn spend_request(&self, e: &AccountEntry, id: &str) -> Result<(String, Value, &'static str), SpendError> {
        let request_id = uuid::Uuid::new_v4().to_string();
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
                let url = format!("{}/api/organizations/{org}/reset_rate_limits", self.ep.anthropic_api);
                let body = json!({ "program": "cedar_ember", "grant_id": id, "request_id": request_id });
                Ok((url, body, "Anthropic"))
            }
            Provider::Codex => {
                let url = format!("{}/wham/rate-limit-reset-credits/consume", self.ep.chatgpt_backend);
                let body = json!({ "redeem_request_id": request_id, "credit_id": id });
                Ok((url, body, "OpenAI"))
            }
            Provider::Grok | Provider::Muse => Err(SpendError::Refused(format!(
                "{} accounts have no limit resets",
                e.provider.display_name()
            ))),
        }
    }

    pub async fn spend_reset(
        &self,
        e: &AccountEntry,
        id: &str,
        still_listed: impl FnOnce() -> bool,
        when_used: impl FnOnce(),
    ) -> Result<Spent, SpendError> {
        let (url, body, who) = self.spend_request(e, id)?;
        if !self.spending.lock().unwrap().insert(e.id.clone()) {
            return Err(SpendError::Busy);
        }
        let refuse = |why: String| {
            self.spending.lock().unwrap().remove(&e.id);
            Err(SpendError::Refused(why))
        };
        let _account = e.op_lock.lock().await;
        if self.is_paused() {
            return refuse("the hub is handing off to a new process. Try again in a minute.".into());
        }
        if !still_listed() {
            return refuse(format!("{} was removed", e.id));
        }
        let Some(reset) = self.get(&e.id).resets.into_iter().find(|r| r.id == id) else {
            return refuse(format!(
                "{} has no reset {id}. Run `conflux reset {}` to list its resets.",
                e.id, e.id
            ));
        };
        let _spending = Spending {
            usage: self,
            account: e.id.clone(),
        };
        let spent = self.send_spend(e, url, body, who, &reset).await;
        if matches!(spent, Err(SpendError::Unconfirmed { .. })) {
            let mut unsettled = self.unsettled.lock().unwrap();
            unsettled.retain(|u| u.account != e.id || u.reset != reset.id);
            unsettled.push(crate::usage::Unsettled {
                account: e.id.clone(),
                reset: reset.id.clone(),
                left: reset.left,
                at: Utc::now(),
            });
        }
        let spent = spent?;
        if spent.used {
            when_used();
        }
        Ok(spent)
    }

    async fn send_spend(
        &self,
        e: &AccountEntry,
        url: String,
        body: Value,
        who: &'static str,
        reset: &LimitReset,
    ) -> Result<Spent, SpendError> {
        let label = reset.label.as_str();
        let unconfirmed = |why: String| {
            tracing::warn!(account = %e.id, "a limit reset was sent, but its outcome is unknown: {why}");
            SpendError::Unconfirmed {
                who,
                label: reset.label.clone(),
                left: reset.left,
            }
        };
        let resp = self
            .signed_on(&self.spend_http, reqwest::Method::POST, url, e)
            .json(&body)
            .timeout(SPEND_LIMIT)
            .send()
            .await
            .map_err(|err| unconfirmed(err.to_string()))?;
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
            Provider::Claude => claude_spent(&v, label),
            _ => codex_spent(&v, label),
        };
        spent.ok_or_else(|| unconfirmed(format!("unknown answer {v}")))
    }
}
