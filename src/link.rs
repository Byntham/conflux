use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::access::{self, Verdict, refuse};
use crate::api::{ApiError, UpdateRequest};
use crate::app::App;
use crate::config::{Config, Endpoints, Paths, Role};
use crate::lifecycle::Lifecycle;
use crate::setup::{self, ClientPaths};
use crate::tailnet::{self, Caller, Peer, TailnetSelf, Tailscale};
use crate::update::{UpdateStatus, Updater};
use crate::{dashboard, hubmove, node, service, update};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const LINK_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const START_TIMEOUT: Duration = Duration::from_secs(20);
const START_POLL: Duration = Duration::from_millis(500);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_POLL: Duration = Duration::from_millis(100);
const SSH_OPTIONS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "StrictHostKeyChecking=accept-new",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "LogLevel=ERROR",
    "-o",
    "ControlPath=none",
];
const LOCAL_ONLY: &str = "run this on the machine itself";
const RESCAN_TAILNET: Duration = Duration::from_secs(30);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(2);

#[derive(Serialize)]
struct Found {
    name: String,
    address: IpAddr,
    os: String,
    state: &'static str,
    install: Option<String>,
    can_install: bool,
}

#[derive(Serialize)]
pub(crate) struct FoundHub {
    pub(crate) name: String,
    pub(crate) address: IpAddr,
    pub(crate) guest: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

impl FoundHub {
    fn new(peer: &Peer, address: IpAddr) -> Self {
        Self {
            name: peer_name(peer, address),
            address,
            guest: peer.guest,
            owner: peer.owner.clone().filter(|_| peer.guest),
        }
    }
}

#[derive(Deserialize)]
pub struct LinkRequest {
    address: IpAddr,
}

pub(crate) fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn address(peer: &Peer) -> Option<IpAddr> {
    let ips = &peer.machine.ips;
    ips.iter().find(|ip| ip.is_ipv4()).or(ips.first()).copied()
}

fn peer_name(peer: &Peer, address: IpAddr) -> String {
    peer.machine.short_name().unwrap_or_else(|| address.to_string())
}

async fn tailnet_status(app: &App) -> Result<Value, ApiError> {
    tailnet::read_status(&app.tailscale).await.ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Tailscale is not running on the hub".into(),
        )
    })
}

async fn probe(app: &App, address: IpAddr) -> &'static str {
    let url = format!("http://{}/conflux/link", SocketAddr::new(address, app.cfg.port));
    let Ok(resp) = app.proxy_http.get(url).timeout(PROBE_TIMEOUT).send().await else {
        return "missing";
    };
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if v["state"] == "waiting" { "waiting" } else { "busy" }
}

pub async fn discover(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let status = tailnet_status(&app).await?;
    let known = app.machines.addresses();
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let install = dashboard::add_machine(&dashboard::hub_name(&app, host));
    let peers = tailnet::same_user_peers(&status)
        .into_iter()
        .filter(|p| !p.machine.ips.iter().any(|ip| known.contains(ip)))
        .filter_map(|p| Some((address(&p)?, p)));
    let mut found: Vec<Found> = futures_util::future::join_all(peers.map(|(address, peer)| {
        let app = app.clone();
        let install = &install;
        async move {
            let state = probe(&app, address).await;
            let key = if peer.os == "windows" {
                "windows_command"
            } else {
                "command"
            };
            Found {
                name: peer_name(&peer, address),
                address,
                install: (state == "missing").then(|| install[key].as_str().unwrap_or_default().to_string()),
                can_install: state == "missing" && installs_over_ssh(&peer.os),
                os: peer.os,
                state,
            }
        }
    }))
    .await;
    found.sort_by(|a, b| (a.state != "waiting", &a.name).cmp(&(b.state != "waiting", &b.name)));
    Ok(Json(json!({ "machines": found })))
}

async fn find_peer(app: &App, address: IpAddr) -> Result<Peer, ApiError> {
    let status = tailnet_status(app).await?;
    tailnet::same_user_peers(&status)
        .into_iter()
        .find(|p| p.machine.ips.contains(&address))
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "that machine is not one of yours on the tailnet".into(),
            )
        })
}

async fn link_peer(app: &App, peer: &Peer, address: IpAddr, name: &str) -> Result<(), ApiError> {
    let url = format!("http://{}/conflux/link", SocketAddr::new(address, app.cfg.port));
    let resp = app
        .proxy_http
        .post(url)
        .timeout(LINK_TIMEOUT)
        .send()
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("could not reach {name}: {e}")))?;
    let code = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !code.is_success() {
        let reason = v["error"].as_str().unwrap_or("it did not accept the link");
        return Err(ApiError(StatusCode::BAD_GATEWAY, format!("{name}: {reason}")));
    }
    connected(app, peer, name).await
}

async fn connected(app: &App, peer: &Peer, name: &str) -> Result<(), ApiError> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    while !app.machines.addresses().iter().any(|a| peer.machine.ips.contains(a)) {
        if tokio::time::Instant::now() >= deadline {
            return Err(ApiError(
                StatusCode::GATEWAY_TIMEOUT,
                format!("{name} is linked, but it has not connected to the hub yet"),
            ));
        }
        tokio::time::sleep(CONNECT_POLL).await;
    }
    Ok(())
}

pub async fn link(State(app): State<Arc<App>>, Json(req): Json<LinkRequest>) -> Result<Json<Value>, ApiError> {
    let peer = find_peer(&app, req.address).await?;
    let name = peer_name(&peer, req.address);
    link_peer(&app, &peer, req.address, &name).await?;
    Ok(Json(json!({ "linked": name })))
}

fn installs_over_ssh(os: &str) -> bool {
    os != "windows"
}

fn ssh_host(peer: &Peer, address: IpAddr) -> String {
    let label = peer.machine.dns_name.as_deref().and_then(|name| name.split('.').next());
    label
        .filter(|label| !label.is_empty() && !label.starts_with('-'))
        .map_or_else(|| address.to_string(), str::to_string)
}

async fn run_installer(app: &App, peer: &Peer, address: IpAddr) -> Result<(), String> {
    let installer = tokio::process::Command::new(&app.ssh)
        .args(SSH_OPTIONS)
        .args(["-o", &format!("HostName={address}")])
        .arg(ssh_host(peer, address))
        .arg(dashboard::install_unless_running(app.cfg.port))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(INSTALL_TIMEOUT, installer).await {
        Err(_) => return Err("the install did not finish in 5 minutes".into()),
        Ok(Err(e)) => return Err(format!("the hub could not run ssh: {e}")),
        Ok(Ok(out)) => out,
    };
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut said: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let last_lines = said.split_off(said.len().saturating_sub(2)).join(" ");
    Err(if last_lines.is_empty() {
        format!("ssh ended with {}", out.status)
    } else {
        last_lines
    })
}

async fn state_once_started(app: &App, address: IpAddr) -> &'static str {
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        let state = probe(app, address).await;
        if state != "missing" || tokio::time::Instant::now() >= deadline {
            return state;
        }
        tokio::time::sleep(START_POLL).await;
    }
}

async fn install_and_link(app: &App, peer: &Peer, address: IpAddr, name: &str) -> Result<(), ApiError> {
    let mut state = probe(app, address).await;
    if state == "missing" {
        if !installs_over_ssh(&peer.os) {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("the hub cannot install conflux on {name}, because it runs Windows"),
            ));
        }
        run_installer(app, peer, address).await.map_err(|e| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                format!("could not install conflux on {name} over ssh: {e}"),
            )
        })?;
        state = state_once_started(app, address).await;
    }
    match state {
        "waiting" => link_peer(app, peer, address, name).await,
        "busy" => Err(ApiError(
            StatusCode::CONFLICT,
            format!("{name} already runs conflux and is not waiting to be linked"),
        )),
        _ => Err(ApiError(
            StatusCode::BAD_GATEWAY,
            format!("conflux is installed on {name}, but it did not start"),
        )),
    }
}

pub async fn install(State(app): State<Arc<App>>, Json(req): Json<LinkRequest>) -> Result<Json<Value>, ApiError> {
    let peer = find_peer(&app, req.address).await?;
    let name = peer_name(&peer, req.address);
    let machine = address(&peer).unwrap_or(req.address);
    if !app.installing.lock().unwrap().insert(machine) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("the hub is already installing conflux on {name}"),
        ));
    }
    let installed = tokio::spawn({
        let (app, name) = (app.clone(), name.clone());
        async move {
            let result = install_and_link(&app, &peer, req.address, &name).await;
            app.installing.lock().unwrap().remove(&machine);
            result
        }
    });
    installed
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("the install stopped: {e}")))??;
    Ok(Json(json!({ "linked": name })))
}

pub fn become_waiting(paths: &Paths) -> Result<Option<Role>> {
    become_waiting_unless_linked(paths, service::installed())
}

pub fn become_waiting_unless_linked(paths: &Paths, service_installed: bool) -> Result<Option<Role>> {
    let cfg = Config::load(paths)?;
    let has_not_left = service_installed || setup::lock_path(&paths.config_dir).exists();
    let still_linked = cfg.role == Role::Node && cfg.hub.is_some() && has_not_left;
    if still_linked || setup::load_joined(&paths.config_dir)?.is_some() || paths.has_accounts() {
        return Ok(Some(cfg.role));
    }
    Config {
        role: Role::Waiting,
        hub: None,
        backup: None,
        pair: None,
        ..cfg
    }
    .save(paths)?;
    Ok(None)
}

pub struct Waiting {
    port: u16,
    hub_port: u16,
    paths: Paths,
    clients: ClientPaths,
    tailscale: Tailscale,
    http: reqwest::Client,
    hostname: String,
    allowed_hosts: RwLock<Vec<String>>,
    accepting: tokio::sync::Mutex<()>,
    linked: watch::Sender<bool>,
    lifecycle: Arc<Lifecycle>,
    updater: Arc<Updater>,
}

impl Waiting {
    pub fn new(port: u16, paths: Paths, clients: ClientPaths, tailscale: Tailscale) -> Arc<Self> {
        Arc::new(Self {
            port,
            hub_port: node::hub_port(port),
            paths,
            clients,
            tailscale,
            http: crate::app::proxy_client(),
            hostname: tailnet::hostname(),
            allowed_hosts: RwLock::new(access::local_hosts(port)),
            accepting: tokio::sync::Mutex::new(()),
            linked: watch::channel(false).0,
            lifecycle: Arc::default(),
            updater: Updater::new(&Endpoints::from_env().releases),
        })
    }

    pub fn routes(self: &Arc<Self>) -> axum::Router {
        let owner_only = axum::Router::new()
            .route("/conflux/api/update", post(update_self))
            .route("/conflux/api/update/check", post(check_update))
            .layer(axum::middleware::from_fn_with_state(self.clone(), require_owner));
        axum::Router::new()
            .merge(owner_only)
            .route("/conflux/link", get(offer).post(accept))
            .route("/conflux/api/hubs", get(find_hubs))
            .route("/conflux/api/join", post(join_hub))
            .route("/conflux/api/status", get(waiting_status))
            .fallback(not_linked)
            .layer(axum::middleware::from_fn_with_state(self.clone(), guard))
            .with_state(self.clone())
    }

    fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut linked = self.linked.subscribe();
        let replaced = self.lifecycle.drain_started();
        let lifecycle = self.lifecycle.clone();
        async move {
            tokio::select! {
                _ = linked.wait_for(|l| *l) => {}
                () = replaced => {}
            }
            lifecycle.close_listeners();
        }
    }

    fn serve_on(self: &Arc<Self>, listener: tokio::net::TcpListener) -> JoinHandle<()> {
        let routes = self.routes().into_make_service_with_connect_info::<SocketAddr>();
        let stop = self.stopped();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, routes).with_graceful_shutdown(stop).await {
                tracing::error!("listener stopped: {e}");
            }
        })
    }

    async fn listen_on_tailnet(self: Arc<Self>) -> Vec<JoinHandle<()>> {
        let mut bound = HashSet::new();
        let mut servers = Vec::new();
        let mut found = TailnetSelf::default();
        let stopped = self.stopped();
        tokio::pin!(stopped);
        loop {
            if let Some(status) = tailnet::read_status(&self.tailscale).await {
                found = TailnetSelf::from_status(&status);
                let mut hosts = access::local_hosts(self.port);
                hosts.extend(found.host_headers(self.port));
                *self.allowed_hosts.write().unwrap() = hosts;
            }
            for &ip in &found.ips {
                if bound.contains(&ip) {
                    continue;
                }
                let addr = SocketAddr::new(ip, self.port);
                match self.lifecycle.listen(addr) {
                    Ok(listener) => {
                        bound.insert(ip);
                        tracing::info!(%addr, "waiting to be linked on the tailnet");
                        servers.push(self.serve_on(listener));
                    }
                    Err(e) => tracing::warn!(%addr, "could not bind the tailnet address yet: {e}"),
                }
            }
            tokio::select! {
                () = &mut stopped => return servers,
                () = tokio::time::sleep(RESCAN_TAILNET) => {}
            }
        }
    }
}

async fn guard(State(w): State<Arc<Waiting>>, req: Request, next: Next) -> Response {
    let allowed = w.allowed_hosts.read().unwrap().clone();
    match access::check(&allowed, req.method(), req.uri().path(), req.headers()) {
        Verdict::Allow => next.run(req).await,
        Verdict::Deny(status, message) => refuse(status, message),
    }
}

async fn require_owner(
    State(w): State<Arc<Waiting>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !w.identify(from.ip()).await.is_owner() {
        return refuse(
            StatusCode::FORBIDDEN,
            "conflux could not confirm that you own this machine",
        );
    }
    next.run(req).await
}

async fn offer(State(w): State<Arc<Waiting>>) -> Json<Value> {
    Json(json!({ "state": "waiting", "hostname": w.hostname, "version": update::CURRENT }))
}

pub(crate) fn local_updates(updater: &Updater, hostname: &str, role: Role) -> Value {
    let latest = updater.latest();
    let machine = json!({
        "hostname": hostname,
        "role": role,
        "guest": role == Role::Node,
        "version": update::CURRENT,
        "online": true,
        "outdated": latest.as_deref().is_some_and(|l| update::is_newer(l, update::CURRENT)),
        "update": updater.status(),
    });
    json!({ "latest_version": latest, "machines": [machine] })
}

async fn waiting_status(State(w): State<Arc<Waiting>>) -> Json<Value> {
    let mut status = local_updates(&w.updater, &w.hostname, Role::Waiting);
    status["role"] = json!(Role::Waiting);
    status["version"] = json!(update::CURRENT);
    status["pid"] = json!(std::process::id());
    Json(status)
}

async fn check_update(State(w): State<Arc<Waiting>>) -> Result<Json<Value>, ApiError> {
    crate::api::check_release(&w.updater).await
}

async fn update_self(State(w): State<Arc<Waiting>>, Json(req): Json<UpdateRequest>) -> Response {
    let version = match crate::api::latest_release(&w.updater).await {
        Ok(version) => version,
        Err(e) => return e.into_response(),
    };
    let _one_at_a_time = w.accepting.lock().await;
    if *w.linked.borrow() {
        return refuse(
            StatusCode::CONFLICT,
            "this machine was just linked to a hub. Run the update again.",
        );
    }
    Json(update_this_machine(
        &w.updater,
        &w.lifecycle,
        w.clone(),
        &w.hostname,
        &version,
        &req,
    ))
    .into_response()
}

pub fn update_this_machine<H: update::Handoff>(
    updater: &Arc<Updater>,
    lifecycle: &Arc<Lifecycle>,
    handoff: Arc<H>,
    hostname: &str,
    version: &str,
    req: &UpdateRequest,
) -> Value {
    let mut skipped: Vec<Value> = req
        .machines
        .iter()
        .flatten()
        .filter(|name| *name != hostname)
        .map(|name| json!({ "machine": name, "reason": "unknown machine" }))
        .collect();
    let mut started = Vec::new();
    if req
        .machines
        .as_ref()
        .is_none_or(|only| only.iter().any(|name| name == hostname))
    {
        let mut skip = |reason| skipped.push(json!({ "machine": hostname, "reason": reason }));
        if !update::is_newer(version, update::CURRENT) {
            skip("already up to date");
        } else if !updater.claim(version) {
            skip("already updating");
        } else {
            started.push(hostname.to_string());
            tokio::spawn(
                updater
                    .clone()
                    .run_claimed(version.to_string(), lifecycle.clone(), handoff),
            );
        }
    }
    json!({ "version": version, "started": started, "skipped": skipped })
}

async fn not_linked() -> Response {
    refuse(
        StatusCode::CONFLICT,
        "this machine is waiting to be linked to a hub. Run `conflux join` here to find the hub, or on the hub's dashboard, open Machines and click Find machines. To make this machine the hub, run `conflux join self`.",
    )
}

async fn accept(State(w): State<Arc<Waiting>>, ConnectInfo(from): ConnectInfo<SocketAddr>) -> Response {
    let caller = from.ip();
    if !matches!(w.identify(caller).await, Caller::Peer(p) if p.owner) {
        return refuse(
            StatusCode::FORBIDDEN,
            "the hub must belong to the same Tailscale user as this machine",
        );
    }
    w.link_to(&url_host(caller), false, json!({ "hostname": w.hostname }))
        .await
}

async fn find_hubs(State(w): State<Arc<Waiting>>, ConnectInfo(from): ConnectInfo<SocketAddr>) -> Response {
    if !from.ip().is_loopback() {
        return refuse(StatusCode::FORBIDDEN, LOCAL_ONLY);
    }
    match hubs_on_tailnet(&w.http, &w.tailscale, w.hub_port).await {
        Some(hubs) => Json(json!({ "hubs": hubs })).into_response(),
        None => no_tailscale(),
    }
}

pub(crate) async fn hubs_on_tailnet(http: &reqwest::Client, tailscale: &Tailscale, port: u16) -> Option<Vec<FoundHub>> {
    let status = tailnet::read_status(tailscale).await?;
    let peers = tailnet::online_peers(&status);
    let probes = peers.iter().filter_map(|peer| {
        let address = address(peer)?;
        Some(async move {
            let status = hubmove::hub_status(http, &url_host(address), port, PROBE_TIMEOUT).await?;
            Some((!status["backup_of"].is_null(), FoundHub::new(peer, address)))
        })
    });
    let found = futures_util::future::join_all(probes).await;
    let (backups, mut hubs): (Vec<_>, Vec<_>) = found.into_iter().flatten().partition(|(backup, _)| *backup);
    let needed = |spare: &FoundHub| {
        !hubs
            .iter()
            .any(|(_, hub)| hub.guest == spare.guest && hub.owner == spare.owner)
    };
    let backups: Vec<_> = backups.into_iter().filter(|(_, spare)| needed(spare)).collect();
    hubs.extend(backups);
    let mut hubs: Vec<FoundHub> = hubs.into_iter().map(|(_, hub)| hub).collect();
    hubs.sort_by(|a, b| (a.guest, &a.name).cmp(&(b.guest, &b.name)));
    Some(hubs)
}

async fn join_hub(
    State(w): State<Arc<Waiting>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Json(req): Json<LinkRequest>,
) -> Response {
    if !from.ip().is_loopback() {
        return refuse(StatusCode::FORBIDDEN, LOCAL_ONLY);
    }
    let Some(peers) = w.online_peers().await else {
        return no_tailscale();
    };
    let Some(peer) = peers.iter().find(|p| p.machine.ips.contains(&req.address)) else {
        return refuse(StatusCode::NOT_FOUND, "that machine is not online on your tailnet");
    };
    let hub = FoundHub::new(peer, req.address);
    let by_address = url_host(req.address);
    if !w.is_hub(&by_address).await {
        return refuse(
            StatusCode::BAD_GATEWAY,
            format!("{} is not running a conflux hub", hub.name),
        );
    }
    w.link_to(&by_address, hub.guest, json!({ "hub": hub.name })).await
}

fn no_tailscale() -> Response {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "Tailscale is not running on this machine",
    )
}

impl Waiting {
    pub async fn run(self: Arc<Self>, listeners: Vec<tokio::net::TcpListener>) {
        let mut servers: Vec<_> = listeners.into_iter().map(|l| self.serve_on(l)).collect();
        servers.extend(self.clone().listen_on_tailnet().await);
        let aborts: Vec<_> = servers.iter().map(JoinHandle::abort_handle).collect();
        let mut finished = std::pin::pin!(futures_util::future::join_all(servers));
        if tokio::time::timeout(SHUTDOWN_LIMIT, &mut finished).await.is_err() {
            for abort in &aborts {
                abort.abort();
            }
            finished.await;
        }
    }

    async fn identify(&self, caller: IpAddr) -> Caller {
        let tailscale = self.tailscale.clone();
        tokio::task::spawn_blocking(move || tailnet::identify(&tailscale, caller))
            .await
            .unwrap_or(Caller::Unknown)
    }

    async fn online_peers(&self) -> Option<Vec<Peer>> {
        let status = tailnet::read_status(&self.tailscale).await?;
        Some(tailnet::online_peers(&status))
    }

    async fn is_hub(&self, host: &str) -> bool {
        hubmove::serves_as_hub(&self.http, host, self.hub_port, PROBE_TIMEOUT).await
    }

    async fn link_to(&self, hub: &str, guest: bool, linked: Value) -> Response {
        let _one_at_a_time = self.accepting.lock().await;
        if self.updater.status().as_ref().is_some_and(UpdateStatus::in_progress) {
            return refuse(
                StatusCode::CONFLICT,
                "this machine is updating conflux. Try again in a minute.",
            );
        }
        match self.become_node(hub, guest) {
            Ok(None) => Json(linked).into_response(),
            Ok(Some(reason)) => refuse(StatusCode::CONFLICT, reason),
            Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        }
    }

    fn become_node(&self, hub: &str, guest: bool) -> Result<Option<String>> {
        let mut cfg = Config::load(&self.paths)?;
        if cfg.role != Role::Waiting {
            return Ok(Some(format!(
                "this machine is already linked to {}",
                cfg.hub.as_deref().unwrap_or("a hub")
            )));
        }
        if self.paths.has_accounts() {
            return Ok(Some("this machine has logged-in accounts".into()));
        }
        if !guest {
            setup::apply(&self.clients, &self.paths.config_dir, self.port)?;
        }
        cfg.role = Role::Node;
        cfg.hub = Some(hub.to_string());
        cfg.ask = Some(uuid::Uuid::new_v4().to_string());
        cfg.route_once_approved = guest;
        cfg.save(&self.paths)?;
        self.linked.send_replace(true);
        tracing::info!(hub, "linked to a hub");
        Ok(None)
    }
}

impl update::Handoff for Waiting {
    async fn pause(&self) -> (Value, mpsc::UnboundedReceiver<Value>) {
        (Value::Null, mpsc::unbounded_channel().1)
    }

    async fn resume(&self) {}
}

pub async fn serve(cfg: Config, paths: Paths) -> Result<bool> {
    let waiting = Waiting::new(cfg.port, paths, ClientPaths::from_env()?, tailnet::system_tailscale());
    let takeover = waiting.lifecycle.take_over().await?;
    let exe = update::running_exe()?;
    waiting.updater.replaces(exe.clone());
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let listener = waiting.lifecycle.listen(addr).with_context(|| format!("bind {addr}"))?;
    tracing::info!(%addr, "conflux is waiting to be linked to a hub");
    if let Some(takeover) = takeover {
        takeover.ready(None, |_| {}).await?;
    }
    update::remove_old_binaries(&exe);
    let checks = tokio::spawn(waiting.updater.clone().run_checks());
    waiting.clone().run(vec![listener]).await;
    checks.abort();
    if waiting.lifecycle.is_draining() {
        tracing::info!("a newer conflux took over");
        return Ok(false);
    }
    Ok(true)
}
