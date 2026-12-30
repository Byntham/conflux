use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::State;
use futures_util::{SinkExt, StreamExt};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

use crate::accounts::{Provider, Settings};
use crate::api::ApiError;
use crate::app::App;
use crate::config::{Config, Pair, Paths};
use crate::guests::GuestList;
use crate::hubstate::HubState;
use crate::node::{HUB_SILENCE_LIMIT, PING_EVERY};
use crate::{activity, fsutil, hubmove, link, node, setup, update};

const REPORT_EVERY: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(5);
const START_LIMIT: Duration = Duration::from_secs(30);
const HANDOVER_LIMIT: Duration = Duration::from_secs(20);
const HANDOVER_CHECK_EVERY: Duration = Duration::from_millis(250);
const LAST_SYNC_LIMIT: Duration = Duration::from_secs(5);
const TERMS_AHEAD_OF_A_TAKE_OVER: u64 = 2;

type HubSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const BUSY: &str = "this machine is busy. Try again in a minute.";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupReport {
    pub accounts: Vec<String>,
    #[serde(default)]
    pub term: u64,
    #[serde(default)]
    pub wants_to_lead: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SharedAccount {
    pub id: String,
    pub provider: Provider,
    pub email: Option<String>,
    pub settings: Settings,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Shared {
    pub name: String,
    pub term: u64,
    pub guests: GuestList,
    pub accounts: Vec<SharedAccount>,
}

#[derive(Clone, Default)]
struct Standing {
    pair: Option<Pair>,
    term: u64,
}

pub struct Backup {
    standing: watch::Sender<Standing>,
    hub_online: AtomicBool,
    hub_accounts: std::sync::Mutex<Option<Vec<SharedAccount>>>,
    wants_to_lead: watch::Sender<u64>,
    changing: std::sync::Mutex<()>,
}

impl Backup {
    pub fn new(cfg: &Config, paths: &Paths) -> Result<Self> {
        let hub_accounts = match &cfg.pair {
            Some(pair) if pair.backup => fsutil::read_json(&paths.hub_accounts_file())?,
            _ => None,
        };
        Ok(Self {
            standing: watch::Sender::new(Standing {
                pair: cfg.pair.clone(),
                term: cfg.term,
            }),
            hub_online: AtomicBool::new(false),
            hub_accounts: std::sync::Mutex::new(hub_accounts),
            wants_to_lead: watch::Sender::new(0),
            changing: std::sync::Mutex::default(),
        })
    }

    pub fn permitted_accounts(&self) -> Option<BTreeSet<String>> {
        self.pair().filter(|p| p.backup).map(|_| self.hub_account_ids())
    }

    fn hub_account_ids(&self) -> BTreeSet<String> {
        let known = self.hub_accounts.lock().unwrap();
        known.iter().flatten().map(|a| a.id.clone()).collect()
    }

    pub fn hub_providers(&self) -> Option<BTreeSet<Provider>> {
        let known = self.hub_accounts.lock().unwrap();
        known.as_ref().map(|list| list.iter().map(|a| a.provider).collect())
    }

    pub fn pair(&self) -> Option<Pair> {
        self.standing.borrow().pair.clone()
    }

    fn term(&self) -> u64 {
        self.standing.borrow().term
    }

    pub async fn changed(&self, known: &Option<Pair>) {
        let role = |pair: &Option<Pair>| pair.as_ref().map(|p| (p.peer.clone(), p.backup));
        let known = role(known);
        let _ = self.standing.subscribe().wait_for(|now| role(&now.pair) != known).await;
    }
}

pub fn replaced_by(hub: &str) -> Value {
    json!({ "type": "hub", "hub": hub, "backup": true })
}

pub fn promoted() -> Value {
    json!({ "type": "promoted" })
}

fn is_peer(pair: &Pair, hostname: &str, address: IpAddr) -> bool {
    link::url_host(address) == pair.peer || hostname == pair.name
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

impl App {
    pub fn is_backup(&self) -> bool {
        self.backup.pair().is_some_and(|p| p.backup)
    }

    pub fn no_account_message(&self, provider: Provider) -> String {
        if self.is_backup() {
            format!(
                "conflux: the backup hub has no {provider} login it can use. The account must be on the hub and \
                 turned on there. If it is, run `conflux login {provider}` on the backup."
            )
        } else {
            format!("conflux: no {provider} account is logged in on the hub. Run `conflux login {provider}` there.")
        }
    }

    pub fn refuse_on_backup(&self) -> Result<(), ApiError> {
        match self.backup.pair() {
            Some(p) if p.backup => Err(conflict(format!(
                "this is the backup of {}, and it copies its settings from there. \
                 Change them on {}, or make this machine the hub first.",
                p.name, p.name
            ))),
            _ => Ok(()),
        }
    }

    fn set_pair(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
        let _one_at_a_time = self.backup.changing.lock().unwrap();
        self.change_pair(change)
    }

    fn change_pair(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
        let mut result = Ok(());
        self.backup.standing.send_modify(|standing| {
            result = Config::load(&self.paths).and_then(|mut cfg| {
                cfg.pair = standing.pair.clone();
                cfg.term = standing.term;
                change(&mut cfg);
                cfg.save(&self.paths)?;
                let backup = cfg.pair.as_ref().is_some_and(|p| p.backup);
                self.usage.leave_resets_to_hub(backup);
                if !backup {
                    fsutil::remove_durable(&self.paths.hub_accounts_file())?;
                    self.backup.hub_accounts.lock().unwrap().take();
                }
                self.store.permit_only(backup.then(|| self.backup.hub_account_ids()));
                *standing = Standing {
                    pair: cfg.pair,
                    term: cfg.term,
                };
                Ok(())
            });
        });
        result
    }

    pub fn standing(&self) -> Value {
        let mut standing = json!({ "term": self.backup.term() });
        if let Some(hub) = self.backup.pair().filter(|p| p.backup) {
            standing["backup_of"] = json!(hub.name);
        }
        standing
    }

    fn ready_accounts(&self) -> Vec<String> {
        let ready =
            |e: &Arc<crate::accounts::AccountEntry>| e.credentials().generation > 0 && e.needs_login().is_none();
        self.store
            .all()
            .iter()
            .filter(|e| ready(e))
            .map(|e| e.id.clone())
            .collect()
    }

    fn shared_with_backup(&self) -> Shared {
        let accounts = self.store.all().into_iter().filter_map(|e| {
            let creds = e.credentials();
            (creds.generation > 0).then(|| SharedAccount {
                id: e.id.clone(),
                provider: e.provider,
                email: creds.email,
                settings: e.settings(),
            })
        });
        Shared {
            name: self.machine_name(),
            term: self.backup.term(),
            guests: self.guests.export(),
            accounts: accounts.collect(),
        }
    }

    pub fn frame_for_backup(&self, hostname: &str, address: IpAddr) -> Option<Value> {
        match self.backup.pair() {
            Some(pair) if pair.backup && is_peer(&pair, hostname, address) => None,
            Some(pair) if !pair.backup && is_peer(&pair, hostname, address) => {
                if pair.name != hostname
                    && let Err(e) = self.rename_peer(hostname)
                {
                    tracing::warn!("could not save the backup's new name: {e:#}");
                }
                Some(json!({ "type": "shared", "shared": self.shared_with_backup() }))
            }
            _ => Some(json!({ "type": "stop_backup", "term": self.backup.term() })),
        }
    }

    fn rename_peer(&self, name: &str) -> Result<()> {
        self.set_pair(|cfg| {
            if let Some(pair) = &mut cfg.pair {
                pair.name = name.to_string();
            }
        })
    }

    pub fn backup_view(&self) -> Option<Value> {
        let pair = self.backup.pair()?;
        let missing = |wanted: Vec<SharedAccount>, ready: &[String]| -> Vec<Value> {
            wanted
                .iter()
                .filter(|a| !ready.contains(&a.id))
                .map(|a| json!({ "id": a.id, "provider": a.provider, "email": a.email }))
                .collect()
        };
        let mut view = json!({
            "name": pair.name,
            "url": format!("http://{}:{}/", pair.peer, node::hub_port(self.cfg.port)),
        });
        if pair.backup {
            let wanted = self.backup.hub_accounts.lock().unwrap().clone().unwrap_or_default();
            view["role"] = json!("backup");
            view["online"] = json!(self.backup.hub_online.load(Ordering::SeqCst));
            view["missing"] = json!(missing(wanted, &self.ready_accounts()));
        } else {
            let report = self
                .machines
                .backup_report(|hostname, address| is_peer(&pair, hostname, address));
            view["role"] = json!("hub");
            view["online"] = json!(report.is_some());
            view["missing"] = json!(
                report
                    .map(|r| missing(self.shared_with_backup().accounts, &r.accounts))
                    .unwrap_or_default()
            );
        }
        Some(view)
    }

    fn copy_from_hub(&self, shared: Shared) -> Result<()> {
        let _one_at_a_time = self.backup.changing.lock().unwrap();
        if !self.is_backup() || shared.term < self.backup.term() {
            return Ok(());
        }
        self.backup.hub_online.store(true, Ordering::SeqCst);
        if self.backup.pair().is_some_and(|p| p.name != shared.name) || self.backup.term() < shared.term {
            self.change_pair(|cfg| {
                cfg.term = cfg.term.max(shared.term);
                if let Some(pair) = &mut cfg.pair {
                    pair.name = shared.name.clone();
                }
            })?;
        }
        self.guests.replace(shared.guests)?;
        for account in &shared.accounts {
            self.store.copy_settings(&account.id, &account.settings)?;
        }
        let mut known = self.backup.hub_accounts.lock().unwrap();
        let removed = known
            .iter()
            .flatten()
            .filter(|old| !shared.accounts.iter().any(|a| a.id == old.id));
        for e in removed.filter_map(|old| self.store.get(&old.id)) {
            tracing::warn!(account = %e.id, "the hub removed this account; the backup stops using it");
            e.update_settings(|s| s.enabled = false)?;
        }
        if known.as_ref() != Some(&shared.accounts) {
            fsutil::write_json_durable(&self.paths.hub_accounts_file(), &shared.accounts)?;
            *known = Some(shared.accounts);
        }
        drop(known);
        self.store.permit_only(self.backup.permitted_accounts());
        Ok(())
    }

    pub fn restore_shared_settings(&self, id: &str) -> Result<()> {
        let known = self.backup.hub_accounts.lock().unwrap();
        match known.iter().flatten().find(|a| a.id == id) {
            Some(account) => self.store.copy_settings(id, &account.settings),
            None => Ok(()),
        }
    }

    fn report_as_backup(&self, wants_to_lead: bool) -> Message {
        let report = json!({
            "hostname": self.machine_name(),
            "use_tailnet_name": self.use_tailnet_name,
            "version": update::CURRENT,
            "routing": setup::routing(&self.paths.config_dir),
            "update": self.updater.status(),
            "has_battery": hubmove::is_laptop(),
            "backup": BackupReport { accounts: self.ready_accounts(), term: self.backup.term(), wants_to_lead },
        });
        Message::Text(report.to_string().into())
    }

    async fn owns(&self, host: &str) -> bool {
        let port = node::hub_port(self.cfg.port);
        let host = host.trim_matches(['[', ']']);
        let Ok(mut found) = tokio::net::lookup_host((host, port)).await else {
            return false;
        };
        match found.next() {
            Some(address) => self.identify(address.ip()).await.is_owner(),
            None => false,
        }
    }

    async fn connect_to(&self, pair: &Pair) -> Result<HubSocket> {
        if !self.owns(&pair.peer).await {
            bail!("could not confirm that {} is one of your machines", pair.name);
        }
        let url = format!("ws://{}:{}/conflux/control", pair.peer, node::hub_port(self.cfg.port));
        let (hub, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url))
            .await
            .context("the hub did not answer")??;
        Ok(hub)
    }

    async fn lead_a_hub_that_started_over(&self, pair: &Pair) -> Result<()> {
        let port = node::hub_port(self.cfg.port);
        let Some(peer) = hubmove::hub_status(&self.control_http, &pair.peer, port, PROBE_TIMEOUT).await else {
            return Ok(());
        };
        if !peer["backup_of"].is_null() || peer["term"].as_u64().unwrap_or_default() >= self.backup.term() {
            return Ok(());
        }
        let mut hub = self.connect_to(pair).await?;
        hub.send(self.report_as_backup(false)).await?;
        hub.send(self.report_as_backup(true)).await?;
        let until_it_steps_back = async { while let Some(Ok(_)) = hub.next().await {} };
        let _ = tokio::time::timeout(LAST_SYNC_LIMIT, until_it_steps_back).await;
        Ok(())
    }

    async fn follow_hub(self: &Arc<Self>, pair: &Pair) -> Result<()> {
        let mut hub = self.connect_to(pair).await?;
        let mut wants_to_lead = self.backup.wants_to_lead.subscribe();
        hub.send(self.report_as_backup(false)).await?;
        let copying = activity::keep_copying(
            self.requests.ledger(),
            self.control_http.clone(),
            format!("http://{}:{}", pair.peer, node::hub_port(self.cfg.port)),
        );
        tokio::pin!(copying);
        let mut report_due = tokio::time::interval(REPORT_EVERY);
        report_due.reset();
        let mut ping_due = tokio::time::interval(PING_EVERY);
        let quiet = tokio::time::sleep(HUB_SILENCE_LIMIT);
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                () = &mut quiet => bail!("the hub went quiet"),
                () = &mut copying => {}
                _ = report_due.tick() => hub.send(self.report_as_backup(false)).await?,
                Ok(()) = wants_to_lead.changed() => hub.send(self.report_as_backup(true)).await?,
                _ = ping_due.tick() => hub.send(Message::Ping(Vec::new().into())).await?,
                frame = hub.next() => {
                    quiet.as_mut().reset(tokio::time::Instant::now() + HUB_SILENCE_LIMIT);
                    match frame {
                        Some(Ok(Message::Text(command))) => {
                            if self.obey_hub(serde_json::from_str(command.as_str()).unwrap_or(Value::Null)).await? {
                                return Ok(());
                            }
                            hub.send(self.report_as_backup(false)).await?;
                        }
                        Some(Ok(Message::Close(_))) | None => bail!("the hub closed the connection"),
                        Some(Err(e)) => return Err(e.into()),
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    }

    async fn obey_hub(self: &Arc<Self>, command: Value) -> Result<bool> {
        match command["type"].as_str() {
            Some("shared") => self.copy_from_hub(serde_json::from_value(command["shared"].clone())?)?,
            Some("routing") => {
                if let Some(on) = command["on"].as_bool()
                    && let Err(e) = setup::set_routing(&self.clients, &self.paths.config_dir, self.cfg.port, on)
                {
                    tracing::warn!("could not change routing: {e:#}");
                }
            }
            Some("update") => {
                if let Some(version) = command["version"].as_str() {
                    tokio::spawn(
                        self.updater
                            .clone()
                            .run(version.to_string(), self.lifecycle.clone(), self.clone()),
                    );
                }
            }
            Some("promote") => {
                if !self.can_change_role() {
                    bail!("this machine is busy, so it did not take over");
                }
                self.copy_from_hub(serde_json::from_value(command["shared"].clone())?)?;
                self.promote()?;
                return Ok(true);
            }
            Some("stop_backup") if command["term"].as_u64() < Some(self.backup.term()) => {
                tracing::warn!("ignored a stop from a hub that has started over; this machine keeps its logins");
            }
            Some("stop_backup") => {
                self.stop_backup().await?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    fn can_change_role(&self) -> bool {
        self.hub_state.get() == HubState::Active && !self.lifecycle.is_draining()
    }

    pub fn promote(&self) -> Result<()> {
        self.set_pair(|cfg| {
            if let Some(pair) = cfg.pair.as_mut().filter(|p| p.backup) {
                pair.backup = false;
                cfg.term += 1;
            }
        })?;
        tracing::info!("this backup is now the hub");
        Ok(())
    }

    async fn stop_backup(self: &Arc<Self>) -> Result<()> {
        let Some(pair) = self.backup.pair().filter(|p| p.backup) else {
            return Ok(());
        };
        if !self.can_change_role() {
            bail!("this machine is busy, so it is still a backup");
        }
        self.refresher.close_gate().await;
        self.usage.set_paused(true);
        hubmove::finish_retirement(&self.paths, &uuid::Uuid::new_v4().to_string())?;
        hubmove::become_node(self, &pair.peer).await
    }

    pub async fn yield_if_replaced(&self) -> Result<bool> {
        let Some(pair) = self.backup.pair().filter(|p| !p.backup) else {
            return Ok(false);
        };
        let port = node::hub_port(self.cfg.port);
        let Some(peer) = hubmove::hub_status(&self.control_http, &pair.peer, port, PROBE_TIMEOUT).await else {
            return Ok(false);
        };
        let theirs = peer["term"].as_u64().unwrap_or_default();
        let backs_this_hub = peer["backup_of"] == self.machine_name();
        if backs_this_hub || theirs <= self.backup.term() || !self.owns(&pair.peer).await {
            return Ok(false);
        }
        let mut replaced = false;
        self.set_pair(|cfg| {
            let same = |now: &&mut Pair| now.peer == pair.peer && !now.backup && theirs > cfg.term;
            if let Some(now) = cfg.pair.as_mut().filter(same) {
                now.backup = true;
                cfg.term = theirs;
                replaced = true;
            }
        })?;
        if !replaced {
            return Ok(false);
        }
        tracing::info!(
            hub = pair.name,
            "another machine took over as the hub; this one is now its backup"
        );
        Ok(true)
    }
}

pub async fn run(app: Arc<App>) {
    loop {
        let pair = app.backup.pair();
        tokio::select! {
            () = keep(&app, pair.as_ref()) => {}
            () = app.backup.changed(&pair) => {}
        }
        app.backup.hub_online.store(false, Ordering::SeqCst);
    }
}

async fn keep(app: &Arc<App>, pair: Option<&Pair>) {
    let Some(pair) = pair else {
        return std::future::pending().await;
    };
    if pair.backup {
        if let Err(e) = app.follow_hub(pair).await {
            tracing::warn!(hub = pair.name, "lost the hub: {e:#}");
        }
    } else {
        if let Err(e) = app.yield_if_replaced().await {
            tracing::error!("could not step back for the new hub: {e:#}");
        }
        tokio::time::sleep(CHECK_EVERY).await;
        if let Err(e) = app.lead_a_hub_that_started_over(pair).await {
            tracing::warn!(hub = pair.name, "could not ask the old hub to step back: {e:#}");
        }
        return;
    }
    tokio::time::sleep(CHECK_EVERY).await;
}

#[derive(Deserialize)]
pub struct Choice {
    machine: String,
    #[serde(default)]
    force: bool,
}

pub async fn choose(State(app): State<Arc<App>>, Json(req): Json<Choice>) -> Result<Json<Value>, ApiError> {
    app.refuse_on_backup()?;
    if let Some(pair) = app.backup.pair() {
        return Err(conflict(format!(
            "{} is already the backup. Stop using it as the backup first.",
            pair.name
        )));
    }
    let target = hubmove::check_target(&app, &req.machine, req.force).map_err(|(status, m)| ApiError(status, m))?;
    let (machine, _) = app
        .machines
        .find(&req.machine)
        .ok_or_else(|| conflict("that machine just disconnected"))?;
    let pair = Pair {
        peer: link::url_host(target.address),
        name: machine.hostname.clone(),
        backup: false,
    };
    let chosen = |app: &App| app.backup.pair().is_some_and(|now| now.peer == pair.peer);
    app.set_pair(|cfg| {
        if cfg.pair.is_none() {
            cfg.pair = Some(pair.clone());
            cfg.term += 1;
        }
    })
    .map_err(internal)?;
    if !chosen(&app) {
        return Err(conflict("another machine was just made the backup"));
    }
    let command = json!({ "type": "become_backup", "name": app.machine_name(), "term": app.backup.term() });
    let started = app.machines.send_to_link(target.link, command)
        && app
            .machines
            .wait_for(machine.key(), START_LIMIT, |m| m.online && m.role == "backup")
            .await;
    if !chosen(&app) {
        return Err(conflict(format!("{} is no longer the backup", req.machine)));
    }
    if !started {
        app.set_pair(|cfg| {
            if cfg.pair.take_if(|now| now.peer == pair.peer).is_some() {
                cfg.term += TERMS_AHEAD_OF_A_TAKE_OVER;
            }
        })
        .map_err(internal)?;
        return Err(ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            format!("{} did not become the backup. Check its conflux log.", req.machine),
        ));
    }
    Ok(Json(
        json!({ "backup": machine.hostname, "url": app.backup_view().map(|v| v["url"].clone()) }),
    ))
}

pub async fn stop(State(app): State<Arc<App>>, Json(req): Json<Choice>) -> Result<Json<Value>, ApiError> {
    app.refuse_on_backup()?;
    if app.backup.pair().is_none_or(|p| p.name != req.machine) {
        return Err(conflict(format!("{} is not the backup", req.machine)));
    }
    app.set_pair(|cfg| {
        cfg.pair = None;
        cfg.term += TERMS_AHEAD_OF_A_TAKE_OVER;
    })
    .map_err(internal)?;
    Ok(Json(json!({ "stopped": req.machine })))
}

pub async fn take_over(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    if !app.is_backup() {
        return Err(conflict("this machine is not a backup"));
    }
    if !app.can_change_role() {
        return Err(conflict(BUSY));
    }
    if app.backup.wants_to_lead.receiver_count() > 0 {
        let pair = app.backup.pair();
        app.backup.wants_to_lead.send_modify(|asked| *asked += 1);
        let _ = tokio::time::timeout(LAST_SYNC_LIMIT, app.backup.changed(&pair)).await;
    }
    if app.is_backup() {
        if !app.can_change_role() {
            return Err(conflict(BUSY));
        }
        app.promote().map_err(internal)?;
    }
    Ok(Json(json!({ "hub": app.machine_name() })))
}

pub async fn hand_to_backup(app: &App, machine: &str) -> Option<Result<String, ApiError>> {
    let pair = app.backup.pair()?;
    Some(hand_over(app, pair, machine).await)
}

pub async fn let_backup_lead(app: Arc<App>, machine: String, address: IpAddr, term: u64) {
    let started_over = app.set_pair(|cfg| {
        if cfg.term < term && cfg.pair.as_ref().is_none_or(|p| !p.backup && p.name != machine) {
            cfg.pair = Some(Pair {
                peer: link::url_host(address),
                name: machine.clone(),
                backup: false,
            });
        }
    });
    if let Err(e) = started_over {
        tracing::warn!(machine, "could not save the backup: {e:#}");
    }
    if let Some(Err(e)) = hand_to_backup(&app, &machine).await {
        tracing::warn!(machine, "could not hand over to the backup: {}", e.1);
    }
}

async fn hand_over(app: &App, pair: Pair, machine: &str) -> Result<String, ApiError> {
    app.refuse_on_backup()?;
    if pair.name != machine {
        return Err(conflict(format!(
            "{} is the backup. Make it the hub, or stop using it as the backup first.",
            pair.name
        )));
    }
    if !app.can_change_role() {
        return Err(conflict(BUSY));
    }
    let command = json!({ "type": "promote", "shared": app.shared_with_backup() });
    let sent = app
        .machines
        .find(machine)
        .is_some_and(|(m, _)| app.machines.send(m.key(), command));
    if !sent {
        return Err(conflict(format!("{machine} is offline")));
    }
    let taken_over = async {
        while !app.yield_if_replaced().await? && !app.is_backup() {
            tokio::time::sleep(HANDOVER_CHECK_EVERY).await;
        }
        Ok(pair.peer)
    };
    match tokio::time::timeout(HANDOVER_LIMIT, taken_over).await {
        Ok(done) => done.map_err(internal),
        Err(_) => Err(ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            format!("{machine} did not confirm that it took over. Check its dashboard before you try again."),
        )),
    }
}
