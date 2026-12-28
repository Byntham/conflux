use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fsutil;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Grok,
    Muse,
}

impl Provider {
    pub fn has_credit_balance(self) -> bool {
        matches!(self, Self::Codex | Self::Grok)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Grok => "grok",
            Provider::Muse => "muse",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Grok => "Grok",
            Provider::Muse => "Muse",
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Credentials {
    pub id: String,
    pub provider: Provider,
    pub identity: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub chatgpt_account_id: Option<String>,
    pub grant: Grant,
    pub generation: u64,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CreditMode {
    #[default]
    Off,
    Pool,
    Account,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub allow_overage: bool,
    pub credit_mode: CreditMode,
    pub auto_reset: bool,
    pub keep_rolling: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_overage: false,
            credit_mode: CreditMode::Off,
            auto_reset: true,
            keep_rolling: false,
        }
    }
}

pub fn account_id(provider: Provider, identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{}-{}", provider.as_str(), hex)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum Receipt {
    Unknown,
    Ok { credentials: Box<Credentials> },
    Retry { next_at: DateTime<Utc>, retries: u32 },
    Rejected { reason: String },
}

pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    pub fn new(accounts_dir: &Path, id: &str) -> Self {
        Self {
            dir: accounts_dir.join(format!("{id}.journal")),
        }
    }

    fn claim_path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("claim-{n}"))
    }
    fn receipt_path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("receipt-{n}"))
    }

    pub fn has_claim(&self, n: u64) -> Result<bool> {
        Ok(self.claim_path(n).try_exists()?)
    }

    pub fn write_claim(&self, n: u64) -> Result<()> {
        fsutil::ensure_private_dir(&self.dir)?;
        fsutil::write_durable(&self.claim_path(n), Utc::now().to_rfc3339().as_bytes())
    }

    pub fn read_receipt(&self, n: u64) -> Result<Option<Receipt>> {
        fsutil::read_json(&self.receipt_path(n))
    }

    pub fn write_receipt(&self, n: u64, r: &Receipt) -> Result<()> {
        fsutil::ensure_private_dir(&self.dir)?;
        fsutil::write_json_durable(&self.receipt_path(n), r)
    }

    pub fn withdraw(&self, n: u64) -> Result<()> {
        fsutil::remove_durable(&self.receipt_path(n))?;
        fsutil::remove_durable(&self.claim_path(n))
    }

    pub fn cleanup(&self, generation: u64) -> Result<()> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut removed = false;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let num = name
                .strip_prefix("claim-")
                .or_else(|| name.strip_prefix("receipt-"))
                .and_then(|s| s.parse::<u64>().ok());
            if let Some(n) = num
                && n <= generation
            {
                std::fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            fsutil::sync_dir(&self.dir)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RefreshState {
    Normal,
    RetryAt { at: DateTime<Utc>, retries: u32 },
    Unknown,
    Rejected(String),
}

pub struct AccountEntry {
    pub id: String,
    pub provider: Provider,
    creds: RwLock<Credentials>,
    settings: RwLock<Settings>,
    refresh: Mutex<RefreshState>,
    unsaved: AtomicBool,
    pub op_lock: Arc<tokio::sync::Mutex<()>>,
    pub journal: Journal,
    accounts_dir: PathBuf,
}

impl AccountEntry {
    pub fn credentials(&self) -> Credentials {
        self.creds.read().unwrap().clone()
    }
    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
    pub fn refresh_state(&self) -> RefreshState {
        self.refresh.lock().unwrap().clone()
    }
    pub fn set_refresh_state(&self, s: RefreshState) {
        *self.refresh.lock().unwrap() = s;
    }
    pub fn access_token(&self) -> String {
        self.creds.read().unwrap().grant.access_token.clone()
    }

    pub fn needs_login(&self) -> Option<String> {
        let expired = match self.refresh_state() {
            RefreshState::Rejected(r) => return Some(format!("refresh rejected: {r}")),
            RefreshState::Unknown => "access token expired after a refresh with an unknown outcome",
            _ => "access token expired",
        };
        (self.credentials().grant.expires_at <= Utc::now()).then(|| expired.into())
    }

    fn creds_path(&self) -> PathBuf {
        self.accounts_dir.join(format!("{}.json", self.id))
    }
    fn settings_path(&self) -> PathBuf {
        self.accounts_dir.join(format!("{}.settings.json", self.id))
    }

    pub fn apply_ok(&self, creds: Credentials) -> Result<()> {
        fsutil::write_json_durable(&self.creds_path(), &creds)?;
        let generation = creds.generation;
        self.apply_unsaved(creds);
        self.unsaved.store(false, Ordering::SeqCst);
        self.journal.cleanup(generation)
    }

    pub fn apply_unsaved(&self, creds: Credentials) {
        *self.creds.write().unwrap() = creds;
        self.unsaved.store(true, Ordering::SeqCst);
        self.set_refresh_state(RefreshState::Normal);
    }

    pub fn is_unsaved(&self) -> bool {
        self.unsaved.load(Ordering::SeqCst)
    }

    pub fn save_if_unsaved(&self) -> Result<()> {
        if self.is_unsaved() {
            fsutil::write_json_durable(&self.creds_path(), &self.credentials())?;
            self.unsaved.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut s = self.settings.write().unwrap();
        let mut next = s.clone();
        f(&mut next);
        fsutil::write_json_durable(&self.settings_path(), &next)?;
        *s = next.clone();
        Ok(next)
    }
}

pub struct Store {
    dir: PathBuf,
    accounts: RwLock<BTreeMap<String, Arc<AccountEntry>>>,
    permitted: RwLock<Option<BTreeSet<String>>>,
    providers: tokio::sync::watch::Sender<BTreeSet<Provider>>,
}

fn saved_providers(accounts: &BTreeMap<String, Arc<AccountEntry>>) -> BTreeSet<Provider> {
    accounts
        .values()
        .filter(|e| e.credentials().generation > 0)
        .map(|e| e.provider)
        .collect()
}

impl Store {
    pub fn load(accounts_dir: &Path) -> Result<Self> {
        fsutil::ensure_private_dir(accounts_dir)?;
        let mut map = BTreeMap::new();
        for entry in std::fs::read_dir(accounts_dir)? {
            let path = entry?.path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.ends_with(".json") || name.ends_with(".settings.json") || name.starts_with('.') {
                continue;
            }
            let creds: Credentials = fsutil::read_json(&path)?.context("account file vanished")?;
            let e = Self::make_entry(accounts_dir, creds)?;
            recover(&e)?;
            map.insert(e.id.clone(), Arc::new(e));
        }
        Ok(Self {
            dir: accounts_dir.to_path_buf(),
            permitted: RwLock::default(),
            providers: tokio::sync::watch::Sender::new(saved_providers(&map)),
            accounts: RwLock::new(map),
        })
    }

    fn make_entry(dir: &Path, creds: Credentials) -> Result<AccountEntry> {
        let settings: Settings =
            fsutil::read_json(&dir.join(format!("{}.settings.json", creds.id)))?.unwrap_or_default();
        Ok(AccountEntry {
            id: creds.id.clone(),
            provider: creds.provider,
            journal: Journal::new(dir, &creds.id),
            creds: RwLock::new(creds),
            settings: RwLock::new(settings),
            refresh: Mutex::new(RefreshState::Normal),
            unsaved: AtomicBool::new(false),
            op_lock: Arc::default(),
            accounts_dir: dir.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn all(&self) -> Vec<Arc<AccountEntry>> {
        self.accounts.read().unwrap().values().cloned().collect()
    }

    pub fn providers(&self) -> tokio::sync::watch::Receiver<BTreeSet<Provider>> {
        self.providers.subscribe()
    }

    pub fn accounts_changed(&self) {
        self.providers.send_if_modified(|known| {
            let now = saved_providers(&self.accounts.read().unwrap());
            let changed = *known != now;
            *known = now;
            changed
        });
    }

    pub fn get(&self, id: &str) -> Option<Arc<AccountEntry>> {
        self.accounts.read().unwrap().get(id).cloned()
    }

    pub fn is_current(&self, e: &Arc<AccountEntry>) -> bool {
        self.get(&e.id).is_some_and(|current| Arc::ptr_eq(&current, e))
    }

    pub fn entry_for_login(&self, provider: Provider, identity: &str) -> Result<Arc<AccountEntry>> {
        let id = account_id(provider, identity);
        if let Some(e) = self.get(&id) {
            return Ok(e);
        }
        let placeholder = Credentials {
            id: id.clone(),
            provider,
            identity: identity.to_string(),
            email: None,
            plan: None,
            chatgpt_account_id: None,
            grant: Grant {
                access_token: String::new(),
                refresh_token: String::new(),
                expires_at: DateTime::<Utc>::MIN_UTC,
            },
            generation: 0,
            updated_at: Utc::now(),
        };
        let e = Arc::new(Self::make_entry(&self.dir, placeholder)?);
        let mut map = self.accounts.write().unwrap();
        Ok(map.entry(id).or_insert(e).clone())
    }

    pub fn permit_only(&self, ids: Option<BTreeSet<String>>) {
        *self.permitted.write().unwrap() = ids;
    }

    pub fn in_use(&self, e: &AccountEntry) -> bool {
        let permitted = self.permitted.read().unwrap();
        e.settings().enabled && permitted.as_ref().is_none_or(|ids| ids.contains(&e.id))
    }

    pub fn copy_settings(&self, id: &str, settings: &Settings) -> Result<()> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            bail!("the hub sent an invalid account id: {id}");
        }
        if let Some(e) = self.get(id) {
            if e.settings() != *settings {
                e.update_settings(|s| *s = settings.clone())?;
            }
            return Ok(());
        }
        let file = self.dir.join(format!("{id}.settings.json"));
        if fsutil::read_json::<Settings>(&file)?.as_ref() != Some(settings) {
            fsutil::write_json_durable(&file, settings)?;
        }
        Ok(())
    }

    pub fn forget_if_unsaved(&self, id: &str) {
        let mut map = self.accounts.write().unwrap();
        if map.get(id).is_some_and(|e| e.credentials().generation == 0) {
            map.remove(id);
        }
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut map = self.accounts.write().unwrap();
        if map.remove(id).is_none() {
            return Ok(false);
        }
        let deleted = self.delete_files(id);
        drop(map);
        self.accounts_changed();
        deleted.map(|()| true)
    }

    fn delete_files(&self, id: &str) -> Result<()> {
        fsutil::remove_durable(&self.dir.join(format!("{id}.json")))?;
        fsutil::remove_durable(&self.dir.join(format!("{id}.settings.json")))?;
        let jdir = self.dir.join(format!("{id}.journal"));
        if jdir.exists() {
            std::fs::remove_dir_all(&jdir)?;
            fsutil::sync_dir(&self.dir)?;
        }
        Ok(())
    }
}

fn recover(e: &AccountEntry) -> Result<()> {
    let n = e.credentials().generation + 1;
    match e.journal.read_receipt(n)? {
        Some(Receipt::Ok { credentials }) => {
            tracing::info!(account = %e.id, generation = n, "recovering a finished refresh from its receipt");
            e.apply_ok(*credentials)?;
            if e.credentials().generation == n {
                return recover(e);
            }
        }
        Some(Receipt::Retry { next_at, retries }) => {
            e.set_refresh_state(RefreshState::RetryAt { at: next_at, retries });
        }
        Some(Receipt::Rejected { reason }) => e.set_refresh_state(RefreshState::Rejected(reason)),
        Some(Receipt::Unknown) => e.set_refresh_state(RefreshState::Unknown),
        None if e.journal.has_claim(n)? => e.set_refresh_state(RefreshState::Unknown),
        None => {}
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sample_creds(provider: Provider, identity: &str, generation: u64) -> Credentials {
        Credentials {
            id: account_id(provider, identity),
            provider,
            identity: identity.into(),
            email: Some(format!("{identity}@example.com")),
            plan: None,
            chatgpt_account_id: None,
            grant: Grant {
                access_token: format!("at-{generation}"),
                refresh_token: format!("rt-{generation}"),
                expires_at: Utc::now() + chrono::Duration::hours(8),
            },
            generation,
            updated_at: Utc::now(),
        }
    }

    fn write_account(dir: &Path, c: &Credentials) {
        fsutil::ensure_private_dir(dir).unwrap();
        fsutil::write_json_durable(&dir.join(format!("{}.json", c.id)), c).unwrap();
    }

    #[test]
    fn recovery_applies_ok_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let c1 = sample_creds(Provider::Claude, "u1", 1);
        write_account(dir.path(), &c1);
        let j = Journal::new(dir.path(), &c1.id);
        j.write_claim(2).unwrap();
        let c2 = sample_creds(Provider::Claude, "u1", 2);
        j.write_receipt(
            2,
            &Receipt::Ok {
                credentials: Box::new(c2.clone()),
            },
        )
        .unwrap();

        let store = Store::load(dir.path()).unwrap();
        let e = store.get(&c1.id).unwrap();
        assert_eq!(e.credentials().generation, 2);
        assert_eq!(e.credentials().grant.refresh_token, "rt-2");
        assert_eq!(e.refresh_state(), RefreshState::Normal);
        assert!(!j.has_claim(2).unwrap(), "journal cleaned up");
    }

    #[test]
    fn a_newer_backoff_survives_a_late_save_and_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let old = sample_creds(Provider::Muse, "u", 1);
        write_account(dir.path(), &old);
        let e = Store::load(dir.path()).unwrap().get(&old.id).unwrap();
        e.apply_unsaved(sample_creds(Provider::Muse, "u", 2));
        let at = Utc::now() + chrono::Duration::hours(1);
        let backoff = RefreshState::RetryAt { at, retries: 0 };
        e.set_refresh_state(backoff.clone());
        let credentials = Box::new(e.credentials());
        e.journal.write_receipt(2, &Receipt::Ok { credentials }).unwrap();
        let retry = Receipt::Retry {
            next_at: at,
            retries: 0,
        };
        e.journal.write_receipt(3, &retry).unwrap();
        let restarted = Store::load(dir.path()).unwrap().get(&old.id).unwrap();
        assert_eq!(restarted.credentials().generation, 2);
        assert_eq!(restarted.refresh_state(), backoff);

        write_account(dir.path(), &old);
        e.save_if_unsaved().unwrap();
        assert_eq!(e.refresh_state(), backoff);
        let saved = Store::load(dir.path()).unwrap().get(&old.id).unwrap();
        assert_eq!(saved.credentials().generation, 2);
    }

    #[test]
    fn a_withdrawn_claim_leaves_the_account_ready() {
        let dir = tempfile::tempdir().unwrap();
        let c = sample_creds(Provider::Claude, "u", 1);
        write_account(dir.path(), &c);
        let j = Journal::new(dir.path(), &c.id);
        j.write_claim(2).unwrap();
        j.write_receipt(2, &Receipt::Unknown).unwrap();
        j.withdraw(2).unwrap();
        let store = Store::load(dir.path()).unwrap();
        assert_eq!(store.get(&c.id).unwrap().refresh_state(), RefreshState::Normal);
    }

    #[test]
    fn recovery_restores_what_the_journal_recorded() {
        let at = Utc::now();
        let rejected = || {
            Some(Receipt::Rejected {
                reason: "invalid_grant".into(),
            })
        };
        let retry = Some(Receipt::Retry {
            next_at: at,
            retries: 1,
        });
        for (case, generation, receipt, expected) in [
            ("a bare claim", 2, None, RefreshState::Unknown),
            ("an unknown receipt", 2, Some(Receipt::Unknown), RefreshState::Unknown),
            ("a stale generation", 1, rejected(), RefreshState::Normal),
            ("a retry", 2, retry, RefreshState::RetryAt { at, retries: 1 }),
            (
                "a rejection",
                2,
                rejected(),
                RefreshState::Rejected("invalid_grant".into()),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let c = sample_creds(Provider::Claude, "u", 1);
            write_account(dir.path(), &c);
            let j = Journal::new(dir.path(), &c.id);
            j.write_claim(generation).unwrap();
            if let Some(receipt) = receipt {
                j.write_receipt(generation, &receipt).unwrap();
            }
            let store = Store::load(dir.path()).unwrap();
            assert_eq!(store.get(&c.id).unwrap().refresh_state(), expected, "{case}");
        }
    }
}
