use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::body::Body;
use axum::extract::ws::{Message as ClientMsg, WebSocket};
use axum::extract::{FromRequest, Request, State};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use futures_util::{FutureExt, SinkExt, StreamExt, TryStreamExt, stream};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

use crate::access::{self, Verdict, refuse};
use crate::analytics::Ledger;
use crate::api::UpdateRequest;
use crate::config::{Config, Endpoints, Pair, Paths, Role};
use crate::lifecycle::{InFlight, Lifecycle};
use crate::setup::{self, ClientPaths};
use crate::tailnet::{Caller, TailnetSelf, Tailscale};
use crate::update::{self, Updater};
use crate::ws::TurnTracker;
use crate::{activity, guests, hubmove, link, proxy, tailnet, ws};

pub const NODE_HEADER: &str = "x-conflux-node";
const REPORT_EVERY: Duration = Duration::from_secs(20);
pub const PING_EVERY: Duration = Duration::from_secs(5);
pub const HUB_SILENCE_LIMIT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
const FAILOVER_AFTER: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_HUB_EVERY: Duration = Duration::from_secs(5);
const RECOVERY_PAGE: &str = include_str!("recovery.html");

#[derive(Clone, Debug, Default, Serialize)]
pub struct HubLink {
    pub connected: bool,
    pub last_error: Option<String>,
}

struct Route {
    hub: String,
    backup: Option<String>,
    on_backup: bool,
}

pub struct Node {
    pub port: u16,
    hub_port: u16,
    route: watch::Sender<Route>,
    hub_suspected: Notify,
    last_heard: Mutex<Instant>,
    pub failover_after: Duration,
    paths: Paths,
    ledger: Arc<Ledger>,
    http: reqwest::Client,
    hostname: RwLock<String>,
    use_tailnet_name: bool,
    has_battery: bool,
    allowed_hosts: Vec<String>,
    hub_link: Mutex<HubLink>,
    report_requested: Notify,
    clients: ClientPaths,
    tailscale: Tailscale,
    guest: AtomicBool,
    access: Mutex<Value>,
    saving: Mutex<()>,
    pub lifecycle: Arc<Lifecycle>,
    pub updater: Arc<Updater>,
}

const HOP_BY_HOP: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "origin",
    "content-length",
];
const CLIENT_CREDENTIALS: &[&str] = &["authorization", "x-api-key", "cookie"];

fn forwarded_headers(path: &str, src: &HeaderMap, also_skip: &[&str]) -> HeaderMap {
    if crate::access::is_proxy_path(path) {
        copy_headers(src, &[HOP_BY_HOP, CLIENT_CREDENTIALS, also_skip])
    } else {
        copy_headers(src, &[HOP_BY_HOP, also_skip])
    }
}

fn copy_headers(src: &HeaderMap, skip: &[&[&str]]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in src {
        let name = k.as_str();
        if skip.iter().any(|list| list.contains(&name)) || name.starts_with("proxy-") {
            continue;
        }
        out.append(k.clone(), v.clone());
    }
    out
}

fn failure(path: &str, headers: &HeaderMap, status: StatusCode, kind: &str, message: &str) -> Response {
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    match proxy::provider_for(path, ua) {
        Some(p) => proxy::provider_error(p, status, kind, message),
        None => refuse(status, message),
    }
}

pub fn hub_port(port: u16) -> u16 {
    std::env::var("CONFLUX_HUB_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(port)
}

impl Node {
    pub fn new(hub: String, port: u16, paths: Paths, clients: ClientPaths) -> Arc<Self> {
        Self::named(
            std::env::var("CONFLUX_HOSTNAME").ok(),
            hub,
            hub_port(port),
            port,
            paths,
            clients,
            tailnet::system_tailscale(),
        )
    }

    pub fn named(
        hostname: Option<String>,
        hub: String,
        hub_port: u16,
        port: u16,
        paths: Paths,
        clients: ClientPaths,
        tailscale: Tailscale,
    ) -> Arc<Self> {
        let backup = Config::load(&paths).ok().and_then(|cfg| cfg.backup);
        Arc::new(Self {
            port,
            hub_port,
            route: watch::Sender::new(Route {
                hub,
                backup,
                on_backup: false,
            }),
            hub_suspected: Notify::new(),
            last_heard: Mutex::new(Instant::now()),
            failover_after: FAILOVER_AFTER,
            ledger: Ledger::open(paths.analytics_dir()),
            paths,
            http: crate::app::proxy_client(),
            use_tailnet_name: hostname.is_none(),
            hostname: RwLock::new(hostname.unwrap_or_else(tailnet::local_hostname)),
            has_battery: hubmove::is_laptop(),
            allowed_hosts: access::local_hosts(port),
            hub_link: Mutex::default(),
            report_requested: Notify::new(),
            clients,
            tailscale,
            guest: AtomicBool::new(false),
            access: Mutex::default(),
            saving: Mutex::default(),
            lifecycle: Arc::default(),
            updater: Updater::new(&Endpoints::from_env().releases),
        })
    }

    pub fn hub(&self) -> String {
        self.route.borrow().hub.clone()
    }

    pub fn backup(&self) -> Option<String> {
        self.route.borrow().backup.clone()
    }

    pub fn on_backup(&self) -> bool {
        self.route.borrow().on_backup
    }

    fn switch(&self, on_backup: bool) -> bool {
        self.route.send_if_modified(|route| {
            let changed = route.on_backup != on_backup;
            route.on_backup = on_backup;
            changed
        })
    }

    fn serving(&self) -> String {
        let route = self.route.borrow();
        let backup = route.backup.as_ref().filter(|_| route.on_backup);
        backup.unwrap_or(&route.hub).clone()
    }

    async fn hub_is_no_longer(&self, hub: &str) {
        let _ = self.route.subscribe().wait_for(|route| route.hub != hub).await;
    }

    fn base_at(&self, scheme: &str, host: &str) -> String {
        format!("{scheme}://{host}:{}", self.hub_port)
    }

    fn hub_base(&self, scheme: &str) -> String {
        self.base_at(scheme, &self.serving())
    }

    fn hub_given_up(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let mut route = self.route.subscribe();
        let from_hub = !route.borrow().on_backup;
        async move {
            if !from_hub || route.wait_for(|route| route.on_backup).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    fn remember(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
        let _one_at_a_time = self.saving.lock().unwrap();
        let mut cfg = Config::load(&self.paths)?;
        change(&mut cfg);
        cfg.save(&self.paths)?;
        self.route.send_modify(|route| {
            let hub = cfg.hub.unwrap_or_else(|| route.hub.clone());
            route.on_backup &= hub == route.hub && cfg.backup == route.backup;
            route.hub = hub;
            route.backup = cfg.backup;
        });
        Ok(())
    }

    fn node_header(&self) -> HeaderValue {
        HeaderValue::from_str(&self.hostname.read().unwrap()).unwrap_or(HeaderValue::from_static("unknown"))
    }

    fn hub_down(&self, path: &str, headers: &HeaderMap) -> Response {
        let message = format!(
            "conflux: the hub ({}) is unreachable. Run `conflux off` to use this machine's own logins until it is back.",
            self.serving()
        );
        failure(path, headers, StatusCode::SERVICE_UNAVAILABLE, "api_error", &message)
    }

    pub fn routes(self: &Arc<Self>) -> axum::Router {
        axum::Router::new()
            .route("/", get(dashboard_or_recovery))
            .route("/conflux/node", get(node_status))
            .route("/conflux/node/recovery", get(recovery_options))
            .route("/conflux/node/use-hub", post(use_hub))
            .route("/conflux/node/become-hub", post(replace_hub))
            .route("/conflux/node/report", post(report_now))
            .route("/conflux/node/ask", post(ask_again))
            .route("/conflux/api/update", post(update))
            .route("/conflux/api/update/check", post(check_update))
            .fallback(forward)
            .layer(axum::middleware::from_fn_with_state(self.clone(), guard))
            .with_state(self.clone())
    }

    fn report(&self, via_backup: bool) -> Message {
        let cfg = Config::load(&self.paths).unwrap_or_default();
        let report = json!({
            "hostname": *self.hostname.read().unwrap(),
            "use_tailnet_name": self.use_tailnet_name,
            "version": update::CURRENT,
            "ask": cfg.ask,
            "routing": setup::routing(&self.paths.config_dir),
            "update": self.updater.status(),
            "has_battery": self.has_battery,
            "via_backup": via_backup,
        });
        Message::Text(report.to_string().into())
    }

    pub async fn follow_redirect(&self, new_hub: &str, old_is_backup: bool) -> Result<bool> {
        if new_hub == self.hub() {
            return Ok(false);
        }
        let tailscale = self.tailscale.clone();
        let me = tokio::task::spawn_blocking(move || tailnet::status(&tailscale).map(|s| TailnetSelf::from_status(&s)))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let named_me = me.names().contains(&new_hub.trim_end_matches('.').to_lowercase());
        let address = new_hub.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok();
        if named_me || address.is_some_and(|a| me.ips.contains(&a)) {
            tracing::warn!(new_hub, "ignoring a hub redirect to this machine");
            return Ok(false);
        }
        if !tailnet::resolves_to_tailnet(new_hub, self.hub_port).await {
            tracing::warn!(new_hub, "ignoring a hub redirect that is not a tailnet address");
            return Ok(false);
        }
        let old = self.hub();
        self.remember(|cfg| {
            cfg.hub = Some(new_hub.to_string());
            cfg.backup = old_is_backup.then_some(old);
        })?;
        tracing::info!(new_hub, "following the hub to its new address");
        Ok(true)
    }

    fn route_while_approved(&self, approved: bool) -> Result<()> {
        let _one_at_a_time = self.saving.lock().unwrap();
        let mut cfg = Config::load(&self.paths)?;
        let change = if approved {
            cfg.route_once_approved
        } else {
            setup::routing(&self.paths.config_dir)
        };
        if change {
            setup::set_routing(&self.clients, &self.paths.config_dir, self.port, approved)?;
            cfg.route_once_approved = !approved;
            cfg.save(&self.paths)?;
        }
        Ok(())
    }

    pub fn is_guest(&self) -> bool {
        self.guest.load(Ordering::SeqCst)
    }

    async fn obey(self: &Arc<Self>, command: &str, from: IpAddr) -> bool {
        let command: Value = serde_json::from_str(command).unwrap_or(Value::Null);
        if self.is_guest() && matches!(command["type"].as_str(), Some("routing" | "update")) {
            tracing::warn!(
                "ignoring a {} command, because this machine is a guest of the hub",
                command["type"]
            );
            return false;
        }
        match (
            command["type"].as_str(),
            command["hub"].as_str(),
            command["version"].as_str(),
        ) {
            (Some("hostname"), _, _) if self.use_tailnet_name => {
                if let Some(name) = command["hostname"].as_str() {
                    *self.hostname.write().unwrap() = name.to_string();
                }
                false
            }
            (Some("routing"), _, _) => {
                if let Some(on) = command["on"].as_bool()
                    && let Err(e) = setup::set_routing(&self.clients, &self.paths.config_dir, self.port, on)
                {
                    tracing::warn!("could not turn routing {}: {e:#}", if on { "on" } else { "off" });
                }
                false
            }
            (Some("providers"), _, _) if self.is_guest() && self.access.lock().unwrap()["state"] != "approved" => false,
            (Some("providers"), _, _) => {
                if !self.on_backup()
                    && let Err(e) = self.use_as_backup(command["backup"].as_str()).await
                {
                    tracing::warn!("could not save the backup hub: {e:#}");
                }
                let providers = command["providers"].as_array().map(|listed| {
                    listed
                        .iter()
                        .filter_map(|p| serde_json::from_value(p.clone()).ok())
                        .collect()
                });
                if let Some(providers) = providers
                    && let Err(e) = setup::set_providers(&self.clients, &self.paths.config_dir, self.port, providers)
                {
                    tracing::warn!("could not route the hub's providers: {e:#}");
                }
                false
            }
            (Some("access"), _, _) => {
                if let Err(e) = self.route_while_approved(command["state"] == "approved") {
                    tracing::warn!("could not change routing after the hub's decision: {e:#}");
                }
                if command["state"] != "approved"
                    && self.backup().is_some()
                    && let Err(e) = self.remember(|cfg| cfg.backup = None)
                {
                    tracing::warn!("could not forget the backup hub: {e:#}");
                }
                *self.access.lock().unwrap() = command;
                false
            }
            (Some("promoted"), _, _) => match self.stay_on_backup() {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("could not save the new hub: {e:#}");
                    false
                }
            },
            (Some("become_backup"), _, _) => self.become_backup(&command, from).await,
            (Some("hub"), Some(hub), _) => match self.follow_redirect(hub, command["backup"] == true).await {
                Ok(moved) => moved,
                Err(e) => {
                    tracing::warn!("could not follow the hub to {hub}: {e:#}");
                    false
                }
            },
            (Some("become_hub"), _, _) => self.become_hub(command.clone()).await,
            (Some("update"), _, Some(version)) => {
                let update = self
                    .updater
                    .clone()
                    .run(version.to_string(), self.lifecycle.clone(), self.clone());
                tokio::spawn(update);
                false
            }
            _ => false,
        }
    }

    async fn use_as_backup(&self, hub: Option<&str>) -> Result<()> {
        if self.backup().as_deref() == hub {
            return Ok(());
        }
        if let Some(hub) = hub
            && !tailnet::resolves_to_tailnet(hub, self.hub_port).await
        {
            bail!("{hub} is not a tailnet address");
        }
        self.remember(|cfg| cfg.backup = hub.map(str::to_string))
    }

    fn stay_on_backup(&self) -> Result<()> {
        let hub = self.serving();
        self.remember(|cfg| {
            cfg.hub = Some(hub.clone());
            cfg.backup = None;
        })?;
        tracing::info!(hub, "the backup is now the hub");
        Ok(())
    }

    async fn become_backup(self: &Arc<Self>, command: &Value, hub: IpAddr) -> bool {
        let updating = self.updater.status().is_some_and(|s| s.in_progress());
        if self.is_guest() || updating || self.lifecycle.is_draining() {
            tracing::warn!("refused to become the backup hub: this machine is a guest or is updating");
            return false;
        }
        let peer = link::url_host(hub);
        let pair = Pair {
            name: command["name"].as_str().unwrap_or(&peer).to_string(),
            peer,
            backup: true,
        };
        let term = command["term"].as_u64().unwrap_or_default();
        if let Err(e) = self.save_as_hub(term, Some(pair)) {
            tracing::error!("could not turn this machine into the backup hub: {e:#}");
            return false;
        }
        self.restart_as_hub().await;
        true
    }

    fn save_as_hub(&self, term: u64, pair: Option<Pair>) -> Result<()> {
        let _one_at_a_time = self.saving.lock().unwrap();
        let mut cfg = Config::load(&self.paths)?;
        if cfg.role == Role::Hub {
            bail!("this machine is already starting as a hub");
        }
        cfg.role = Role::Hub;
        cfg.hub = None;
        cfg.backup = None;
        cfg.term = term;
        cfg.pair = pair;
        crate::fsutil::remove_durable(&hubmove::hub_state_file(&self.paths))?;
        crate::fsutil::remove_durable(&self.paths.hub_accounts_file())?;
        crate::fsutil::remove_durable(&guests::guests_file(&self.paths))?;
        cfg.save(&self.paths)
    }

    async fn restart_as_hub(self: &Arc<Self>) {
        hubmove::hand_off_and_drain(&self.lifecycle, self.updater.exe(), &**self).await;
    }

    async fn become_hub(self: &Arc<Self>, command: Value) -> bool {
        let Ok(bundle) = serde_json::from_value::<hubmove::Bundle>(command) else {
            return false;
        };
        let updating = self.updater.status().is_some_and(|s| s.in_progress());
        let imported = if self.is_guest() {
            Err(anyhow::anyhow!("the hub belongs to another Tailscale user"))
        } else if updating || self.lifecycle.is_draining() {
            Err(anyhow::anyhow!("this machine is updating"))
        } else if self.paths.has_accounts() {
            Err(anyhow::anyhow!("this machine already holds accounts"))
        } else {
            hubmove::import_bundle(&self.paths, &bundle, &self.hub(), self.hub_port)
        };
        match imported {
            Ok((dir, pending)) => self.finish_move(dir, pending).await,
            Err(e) => {
                tracing::warn!("refused to become the hub: {e:#}");
                let _ = self
                    .http
                    .post(format!("{}/conflux/move/abort", self.hub_base("http")))
                    .json(&json!({ "id": bundle.id }))
                    .timeout(CONNECT_TIMEOUT)
                    .send()
                    .await;
                false
            }
        }
    }

    pub async fn resume_move(self: &Arc<Self>) -> Result<bool> {
        match hubmove::find_pending(&self.paths)? {
            Some((dir, pending)) => Ok(self.finish_move(dir, pending).await),
            None => Ok(false),
        }
    }

    async fn finish_move(self: &Arc<Self>, dir: PathBuf, pending: hubmove::Pending) -> bool {
        let became_hub = match hubmove::commit_move(&self.http, &pending).await {
            Ok(true) => hubmove::become_hub(&self.paths, &dir, &pending),
            Ok(false) => {
                tracing::warn!(old_hub = %pending.old_hub, "the hub move was cancelled");
                if let Err(e) = hubmove::discard_incoming(&dir) {
                    tracing::warn!("could not remove the cancelled move: {e:#}");
                }
                return false;
            }
            Err(e) => {
                tracing::warn!("{e:#}. conflux tries again when it restarts.");
                return false;
            }
        };
        if let Err(e) = became_hub {
            tracing::error!("could not take over the accounts: {e:#}");
            return false;
        }
        tracing::info!(old_hub = %pending.old_hub, "this machine is now the hub");
        hubmove::hand_off_and_drain(&self.lifecycle, self.updater.exe(), &**self).await;
        true
    }

    async fn control_session(
        self: &Arc<Self>,
        host: &str,
        via_backup: bool,
        checks: &mut tokio::task::JoinSet<()>,
    ) -> Result<()> {
        let url = format!("{}/conflux/control", self.base_at("ws", host));
        let (mut hub, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url))
            .await
            .context("the hub did not answer")??;
        let MaybeTlsStream::Plain(socket) = hub.get_ref() else {
            bail!("the hub connection is not plain TCP");
        };
        let address = socket.peer_addr()?.ip();
        let tailscale = self.tailscale.clone();
        let guest = match tokio::task::spawn_blocking(move || tailnet::identify(&tailscale, address)).await? {
            Caller::Unknown => bail!("could not ask Tailscale who runs the hub"),
            caller => !caller.is_owner(),
        };
        self.guest.store(guest, Ordering::SeqCst);
        if guest && checks.is_empty() {
            checks.spawn(self.updater.clone().run_checks());
        } else if !guest {
            checks.shutdown().await;
            *self.access.lock().unwrap() = Value::Null;
        }
        hub.send(self.report(via_backup)).await?;
        if !via_backup && self.switch(false) {
            tracing::info!(hub = host, "the hub is back; leaving the backup");
        }
        *self.hub_link.lock().unwrap() = HubLink {
            connected: true,
            last_error: None,
        };
        let copying = activity::keep_copying(
            self.ledger.clone(),
            crate::oauth::control_client(),
            self.base_at("http", &link::url_host(address)),
        );
        tokio::pin!(copying);
        let mut status = self.updater.watch_status();
        let mut report_due = tokio::time::interval(REPORT_EVERY);
        report_due.reset();
        let mut ping_due = tokio::time::interval(PING_EVERY);
        let quiet = tokio::time::sleep(HUB_SILENCE_LIMIT);
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                () = &mut quiet => bail!("the hub went quiet"),
                () = &mut copying, if !guest => {}
                _ = report_due.tick() => hub.send(self.report(via_backup)).await?,
                _ = ping_due.tick() => hub.send(Message::Ping(Vec::new().into())).await?,
                changed = status.changed() => {
                    changed?;
                    hub.send(self.report(via_backup)).await?;
                }
                () = self.report_requested.notified() => hub.send(self.report(via_backup)).await?,
                () = self.hub_suspected.notified() => {
                    if !hubmove::serves_as_hub(&self.http, host, self.hub_port, PROBE_TIMEOUT).await {
                        bail!("the hub stopped answering");
                    }
                }
                frame = hub.next() => match frame.inspect(|frame| {
                    if frame.as_ref().is_ok_and(|frame| !frame.is_close()) {
                        quiet.as_mut().reset(tokio::time::Instant::now() + HUB_SILENCE_LIMIT);
                        *self.last_heard.lock().unwrap() = Instant::now();
                    }
                }) {
                    Some(Ok(Message::Text(command))) => {
                        if self.obey(command.as_str(), address).await {
                            return Ok(());
                        }
                        hub.send(self.report(via_backup)).await?;
                    }
                    Some(Ok(Message::Close(_))) | None => bail!("the hub closed the connection"),
                    Some(Err(e)) => return Err(e.into()),
                    Some(Ok(_)) => {}
                },
            }
        }
    }

    pub async fn run_control(self: Arc<Self>) {
        let mut checks = tokio::task::JoinSet::new();
        let mut wait = RECONNECT_MIN;
        while !self.lifecycle.is_draining() {
            let hub = self.hub();
            let ended = tokio::select! {
                ended = self.control_session(&hub, false, &mut checks) => ended,
                () = self.hub_is_no_longer(&hub) => Ok(()),
            };
            if self.session_ended(ended) {
                wait = RECONNECT_MIN;
            }
            let down_for = self.last_heard.lock().unwrap().elapsed();
            if (self.on_backup() || down_for >= self.failover_after) && self.fail_over(&hub, &mut checks).await {
                wait = RECONNECT_MIN;
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.hub_is_no_longer(&hub) => {
                    tokio::time::sleep(RECONNECT_MIN).await;
                    wait = RECONNECT_MIN;
                }
            }
            let longest = match self.backup() {
                Some(_) => PROBE_HUB_EVERY,
                None => RECONNECT_MAX,
            };
            wait = (wait * 2).min(longest);
        }
    }

    fn session_ended(&self, ended: Result<()>) -> bool {
        let mut link = self.hub_link.lock().unwrap();
        if let Err(e) = ended {
            link.last_error = Some(format!("{e:#}"));
        }
        std::mem::take(&mut link.connected)
    }

    async fn hub_answers(&self) -> bool {
        hubmove::serves_as_hub(&self.http, &self.hub(), self.hub_port, PROBE_TIMEOUT).await
    }

    async fn fail_over(self: &Arc<Self>, hub: &str, checks: &mut tokio::task::JoinSet<()>) -> bool {
        let Some(backup) = self.backup() else {
            return false;
        };
        let (hub_answers, backup_answers) = tokio::join!(
            self.hub_answers(),
            hubmove::serves_as_hub(&self.http, &backup, self.hub_port, PROBE_TIMEOUT)
        );
        if hub_answers {
            self.switch(false);
        }
        if hub_answers || !backup_answers || self.hub() != hub || self.backup().as_ref() != Some(&backup) {
            return false;
        }
        if self.switch(true) {
            tracing::warn!(hub, backup, "the hub does not answer; using the backup");
        }
        let hub_is_back = async {
            while !self.hub_answers().await {
                tokio::time::sleep(PROBE_HUB_EVERY).await;
            }
        };
        let ended = tokio::select! {
            ended = self.control_session(&backup, true, checks) => ended,
            () = hub_is_back => Ok(()),
            () = self.hub_is_no_longer(hub) => Ok(()),
        };
        self.session_ended(ended);
        true
    }
}

impl update::Handoff for Node {
    async fn pause(&self) -> (Value, mpsc::UnboundedReceiver<Value>) {
        (Value::Null, mpsc::unbounded_channel().1)
    }

    async fn resume(&self) {}
}

async fn guard(State(node): State<Arc<Node>>, req: Request, next: Next) -> Response {
    match access::check(&node.allowed_hosts, req.method(), req.uri().path(), req.headers()) {
        Verdict::Allow => next.run(req).await,
        Verdict::Deny(status, message) => refuse(status, message),
    }
}

async fn dashboard_or_recovery(State(node): State<Arc<Node>>, uri: http::Uri) -> Response {
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    for host in std::iter::once(node.hub()).chain(node.backup()) {
        if hubmove::serves_as_hub(&node.http, &host, node.hub_port, PAGE_PROBE_TIMEOUT).await {
            return Redirect::temporary(&format!("{}/{query}", node.base_at("http", &host))).into_response();
        }
    }
    ([(http::header::CACHE_CONTROL, "no-store")], Html(RECOVERY_PAGE)).into_response()
}

async fn recovery_options(State(node): State<Arc<Node>>) -> Json<Value> {
    let hubs = link::hubs_on_tailnet(&node.http, &node.tailscale, node.hub_port).await;
    let status = crate::tailnet::read_status(&node.tailscale)
        .await
        .unwrap_or(Value::Null);
    let name = |host: String| tailnet::name_of(&status, &host).unwrap_or(host);
    let hostname = node.hostname.read().unwrap().clone();
    let mine: Vec<_> = hubs.iter().flatten().filter(|hub| !hub.guest).collect();
    Json(json!({
        "hub": name(node.hub()),
        "backup": node.backup().map(name),
        "machine": hostname,
        "tailscale": hubs.is_some(),
        "hubs": mine,
        "error": node.hub_link.lock().unwrap().last_error,
    }))
}

#[derive(serde::Deserialize)]
struct HubChoice {
    address: IpAddr,
}

async fn use_hub(State(node): State<Arc<Node>>, Json(req): Json<HubChoice>) -> Response {
    let found = link::hubs_on_tailnet(&node.http, &node.tailscale, node.hub_port).await;
    let Some(hub) = found
        .into_iter()
        .flatten()
        .find(|hub| hub.address == req.address && !hub.guest)
    else {
        return refuse(StatusCode::NOT_FOUND, "that machine is not one of your hubs right now");
    };
    let saved = node.remember(|cfg| {
        cfg.hub = Some(link::url_host(hub.address));
        cfg.backup = None;
    });
    if let Err(e) = saved.and_then(|()| node.route_while_approved(true)) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    }
    node.guest.store(false, Ordering::SeqCst);
    *node.access.lock().unwrap() = Value::Null;
    tracing::info!(hub = hub.name, "using another hub");
    Json(json!({ "hub": hub.name })).into_response()
}

async fn replace_hub(State(node): State<Arc<Node>>) -> Response {
    if node.hub_answers().await {
        return refuse(
            StatusCode::CONFLICT,
            "the hub is back. Reload the page to open its dashboard.",
        );
    }
    if node.lifecycle.is_draining() || node.updater.status().is_some_and(|s| s.in_progress()) {
        return refuse(StatusCode::CONFLICT, "this machine is updating. Try again in a minute.");
    }
    if let Err(e) = node.save_as_hub(0, None) {
        return refuse(StatusCode::CONFLICT, format!("{e:#}"));
    }
    if let Err(e) = node.route_while_approved(true) {
        tracing::warn!("could not route the coding tools: {e:#}");
    }
    tokio::spawn(async move { node.restart_as_hub().await });
    StatusCode::ACCEPTED.into_response()
}

async fn node_status(State(node): State<Arc<Node>>) -> Json<Value> {
    let guest = node.is_guest();
    let hostname = node.hostname.read().unwrap();
    Json(json!({
        "role": "node",
        "hostname": *hostname,
        "hub": node.hub(),
        "backup": node.backup(),
        "on_backup": node.on_backup(),
        "port": node.port,
        "version": update::CURRENT,
        "pid": std::process::id(),
        "hub_link": node.hub_link.lock().unwrap().clone(),
        "guest": guest,
        "guest_updates": guest.then(|| link::local_updates(&node.updater, &hostname, Role::Node)),
        "access": node.access.lock().unwrap().clone(),
        "update": node.updater.status(),
    }))
}

async fn report_now(State(node): State<Arc<Node>>) -> StatusCode {
    node.report_requested.notify_one();
    StatusCode::NO_CONTENT
}

async fn ask_again(State(node): State<Arc<Node>>) -> Response {
    if let Err(e) = node.remember(|cfg| cfg.ask = Some(uuid::Uuid::new_v4().to_string())) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    }
    node.report_requested.notify_one();
    StatusCode::NO_CONTENT.into_response()
}

async fn check_update(State(node): State<Arc<Node>>, req: Request) -> Response {
    if node.is_guest() {
        crate::api::check_release(&node.updater).await.into_response()
    } else {
        forward(State(node), req).await
    }
}

async fn update(State(node): State<Arc<Node>>, req: Request) -> Response {
    if !node.is_guest() {
        return forward(State(node), req).await;
    }
    let Json(asked) = match Json::<UpdateRequest>::from_request(req, &()).await {
        Ok(asked) => asked,
        Err(e) => return e.into_response(),
    };
    let version = match crate::api::latest_release(&node.updater).await {
        Ok(version) => version,
        Err(e) => return e.into_response(),
    };
    let lifecycle = node.lifecycle.clone();
    let updater = node.updater.clone();
    let hostname = node.hostname.read().unwrap().clone();
    Json(link::update_this_machine(
        &updater, &lifecycle, node, &hostname, &version, &asked,
    ))
    .into_response()
}

async fn forward(State(node): State<Arc<Node>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or(path.clone());
    let is_ws = parts
        .headers
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if is_ws {
        return forward_ws(node, parts, path_and_query).await;
    }
    let mut headers = forwarded_headers(&path, &parts.headers, &[]);
    headers.insert(NODE_HEADER, node.node_header());
    let mut given_up = Box::pin(node.hub_given_up());
    let url = format!("{}{path_and_query}", node.hub_base("http"));
    let sending = node
        .http
        .request(parts.method.clone(), url)
        .headers(headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send();
    let sent = tokio::select! {
        sent = sending => sent,
        () = &mut given_up => return switched_to_backup(&path, &parts.headers),
    };
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            let e = anyhow::Error::new(e);
            if e.chain().any(|cause| cause.is::<axum::Error>()) {
                tracing::warn!("could not read a request body: {e:#}");
                return failure(
                    &path,
                    &parts.headers,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "conflux: could not read the request body",
                );
            }
            tracing::warn!("hub request failed: {e}");
            node.hub_suspected.notify_one();
            return node.hub_down(&path, &parts.headers);
        }
    };
    let headers = copy_headers(resp.headers(), &[HOP_BY_HOP]);
    let status = resp.status();
    let cut = given_up.map(|()| Err(std::io::Error::other("the hub stopped answering")));
    let body = futures_util::stream::select(
        resp.bytes_stream()
            .map_err(std::io::Error::other)
            .map(Some)
            .chain(stream::iter([None])),
        cut.into_stream().map(Some),
    )
    .scan((), |(), part| std::future::ready(part));
    (status, headers, Body::from_stream(body)).into_response()
}

fn switched_to_backup(path: &str, headers: &HeaderMap) -> Response {
    let message = "conflux: the hub stopped answering, so conflux switched to the backup. Try again.";
    failure(path, headers, StatusCode::SERVICE_UNAVAILABLE, "api_error", message)
}

async fn forward_ws(node: Arc<Node>, mut parts: http::request::Parts, path_and_query: String) -> Response {
    let upgrade = match ws::client_upgrade(&mut parts).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let mut given_up = Box::pin(node.hub_given_up());
    let url = format!("{}{path_and_query}", node.hub_base("ws"));
    let mut req = match url.into_client_request() {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };
    req.headers_mut().extend(forwarded_headers(
        parts.uri.path(),
        &parts.headers,
        ws::WS_HANDSHAKE_HEADERS,
    ));
    req.headers_mut().insert(NODE_HEADER, node.node_header());
    let in_flight = node.lifecycle.in_flight();
    let drain = node.lifecycle.watch_drain();
    let dialled = tokio::select! {
        dialled = ws::dial(req) => dialled,
        () = &mut given_up => return switched_to_backup(parts.uri.path(), &parts.headers),
    };
    match dialled {
        Ok((upstream, _)) => upgrade.on_upgrade(move |client| pipe(client, upstream, drain, given_up, in_flight)),
        Err(tungstenite::Error::Http(resp)) => {
            let body = Body::from(resp.body().clone().unwrap_or_default());
            (resp.status(), copy_headers(resp.headers(), &[HOP_BY_HOP]), body).into_response()
        }
        Err(e) => {
            tracing::warn!("hub websocket failed: {e}");
            node.hub_suspected.notify_one();
            node.hub_down(parts.uri.path(), &parts.headers)
        }
    }
}

async fn pipe(
    mut client: WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    mut drain: tokio::sync::watch::Receiver<bool>,
    mut given_up: std::pin::Pin<Box<impl Future<Output = ()>>>,
    _in_flight: InFlight,
) {
    let (mut up_tx, mut up_rx) = upstream.split();
    let mut turns = TurnTracker::default();
    loop {
        tokio::select! {
            biased;
            msg = client.recv() => {
                let Some(Ok(msg)) = msg else { break };
                turns.client_sent(&msg);
                let closing = matches!(msg, ClientMsg::Close(_));
                if up_tx.send(ws::to_upstream(msg)).await.is_err() || closing {
                    break;
                }
            }
            msg = up_rx.next() => {
                let Some(Ok(msg)) = msg else { break };
                if let Message::Text(text) = &msg {
                    turns.upstream_sent(text.as_str());
                }
                let closing = matches!(msg, tungstenite::Message::Close(_));
                let Some(out) = ws::to_client(msg) else { continue };
                if client.send(out).await.is_err() || closing {
                    break;
                }
            }
            () = ws::stop_requested(&mut drain), if turns.idle() => break,
            () = &mut given_up => break,
        }
    }
    let _ = client.close().await;
    let _ = up_tx.close().await;
}

pub async fn serve(cfg: Config, paths: Paths) -> Result<()> {
    let hub = cfg
        .hub
        .clone()
        .context("this machine is a node but has no hub set; run `conflux join <hub>`")?;
    let node = Node::new(hub.clone(), cfg.port, paths, ClientPaths::from_env()?);
    let takeover = node.lifecycle.take_over().await?;
    let exe = update::running_exe()?;
    node.updater.replaces(exe.clone());
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let listener = node.lifecycle.listen(addr).with_context(|| format!("bind {addr}"))?;
    node.lifecycle.drop_inherited();
    tracing::info!(%addr, hub, "conflux node listening");
    let in_flight = node.lifecycle.in_flight();
    let stop = node.lifecycle.drain_started();
    let routes = node.routes();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, routes).with_graceful_shutdown(stop).await {
            tracing::error!("listener stopped: {e}");
        }
        drop(in_flight);
    });
    if let Some(takeover) = takeover {
        takeover.ready(None, |_| {}).await?;
    }
    node.lifecycle.restart_if_hung(addr);
    node.resume_move().await?;
    let control = tokio::spawn(node.clone().run_control());
    update::remove_old_binaries(&exe);
    node.lifecycle.drain_started().await;
    tracing::info!("a newer conflux took over; finishing the requests already running");
    control.abort();
    node.lifecycle.drained().await;
    Ok(())
}
