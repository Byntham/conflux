use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::fsutil;

pub const DEFAULT_PORT: u16 = 8317;

pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("neither HOME nor USERPROFILE is set")
}

pub fn env_dir(name: &str, default: PathBuf) -> PathBuf {
    std::env::var(name)
        .ok()
        .filter(|dir| !dir.is_empty())
        .map_or(default, PathBuf::from)
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        if let Ok(home) = std::env::var("CONFLUX_HOME") {
            return Ok(Self::under(std::path::Path::new(&home)));
        }
        let home = home_dir()?;
        Ok(Self {
            config_dir: env_dir("XDG_CONFIG_HOME", home.join(".config")).join("conflux"),
            data_dir: env_dir("XDG_DATA_HOME", home.join(".local/share")).join("conflux"),
        })
    }

    pub fn under(base: &std::path::Path) -> Self {
        Self {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("conflux.log")
    }
    pub fn accounts_dir(&self) -> PathBuf {
        self.data_dir.join("accounts")
    }
    pub fn usage_history_file(&self) -> PathBuf {
        self.data_dir.join("usage-history.json")
    }
    pub fn analytics_dir(&self) -> PathBuf {
        self.data_dir.join("analytics")
    }
    pub fn prices_file(&self) -> PathBuf {
        self.data_dir.join("prices.json")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.data_dir.join("hub.lock")
    }
    pub fn hub_accounts_file(&self) -> PathBuf {
        self.config_dir.join("hub-accounts.json")
    }
    pub fn management_key_file(&self) -> PathBuf {
        self.config_dir.join("management-key")
    }
    pub fn dashboard_css(&self) -> PathBuf {
        self.config_dir.join("dashboard.css")
    }
    pub fn dashboard_html(&self) -> PathBuf {
        self.config_dir.join("dashboard.html")
    }
    pub fn has_accounts(&self) -> bool {
        std::fs::read_dir(self.accounts_dir()).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.ends_with(".json") && !n.ends_with(".settings.json")
            })
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Hub,
    Node,
    Waiting,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Pair {
    pub peer: String,
    pub name: String,
    pub backup: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub role: Role,
    pub hub: Option<String>,
    pub port: u16,
    pub claude_code_only: bool,
    pub ask: Option<String>,
    pub route_once_approved: bool,
    pub backup: Option<String>,
    pub term: u64,
    pub pair: Option<Pair>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            role: Role::Hub,
            hub: None,
            port: DEFAULT_PORT,
            claude_code_only: true,
            ask: None,
            route_once_approved: false,
            backup: None,
            term: 0,
            pair: None,
        }
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        match std::fs::read_to_string(paths.config_file()) {
            Ok(s) => Ok(toml::from_str(&s).context("parse config.toml")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        fsutil::ensure_private_dir(&paths.config_dir)?;
        fsutil::write_durable(&paths.config_file(), toml::to_string_pretty(self)?.as_bytes())
    }
}

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub anthropic_api: String,
    pub claude_authorize: String,
    pub claude_token: String,
    pub codex_api: String,
    pub chatgpt_backend: String,
    pub openai_auth: String,
    pub grok_api: String,
    pub xai_auth: String,
    pub meta_api: String,
    pub meta_auth: String,
    pub releases: String,
    pub prices: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            anthropic_api: "https://api.anthropic.com".into(),
            claude_authorize: "https://claude.ai/oauth/authorize".into(),
            claude_token: "https://platform.claude.com/v1/oauth/token".into(),
            codex_api: "https://chatgpt.com/backend-api/codex".into(),
            chatgpt_backend: "https://chatgpt.com/backend-api".into(),
            openai_auth: "https://auth.openai.com".into(),
            grok_api: "https://cli-chat-proxy.grok.com/v1".into(),
            xai_auth: "https://auth.x.ai".into(),
            meta_api: "https://api.meta.ai".into(),
            meta_auth: "https://auth.meta.com".into(),
            releases: "https://github.com/Byntham/conflux/releases".into(),
            prices: "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"
                .into(),
        }
    }
}

impl Endpoints {
    fn variables(&mut self) -> [(&'static str, &mut String); 12] {
        [
            ("CONFLUX_ANTHROPIC_API", &mut self.anthropic_api),
            ("CONFLUX_CLAUDE_AUTHORIZE", &mut self.claude_authorize),
            ("CONFLUX_CLAUDE_TOKEN", &mut self.claude_token),
            ("CONFLUX_CODEX_API", &mut self.codex_api),
            ("CONFLUX_CHATGPT_BACKEND", &mut self.chatgpt_backend),
            ("CONFLUX_OPENAI_AUTH", &mut self.openai_auth),
            ("CONFLUX_GROK_API", &mut self.grok_api),
            ("CONFLUX_XAI_AUTH", &mut self.xai_auth),
            ("CONFLUX_META_API", &mut self.meta_api),
            ("CONFLUX_META_AUTH", &mut self.meta_auth),
            ("CONFLUX_RELEASES", &mut self.releases),
            ("CONFLUX_PRICES", &mut self.prices),
        ]
    }

    pub fn from_env() -> Self {
        let mut endpoints = Self::default();
        for (name, field) in endpoints.variables() {
            if let Ok(value) = std::env::var(name) {
                *field = value.trim_end_matches('/').to_string();
            }
        }
        endpoints
    }

    pub fn into_env(mut self) -> Vec<(&'static str, String)> {
        self.variables()
            .map(|(name, field)| (name, std::mem::take(field)))
            .into()
    }

    pub fn all_at(base: &str) -> Self {
        let b = base.trim_end_matches('/');
        Self {
            anthropic_api: b.to_string(),
            claude_authorize: format!("{b}/oauth/authorize"),
            claude_token: format!("{b}/v1/oauth/token"),
            codex_api: format!("{b}/backend-api/codex"),
            chatgpt_backend: format!("{b}/backend-api"),
            openai_auth: b.to_string(),
            grok_api: format!("{b}/grok-api"),
            xai_auth: format!("{b}/xai"),
            meta_api: format!("{b}/meta"),
            meta_auth: format!("{b}/meta-auth"),
            releases: format!("{b}/releases"),
            prices: format!("{b}/prices.json"),
        }
    }
}
