use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::State;
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

use crate::accounts::{Provider, Settings};
use crate::api::ApiError;
use crate::app::App;
use crate::config::{Config, Pair};
use crate::guests::GuestList;
use crate::hubstate::HubState;
use crate::machines;
use crate::node::{HUB_SILENCE_LIMIT, PING_EVERY};
use crate::{hubmove, link, node, setup, update};

const REPORT_EVERY: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(5);
const START_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupReport {
    pub accounts: Vec<String>,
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
    hub_seen: std::sync::Mutex<HubSeen>,
    hub_accounts: std::sync::Mutex<Vec<SharedAccount>>,
}

#[derive(Clone, Copy)]
struct HubSeen {
    online: bool,
    since: DateTime<Utc>,
}

impl Backup {
    pub fn new(cfg: &Config) -> Self {
        Self {
            standing: watch::Sender::new(Standing {
                pair: cfg.pair.clone(),
                term: cfg.term,
            }),
            hub_seen: std::sync::Mutex::new(HubSeen {
                online: false,
                since: Utc::now(),
            }),
            hub_accounts: std::sync::Mutex::default(),
        }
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

    fn see_hub(&self, online: bool) {
        let mut seen = self.hub_seen.lock().unwrap();
        if seen.online != online {
            *seen = HubSeen {
                online,
                since: Utc::now(),
            };
        }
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
        let mut result = Ok(());
        self.backup.standing.send_modify(|standing| {
            result = Config::load(&self.paths).and_then(|mut cfg| {
                cfg.pair = standing.pair.clone();
                cfg.term = standing.term;
                change(&mut cfg);
                cfg.save(&self.paths)?;
                self.usage
                    .leave_resets_to_hub(cfg.pair.as_ref().is_some_and(|p| p.backup));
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
            Some(pair) if pair.backup => None,
            Some(pair) if is_peer(&pair, hostname, address) => {
                Some(json!({ "type": "shared", "shared": self.shared_with_backup() }))
            }
            _ => Some(json!({ "type": "stop_backup" })),
        }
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
            let seen = *self.backup.hub_seen.lock().unwrap();
            view["role"] = json!("backup");
            view["online"] = json!(seen.online);
            view["since"] = json!(seen.since);
            let here: Vec<_> = self.shared_with_backup().accounts.into_iter().map(|a| a.id).collect();
            view["missing"] = json!(missing(self.backup.hub_accounts.lock().unwrap().clone(), &here));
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
        if self.backup.pair().is_some_and(|p| p.name != shared.name) || self.backup.term() < shared.term {
            self.set_pair(|cfg| {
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
        for e in self.store.all() {
            if e.settings().enabled && !shared.accounts.iter().any(|a| a.id == e.id) {
                tracing::warn!(account = %e.id, "the hub does not have this account; the backup stops using it");
                e.update_settings(|s| s.enabled = false)?;
            }
        }
        *self.backup.hub_accounts.lock().unwrap() = shared.accounts;
        Ok(())
    }

    fn report_as_backup(&self) -> Message {
        let report = json!({
            "hostname": self.machine_name(),
            "use_tailnet_name": true,
            "version": update::CURRENT,
            "routing": setup::routing(&self.paths.config_dir),
            "update": self.updater.status(),
            "has_battery": hubmove::is_laptop(),
            "backup": BackupReport { accounts: self.ready_accounts() },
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

    async fn follow_hub(self: &Arc<Self>, pair: &Pair) -> Result<()> {
        if !self.owns(&pair.peer).await {
            bail!("could not confirm that {} is one of your machines", pair.name);
        }
        let url = format!("ws://{}:{}/conflux/control", pair.peer, node::hub_port(self.cfg.port));
        let (mut hub, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url))
            .await
            .context("the hub did not answer")??;
        hub.send(self.report_as_backup()).await?;
        self.backup.see_hub(true);
        let mut report_due = tokio::time::interval(REPORT_EVERY);
        report_due.reset();
        let mut ping_due = tokio::time::interval(PING_EVERY);
        let quiet = tokio::time::sleep(HUB_SILENCE_LIMIT);
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                () = &mut quiet => bail!("the hub went quiet"),
                _ = report_due.tick() => hub.send(self.report_as_backup()).await?,
                _ = ping_due.tick() => hub.send(Message::Ping(Vec::new().into())).await?,
                frame = hub.next() => {
                    quiet.as_mut().reset(tokio::time::Instant::now() + HUB_SILENCE_LIMIT);
                    match frame {
                        Some(Ok(Message::Text(command))) => {
                            self.obey_hub(serde_json::from_str(command.as_str()).unwrap_or(Value::Null)).await?;
                            hub.send(self.report_as_backup()).await?;
                        }
                        Some(Ok(Message::Close(_))) | None => bail!("the hub closed the connection"),
                        Some(Err(e)) => return Err(e.into()),
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    }

    async fn obey_hub(self: &Arc<Self>, command: Value) -> Result<()> {
        match command["type"].as_str() {
            Some("shared") => self.copy_from_hub(serde_json::from_value(command["shared"].clone())?)?,
            Some("routing") => {
                if let Some(on) = command["on"].as_bool() {
                    setup::set_routing(&self.clients, &self.paths.config_dir, self.cfg.port, on)?;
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
            Some("promote") => self.promote()?,
            Some("stop_backup") => self.stop_backup().await?,
            _ => {}
        }
        Ok(())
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
        if !peer["backup_of"].is_null() || theirs <= self.backup.term() || !self.owns(&pair.peer).await {
            return Ok(false);
        }
        self.set_pair(|cfg| {
            cfg.term = theirs;
            if let Some(pair) = &mut cfg.pair {
                pair.backup = true;
            }
        })?;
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
        app.backup.see_hub(false);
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
    } else if let Err(e) = app.yield_if_replaced().await {
        tracing::error!("could not step back for the new hub: {e:#}");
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
    app.set_pair(|cfg| cfg.pair = Some(pair)).map_err(internal)?;
    let command = json!({ "type": "become_backup", "name": app.machine_name(), "term": app.backup.term() });
    let started = app.machines.send_to_link(target.link, command)
        && app
            .machines
            .wait_for(machine.key(), START_LIMIT, |m| m.online && m.role == "backup")
            .await;
    if !started {
        app.set_pair(|cfg| cfg.pair = None).map_err(internal)?;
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
    app.set_pair(|cfg| cfg.pair = None).map_err(internal)?;
    Ok(Json(json!({ "stopped": req.machine })))
}

pub async fn take_over(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    if !app.is_backup() {
        return Err(conflict("this machine is not a backup"));
    }
    if app.hub_state.get() != HubState::Active || app.lifecycle.is_draining() {
        return Err(conflict("this machine is busy. Try again in a minute."));
    }
    app.promote().map_err(internal)?;
    Ok(Json(json!({ "hub": app.machine_name() })))
}

pub fn hand_to_backup(app: &App, machine: &str) -> Option<Result<String, ApiError>> {
    let pair = app.backup.pair()?;
    if pair.backup {
        return Some(app.refuse_on_backup().map(|()| String::new()));
    }
    if pair.name != machine {
        return Some(Err(conflict(format!(
            "{} is the backup. Make it the hub, or stop using it as the backup first.",
            pair.name
        ))));
    }
    let online = app
        .machines
        .find(machine)
        .is_some_and(|(m, _)| app.machines.send(m.key(), machines::promote()));
    Some(if online {
        Ok(pair.peer)
    } else {
        Err(conflict(format!("{machine} is offline")))
    })
}
