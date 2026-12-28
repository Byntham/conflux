use std::io::{BufRead, Write};
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::accounts::{CreditMode, Provider};
use crate::config::{Config, Endpoints, Pair, Paths, Role};
use crate::setup::{self, ClientPaths};
use crate::tailnet::{self, TailnetSelf};
use crate::usage::Snapshot;
use crate::{app, hubmove, link, node, service, supervisor};

#[derive(Parser)]
#[command(
    name = "conflux",
    version,
    disable_version_flag = true,
    arg = clap::Arg::new("version")
        .short('v')
        .long("version")
        .action(clap::ArgAction::Version)
        .help("Print version"),
    max_term_width = 100,
    after_help = "Account commands work from any machine. A node passes them to the hub.\n\
                  Run `conflux help <command>` for details.\n\
                  Docs: https://github.com/Byntham/conflux/blob/main/docs/commands.md"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(
        about = "Show each account's usage, cooldowns, and state",
        long_about = "Show each account's usage, cooldowns, and state.\n\n\
                      SHORT and LONG are the percentage used in the shortest and longest usage \
                      windows, for example 5 hours and 7 days."
    )]
    Status,
    #[command(
        about = "Add an account to the pool, or log one in again",
        long_about = "Add an account to the pool, or log one in again.\n\n\
                      claude prints a link. Approve access in a browser signed in to the account, \
                      then paste the URL from the address bar. The browser shows a connection \
                      error at that point, which is expected.\n\n\
                      codex, grok, and muse print a link and a code. Enter the code in a browser \
                      signed in to the ChatGPT, xAI, or Meta account, and conflux finishes on its own."
    )]
    Login {
        #[arg(help = "Which kind of account to add")]
        provider: LoginProvider,
    },
    #[command(about = "Check an account's usage now and show it")]
    Usage(AccountArg),
    #[command(
        about = "Use one of a Codex account's banked resets now",
        long_about = "Use one of a Codex account's banked resets now.\n\n\
                      It refills the account's usage windows. A used reset cannot be \
                      given back. `conflux status` shows how many each account has banked."
    )]
    Reset(AccountArg),
    #[command(about = "Use banked Codex resets in the last 10 minutes before they expire (on by default)")]
    AutoReset(AccountSetting),
    #[command(
        about = "Start an account's next five-hour window as soon as it resets (off by default)",
        long_about = "Start a Claude, Codex or Muse account's next five-hour window as soon as it resets \
                      (off by default).\n\n\
                      When the window resets and nothing has used the account since, the hub sends a \
                      tiny request, so the next reset comes five hours later instead of five hours \
                      after your next request."
    )]
    KeepRolling(AccountSetting),
    #[command(about = "Let conflux send requests to an account again")]
    Enable(AccountArg),
    #[command(
        about = "Stop using an account for new requests. Its login stays",
        long_about = "Stop using an account for new requests. Its login stays, and `conflux enable` brings it back."
    )]
    Disable(AccountArg),
    #[command(
        about = "Choose when a Codex or Grok account can spend usage credits",
        long_about = "Choose when a Codex or Grok account can spend usage credits.\n\n\
                      off (default) skips the account at its limit. pool allows credits when no other \
                      account can take the request. account allows credits at this account's limit, \
                      even if others have quota. Auto-reload in ChatGPT or Auto Top-up in Grok can charge you. \
                      Third-party Grok models can use credit even before the limit."
    )]
    Credits {
        #[command(flatten)]
        account: AccountArg,
        mode: CreditMode,
    },
    #[command(
        about = "Choose whether Claude can use extra usage after the pool limit",
        long_about = "Choose whether Claude can use extra usage after the pool limit.\n\n\
                      It is off by default. When on, conflux uses extra usage only when no other \
                      account has room. Claude controls billing. Fast mode can spend credits before the limit."
    )]
    Overage(AccountSetting),
    #[command(
        about = "Delete an account and its tokens from the hub",
        long_about = "Delete an account and its tokens from the hub. To use it again, run `conflux login`."
    )]
    Remove(AccountArg),
    #[command(
        about = "Make this machine the hub, or connect it to one",
        long_about = "Make this machine the hub, or connect it to one.\n\n\
                      Pass `self` to make this machine the hub. Pass another machine's tailnet \
                      name to make this machine a node of that hub. On a machine that is waiting \
                      to be linked, pass nothing, and conflux finds the hub on your tailnet.\n\n\
                      join installs conflux as a background service and points Claude Code \
                      (~/.claude/settings.json), Codex (~/.codex/config.toml), Grok Build \
                      (~/.grok/config.toml), and Muse Code (~/.config/muse/settings.json) at it, \
                      the last two only if their folder exists. It saves \
                      the values it replaces, so `conflux off` and `conflux leave` can put them back."
    )]
    Join {
        #[arg(help = "`self` to make this machine the hub, or the hub's tailnet name. Leave empty to find the hub")]
        hub: Option<String>,
        #[arg(
            long,
            requires = "hub",
            help = "Do not install the background service. Run `conflux serve` yourself"
        )]
        no_service: bool,
        #[arg(
            long,
            requires = "hub",
            help = "Join another hub even though this machine holds accounts"
        )]
        force: bool,
    },
    #[command(
        about = "Start conflux and wait to be linked to a hub",
        long_about = "Install conflux as a background service and wait to be linked to a hub.\n\n\
                      Run `conflux join` here to find the hub and link to it. Or on the hub's \
                      dashboard, open Machines and click Find machines, then Link. \
                      To make this machine the hub, run `conflux join self`. \
                      If this machine has already joined a hub or holds accounts, wait changes \
                      nothing. It only restarts the service if one is installed."
    )]
    Wait,
    #[command(
        about = "Add machines on your tailnet to the hub",
        long_about = "Add machines on your tailnet to the hub.\n\n\
                      Pass nothing to list the machines conflux finds. Pass names to add those machines. \
                      A machine that waits to be linked is linked. On a Mac or Linux machine without \
                      conflux, the hub installs it over ssh first. That needs the hub's user to reach \
                      the machine with ssh without a password prompt. On Windows, run the install \
                      command that `conflux add` prints."
    )]
    Add {
        #[arg(help = "Machine names as `conflux add` lists them. Leave empty to list them")]
        machines: Vec<String>,
    },
    #[command(
        about = "Point the coding tools back at this machine's own logins",
        long_about = "Point the coding tools back at this machine's own logins.\n\n\
                      Use it when the hub is down. The service keeps running. Restart open \
                      sessions to pick up the change. `conflux on` undoes it."
    )]
    Off,
    #[command(about = "Point the coding tools at conflux again after `conflux off`")]
    On,
    #[command(
        about = "Stop conflux and give the coding tools their old settings back",
        long_about = "Stop conflux and give the coding tools their old settings back.\n\n\
                      leave removes the background service. It keeps the binary, the config, and \
                      any account tokens on this machine. Run `conflux remove` first if you want \
                      the tokens gone."
    )]
    Leave,
    #[command(
        about = "Update machines to the latest release",
        long_about = "Update every online machine, or the ones you name, to the latest release.\n\n\
                      Each machine starts the new version next to the old one. The new version \
                      takes new requests, and the old one exits once its requests finish. The \
                      command waits up to 5 minutes and reports each machine."
    )]
    Update {
        #[arg(help = "Machine names as the dashboard shows them. Leave empty for every machine")]
        machines: Vec<String>,
    },
    #[command(
        about = "Approve, deny, or remove a machine of another Tailscale user",
        long_about = "Approve, deny, or remove a machine of another Tailscale user.\n\n\
                      A guest is a machine signed in to Tailscale as another user, or a tagged \
                      machine. It asks to use the hub when it joins. approve lets it send requests \
                      through the hub. deny turns down its request, and remove takes away an \
                      approval. The guest can ask again with `conflux join <hub>`."
    )]
    Guest {
        action: GuestAction,
        #[arg(help = "The machine's name as the dashboard shows it, or its Tailscale ID")]
        machine: String,
    },
    #[command(about = "Print the URL and key that T3 Code needs to show your pooled usage")]
    T3Key,
    #[command(about = "Move the hub, or set up a backup for it")]
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },
    #[command(
        about = "Run conflux in the foreground",
        long_about = "Run conflux in the foreground.\n\n\
                      The background service runs this command. Run it yourself after \
                      `conflux join <hub> --no-service`, or to watch logs while you debug. Set \
                      CONFLUX_LOG to change the log level."
    )]
    Serve,
    #[command(
        about = "Show conflux in the Windows notification area",
        long_about = "Show conflux in the Windows notification area.\n\n\
                      The icon shows each provider's limits, pooled across its accounts. Click it \
                      to update machines, turn routing on or off for this PC, and open the dashboard. \
                      The background service opens it when you sign in."
    )]
    #[cfg_attr(not(windows), command(hide = true))]
    Tray,
    #[command(hide = true)]
    Worker,
}

#[derive(Args)]
pub struct AccountArg {
    #[arg(help = "Account ID, as shown by `conflux status`")]
    account: String,
}

#[derive(Args)]
pub struct AccountSetting {
    #[command(flatten)]
    account: AccountArg,
    setting: OnOff,
}

impl AccountSetting {
    async fn save(self, daemon: &Daemon, field: &str) -> Result<()> {
        patch(
            daemon,
            &self.account.account,
            json!({ field: matches!(self.setting, OnOff::On) }),
        )
        .await
    }
}

#[derive(Subcommand)]
pub enum HubAction {
    #[command(
        about = "Make another of your machines the hub. Run it on the current hub",
        long_about = "Make another of your machines the hub. Run it on the current hub.\n\n\
                      The accounts move to that machine, and this machine becomes its node. \
                      Other machines follow within a minute. Codex WebSocket sessions close when \
                      the move starts."
    )]
    Move {
        #[arg(help = "The machine to make the hub, as the dashboard names it")]
        machine: String,
        #[arg(long, help = "Allow a machine with a battery, such as a laptop, to become the hub")]
        force: bool,
    },
    #[command(
        about = "Choose a machine that stands in when the hub is down. Run it on the hub",
        long_about = "Choose a machine that stands in when the hub is down. Run it on the hub.\n\n\
                      Your machines switch to the backup when the hub stops answering, and switch back \
                      when it returns. Account settings and guest approvals copy over. Logins do not, \
                      so log in to each account once on the backup."
    )]
    Backup {
        #[arg(help = "The machine to use, as the dashboard names it")]
        machine: String,
        #[arg(long, help = "Allow a machine with a battery, such as a laptop")]
        force: bool,
        #[arg(long, conflicts_with = "force", help = "Stop using the machine as the backup")]
        stop: bool,
    },
    #[command(
        about = "Make this backup the hub for good. Run it on the backup",
        long_about = "Make this backup the hub for good. Run it on the backup.\n\n\
                      Your machines stay here. When the old hub comes back, it becomes the backup."
    )]
    TakeOver,
    #[command(
        about = "Cancel a hub move that has not finished",
        long_about = "Cancel a hub move that has not finished, and put this hub back in service. Run it on the hub."
    )]
    Resume,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum LoginProvider {
    #[value(help = "A Claude subscription, used by Claude Code")]
    Claude,
    #[value(help = "A ChatGPT subscription, used by Codex")]
    Codex,
    #[value(help = "A Grok subscription from xAI, used by Grok Build")]
    Grok,
    #[value(help = "A Muse Code subscription from Meta, used by Muse Code")]
    Muse,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum GuestAction {
    #[value(help = "Let the machine send requests through the hub")]
    Approve,
    #[value(help = "Turn down the machine's request")]
    Deny,
    #[value(help = "Take away the machine's approval")]
    Remove,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

const UPDATE_WAIT: Duration = Duration::from_secs(300);
const HOW_TO_LINK: &str = "To link it, run `conflux join` here. conflux finds the hub on your tailnet. \
                           Or run `conflux add` on the hub, or open Machines on its dashboard and click Find machines. \
                           To make this machine the hub, run `conflux join self`.";

const LOCAL_LIMIT: Duration = Duration::from_secs(2);
const FAILED_POLLS_LIMIT: u32 = 20;

#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn direct_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build HTTP client")
}

struct Daemon {
    base: String,
    http: reqwest::Client,
}

impl Daemon {
    fn new(cfg: &Config) -> Self {
        Self {
            base: format!("http://127.0.0.1:{}", cfg.port),
            http: direct_client(),
        }
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(method, format!("{}{path}", self.base));
        if let Some(b) = body {
            req = req.json(&b);
        } else {
            req = req.header("content-type", "application/json");
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_connect() {
                let fix = if service::installed() {
                    "Restart its background service. \
                     See https://github.com/Byntham/conflux/blob/main/docs/troubleshooting.md"
                } else {
                    "Start it with `conflux serve`."
                };
                anyhow::anyhow!("the conflux daemon is not running on {}. {fix}", self.base)
            } else {
                e.into()
            }
        })?;
        let status = resp.status();
        if !status.is_success() {
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            let error = v["error"].as_str().map_or(format!("HTTP {status}"), str::to_string);
            if status.is_client_error() {
                return Err(Refused(error).into());
            }
            bail!(error);
        }
        let body = resp.bytes().await.context("the reply was cut off")?;
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&body).context("the reply is not JSON")
    }

    async fn own_node(&self, cfg: &Config) -> Value {
        if cfg.role != Role::Node {
            return Value::Null;
        }
        match tokio::time::timeout(LOCAL_LIMIT, self.get("/conflux/node")).await {
            Ok(Ok(node)) => node,
            _ => Value::Null,
        }
    }

    async fn report_to_hub(&self, cfg: &Config) {
        if cfg.role != Role::Node {
            return;
        }
        let report = self.call(reqwest::Method::POST, "/conflux/node/report", None);
        let _ = tokio::time::timeout(LOCAL_LIMIT, report).await;
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, path, None).await
    }

    async fn get_unless_seen(
        &self,
        path: &str,
        seen: &mut Option<(reqwest::header::HeaderValue, Value)>,
    ) -> Result<Value> {
        let mut asked = self.http.get(format!("{}{path}", self.base));
        if let Some((tag, _)) = seen.as_ref() {
            asked = asked.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        let response = asked.send().await?;
        if let (reqwest::StatusCode::NOT_MODIFIED, Some((_, known))) = (response.status(), seen.as_ref()) {
            return Ok(known.clone());
        }
        if !response.status().is_success() {
            bail!("the hub answered HTTP {}", response.status());
        }
        let tag = response.headers().get(reqwest::header::ETAG).cloned();
        let fresh: Value = response.json().await?;
        *seen = tag.map(|tag| (tag, fresh.clone()));
        Ok(fresh)
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }
}

pub async fn run(cli: Cli) -> Result<()> {
    #[cfg(windows)]
    if matches!(cli.command, Some(Command::Tray)) {
        return tokio::task::spawn_blocking(crate::tray::run).await?;
    }
    let paths = Paths::from_env()?;
    let mut cfg = Config::load(&paths)?;
    if cfg.port == 80 && !matches!(cli.command, Some(Command::Serve | Command::Off | Command::Leave)) {
        bail!(
            "conflux cannot use port 80. Set another port in config.toml. \
             If your coding tools already use conflux, run `conflux on` after that."
        );
    }
    let daemon = Daemon::new(&cfg);
    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        if let Some(url) = dashboard_url(&cfg) {
            println!("\nDashboard: {url}");
        }
        return Ok(());
    };
    match command {
        Command::Hub {
            action: HubAction::Move { machine, force },
        } => {
            let v = daemon
                .post("/conflux/api/hub/move", json!({ "machine": machine, "force": force }))
                .await?;
            if v["status"] == "promoted" {
                println!("{machine} is now the hub. This machine becomes its backup.");
                return Ok(());
            }
            println!(
                "Moving the hub to {}. Other machines follow within a minute.",
                v["hub"].as_str().unwrap_or(&machine)
            );
            println!("To cancel before it finishes, run `conflux hub resume`.");
            Ok(())
        }
        Command::Hub {
            action: HubAction::Backup {
                machine, stop: true, ..
            },
        } => {
            let body = json!({ "machine": machine });
            daemon
                .call(reqwest::Method::DELETE, "/conflux/api/hub/backup", Some(body))
                .await?;
            println!("{machine} is no longer the backup.");
            Ok(())
        }
        Command::Hub {
            action: HubAction::Backup { machine, force, .. },
        } => {
            let v = daemon
                .post("/conflux/api/hub/backup", json!({ "machine": machine, "force": force }))
                .await?;
            println!("{machine} is now the backup. Log in to each account once on its dashboard:");
            println!("{}", v["url"].as_str().unwrap_or_default());
            Ok(())
        }
        Command::Hub {
            action: HubAction::TakeOver,
        } => {
            if cfg.role != Role::Hub {
                bail!("this machine is not a backup. Run this on the backup.");
            }
            daemon.post("/conflux/api/hub/take-over", json!({})).await?;
            println!("This machine is now the hub. The old hub becomes the backup as soon as it is online.");
            Ok(())
        }
        Command::Hub {
            action: HubAction::Resume,
        } => {
            daemon.post("/conflux/api/hub/resume", json!({})).await?;
            println!("The hub is back in service.");
            Ok(())
        }
        Command::Serve => tokio::task::spawn_blocking(supervisor::run).await?,
        Command::Tray => bail!("the tray app runs only on Windows"),
        Command::Update { machines } => update(&daemon, &cfg, machines).await,
        Command::Worker => {
            #[cfg(windows)]
            service::keep_std_handles_private();
            if cfg.role == Role::Hub
                && let Some((dir, _)) = hubmove::find_pending(&paths)?
            {
                hubmove::discard_incoming(&dir)?;
            }
            loop {
                let cfg = Config::load(&paths)?;
                match cfg.role {
                    Role::Hub => return app::serve(cfg, paths, Endpoints::from_env()).await,
                    Role::Node => return node::serve(cfg, paths).await,
                    Role::Waiting => {
                        let linked = link::serve(cfg, paths.clone()).await?;
                        if !linked {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Command::Wait => match link::become_waiting(&paths)? {
            Some(role) if role != Role::Waiting => {
                let role = if role == Role::Node { "linked to a hub" } else { "a hub" };
                println!("This machine is already {role}. Its role did not change.");
                if service::installed() {
                    service::install()?;
                }
                Ok(())
            }
            _ => {
                println!("Installed {}.", service::install()?);
                println!("conflux is running and waiting to be linked to a hub.");
                println!("{HOW_TO_LINK}");
                Ok(())
            }
        },
        Command::Join {
            hub: Some(hub),
            no_service,
            force,
        } => join(cfg, paths, &hub, no_service, force).await,
        Command::Join { hub: None, .. } => join_found_hub(cfg, paths, &daemon).await,
        Command::Add { machines } => add_machines(&daemon, machines).await,
        Command::T3Key => {
            match cfg.role {
                Role::Hub => {}
                Role::Node => bail!("run this on the hub ({})", cfg.hub.as_deref().unwrap_or("not set")),
                Role::Waiting => bail!("this machine is waiting to be linked to a hub. Run this on the hub."),
            }
            let key = crate::management::load_or_create_key(&paths.management_key_file())?;
            println!("In T3 Code, open Settings > Providers > Usage providers > Add hub.");
            println!("URL: http://{}:{}", hub_address(), cfg.port);
            println!("Management key: {key}");
            Ok(())
        }
        Command::Off => {
            let was_waiting = std::mem::take(&mut cfg.route_once_approved);
            if was_waiting {
                cfg.save(&paths)?;
            }
            let restored = setup::restore(&ClientPaths::from_env()?, &paths.config_dir, cfg.port)?;
            daemon.report_to_hub(&cfg).await;
            println!(
                "{}",
                if restored.is_some() || was_waiting || daemon.own_node(&cfg).await["guest"] == true {
                    "The coding tools now use this machine's own logins. Run `conflux on` to go back."
                } else {
                    "This machine has not joined a hub."
                }
            );
            Ok(())
        }
        Command::On => {
            let node = daemon.own_node(&cfg).await;
            let approved = node["access"]["state"] == "approved";
            let connected = node["hub_link"]["connected"] == true;
            cfg = Config::load(&paths)?;
            let was_waiting = cfg.role == Role::Node && cfg.route_once_approved && !connected;
            if !approved && (node["guest"] == true || was_waiting) {
                cfg.route_once_approved = true;
                cfg.save(&paths)?;
                print_access(&node);
                println!("The coding tools keep using this machine's own logins until the hub's owner approves it.");
                return Ok(());
            }
            if !approved && !connected && setup::load_joined(&paths.config_dir)?.is_none() {
                bail!(
                    "this machine has not joined a hub, or the hub's owner has not approved it yet. \
                     Run `conflux join <hub>`, or `conflux join self` to make this machine the hub."
                );
            }
            if std::mem::take(&mut cfg.route_once_approved) {
                cfg.save(&paths)?;
            }
            setup::apply(&ClientPaths::from_env()?, &paths.config_dir, cfg.port)?;
            daemon.report_to_hub(&cfg).await;
            println!("Coding tools with an account in conflux now go through it. The others keep their own logins.");
            Ok(())
        }
        Command::Leave => {
            setup::restore(&ClientPaths::from_env()?, &paths.config_dir, cfg.port)?;
            service::uninstall()?;
            if cfg.route_once_approved {
                cfg.route_once_approved = false;
                cfg.save(&paths)?;
            }
            crate::fsutil::remove_durable(&setup::joined_path(&paths.config_dir))?;
            crate::fsutil::remove_durable(&setup::lock_path(&paths.config_dir))?;
            println!("conflux is stopped and removed from the coding tools. Account data was left in place.");
            Ok(())
        }
        Command::Login { provider } => match provider {
            LoginProvider::Claude => login_claude(&daemon).await,
            LoginProvider::Codex => login_device(&daemon, "codex", "ChatGPT").await,
            LoginProvider::Grok => login_device(&daemon, "grok", "xAI").await,
            LoginProvider::Muse => login_device(&daemon, "muse", "Meta").await,
        },
        Command::Status => {
            let node = daemon.own_node(&cfg).await;
            print_access(&node);
            let status = daemon.get("/conflux/api/status").await?;
            if node["on_backup"] == true {
                println!("The hub is down. This machine is using the backup hub.\n");
            } else if let Some(hub) = status["backup_of"].as_str().filter(|_| cfg.role == Role::Hub) {
                println!("This machine is the backup of {hub}.\n");
            }
            print_status(&status)
        }
        Command::Guest { action, machine } => {
            let path = format!("/conflux/api/guests/{machine}");
            let done = match action {
                GuestAction::Approve => daemon.post(&path, json!({ "approve": true })).await?,
                GuestAction::Deny => daemon.post(&path, json!({ "approve": false })).await?,
                GuestAction::Remove => daemon.call(reqwest::Method::DELETE, &path, None).await?,
            };
            let name = done["hostname"].as_str().unwrap_or(&machine);
            match action {
                GuestAction::Approve => println!("Approved {name}. Its requests go through the hub now."),
                GuestAction::Deny => println!("Turned down {name}. It can ask again with `conflux join <hub>`."),
                GuestAction::Remove => println!("Removed {name}. Its requests no longer go through the hub."),
            }
            Ok(())
        }
        Command::Enable(AccountArg { account }) => patch(&daemon, &account, json!({ "enabled": true })).await,
        Command::Disable(AccountArg { account }) => patch(&daemon, &account, json!({ "enabled": false })).await,
        Command::Credits { account, mode } => patch(&daemon, &account.account, json!({ "credit_mode": mode })).await,
        Command::AutoReset(chosen) => chosen.save(&daemon, "auto_reset").await,
        Command::KeepRolling(chosen) => chosen.save(&daemon, "keep_rolling").await,
        Command::Overage(chosen) => chosen.save(&daemon, "allow_overage").await,
        Command::Remove(AccountArg { account }) => {
            daemon
                .call(
                    reqwest::Method::DELETE,
                    &format!("/conflux/api/accounts/{account}"),
                    None,
                )
                .await?;
            println!("Removed {account}.");
            Ok(())
        }
        Command::Reset(AccountArg { account }) => {
            daemon
                .post(&format!("/conflux/api/accounts/{account}/reset"), json!({}))
                .await?;
            println!(
                "Used a banked reset on {account}. Codex refills its usage within about 30 seconds, and `conflux status` shows it then."
            );
            Ok(())
        }
        Command::Usage(AccountArg { account }) => {
            let v = daemon
                .post(&format!("/conflux/api/accounts/{account}/usage"), json!({}))
                .await?;
            print_status(&json!({ "accounts": [v] }))
        }
    }
}

fn hub_address() -> String {
    let me = TailnetSelf::detect();
    me.dns_name
        .clone()
        .or_else(|| me.short_name())
        .unwrap_or_else(|| "127.0.0.1".into())
}

fn dashboard_url(cfg: &Config) -> Option<String> {
    let host = match cfg.role {
        Role::Hub => hub_address(),
        Role::Node => cfg.hub.clone()?,
        Role::Waiting => return None,
    };
    Some(format!("http://{host}:{}", cfg.port))
}

fn is_this_machine(hub: &str) -> bool {
    let hub = hub.to_lowercase();
    let t = TailnetSelf::detect();
    ["self", "localhost", "127.0.0.1"].contains(&hub.as_str())
        || hub == tailnet::hostname()
        || t.names().contains(&hub)
        || t.ips.iter().any(|ip| ip.to_string() == hub)
}

async fn joins_a_backup(pair: &Pair, hub: &str, host: &str, port: u16) -> bool {
    let named = host == pair.peer
        || hub
            .split('.')
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(&pair.name));
    hubmove::hub_status(&direct_client(), host, port, Duration::from_secs(5))
        .await
        .map_or(named, |status| !status["backup_of"].is_null())
}

fn pair_after_join(cfg: &Config, becoming_hub: bool, joins_a_backup: bool) -> Result<Option<Pair>> {
    match &cfg.pair {
        Some(pair) if joins_a_backup && !pair.backup => bail!(
            "this hub has a backup, and that machine is only standing by. \
             Run `conflux hub move {}` to make the backup the hub.",
            pair.name
        ),
        Some(pair) if becoming_hub && pair.backup => bail!(
            "this machine is the backup of {}. Run `conflux hub take-over` to make it the hub.",
            pair.name
        ),
        Some(pair) if becoming_hub => Ok(Some(pair.clone())),
        _ => Ok(None),
    }
}

async fn join(mut cfg: Config, paths: Paths, hub: &str, no_service: bool, force: bool) -> Result<()> {
    let state_file = hubmove::hub_state_file(&paths);
    match crate::hubstate::HubStateStore::load(&state_file)?.get() {
        crate::hubstate::HubState::Moving { .. } => {
            bail!("this hub is in the middle of a move. Finish it, or run `conflux hub resume`.")
        }
        _ => crate::fsutil::remove_durable(&state_file)?,
    }
    let address = hub.trim_matches(['[', ']']).parse::<IpAddr>().ok();
    let hub = &address.map_or_else(|| hub.to_string(), |ip| ip.to_string());
    let host = address.map_or_else(|| hub.clone(), link::url_host);
    let becoming_hub = is_this_machine(hub);
    let joins_a_backup = match &cfg.pair {
        Some(pair) if !becoming_hub && !pair.backup => joins_a_backup(pair, hub, &host, node::hub_port(cfg.port)).await,
        _ => false,
    };
    cfg.pair = pair_after_join(&cfg, becoming_hub, joins_a_backup)?;
    if !becoming_hub && paths.has_accounts() && !force {
        bail!(
            "this machine holds logged-in accounts. Joining another hub would strand them. \
             Move them with `conflux hub move <machine>` on this hub, or pass --force."
        );
    }
    let guest = !becoming_hub && hub_is_guest(hub, cfg.port).await;
    cfg.role = if becoming_hub { Role::Hub } else { Role::Node };
    cfg.hub = (!becoming_hub).then(|| host.clone());
    cfg.ask = (!becoming_hub).then(|| uuid::Uuid::new_v4().to_string());
    cfg.route_once_approved = guest;
    cfg.backup = None;
    cfg.save(&paths)?;

    if !becoming_hub {
        let url = format!("http://{host}:{}/conflux/api/status", cfg.port);
        let reachable = direct_client().get(&url).timeout(Duration::from_secs(5)).send().await;
        match reachable {
            Ok(r) if r.status().is_success() => {
                if r.json::<Value>().await.is_ok_and(|v| v["role"] == "hub") {
                    println!("Reached the hub at {hub}.");
                } else {
                    println!("Warning: {hub} answered, but it is not a conflux hub.");
                }
            }
            Ok(r) => println!("Warning: the hub at {hub} answered HTTP {}.", r.status()),
            Err(_) => println!(
                "Warning: could not reach a conflux hub at {host}:{}. Is it running?",
                cfg.port
            ),
        }
        setup::set_providers(
            &ClientPaths::from_env()?,
            &paths.config_dir,
            cfg.port,
            Default::default(),
        )?;
    }
    if no_service {
        println!("Skipped the service. Start the daemon with `conflux serve`.");
    } else {
        println!("Installed {}.", service::install()?);
    }

    print_env_warnings();
    if guest {
        println!(
            "{hub} belongs to another Tailscale user, who must approve this machine unless they already have. \
             Until then, the coding tools keep using this machine's own logins. \
             `conflux status` shows when the hub approves it."
        );
        return Ok(());
    }
    setup::apply(&ClientPaths::from_env()?, &paths.config_dir, cfg.port)?;
    print_joined(&cfg);
    Ok(())
}

async fn hub_is_guest(hub: &str, port: u16) -> bool {
    let Some(address) = tokio::net::lookup_host((hub, port))
        .await
        .ok()
        .and_then(|mut found| found.next())
    else {
        return false;
    };
    let tailscale = tailnet::system_tailscale();
    tokio::task::spawn_blocking(move || tailnet::identify(&tailscale, address.ip()))
        .await
        .is_ok_and(|caller| matches!(caller, tailnet::Caller::Peer(p) if !p.owner))
}

fn print_env_warnings() {
    for warning in setup::env_warnings() {
        println!("Warning: {warning}");
    }
}

fn print_joined(cfg: &Config) {
    match &cfg.hub {
        None => {
            println!(
                "This machine is now the hub. Add accounts with `conflux login claude`, `conflux login codex`, `conflux login grok`, or `conflux login muse`."
            )
        }
        Some(hub) => {
            println!("Coding tools with an account on {hub} now go through it. The others keep their own logins.")
        }
    }
    println!("New or restarted coding tool sessions pick this up. Running ones keep their old settings.");
    if let Some(url) = dashboard_url(cfg) {
        println!("\nDashboard: {url}");
    }
}

async fn join_found_hub(cfg: Config, paths: Paths, daemon: &Daemon) -> Result<()> {
    match (cfg.role, &cfg.hub) {
        (Role::Waiting, _) => {}
        (Role::Node, Some(hub)) => bail!(
            "this machine is already linked to {hub}. To link it to another hub, run `conflux join <hub>` with that hub's name."
        ),
        _ => bail!(
            "conflux only looks for a hub while this machine waits to be linked. \
             Run `conflux wait` first, or run `conflux join <hub>` with the hub's name."
        ),
    }
    let found = daemon.get("/conflux/api/hubs").await?;
    let hubs = found["hubs"].as_array().context("no hubs")?;
    let name = |hub: &Value| hub["name"].as_str().unwrap_or("?").to_string();
    let hub = match hubs.as_slice() {
        [hub] if hub["guest"] != true => hub,
        [] => bail!(
            "found no hub on your tailnet. The hub must be on and signed in to Tailscale. \
             To name it yourself, run `conflux join <hub>`. To make this machine the hub, run `conflux join self`."
        ),
        _ => {
            println!("Found these hubs on your tailnet:");
            for hub in hubs {
                let address = hub["address"].as_str().unwrap_or("?");
                println!("  {:<24} {:<16} {}", name(hub), address, found_hub(hub));
            }
            let guests = if hubs.iter().any(|hub| hub["guest"] == true) {
                " A guest's coding tools go through the owner's hub."
            } else {
                ""
            };
            bail!("pick one with `conflux join <hub>`, using its name or address.{guests}")
        }
    };
    daemon
        .post("/conflux/api/join", json!({ "address": hub["address"] }))
        .await?;
    println!("Found the hub {}.", name(hub));
    print_env_warnings();
    print_joined(&Config::load(&paths)?);
    Ok(())
}

fn found_hub(hub: &Value) -> String {
    match (hub["guest"] == true, hub["owner"].as_str()) {
        (false, _) => "your hub".into(),
        (true, Some(owner)) => format!("join {owner}'s hub as a guest"),
        (true, None) => "join this tagged hub as a guest".into(),
    }
}

fn found_state(machine: &Value) -> &'static str {
    match (machine["state"].as_str(), machine["can_install"] == true) {
        (Some("waiting"), _) => "waiting to be linked",
        (Some("missing"), true) => "conflux is not running. The hub can install it",
        (Some("missing"), false) => "conflux is not running. Install it there",
        _ => "runs conflux, but is not waiting to be linked",
    }
}

async fn add_machines(daemon: &Daemon, names: Vec<String>) -> Result<()> {
    let found = daemon.get("/conflux/api/discover").await?;
    let found = found["machines"].as_array().context("no machines")?;
    let name = |machine: &Value| machine["name"].as_str().unwrap_or("?").to_string();
    if names.is_empty() {
        if found.is_empty() {
            println!("No other machines of yours are online on the tailnet.");
            return Ok(());
        }
        println!("{:<24} {:<8} STATE", "MACHINE", "OS");
        for machine in found {
            println!(
                "{:<24} {:<8} {}",
                name(machine),
                machine["os"].as_str().unwrap_or("?"),
                found_state(machine)
            );
        }
        println!("\nAdd machines with `conflux add <machine>...`.");
        return Ok(());
    }
    let mut failed = false;
    for asked in &names {
        let Some(machine) = found.iter().find(|m| name(m).eq_ignore_ascii_case(asked)) else {
            println!("{asked}: not found. It must be online on your tailnet and not linked yet.");
            failed = true;
            continue;
        };
        let name = name(machine);
        if machine["can_install"] == true {
            println!("{name}: installing conflux over ssh. This can take a minute.");
        }
        match daemon
            .post("/conflux/api/install", json!({ "address": machine["address"] }))
            .await
        {
            Ok(_) => println!("{name}: linked to the hub."),
            Err(e) => {
                println!("{name}: {e}");
                if let Some(command) = machine["install"].as_str() {
                    println!("Run this on {name} instead:\n\n{command}\n");
                }
                failed = true;
            }
        }
    }
    if failed {
        bail!("not every machine was added");
    }
    Ok(())
}

async fn update(daemon: &Daemon, cfg: &Config, machines: Vec<String>) -> Result<()> {
    let only = (!machines.is_empty()).then_some(machines);
    let was_guest = daemon.own_node(cfg).await["guest"] == true;
    let asked = daemon.post("/conflux/api/update", json!({ "machines": only })).await?;
    let guest = was_guest || daemon.own_node(cfg).await["guest"] == true;
    let version = asked["version"].as_str().context("no version")?.to_string();
    let mut failed = false;
    for s in asked["skipped"].as_array().into_iter().flatten() {
        failed |= s["reason"] == "unknown machine";
        if only.is_some() || s["reason"] != "already up to date" {
            println!(
                "{}: skipped, {}",
                s["machine"].as_str().unwrap_or("?"),
                s["reason"].as_str().unwrap_or("?")
            );
        }
    }
    let mut waiting: Vec<String> = asked["started"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(str::to_string))
        .collect();
    if waiting.is_empty() {
        if failed {
            bail!("conflux does not know every machine you named");
        }
        println!("Nothing to update. The latest release is v{version}.");
        return Ok(());
    }
    println!("Updating {} to v{version}.", waiting.join(", "));
    let deadline = std::time::Instant::now() + UPDATE_WAIT;
    let mut seen = None;
    while !waiting.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let fleet = if guest {
            let own = daemon.own_node(cfg).await;
            let own = json!({
                "hostname": waiting[0],
                "version": own["version"],
                "online": true,
                "update": own["update"],
            });
            json!({ "machines": [own] })
        } else if let Ok(dashboard) = daemon.get_unless_seen("/conflux/api/dashboard", &mut seen).await {
            dashboard
        } else if let Ok(waiting) = daemon.get("/conflux/api/status").await {
            waiting
        } else {
            continue;
        };
        for m in fleet["machines"].as_array().into_iter().flatten() {
            let Some(name) = m["hostname"].as_str().filter(|n| waiting.iter().any(|w| w == n)) else {
                continue;
            };
            if m["update"]["state"] == "failed" {
                println!("{name}: failed, {}", m["update"]["error"].as_str().unwrap_or("?"));
                failed = true;
            } else if m["version"] == version.as_str() && m["online"] == true {
                println!("{name}: now on v{version}");
            } else {
                continue;
            }
            waiting.retain(|w| w != name);
        }
    }
    for name in &waiting {
        println!("{name}: still updating. Check the dashboard.");
    }
    if failed || !waiting.is_empty() {
        bail!("not every machine updated");
    }
    Ok(())
}

async fn patch(daemon: &Daemon, account: &str, body: Value) -> Result<()> {
    let v = daemon
        .call(
            reqwest::Method::PATCH,
            &format!("/conflux/api/accounts/{account}"),
            Some(body),
        )
        .await?;
    print_status(&json!({ "accounts": [v] }))
}

async fn login_claude(daemon: &Daemon) -> Result<()> {
    let start = daemon.post("/conflux/api/login/claude/start", json!({})).await?;
    let url = start["url"].as_str().context("no url")?;
    let login_id = start["login_id"].as_str().context("no login_id")?;
    println!("1. Open this URL in a browser signed in to the Claude account:\n\n   {url}\n");
    println!("2. Approve access. The browser then shows a connection error. That is expected.");
    print!("3. Paste the whole URL from the address bar here: ");
    std::io::stdout().flush()?;
    let mut code = String::new();
    std::io::stdin().lock().read_line(&mut code)?;
    let done = daemon
        .post(
            "/conflux/api/login/claude/finish",
            json!({ "login_id": login_id, "code": code.trim() }),
        )
        .await?;
    println!(
        "\nLogged in {} as account {}.",
        done["email"].as_str().unwrap_or("(no email)"),
        done["account"].as_str().unwrap_or("?")
    );
    Ok(())
}

async fn login_device(daemon: &Daemon, provider: &str, site: &str) -> Result<()> {
    let start = daemon
        .post(&format!("/conflux/api/login/{provider}/start"), json!({}))
        .await?;
    let login_id = start["login_id"].as_str().context("no login_id")?.to_string();
    println!(
        "1. Open {} in a browser signed in to the {site} account.",
        start["status"]["verify_url"].as_str().unwrap_or("")
    );
    println!(
        "2. Enter this code: {}\n",
        start["status"]["user_code"].as_str().unwrap_or("")
    );
    println!("Waiting for approval...");
    let mut failed_polls = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let s = match daemon.get(&format!("/conflux/api/login/{login_id}")).await {
            Ok(s) => s,
            Err(e) if e.is::<Refused>() || failed_polls == FAILED_POLLS_LIMIT => return Err(e),
            Err(_) => {
                failed_polls += 1;
                continue;
            }
        };
        failed_polls = 0;
        match s["state"].as_str() {
            Some("pending") => continue,
            Some("done") => {
                println!(
                    "Logged in {} as account {}.",
                    s["email"].as_str().unwrap_or("(no email)"),
                    s["account"].as_str().unwrap_or("?")
                );
                return Ok(());
            }
            _ => bail!("login failed: {}", s["error"].as_str().unwrap_or("unknown error")),
        }
    }
}

fn pct(v: &Value) -> String {
    v.as_f64().map(|p| format!("{p:.0}%")).unwrap_or_else(|| "-".into())
}

fn print_access(node: &Value) {
    let owner = node["access"]["owner"].as_str().unwrap_or("the hub's owner");
    match node["access"]["state"].as_str() {
        Some("pending") => println!("Waiting for {owner} to approve this machine.\n"),
        Some("denied") => println!(
            "{owner} did not approve this machine. To ask again, run `conflux join {}`.\n",
            node["hub"].as_str().unwrap_or("<hub>").trim_matches(['[', ']'])
        ),
        _ => {}
    }
}

fn out_of_quota(account: &Value) -> Option<String> {
    let provider: Provider = serde_json::from_value(account["provider"].clone()).ok()?;
    let usage: Snapshot = serde_json::from_value(account["usage"].clone()).ok()?;
    let now = Utc::now();
    let fresh = usage.is_fresh(now);
    let limited = usage.exhausted(now) && (fresh || provider.has_credit_balance());
    if account["allow_overage"] == true || !(limited || fresh && usage.overage_in_use) {
        return None;
    }
    let resets: Option<Vec<_>> = usage
        .shared_windows()
        .filter(|w| w.used_pct >= 100.0)
        .map(|w| w.resets_at)
        .collect();
    let until = resets.and_then(|r| r.into_iter().max()).filter(|r| *r > now);
    Some(until.map_or_else(
        || "out of quota".into(),
        |r| format!("out of quota until {}", r.to_rfc3339_opts(SecondsFormat::Secs, true)),
    ))
}

fn print_status(v: &Value) -> Result<()> {
    if v["role"] == "waiting" {
        println!("This machine is waiting to be linked to a hub.");
        println!("{HOW_TO_LINK}");
        return Ok(());
    }
    if v["accounts"].is_null()
        && let Some(hub) = v["hub"].as_str()
    {
        println!("This machine is a guest of the hub {hub}. Only the hub's owner can see its accounts.");
        return Ok(());
    }
    if let Some(waiting) = v["guests_waiting"].as_array().filter(|w| !w.is_empty()) {
        let names: Vec<String> = waiting
            .iter()
            .map(|g| {
                format!(
                    "{} ({})",
                    g["hostname"].as_str().unwrap_or("?"),
                    g["user"].as_str().unwrap_or("tagged")
                )
            })
            .collect();
        println!(
            "Waiting for your approval: {}. Run `conflux guest approve <machine>` or `conflux guest deny <machine>`.\n",
            names.join(", ")
        );
    }
    let accounts = v["accounts"].as_array().context("no accounts")?;
    if accounts.is_empty() {
        println!(
            "No accounts yet. Add one with `conflux login claude`, `conflux login codex`, `conflux login grok`, or `conflux login muse`."
        );
        return Ok(());
    }
    println!(
        "{:<20} {:<7} {:<32} {:<6} {:<6} STATUS",
        "ACCOUNT", "TYPE", "EMAIL", "SHORT", "LONG"
    );
    for a in accounts {
        let windows = a["usage"]["windows"].as_array().into_iter().flatten();
        let shared: Vec<_> = windows.filter(|w| w["model_scope"].is_null()).collect();
        let short = shared
            .iter()
            .min_by_key(|w| w["duration_secs"].as_i64().unwrap_or(i64::MAX));
        let long = shared.iter().max_by_key(|w| w["duration_secs"].as_i64().unwrap_or(0));
        let short = short.filter(|_| shared.len() > 1);
        let mut status = Vec::new();
        if a["enabled"] == false {
            status.push("disabled".to_string());
        }
        if let Some(r) = a["needs_login"].as_str() {
            status.push(format!("needs login ({r})"));
        }
        if let Some(r) = a["billing_blocked"].as_str() {
            status.push(format!("billing blocked ({r})"));
        }
        for c in a["cooldowns"].as_array().into_iter().flatten() {
            status.push(format!(
                "cooling {} until {}",
                c["scope"].as_str().unwrap_or(""),
                c["until"].as_str().unwrap_or("")
            ));
        }
        let cooling = a["cooldowns"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c["scope"] == "account"));
        if !cooling {
            status.extend(out_of_quota(a));
        }
        if let Some(mode) = a["credit_mode"].as_str() {
            let balance = a["usage"]["credits"]["balance"].as_f64();
            if mode != "off" || balance.is_some_and(|b| b > 0.0) {
                let amount = match balance {
                    Some(b) if a["provider"] == "grok" => format!("USD {b:.2} prepaid"),
                    Some(b) => format!("{b} left"),
                    None => "balance unavailable".into(),
                };
                status.push(format!("credits {mode} ({amount})"));
            }
        } else if a["provider"] == "claude" {
            let extra = &a["usage"]["extra_usage"];
            let state = extra["enabled"].as_bool();
            let allowed = a["allow_overage"] == true;
            if allowed || state == Some(true) || extra["spent"].is_string() {
                let label = state.map_or("unknown", |on| if on { "on" } else { "off" });
                status.push(format!("Claude credits {label}"));
                if let Some(spent) = extra["spent"].as_str() {
                    status.push(format!("{spent} spent"));
                }
                if let Some(cap) = extra["monthly_limit"].as_str() {
                    status.push(format!("{cap} monthly cap"));
                }
                status.push(
                    if allowed {
                        "try after pool limit"
                    } else {
                        "skip at plan limit"
                    }
                    .into(),
                );
            }
        }
        if a["auto_reset"] == true {
            status.push("auto-reset on".into());
        }
        if a["keep_rolling"] == true {
            status.push("keep-rolling on".into());
        }
        if status.is_empty() {
            status.push("ok".into());
        }
        match a["usage"]["reset_credits"].as_u64() {
            Some(1) => status.push("1 reset banked".into()),
            Some(n) => status.push(format!("{n} resets banked")),
            None => {}
        }
        println!(
            "{:<20} {:<7} {:<32} {:<6} {:<6} {}",
            a["id"].as_str().unwrap_or(""),
            a["provider"].as_str().unwrap_or(""),
            a["email"].as_str().unwrap_or("-"),
            short.map(|w| pct(&w["used_pct"])).unwrap_or_else(|| "-".into()),
            long.map(|w| pct(&w["used_pct"])).unwrap_or_else(|| "-".into()),
            status.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_itself_never_breaks_a_backup_pair() {
        let paired = |backup| Config {
            pair: Some(Pair {
                peer: "100.64.0.9".into(),
                name: "attic".into(),
                backup,
            }),
            ..Config::default()
        };
        assert!(pair_after_join(&paired(true), true, false).is_err());
        assert_eq!(
            pair_after_join(&paired(false), true, false).unwrap(),
            paired(false).pair
        );
        assert!(pair_after_join(&paired(false), false, true).is_err());
        for backup in [true, false] {
            assert_eq!(pair_after_join(&paired(backup), false, false).unwrap(), None);
        }
    }
}
