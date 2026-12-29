use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use crate::accounts::Provider;
use crate::app::App;
use crate::backup::{self, BackupReport};
use crate::guests::Access;
use crate::tailnet::{Caller, Identity};
use crate::update::UpdateStatus;

const SILENCE_LIMIT: Duration = Duration::from_secs(75);
const CORRECT_AGAIN_AFTER: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub hostname: String,
    #[serde(default)]
    pub use_tailnet_name: bool,
    pub version: String,
    #[serde(default)]
    pub routing: Option<bool>,
    #[serde(default)]
    pub update: Value,
    #[serde(default)]
    pub has_battery: bool,
    #[serde(default)]
    pub ask: Option<String>,
    #[serde(default)]
    pub via_backup: bool,
    #[serde(default)]
    pub backup: Option<BackupReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Machine {
    pub hostname: String,
    pub version: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<DateTime<Utc>>,
    pub online: bool,
    pub routing: Option<bool>,
    pub update: Option<UpdateStatus>,
    pub outdated: bool,
    pub guest: bool,
    pub tailnet_name: Option<String>,
    pub has_battery: bool,
    pub id: Option<String>,
    pub user: Option<String>,
    pub access: Option<Access>,
    #[serde(skip)]
    pub ask: String,
}

struct Link {
    id: u64,
    commands: mpsc::UnboundedSender<Value>,
    address: IpAddr,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    report: Report,
    last_seen: DateTime<Utc>,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    guest: bool,
    #[serde(default)]
    tailnet_name: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(skip)]
    link: Option<Link>,
}

impl Machine {
    pub fn key(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.hostname)
    }
}

impl Entry {
    fn key(&self) -> String {
        self.node.clone().unwrap_or_else(|| self.report.hostname.clone())
    }

    fn is_backup(&self) -> bool {
        !self.guest && self.report.backup.is_some()
    }

    fn sync_hostname(&mut self) -> bool {
        if self.report.use_tailnet_name
            && let Some(name) = self.tailnet_name.as_deref().and_then(|dns| dns.split('.').next())
            && !name.is_empty()
            && name != self.report.hostname
        {
            self.report.hostname = name.to_string();
            if let Some(link) = &self.link {
                let _ = link.commands.send(json!({ "type": "hostname", "hostname": name }));
            }
            return true;
        }
        false
    }

    fn machine(&self) -> Machine {
        Machine {
            hostname: self.report.hostname.clone(),
            version: self.report.version.clone(),
            role: if self.is_backup() { "backup" } else { "node" }.into(),
            last_seen: self.link.is_none().then_some(self.last_seen),
            online: self.link.is_some(),
            routing: self.report.routing,
            update: serde_json::from_value(self.report.update.clone()).unwrap_or(None),
            outdated: false,
            guest: self.guest,
            tailnet_name: self.tailnet_name.clone(),
            has_battery: self.report.has_battery,
            id: self.node.clone(),
            user: self.user.clone(),
            access: None,
            ask: self.report.ask.clone().unwrap_or_default(),
        }
    }
}

#[derive(Default)]
pub struct Machines {
    map: Mutex<BTreeMap<String, Entry>>,
    next_link: AtomicU64,
    reported: Notify,
}

impl Machines {
    pub fn connect(
        &self,
        report: Report,
        address: IpAddr,
        peer: Option<&Identity>,
    ) -> (String, u64, mpsc::UnboundedReceiver<Value>) {
        let id = self.next_link.fetch_add(1, Ordering::SeqCst);
        let (commands, receiver) = mpsc::unbounded_channel();
        let mut entry = Entry {
            last_seen: Utc::now(),
            node: peer.map(|p| p.node.clone()),
            guest: peer.is_some_and(|p| !p.owner),
            tailnet_name: peer.and_then(|p| p.name.clone()),
            user: peer.and_then(|p| p.user.clone()),
            link: Some(Link { id, commands, address }),
            report,
        };
        entry.sync_hostname();
        let key = entry.key();
        let mut map = self.map.lock().unwrap();
        if !entry.guest {
            map.retain(|_, e| e.link.is_some() || e.guest || e.report.hostname != entry.report.hostname);
        }
        map.insert(key.clone(), entry);
        drop(map);
        self.reported.notify_waiters();
        (key, id, receiver)
    }

    pub(crate) fn refresh_names(&self, names: &HashMap<&str, String>) {
        let mut map = self.map.lock().unwrap();
        let mut renamed = HashSet::new();
        for entry in map.values_mut() {
            if let Some(dns) = entry.node.as_deref().and_then(|id| names.get(id))
                && entry.tailnet_name.as_ref() != Some(dns)
            {
                entry.tailnet_name = Some(dns.clone());
                if entry.sync_hostname() && entry.link.is_some() && !entry.guest {
                    renamed.insert(entry.report.hostname.clone());
                }
            }
        }
        if !renamed.is_empty() {
            map.retain(|_, e| e.link.is_some() || e.guest || !renamed.contains(&e.report.hostname));
        }
    }

    pub fn report(&self, key: &str, link: u64, report: Report) {
        let mut map = self.map.lock().unwrap();
        if let Some(entry) = map.get_mut(key)
            && entry.link.as_ref().is_some_and(|l| l.id == link)
        {
            entry.report = Report {
                hostname: entry.report.hostname.clone(),
                use_tailnet_name: entry.report.use_tailnet_name,
                ..report
            };
            entry.last_seen = Utc::now();
            self.reported.notify_waiters();
        }
    }

    pub async fn wait_for(&self, key: &str, limit: Duration, done: impl Fn(&Machine) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let reported = self.reported.notified();
            tokio::pin!(reported);
            reported.as_mut().enable();
            if self.list().iter().any(|m| m.key() == key && !m.guest && done(m)) {
                return true;
            }
            if tokio::time::timeout_at(deadline, reported).await.is_err() {
                return false;
            }
        }
    }

    pub fn disconnect(&self, key: &str, link: u64) {
        let mut map = self.map.lock().unwrap();
        if let Some(entry) = map.get_mut(key)
            && entry.link.as_ref().is_some_and(|l| l.id == link)
        {
            entry.link = None;
            entry.last_seen = Utc::now();
        }
    }

    pub fn send(&self, key: &str, command: Value) -> bool {
        let map = self.map.lock().unwrap();
        map.get(key)
            .filter(|e| !e.guest)
            .and_then(|e| e.link.as_ref())
            .is_some_and(|l| l.commands.send(command).is_ok())
    }

    pub fn find(&self, hostname: &str) -> Option<(Machine, Option<(u64, IpAddr)>)> {
        let map = self.map.lock().unwrap();
        map.values()
            .filter(|e| e.report.hostname == hostname)
            .min_by_key(|e| (e.guest, e.link.is_none()))
            .map(|e| (e.machine(), e.link.as_ref().map(|l| (l.id, l.address))))
    }

    fn hostname(&self, key: &str) -> Option<String> {
        self.map.lock().unwrap().get(key).map(|e| e.report.hostname.clone())
    }

    pub fn backup_report(&self, chosen: impl Fn(&str, IpAddr) -> bool) -> Option<BackupReport> {
        let map = self.map.lock().unwrap();
        map.values()
            .filter(|e| e.is_backup())
            .filter(|e| e.link.as_ref().is_some_and(|l| chosen(&e.report.hostname, l.address)))
            .find_map(|e| e.report.backup.clone())
    }

    pub fn send_to_link(&self, link: u64, command: Value) -> bool {
        let map = self.map.lock().unwrap();
        map.values()
            .filter_map(|e| e.link.as_ref())
            .find(|l| l.id == link)
            .is_some_and(|l| l.commands.send(command).is_ok())
    }

    pub fn broadcast(&self, command: &Value) {
        for entry in self.map.lock().unwrap().values() {
            if let Some(link) = &entry.link {
                let _ = link.commands.send(command.clone());
            }
        }
    }

    pub fn export(&self) -> Value {
        let now = Utc::now();
        let mut map = self.map.lock().unwrap();
        for entry in map.values_mut().filter(|e| e.link.is_some()) {
            entry.last_seen = now;
        }
        json!(map.values().collect::<Vec<_>>())
    }

    pub fn import(&self, state: &Value) {
        let Ok(known) = serde_json::from_value::<Vec<Entry>>(state.clone()) else {
            return;
        };
        let mut map = self.map.lock().unwrap();
        for mut entry in known {
            entry.report.update = Value::Null;
            map.insert(entry.key(), entry);
        }
    }

    pub fn addresses(&self) -> HashSet<IpAddr> {
        self.map
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| e.link.as_ref().map(|l| l.address))
            .collect()
    }

    pub fn list(&self) -> Vec<Machine> {
        let mut machines: Vec<Machine> = self.map.lock().unwrap().values().map(Entry::machine).collect();
        machines.sort_by(|a, b| a.hostname.cmp(&b.hostname));
        machines
    }
}

pub fn hub_moved(hub: &str) -> Value {
    json!({ "type": "hub", "hub": hub })
}

pub fn access(state: Access, owner: Option<&str>) -> Value {
    json!({ "type": "access", "state": state, "owner": owner })
}

pub fn providers(providers: &BTreeSet<Provider>, backup: Option<&str>) -> Value {
    let mut frame = json!({ "type": "providers", "providers": providers });
    if let Some(backup) = backup {
        frame["backup"] = json!(backup);
    }
    frame
}

pub fn set_routing(on: bool) -> Value {
    json!({ "type": "routing", "on": on })
}

pub async fn control(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let peer = match app.identify(from.ip()).await {
        Caller::Unknown => {
            tracing::warn!(address = %from.ip(), "refused a machine that Tailscale could not identify");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "the hub could not ask Tailscale who this machine is",
            )
                .into_response();
        }
        Caller::Local => None,
        Caller::Peer(identity) => Some(identity),
    };
    upgrade.on_upgrade(move |socket| serve_control(app, socket, from.ip(), peer))
}

async fn tell(node: &mut WebSocket, frame: Value) -> bool {
    node.send(Message::Text(frame.to_string().into())).await.is_ok()
}

async fn next_report(node: &mut WebSocket) -> Option<Option<Report>> {
    match tokio::time::timeout(SILENCE_LIMIT, node.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => Some(serde_json::from_str(text.as_str()).ok()),
        Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) | Err(_) => None,
        Ok(Some(Ok(_))) => Some(None),
    }
}

async fn serve_control(app: Arc<App>, mut node: WebSocket, address: IpAddr, peer: Option<Identity>) {
    let Some(Some(first)) = next_report(&mut node).await else {
        return;
    };
    let mut ask = first.ask.clone().unwrap_or_default();
    let via_backup = first.via_backup;
    let as_backup = first.backup.is_some();
    let (key, link, mut commands) = app.machines.connect(first, address, peer.as_ref());
    let guest = peer.filter(|p| !p.owner).map(|p| p.node);
    let mut access_changed = app.guests.watch();
    let mut accounts = app.store.providers();
    let mut told = None;
    let mut told_providers = None;
    let mut told_as_backup = None;
    let mut corrected: Option<(Value, Instant)> = None;
    if let Some(hub) = app.redirect_hub()
        && node
            .send(Message::Text(hub_moved(&hub).to_string().into()))
            .await
            .is_err()
    {
        app.machines.disconnect(&key, link);
        return;
    }
    let drain = app.lifecycle.drain_started();
    tokio::pin!(drain);
    loop {
        let pair = app.backup.pair();
        if guest.is_none() && as_backup {
            let hostname = app.machines.hostname(&key).unwrap_or_default();
            let now = app.frame_for_backup(&hostname, address);
            if told_as_backup != now
                && let Some(frame) = &now
                && !tell(&mut node, frame.clone()).await
            {
                break;
            }
            told_as_backup = now;
        }
        if !as_backup {
            let correction = match &pair {
                Some(hub) if hub.backup && !via_backup => Some(backup::replaced_by(&hub.peer)),
                Some(hub) if hub.backup => None,
                _ => via_backup.then(backup::promoted),
            };
            corrected = match (correction, corrected) {
                (None, _) => None,
                (Some(now), Some((told, at))) if told == now && at.elapsed() < CORRECT_AGAIN_AFTER => Some((told, at)),
                (Some(now), _) => {
                    if !tell(&mut node, now.clone()).await {
                        break;
                    }
                    Some((now, Instant::now()))
                }
            };
        }
        if let Some(guest) = &guest {
            let now = app.guests.access(guest, &ask);
            if told != Some(now) && (!via_backup || now == Access::Approved) {
                let owner = app.tailnet.read().unwrap().owner.clone();
                let frame = access(now, owner.as_deref());
                if !tell(&mut node, frame).await {
                    break;
                }
                if told == Some(Access::Approved) && now == Access::Denied {
                    break;
                }
                told = Some(now);
            }
        }
        let own_providers = accounts.borrow_and_update().clone();
        let now = match &pair {
            Some(hub) if hub.backup => app.backup.hub_providers().map(|known| (known, None)),
            _ => Some((own_providers, pair.as_ref().map(|p| p.peer.clone()))),
        };
        let may_know = app.redirect_hub().is_none()
            && !as_backup
            && via_backup == pair.as_ref().is_some_and(|p| p.backup)
            && (guest.is_none() || told == Some(Access::Approved));
        if let Some((known, peer)) = &now
            && may_know
            && told_providers != now
        {
            if !tell(&mut node, providers(known, peer.as_deref())).await {
                break;
            }
            told_providers = now;
        }
        tokio::select! {
            () = &mut drain => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                if !tell(&mut node, command).await {
                    break;
                }
            }
            _ = accounts.changed() => {}
            () = app.backup.changed(&pair) => {}
            _ = access_changed.changed(), if guest.is_some() || as_backup => {}
            report = next_report(&mut node) => match report {
                Some(Some(report)) => {
                    ask = report.ask.clone().unwrap_or_default();
                    if let Some(backup) = report.backup.as_ref().filter(|b| b.wants_to_lead)
                        && guest.is_none()
                        && let Some(name) = app.machines.hostname(&key)
                    {
                        tokio::spawn(backup::let_backup_lead(app.clone(), name, address, backup.term));
                    }
                    app.machines.report(&key, link, report);
                }
                Some(None) => {}
                None => break,
            },
        }
    }
    let _ = node.send(Message::Close(None)).await;
    app.machines.disconnect(&key, link);
}
