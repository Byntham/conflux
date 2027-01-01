use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DurationRound, TimeDelta};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts::{AccountEntry, CreditMode, Provider, RefreshState};
use crate::app::App;
use crate::guests::{Access, Guest};
use crate::hubstate::HubState;
use crate::machines;
use crate::oauth::{self, DeviceCode, DeviceToken, Pkce};
use crate::usage::{ResetOutcome, Snapshot};
use crate::{dashboard, router, setup, update};

const LOGIN_TTL: Duration = Duration::from_secs(15 * 60);
const FAILED_POLL_PAUSE: Duration = Duration::from_secs(5);

pub enum PendingLogin {
    Claude {
        pkce: Pkce,
        state: String,
        created: Instant,
    },
    Device {
        status: Arc<Mutex<LoginStatus>>,
        created: Instant,
    },
}

impl PendingLogin {
    fn created(&self) -> Instant {
        match self {
            PendingLogin::Claude { created, .. } | PendingLogin::Device { created, .. } => *created,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum LoginStatus {
    Pending { user_code: String, verify_url: String },
    Done { account: String, email: Option<String> },
    Failed { error: String },
}

#[derive(Default)]
pub struct Logins {
    map: Mutex<HashMap<String, PendingLogin>>,
}

impl Logins {
    fn insert(&self, p: PendingLogin) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut m = self.map.lock().unwrap();
        m.retain(|_, v| v.created().elapsed() < LOGIN_TTL);
        m.insert(id.clone(), p);
        id
    }
}

pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<T, ApiError>;

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{what} not found"))
}

fn bad_request(message: &str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Disabled,
    NeedsLogin,
    BillingBlocked,
    Cooling,
    OutOfQuota,
    ModelsCooling,
    CreditsOnly,
    Ready,
}

#[derive(Serialize)]
pub struct AccountView {
    pub id: String,
    pub provider: String,
    pub state: AccountState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frees_up_at: Option<chrono::DateTime<chrono::Utc>>,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub enabled: bool,
    pub allow_overage: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub serves_past_limit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_mode: Option<CreditMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_reset: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_rolling: Option<bool>,
    pub needs_login: Option<String>,
    pub refresh: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub billing_blocked: Option<String>,
    pub cooldowns: Vec<router::Cooldown>,
    pub usage: Snapshot,
}

fn to_the_minute(mut usage: Snapshot) -> Snapshot {
    let truncate = |at: chrono::DateTime<chrono::Utc>| at.duration_trunc(TimeDelta::minutes(1)).unwrap_or(at);
    usage.updated_at = usage.updated_at.map(truncate);
    if let Some(c) = &mut usage.credits {
        c.checked_at = truncate(c.checked_at);
    }
    if let Some(x) = &mut usage.extra_usage {
        x.checked_at = truncate(x.checked_at);
    }
    usage
}

pub fn account_view(app: &App, e: &AccountEntry) -> AccountView {
    let c = e.credentials();
    let s = e.settings();
    let usage = app.usage.get(&e.id);
    let allow_overage = usage.allows_overage(e.provider, &s);
    let serves_past_limit =
        allow_overage && (usage.overage_in_use || usage.extra_usage.as_ref().is_none_or(|x| x.enabled));
    let enabled = app.store.in_use(e);
    let needs_login = e.needs_login();
    let billing_blocked = app.router.billing_blocked(&e.id);
    let cooldowns = app.router.cooldowns(&e.id);
    let account_wide: Vec<_> = cooldowns.iter().filter(|c| c.scope == router::ACCOUNT).collect();
    let now = chrono::Utc::now();
    let at_limit = usage.at_plan_limit(e.provider, now);
    let state = if !enabled {
        AccountState::Disabled
    } else if needs_login.is_some() {
        AccountState::NeedsLogin
    } else if billing_blocked.is_some() {
        AccountState::BillingBlocked
    } else if !account_wide.is_empty() {
        AccountState::Cooling
    } else if at_limit && !serves_past_limit {
        AccountState::OutOfQuota
    } else if !cooldowns.is_empty() {
        AccountState::ModelsCooling
    } else if at_limit {
        AccountState::CreditsOnly
    } else {
        AccountState::Ready
    };
    let frees_up_at = matches!(state, AccountState::Cooling | AccountState::OutOfQuota)
        .then(|| router::frees_up_at(&usage, e.provider, serves_past_limit, &account_wide, now))
        .flatten();
    AccountView {
        id: e.id.clone(),
        provider: e.provider.to_string(),
        state,
        frees_up_at,
        email: c.email,
        plan: c.plan,
        enabled,
        allow_overage,
        serves_past_limit,
        credit_mode: e.provider.has_credit_balance().then_some(s.credit_mode),
        auto_reset: (e.provider == Provider::Codex).then_some(s.auto_reset),
        keep_rolling: crate::keeprolling::supported(e.provider).then_some(s.keep_rolling),
        needs_login,
        refresh: match e.refresh_state() {
            RefreshState::Normal => "ok".into(),
            RefreshState::RetryAt { at, .. } => format!("retry at {at}"),
            RefreshState::Unknown => "unknown".into(),
            RefreshState::Rejected(r) => format!("rejected: {r}"),
        },
        expires_at: c.grant.expires_at,
        billing_blocked,
        cooldowns,
        usage: to_the_minute(usage),
    }
}

pub async fn status(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<Value> {
    if !app.identify(from.ip()).await.is_owner() {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let mut status = json!({
            "role": app.cfg.role,
            "version": update::CURRENT,
            "hub": dashboard::hub_name(&app, host),
        });
        if app.is_backup() {
            status["backup_of"] = app.standing()["backup_of"].take();
        }
        return Json(status);
    }
    let accounts: Vec<_> = app
        .store
        .all()
        .iter()
        .filter(|e| e.credentials().generation > 0)
        .map(|e| account_view(&app, e))
        .collect();
    let waiting: Vec<_> = app
        .fleet()
        .into_iter()
        .filter(|m| m.access == Some(Access::Pending) && !app.is_backup())
        .map(|m| json!({ "id": m.id, "hostname": m.hostname, "user": m.user }))
        .collect();
    let mut status = app.standing();
    status["role"] = json!(app.cfg.role);
    status["version"] = json!(update::CURRENT);
    status["pid"] = json!(std::process::id());
    status["accounts"] = json!(accounts);
    status["guests_waiting"] = json!(waiting);
    Json(status)
}

#[derive(Deserialize)]
pub struct UpdateRequest {
    #[serde(default)]
    pub machines: Option<Vec<String>>,
}

pub async fn latest_release(updater: &update::Updater) -> ApiResult<String> {
    updater.check_latest().await.map_err(|e| {
        ApiError(
            StatusCode::BAD_GATEWAY,
            format!("could not check for a new release: {e:#}"),
        )
    })
}

pub async fn check_release(updater: &update::Updater) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "latest_version": latest_release(updater).await? })))
}

pub async fn check_update(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    check_release(&app.updater).await
}

pub async fn update(State(app): State<Arc<App>>, Json(req): Json<UpdateRequest>) -> ApiResult<Json<Value>> {
    let version = latest_release(&app.updater).await?;
    let mut started = Vec::new();
    let mut skipped = Vec::new();
    let mut hub_starts = false;
    for m in app.fleet() {
        if req.machines.as_ref().is_some_and(|only| !only.contains(&m.hostname)) {
            continue;
        }
        let is_hub = m.role == "hub";
        let obstacle = if !m.outdated {
            Some("already up to date")
        } else if m.guest {
            Some("guest machine")
        } else if !m.online {
            Some("offline")
        } else if m.update.as_ref().is_some_and(update::UpdateStatus::in_progress) {
            Some("already updating")
        } else if is_hub && app.hub_state.get() != HubState::Active {
            Some("the hub is moving")
        } else if !is_hub
            && !app
                .machines
                .send(m.key(), json!({ "type": "update", "version": version }))
        {
            Some("offline")
        } else {
            None
        };
        match obstacle {
            Some(reason) => skipped.push(json!({ "machine": m.hostname, "reason": reason })),
            None => {
                hub_starts |= is_hub;
                started.push(m.hostname);
            }
        }
    }
    let known: Vec<String> = app.fleet().into_iter().map(|m| m.hostname).collect();
    for name in req.machines.iter().flatten().filter(|name| !known.contains(name)) {
        skipped.push(json!({ "machine": name, "reason": "unknown machine" }));
    }
    if hub_starts {
        tokio::spawn(
            app.updater
                .clone()
                .run(version.clone(), app.lifecycle.clone(), app.clone()),
        );
    }
    Ok(Json(
        json!({ "version": version, "started": started, "skipped": skipped }),
    ))
}

#[derive(Deserialize)]
pub struct MachinePatch {
    routing: bool,
}

const ROUTING_CONFIRM_LIMIT: Duration = Duration::from_secs(5);

pub async fn update_machine(
    State(app): State<Arc<App>>,
    Path(hostname): Path<String>,
    Json(patch): Json<MachinePatch>,
) -> ApiResult<Json<Value>> {
    let on = patch.routing;
    let done = json!({ "machine": hostname, "routing": on });
    if hostname == app.machine_name() {
        let hub = app.clone();
        tokio::task::spawn_blocking(move || setup::set_routing(&hub.clients, &hub.paths.config_dir, hub.cfg.port, on))
            .await
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
        return Ok(Json(done));
    }
    let (machine, _) = app.machines.find(&hostname).ok_or_else(|| not_found("machine"))?;
    if machine.guest {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            format!("{hostname} is a guest machine. Its owner controls its routing."),
        ));
    }
    let offline = || ApiError(StatusCode::CONFLICT, format!("{hostname} is offline"));
    if !machine.online {
        return Err(offline());
    }
    if machine.routing.is_none() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("{hostname} runs an older conflux. Update it to change its routing from here."),
        ));
    }
    if !app.machines.send(machine.key(), machines::set_routing(on)) {
        return Err(offline());
    }
    if !app
        .machines
        .wait_for(machine.key(), ROUTING_CONFIRM_LIMIT, |m| m.routing == Some(on))
        .await
    {
        return Err(ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "{hostname} did not confirm the change. Update it if it runs an older conflux, or check its conflux log."
            ),
        ));
    }
    Ok(Json(done))
}

pub async fn claude_start(State(app): State<Arc<App>>) -> Json<Value> {
    let pkce = Pkce::generate();
    let state = oauth::new_state();
    let url = oauth::claude_authorize_url(&app.ep, &pkce, &state);
    let id = app.logins.insert(PendingLogin::Claude {
        pkce,
        state,
        created: Instant::now(),
    });
    Json(json!({ "login_id": id, "url": url }))
}

#[derive(Deserialize)]
pub struct ClaudeFinish {
    login_id: String,
    code: String,
}

pub async fn claude_finish(State(app): State<Arc<App>>, Json(req): Json<ClaudeFinish>) -> ApiResult<Json<Value>> {
    let pending = app.logins.map.lock().unwrap().remove(&req.login_id);
    let Some(PendingLogin::Claude { pkce, state, created }) = pending else {
        return Err(not_found("login"));
    };
    let exchanged = oauth::claude_exchange(&app.control_http, &app.ep, &req.code, &pkce, &state).await;
    let tokens = match exchanged {
        Ok(tokens) => tokens,
        Err(e) => {
            let again = PendingLogin::Claude { pkce, state, created };
            app.logins.map.lock().unwrap().insert(req.login_id, again);
            return Err(e.into());
        }
    };
    let e = app.refresher.install_login(tokens).await?;
    Ok(Json(json!({ "account": e.id, "email": e.credentials().email })))
}

pub async fn codex_start(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    let code = oauth::codex_device_start(&app.control_http, &app.ep).await?;
    Ok(start_device_login(&app, DeviceFlow::Codex, code))
}

pub async fn grok_start(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    let code = oauth::grok_device_start(&app.control_http, &app.ep).await?;
    Ok(start_device_login(&app, DeviceFlow::Grok, code))
}

pub async fn muse_start(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    let code = oauth::muse_device_start(&app.control_http, &app.ep).await?;
    Ok(start_device_login(&app, DeviceFlow::Muse, code))
}

enum DeviceFlow {
    Codex,
    Grok,
    Muse,
}

impl DeviceFlow {
    async fn poll(&self, app: &App, code: &DeviceCode) -> anyhow::Result<DeviceToken> {
        let (http, ep) = (&app.control_http, &app.ep);
        match self {
            DeviceFlow::Codex => oauth::codex_device_poll(http, ep, code).await,
            DeviceFlow::Grok => oauth::grok_device_poll(http, ep, &code.device_code).await,
            DeviceFlow::Muse => oauth::muse_device_poll(http, ep, &code.device_code).await,
        }
    }

    async fn log_in(&self, app: &App, approval: &Value) -> anyhow::Result<Arc<AccountEntry>> {
        let (http, ep) = (&app.control_http, &app.ep);
        let tokens = match self {
            DeviceFlow::Codex => oauth::codex_tokens(http, ep, approval).await?,
            DeviceFlow::Grok => oauth::grok_tokens(http, ep, approval).await?,
            DeviceFlow::Muse => oauth::muse_tokens(http, ep, approval).await?,
        };
        app.refresher.install_login(tokens).await
    }
}

fn start_device_login(app: &Arc<App>, flow: DeviceFlow, code: DeviceCode) -> Json<Value> {
    let pending = LoginStatus::Pending {
        user_code: code.user_code.clone(),
        verify_url: code.verify_url.clone(),
    };
    let status = Arc::new(Mutex::new(pending.clone()));
    let id = app.logins.insert(PendingLogin::Device {
        status: status.clone(),
        created: Instant::now(),
    });
    tokio::spawn(poll_device_login(app.clone(), flow, code, status));
    Json(json!({ "login_id": id, "status": pending }))
}

async fn poll_device_login(app: Arc<App>, flow: DeviceFlow, code: DeviceCode, status: Arc<Mutex<LoginStatus>>) {
    let mut interval_secs = code.interval_secs;
    let deadline = Instant::now() + LOGIN_TTL;
    let mut failed_poll = None;
    let outcome = loop {
        if Instant::now() > deadline {
            let timed_out = "timed out waiting for the device code to be entered";
            break Err(match failed_poll {
                Some(e) => anyhow::Error::context(e, timed_out),
                None => anyhow::anyhow!(timed_out),
            });
        }
        failed_poll = None;
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        match flow.poll(&app, &code).await {
            Ok(DeviceToken::Pending) => continue,
            Ok(DeviceToken::SlowDown) => interval_secs += 5,
            Ok(DeviceToken::Retry(e)) => {
                tracing::warn!("device login poll failed, trying again: {e:#}");
                failed_poll = Some(e);
                tokio::time::sleep(FAILED_POLL_PAUSE).await;
            }
            Ok(DeviceToken::Done(approval)) => break flow.log_in(&app, &approval).await,
            Err(e) => break Err(e),
        }
    };
    *status.lock().unwrap() = match outcome {
        Ok(e) => LoginStatus::Done {
            account: e.id.clone(),
            email: e.credentials().email,
        },
        Err(e) => LoginStatus::Failed {
            error: format!("{e:#}"),
        },
    };
}

pub async fn login_status(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult<Json<LoginStatus>> {
    let m = app.logins.map.lock().unwrap();
    match m.get(&id) {
        Some(PendingLogin::Device { status, .. }) => Ok(Json(status.lock().unwrap().clone())),
        _ => Err(not_found("login")),
    }
}

fn account(app: &App, id: &str) -> ApiResult<Arc<AccountEntry>> {
    app.store
        .get(id)
        .filter(|e| e.credentials().generation > 0)
        .ok_or_else(|| not_found("account"))
}

#[derive(Deserialize)]
pub struct SettingsPatch {
    enabled: Option<bool>,
    allow_overage: Option<bool>,
    credit_mode: Option<CreditMode>,
    auto_reset: Option<bool>,
    keep_rolling: Option<bool>,
}

pub async fn update_account(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(patch): Json<SettingsPatch>,
) -> ApiResult<Json<AccountView>> {
    app.refuse_on_backup()?;
    let e = account(&app, &id)?;
    if patch.credit_mode.is_some() && !e.provider.has_credit_balance() {
        return Err(bad_request("use conflux credits only for Codex and Grok accounts"));
    }
    if patch.allow_overage.is_some() && e.provider != Provider::Claude {
        return Err(bad_request(
            "only Claude supports overage. Use conflux credits for Codex and Grok",
        ));
    }
    if patch.auto_reset.is_some() && e.provider != Provider::Codex {
        return Err(bad_request("only Codex accounts have banked resets"));
    }
    if patch.keep_rolling.is_some() && !crate::keeprolling::supported(e.provider) {
        return Err(bad_request(
            "only Claude, Codex and Muse accounts have a five-hour window",
        ));
    }
    let settings = e.update_settings(|s| {
        if let Some(v) = patch.keep_rolling {
            s.keep_rolling = v;
        }
        if let Some(v) = patch.auto_reset {
            s.auto_reset = v;
        }
        if let Some(mode) = patch.credit_mode {
            s.credit_mode = mode;
        }
        if let Some(v) = patch.enabled {
            s.enabled = v;
        }
        if let Some(v) = patch.allow_overage {
            s.allow_overage = v;
        }
    })?;
    if e.provider == Provider::Codex
        && settings.auto_reset
        && settings.enabled
        && (patch.auto_reset == Some(true) || patch.enabled == Some(true))
    {
        tokio::spawn(app.usage.clone().check_expiring_reset(app.store.clone(), e.clone()));
    }
    Ok(Json(account_view(&app, &e)))
}

pub async fn remove_account(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let e = account(&app, &id)?;
    let _op = e.op_lock.lock().await;
    app.store.remove(&id)?;
    app.restore_shared_settings(&id)?;
    app.router.clear(&id);
    Ok(Json(json!({ "removed": id })))
}

pub async fn poll_usage(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult<Json<AccountView>> {
    let e = account(&app, &id)?;
    app.usage.poll(&e).await?;
    app.usage.poll_reset_expiries(&e).await;
    Ok(Json(account_view(&app, &e)))
}

pub async fn redeem_reset(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult<Json<AccountView>> {
    let e = account(&app, &id)?;
    if e.provider != Provider::Codex {
        return Err(bad_request("only Codex accounts have banked resets"));
    }
    let refused = |why: &str| Err(ApiError(StatusCode::CONFLICT, why.into()));
    let (usage, owned) = (app.usage.clone(), e.clone());
    let redeemed = tokio::spawn(async move { usage.redeem_reset(&owned, None).await })
        .await
        .map_err(|err| ApiError(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    match redeemed? {
        ResetOutcome::Reset => Ok(Json(account_view(&app, &e))),
        ResetOutcome::Busy => refused("a reset is already running on this account"),
        ResetOutcome::NoCredit => refused("this account has no banked resets"),
        ResetOutcome::NothingToReset => refused("Codex found nothing to reset on this account and kept its reset"),
    }
}

fn find_guest(app: &App, name: &str) -> ApiResult<(String, Guest)> {
    let mut known: Vec<(String, Guest)> = app
        .machines
        .list()
        .into_iter()
        .filter(|m| m.guest)
        .filter_map(|m| {
            let guest = Guest {
                login: m.user.unwrap_or_default(),
                hostname: m.hostname,
                approved: false,
                ask: m.ask,
            };
            Some((m.id?, guest))
        })
        .collect();
    for (id, guest) in app.guests.export() {
        if !known.iter().any(|(k, _)| *k == id) {
            known.push((id, guest));
        }
    }
    if let Some(found) = known.iter().find(|(id, _)| id == name) {
        return Ok(found.clone());
    }
    let mut named: Vec<_> = known.into_iter().filter(|(_, g)| g.hostname == name).collect();
    match named.len() {
        0 => Err(not_found("guest machine")),
        1 => Ok(named.remove(0)),
        _ => Err(ApiError(
            StatusCode::CONFLICT,
            format!(
                "more than one guest machine is named {name}. Use its ID instead: {}",
                named.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")
            ),
        )),
    }
}

#[derive(Deserialize)]
pub struct GuestDecision {
    approve: bool,
}

fn set_guest(app: &App, name: &str, approved: bool) -> ApiResult<Json<Value>> {
    app.refuse_on_backup()?;
    let (id, guest) = find_guest(app, name)?;
    let hostname = guest.hostname.clone();
    app.guests
        .set(&id, Guest { approved, ..guest })
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(json!({ "id": id, "hostname": hostname, "approved": approved })))
}

pub async fn decide_guest(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    Json(req): Json<GuestDecision>,
) -> ApiResult<Json<Value>> {
    set_guest(&app, &name, req.approve)
}

pub async fn remove_guest(State(app): State<Arc<App>>, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    set_guest(&app, &name, false)
}
