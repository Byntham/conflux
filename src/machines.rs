use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use crate::guests::Access;
use crate::tailnet::{Caller, Identity};
use crate::update::UpdateStatus;

const SILENCE_LIMIT: Duration = Duration::from_secs(75);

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

struct Entry {
    report: Report,
    last_seen: DateTime<Utc>,
    node: Option<String>,
    guest: bool,
    tailnet_name: Option<String>,
    user: Option<String>,
    link: Option<Link>,
}

impl Entry {
    fn key(&self) -> String {
        self.node.clone().unwrap_or_else(|| self.report.hostname.clone())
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
            role: "node".into(),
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

#[derive(Serialize, Deserialize)]
struct Saved {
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

    pub async fn wait_for(&self, hostname: &str, limit: Duration, done: impl Fn(&Machine) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let reported = self.reported.notified();
            tokio::pin!(reported);
            reported.as_mut().enable();
            if self
                .list()
                .iter()
                .any(|m| m.hostname == hostname && !m.guest && done(m))
            {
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

    pub fn send(&self, hostname: &str, command: Value) -> bool {
        let map = self.map.lock().unwrap();
        map.values()
            .filter(|e| !e.guest && e.report.hostname == hostname)
            .find_map(|e| e.link.as_ref())
            .is_some_and(|l| l.commands.send(command).is_ok())
    }

    pub fn find(&self, hostname: &str) -> Option<(Machine, Option<(u64, IpAddr)>)> {
        let map = self.map.lock().unwrap();
        map.values()
            .filter(|e| e.report.hostname == hostname)
            .min_by_key(|e| (e.guest, e.link.is_none()))
            .map(|e| (e.machine(), e.link.as_ref().map(|l| (l.id, l.address))))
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
        let map = self.map.lock().unwrap();
        let known: Vec<_> = map
            .values()
            .map(|e| Saved {
                report: e.report.clone(),
                last_seen: if e.link.is_some() { now } else { e.last_seen },
                node: e.node.clone(),
                guest: e.guest,
                tailnet_name: e.tailnet_name.clone(),
                user: e.user.clone(),
            })
            .collect();
        json!(known)
    }

    pub fn import(&self, state: &Value) {
        let Ok(known) = serde_json::from_value::<Vec<Saved>>(state.clone()) else {
            return;
        };
        let mut map = self.map.lock().unwrap();
        for saved in known {
            let entry = Entry {
                report: Report {
                    update: Value::Null,
                    ..saved.report
                },
                last_seen: saved.last_seen,
                node: saved.node,
                guest: saved.guest,
                tailnet_name: saved.tailnet_name,
                user: saved.user,
                link: None,
            };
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

pub fn providers(providers: &BTreeSet<Provider>) -> Value {
    json!({ "type": "providers", "providers": providers })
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
    let (key, link, mut commands) = app.machines.connect(first, address, peer.as_ref());
    let guest = peer.filter(|p| !p.owner).map(|p| p.node);
    let mut access_changed = app.guests.watch();
    let mut accounts = app.store.providers();
    let mut told = None;
    let mut told_providers = None;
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
        if let Some(guest) = &guest {
            let now = app.guests.access(guest, &ask);
            if told != Some(now) {
                let owner = app.tailnet.read().unwrap().owner.clone();
                let frame = access(now, owner.as_deref());
                if node.send(Message::Text(frame.to_string().into())).await.is_err() {
                    break;
                }
                if told == Some(Access::Approved) && now == Access::Denied {
                    break;
                }
                told = Some(now);
            }
        }
        let now = accounts.borrow_and_update().clone();
        let may_know = app.redirect_hub().is_none() && (guest.is_none() || told == Some(Access::Approved));
        if may_know && told_providers.as_ref() != Some(&now) {
            if node
                .send(Message::Text(providers(&now).to_string().into()))
                .await
                .is_err()
            {
                break;
            }
            told_providers = Some(now);
        }
        tokio::select! {
            () = &mut drain => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                if node.send(Message::Text(command.to_string().into())).await.is_err() {
                    break;
                }
            }
            changed = accounts.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            changed = access_changed.changed(), if guest.is_some() => {
                if changed.is_err() {
                    break;
                }
            }
            report = next_report(&mut node) => match report {
                Some(Some(report)) => {
                    ask = report.ask.clone().unwrap_or_default();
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
