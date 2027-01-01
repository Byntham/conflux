use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{any, get, patch, post};
use axum::serve::ListenerExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower_http::compression::CompressionLayer;

use crate::accounts::Store;
use crate::activity;
use crate::analytics::{self, Ledger};
use crate::api::{self, Logins};
use crate::backup::{self, Backup};
use crate::config::{Config, Endpoints, Paths};
use crate::guests::{self, Access, ApprovedGuest, Guests};
use crate::hubmove;
use crate::hubstate::{HubState, HubStateStore};
use crate::lifecycle::Lifecycle;
use crate::machines::{self, Machine, Machines};
use crate::oauth;
use crate::pricing::Prices;
use crate::refresh::Refresher;
use crate::requests::RequestLog;
use crate::router::Router;
use crate::setup::ClientPaths;
use crate::tailnet::{self, Caller, TailnetSelf, Tailscale};
use crate::update::{self, Updater};
use crate::usage::Usage;
use crate::{access, dashboard, fsutil, link, management, proxy};

const IDENTITY_TTL: Duration = Duration::from_secs(60);
const PROBE_PEER_AFTER_IDLE: Duration = Duration::from_secs(60);
const PROBE_PEER_EVERY: Duration = Duration::from_secs(15);
const UNANSWERED_PROBES_BEFORE_CLOSE: u32 = 4;

pub struct App {
    pub cfg: Config,
    pub ep: Endpoints,
    pub store: Arc<Store>,
    pub refresher: Arc<Refresher>,
    pub usage: Arc<Usage>,
    pub router: Arc<Router>,
    pub proxy_http: reqwest::Client,
    pub control_http: reqwest::Client,
    pub logins: Logins,
    pub allowed_hosts: RwLock<Vec<String>>,
    pub machines: Machines,
    pub guests: Guests,
    pub tailnet: RwLock<TailnetSelf>,
    pub hostname: String,
    pub(crate) use_tailnet_name: bool,
    pub paths: Paths,
    pub hub_state: HubStateStore,
    pub backup: Backup,
    pub ws_shutdown: tokio::sync::watch::Sender<bool>,
    pub management_key: String,
    pub api_call_http: reqwest::Client,
    pub model_lists: management::ModelLists,
    pub requests: Arc<RequestLog>,
    pub prices: Arc<Prices>,
    pub lifecycle: Arc<Lifecycle>,
    pub updater: Arc<Updater>,
    pub tailscale: Tailscale,
    pub ssh: String,
    pub installing: Mutex<HashSet<IpAddr>>,
    pub clients: ClientPaths,
    identities: Mutex<HashMap<IpAddr, (Instant, Caller)>>,
}

pub fn proxy_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build proxy client")
}

fn close_when_peer_vanishes(peer: &mut tokio::net::TcpStream) {
    let probes = socket2::TcpKeepalive::new()
        .with_time(PROBE_PEER_AFTER_IDLE)
        .with_interval(PROBE_PEER_EVERY)
        .with_retries(UNANSWERED_PROBES_BEFORE_CLOSE);
    if let Err(e) = socket2::SockRef::from(&*peer).set_tcp_keepalive(&probes) {
        tracing::warn!("could not turn on TCP keepalive for a connection: {e}");
    }
}

impl App {
    pub fn new(cfg: Config, paths: &Paths, ep: Endpoints) -> Result<Arc<Self>> {
        Self::on_tailnet(cfg, paths, ep, tailnet::system_tailscale())
    }

    pub fn on_tailnet(cfg: Config, paths: &Paths, ep: Endpoints, tailscale: Tailscale) -> Result<Arc<Self>> {
        Self::with_lifecycle(cfg, paths, ep, Arc::default(), tailscale)
    }

    fn with_lifecycle(
        cfg: Config,
        paths: &Paths,
        ep: Endpoints,
        lifecycle: Arc<Lifecycle>,
        tailscale: Tailscale,
    ) -> Result<Arc<Self>> {
        let hub_state = HubStateStore::load(&hubmove::hub_state_file(paths))?;
        match hub_state.get() {
            HubState::Aborted { id } => {
                hub_state.compare_and_set(&HubState::Aborted { id }, HubState::Active)?;
            }
            HubState::Retired { id, .. } => hubmove::finish_retirement(paths, &id)?,
            HubState::Active | HubState::Moving { .. } => {}
        }
        let moving = matches!(hub_state.get(), HubState::Moving { .. });
        let store = Arc::new(Store::load(&paths.accounts_dir())?);
        let control_http = oauth::control_client();
        let refresher = Arc::new(Refresher::new(store.clone(), ep.clone(), control_http.clone(), !moving));
        let usage = Arc::new(Usage::new(
            ep.clone(),
            control_http.clone(),
            Some(paths.usage_history_file()),
        ));
        usage.set_paused(moving);
        usage.leave_resets_to_hub(cfg.pair.as_ref().is_some_and(|p| p.backup));
        let backup = Backup::new(&cfg, paths)?;
        store.permit_only(backup.permitted_accounts());
        let router = Router::new(store.clone(), usage.clone());
        let prices = Arc::new(Prices::new(ep.prices.clone(), paths.prices_file()));
        let updater = Updater::new(&ep.releases);
        let hostname = std::env::var("CONFLUX_HOSTNAME").ok();
        Ok(Arc::new(Self {
            allowed_hosts: RwLock::new(access::local_hosts(cfg.port)),
            backup,
            cfg,
            ep,
            store,
            refresher,
            usage,
            router,
            proxy_http: proxy_client(),
            control_http,
            logins: Logins::default(),
            machines: Machines::default(),
            guests: Guests::load(&guests::guests_file(paths))?,
            tailnet: RwLock::default(),
            use_tailnet_name: hostname.is_none(),
            hostname: hostname.unwrap_or_else(tailnet::local_hostname),
            paths: paths.clone(),
            hub_state,
            ws_shutdown: tokio::sync::watch::channel(moving).0,
            management_key: management::load_or_create_key(&paths.management_key_file())?,
            api_call_http: management::api_call_client(),
            model_lists: Default::default(),
            requests: Arc::new(RequestLog::new(Ledger::open(paths.analytics_dir()))),
            prices,
            lifecycle,
            updater,
            tailscale,
            ssh: std::env::var("CONFLUX_SSH").unwrap_or_else(|_| "ssh".into()),
            installing: Mutex::default(),
            clients: ClientPaths::from_env()?,
            identities: Mutex::default(),
        }))
    }

    pub fn apply_tailnet(&self, tailnet: TailnetSelf) {
        let mut hosts = access::local_hosts(self.cfg.port);
        hosts.extend(tailnet.host_headers(self.cfg.port));
        *self.allowed_hosts.write().unwrap() = hosts;
        *self.tailnet.write().unwrap() = tailnet;
    }

    pub fn machine_name(&self) -> String {
        if self.use_tailnet_name {
            self.network_name()
        } else {
            self.hostname.clone()
        }
    }

    pub fn network_name(&self) -> String {
        self.tailnet
            .read()
            .unwrap()
            .short_name()
            .unwrap_or_else(|| self.hostname.clone())
    }

    fn serve_on(self: &Arc<Self>, listener: tokio::net::TcpListener) {
        let in_flight = self.lifecycle.in_flight();
        let stop = self.lifecycle.drain_started();
        let routes = self.routes().into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            let addr = listener.local_addr().ok();
            let listener = listener.tap_io(close_when_peer_vanishes);
            if let Err(e) = axum::serve(listener, routes).with_graceful_shutdown(stop).await {
                tracing::error!(?addr, "listener stopped: {e}");
            }
            drop(in_flight);
        });
    }

    pub fn refresh_names(&self, status: &Value) {
        let Some(peers) = status["Peer"].as_object() else {
            return;
        };
        let names: HashMap<_, _> = peers
            .values()
            .filter_map(|peer| Some((peer["ID"].as_str()?, tailnet::normalized_name(&peer["DNSName"])?)))
            .collect();
        for (_, caller) in self.identities.lock().unwrap().values_mut() {
            if let Caller::Peer(peer) = caller
                && let Some(name) = names.get(peer.node.as_str())
            {
                peer.name = Some(name.clone());
            }
        }
        self.machines.refresh_names(&names);
    }

    async fn update_tailnet(&self) {
        if let Some(status) = tailnet::read_status(&self.tailscale).await {
            self.refresh_names(&status);
            let found = TailnetSelf::from_status(&status);
            if found != *self.tailnet.read().unwrap() {
                self.apply_tailnet(found);
            }
        }
    }

    async fn watch_tailnet(self: Arc<Self>, mut bound: HashSet<IpAddr>) {
        let mut warned = false;
        loop {
            self.update_tailnet().await;
            let ips = self.tailnet.read().unwrap().ips.clone();
            if ips.is_empty() && !warned {
                tracing::warn!("Tailscale was not detected; the hub is only reachable from this machine for now");
                warned = true;
            }
            for ip in ips {
                if bound.contains(&ip) {
                    continue;
                }
                let addr = SocketAddr::new(ip, self.cfg.port);
                match self.lifecycle.listen(addr) {
                    Ok(listener) => {
                        bound.insert(ip);
                        tracing::info!(%addr, "conflux hub listening on the tailnet");
                        self.serve_on(listener);
                    }
                    Err(e) => tracing::warn!(%addr, "could not bind the tailnet address yet: {e}"),
                }
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    pub async fn identify(&self, caller: IpAddr) -> Caller {
        if let Some((at, known)) = self.identities.lock().unwrap().get(&caller)
            && at.elapsed() < IDENTITY_TTL
        {
            return known.clone();
        }
        let tailscale = self.tailscale.clone();
        let found = tokio::task::spawn_blocking(move || tailnet::identify(&tailscale, caller))
            .await
            .unwrap_or(Caller::Unknown);
        let mut identities = self.identities.lock().unwrap();
        if found == Caller::Unknown {
            let Some(entry) = identities.get_mut(&caller) else {
                return Caller::Unknown;
            };
            entry.0 = Instant::now();
            return entry.1.clone();
        }
        identities.insert(caller, (Instant::now(), found.clone()));
        found
    }

    pub fn forget_identities(&self) {
        self.identities.lock().unwrap().clear();
    }

    pub fn waiting_for_owner(&self) -> String {
        let owner = self.tailnet.read().unwrap().owner.clone();
        format!(
            "Waiting for {} to approve this machine",
            owner.as_deref().unwrap_or("the hub's owner")
        )
    }

    pub fn accepting_requests(&self) -> bool {
        self.hub_state.get() == HubState::Active
    }

    pub fn redirect_hub(&self) -> Option<String> {
        match self.hub_state.get() {
            HubState::Retired { hub, .. } => Some(hub),
            _ => None,
        }
    }

    pub fn fleet(&self) -> Vec<Machine> {
        let latest = self.updater.latest();
        let hub = Machine {
            hostname: self.machine_name(),
            version: update::CURRENT.to_string(),
            role: "hub".into(),
            last_seen: None,
            online: true,
            routing: Some(crate::setup::routing(&self.paths.config_dir)),
            update: self.updater.status(),
            outdated: false,
            guest: false,
            tailnet_name: self.tailnet.read().unwrap().dns_name.clone(),
            has_battery: false,
            id: None,
            user: None,
            access: None,
            ask: String::new(),
        };
        let is_backup = self.is_backup();
        let nodes = self.machines.list().into_iter().filter_map(|mut m| {
            if is_backup && m.role == "backup" {
                return None;
            }
            if let Some(id) = m.id.as_deref().filter(|_| m.guest) {
                let access = self.guests.access(id, &m.ask);
                if access == Access::Denied {
                    return None;
                }
                m.access = Some(access);
            }
            Some(m)
        });
        std::iter::once(hub)
            .chain(nodes)
            .map(|mut m| {
                m.outdated = latest.as_deref().is_some_and(|l| update::is_newer(l, &m.version));
                m
            })
            .collect()
    }

    fn export_state(&self) -> (Value, mpsc::UnboundedReceiver<Value>) {
        let (successor, later) = mpsc::unbounded_channel();
        let state = json!({
            "router": self.router.export(),
            "usage": self.usage.export(),
            "requests": self.requests.export(successor),
            "machines": self.machines.export(),
            "latest": self.updater.latest(),
            "tailnet": *self.tailnet.read().unwrap(),
        });
        (state, later)
    }

    fn import_state(&self, state: &Value) {
        if let Ok(tailnet) = serde_json::from_value(state["tailnet"].clone()) {
            self.apply_tailnet(tailnet);
        }
        self.router.import(&state["router"]);
        self.usage.import(&state["usage"]);
        self.requests.import(&state["requests"]);
        self.machines.import(&state["machines"]);
        self.updater.set_latest(state["latest"].as_str().map(str::to_string));
    }

    pub fn routes(self: &Arc<Self>) -> axum::Router {
        let t3 = axum::Router::new()
            .route("/v0/management/auth-files", get(management::auth_files))
            .route("/v0/management/auth-files/models", get(management::auth_file_models))
            .route("/v0/management/api-call", post(management::api_call))
            .route("/v0/management/reset-quota", post(management::reset_quota))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                management::require_key,
            ));
        let owner_only = axum::Router::new()
            .route("/conflux/api/usage", get(analytics::usage))
            .route("/conflux/api/activity", get(activity::sizes))
            .route(
                "/conflux/api/activity/{file}",
                get(activity::part).post(activity::extend),
            )
            .route("/conflux/api/dashboard/requests", get(dashboard::requests))
            .route("/conflux/api/update", post(api::update))
            .route("/conflux/api/update/check", post(api::check_update))
            .route("/conflux/api/machines/{hostname}", patch(api::update_machine))
            .route("/conflux/api/discover", get(link::discover))
            .route("/conflux/api/link", post(link::link))
            .route("/conflux/api/install", post(link::install))
            .route("/conflux/api/login/claude/start", post(api::claude_start))
            .route("/conflux/api/login/claude/finish", post(api::claude_finish))
            .route("/conflux/api/login/codex/start", post(api::codex_start))
            .route("/conflux/api/login/grok/start", post(api::grok_start))
            .route("/conflux/api/login/muse/start", post(api::muse_start))
            .route("/conflux/api/login/{id}", get(api::login_status))
            .route(
                "/conflux/api/accounts/{id}",
                patch(api::update_account).delete(api::remove_account),
            )
            .route("/conflux/api/accounts/{id}/usage", post(api::poll_usage))
            .route("/conflux/api/accounts/{id}/reset", post(api::redeem_reset))
            .route("/conflux/api/hub/resume", post(hubmove::resume))
            .route("/conflux/api/hub/move", post(hubmove::start))
            .route("/conflux/api/hub/backup", post(backup::choose).delete(backup::stop))
            .route("/conflux/api/hub/take-over", post(backup::take_over))
            .route(
                "/conflux/api/guests/{id}",
                post(api::decide_guest).delete(api::remove_guest),
            )
            .layer(axum::middleware::from_fn_with_state(self.clone(), require_owner));
        let proxied = axum::Router::new()
            .route("/v1/{*rest}", any(proxy::handle))
            .route("/backend-api/{*rest}", any(proxy::handle))
            .route("/grok/{*rest}", any(proxy::handle))
            .route("/muse/{*rest}", any(proxy::handle))
            .route("/muse-code/{*rest}", any(proxy::handle))
            .layer(axum::middleware::from_fn_with_state(self.clone(), require_approved));
        let compressed = axum::Router::new()
            .route("/", get(dashboard::page))
            .route("/conflux/api/dashboard", get(dashboard::data))
            .route("/conflux/api/dashboard/history", get(dashboard::history))
            .route("/conflux/api/dashboard/icon.svg", get(dashboard::icon))
            .route("/conflux/api/status", get(api::status))
            .merge(owner_only)
            .merge(t3)
            .layer(CompressionLayer::new());
        axum::Router::new()
            .merge(compressed)
            .merge(proxied)
            .route("/conflux/move/commit", post(hubmove::commit))
            .route("/conflux/move/abort", post(hubmove::abort))
            .route("/conflux/control", get(machines::control))
            .route("/conflux/api/dashboard/font.woff2", get(dashboard::font))
            .layer(axum::middleware::from_fn_with_state(self.clone(), hubmove::state_guard))
            .layer(axum::middleware::from_fn_with_state(self.clone(), access::guard))
            .with_state(self.clone())
    }

    pub fn start_background(self: &Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        vec![
            tokio::spawn(self.refresher.clone().run_scheduler()),
            tokio::spawn(self.usage.clone().run_poller(self.store.clone())),
            tokio::spawn(crate::keeprolling::run(self.clone())),
            tokio::spawn(self.clone().route_accounts()),
            tokio::spawn(backup::run(self.clone())),
            tokio::spawn(self.prices.clone().run(crate::pricing::download_client())),
        ]
    }

    pub async fn route_accounts(self: Arc<Self>) {
        let mut accounts = self.store.providers();
        loop {
            if self.redirect_hub().is_some() {
                return;
            }
            let providers = accounts.borrow_and_update().clone();
            let hub = self.clone();
            let routed = tokio::task::spawn_blocking(move || {
                crate::setup::set_providers(&hub.clients, &hub.paths.config_dir, hub.cfg.port, providers)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r);
            if let Err(e) = routed {
                tracing::warn!("could not route this machine's coding tools to its accounts: {e:#}");
            }
            if accounts.changed().await.is_err() {
                return;
            }
        }
    }
}

async fn require_approved(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    let ua = req
        .headers()
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provider = proxy::provider_for(req.uri().path(), ua);
    let refuse = |status: StatusCode, message: &str| match provider {
        Some(p) => proxy::provider_error(p, status, "permission_error", message),
        None => access::refuse(status, message),
    };
    match app.identify(from.ip()).await {
        Caller::Local => {}
        Caller::Peer(p) if p.owner => {}
        Caller::Peer(p) if app.guests.is_approved(&p.node) => {
            req.extensions_mut().insert(ApprovedGuest(p.node));
        }
        Caller::Peer(_) => {
            return refuse(
                StatusCode::FORBIDDEN,
                &format!(
                    "conflux: {}. Run `conflux off` to use your own logins until then.",
                    app.waiting_for_owner()
                ),
            );
        }
        Caller::Unknown => {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "conflux: the hub could not ask Tailscale who this machine is. Try again in a minute.",
            );
        }
    }
    next.run(req).await
}

pub async fn require_owner(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    match app.identify(from.ip()).await {
        Caller::Unknown => access::refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "the hub could not ask Tailscale who you are. Try again in a minute.",
        ),
        caller if caller.is_owner() => next.run(req).await,
        _ => access::refuse(
            StatusCode::FORBIDDEN,
            "only the hub's owner can do this. Your machine is a guest, because it signs in to Tailscale as a different user or is tagged.",
        ),
    }
}

impl update::Handoff for App {
    async fn pause(&self) -> (Value, mpsc::UnboundedReceiver<Value>) {
        self.refresher.close_gate().await;
        self.usage.set_paused(true);
        self.export_state()
    }

    async fn resume(&self) {
        if self.hub_state.get() == HubState::Active {
            self.refresher.open_gate().await;
            self.usage.set_paused(false);
        }
    }
}

fn lock_hub(paths: &Paths) -> Result<std::fs::File> {
    let file = fsutil::open_lock_file(&paths.lock_file())?;
    if file.try_lock().is_err() {
        bail!("another conflux hub is already running with this data directory");
    }
    Ok(file)
}

fn lock_hub_after_predecessor(paths: &Paths) -> Result<()> {
    let file = fsutil::open_lock_file(&paths.lock_file())?;
    std::thread::spawn(move || {
        if file.lock().is_ok() {
            std::mem::forget(file);
        }
    });
    Ok(())
}

pub async fn serve(cfg: Config, paths: Paths, ep: Endpoints) -> Result<()> {
    let lifecycle = Arc::new(Lifecycle::default());
    let takeover = lifecycle.take_over().await?;
    let _lock = match &takeover {
        None => Some(lock_hub(&paths)?),
        Some(_) => {
            lock_hub_after_predecessor(&paths)?;
            None
        }
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let app = App::with_lifecycle(cfg, &paths, ep, lifecycle.clone(), tailnet::system_tailscale())?;
    if let Some(takeover) = &takeover {
        app.import_state(&takeover.state);
    }
    let exe = update::running_exe()?;
    app.updater.replaces(exe.clone());
    let mut background = app.start_background();
    hubmove::continue_move(&app);
    let listener = lifecycle.listen(addr).with_context(|| format!("bind {addr}"))?;
    app.serve_on(listener);
    let mut bound = HashSet::new();
    for listener in lifecycle.listen_inherited() {
        bound.extend(listener.local_addr().map(|a| a.ip()));
        app.serve_on(listener);
    }
    background.extend([
        tokio::spawn(app.clone().watch_tailnet(bound)),
        tokio::spawn(app.updater.clone().run_checks()),
    ]);
    tracing::info!(%addr, accounts = app.store.all().len(), "conflux hub listening");
    if let Some(takeover) = takeover {
        let app = app.clone();
        takeover
            .ready(Some(app.lifecycle.in_flight()), move |change| {
                app.requests.import_later(&change["request"])
            })
            .await?;
    }
    lifecycle.restart_if_hung(addr);
    update::remove_old_binaries(&exe);
    lifecycle.drain_started().await;
    tracing::info!("a newer conflux took over; finishing the requests already running");
    for task in background {
        task.abort();
    }
    lifecycle.drained().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_status_keeps_the_hubs_names_until_tailscale_reports_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let status = Arc::new(Mutex::new(None));
        let answer = status.clone();
        let app = App::on_tailnet(
            Config::default(),
            &Paths::under(dir.path()),
            Endpoints::all_at("http://127.0.0.1:9"),
            Arc::new(move |_: &[&str]| answer.lock().unwrap().clone()),
        )
        .unwrap();
        let poll_once = async |answer: Option<Value>| {
            *status.lock().unwrap() = answer;
            app.update_tailnet().await;
            app.allowed_hosts.read().unwrap()[3..].to_vec()
        };
        let named = |name: &str| Some(json!({ "Self": { "HostName": name } }));

        assert_eq!(poll_once(named("old-hub")).await, ["old-hub:8317"]);
        assert_eq!(poll_once(None).await, ["old-hub:8317"]);
        let restarting = json!({ "BackendState": "NoState", "Self": { "HostName": "os-name" } });
        assert_eq!(poll_once(Some(restarting)).await, ["old-hub:8317"]);
        assert_eq!(poll_once(named("new-hub")).await, ["new-hub:8317"]);
    }
}
