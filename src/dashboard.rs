use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::{AccountState, ApiError, account_view};
use crate::app::App;
use crate::tailnet::Caller;
use crate::update;

const PAGE: &str = include_str!("dashboard.html");
const FONT: &[u8] = include_bytes!("dashboard.woff2");
const ICON: &str = include_str!("../assets/icon.svg");
const INSTALL_BASE: &str = "https://raw.githubusercontent.com/Byntham/conflux/main";

type Asks = Query<BTreeMap<String, String>>;

fn content_tag(body: &str) -> String {
    format!("W/\"{}\"", URL_SAFE_NO_PAD.encode(&Sha256::digest(body)[..12]))
}

fn unless_tag_seen(asked: &HeaderMap, tag: String, cache: &'static str, body: impl IntoResponse) -> Response {
    let seen = asked
        .get(header::IF_NONE_MATCH)
        .is_some_and(|seen| seen.as_bytes() == tag.as_bytes());
    let named = [(header::ETAG, tag), (header::CACHE_CONTROL, cache.into())];
    if seen {
        return (StatusCode::NOT_MODIFIED, named).into_response();
    }
    (named, body).into_response()
}

const SCRIPTS_FROM_THIS_HUB_ONLY: &str = "script-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'";

pub async fn page(State(app): State<Arc<App>>, Query(asks): Asks, headers: HeaderMap) -> Response {
    static SERVED: OnceLock<(String, String)> = OnceLock::new();
    let (built_in, built_in_tag) = SERVED.get_or_init(|| {
        let page = PAGE.replace("__VERSION__", update::CURRENT);
        let tag = content_tag(&page);
        (page, tag)
    });
    let custom = match asks.contains_key("default") {
        true => None,
        false => customized(&app, built_in).await,
    };
    let served = match custom {
        Some(page) => unless_tag_seen(&headers, content_tag(&page), "no-cache", Html(page)),
        None => unless_tag_seen(&headers, built_in_tag.clone(), "no-cache", Html(built_in.as_str())),
    };
    ([(header::CONTENT_SECURITY_POLICY, SCRIPTS_FROM_THIS_HUB_ONLY)], served).into_response()
}

async fn customized(app: &App, built_in: &str) -> Option<String> {
    if let Ok(page) = tokio::fs::read_to_string(app.paths.dashboard_html()).await {
        return Some(page);
    }
    let css = tokio::fs::read_to_string(app.paths.dashboard_css()).await.ok()?;
    Some(built_in.replacen("</head>", &format!("<style>\n{css}\n</style>\n</head>"), 1))
}

pub async fn font() -> Response {
    let named = [
        (header::CONTENT_TYPE, "font/woff2"),
        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];
    (named, FONT).into_response()
}

pub async fn icon() -> Response {
    let named = [
        (header::CONTENT_TYPE, "image/svg+xml"),
        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];
    (named, ICON).into_response()
}

pub fn hub_name(app: &App, request_host: Option<&str>) -> String {
    match request_host.and_then(|h| h.rsplit_once(':')) {
        None | Some(("127.0.0.1" | "localhost", _)) => app.network_name(),
        Some((name, _)) if name.starts_with('[') => app.network_name(),
        Some((name, _)) => name.to_string(),
    }
}

pub fn install_unless_running(port: u16) -> String {
    format!(
        "sh -c 'if curl -s -m 3 --noproxy \"*\" -o /dev/null http://127.0.0.1:{port}/; then \
         echo \"conflux already runs there, so the hub left it alone\" >&2; exit 1; fi; \
         installer=$(curl -fsSL {INSTALL_BASE}/install.sh) || exit 1; \
         printf \"%s\\n\" \"$installer\" | sh'"
    )
}

pub fn add_machine(hub: &str) -> Value {
    let command = format!("curl -fsSL {INSTALL_BASE}/install.sh | sh -s -- {hub}");
    let windows_command = format!("irm {INSTALL_BASE}/install.ps1 | iex\nconflux join {hub}");
    let agent_prompt = format!(
        "Set up conflux on this machine so its coding tools use my hub. Run `{command}`, \
         or on Windows run `{windows_command}` in PowerShell. The machine must be on my tailnet. \
         When it finishes, run `conflux status` and tell me whether it can reach the hub."
    );
    json!({ "command": command, "windows_command": windows_command, "agent_prompt": agent_prompt })
}

async fn admitted(app: &App, from: SocketAddr) -> Result<Caller, ApiError> {
    match app.identify(from.ip()).await {
        Caller::Unknown => Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "the hub could not ask Tailscale who you are. Try again in a minute.".into(),
        )),
        Caller::Peer(guest) if !guest.owner && !app.guests.is_approved(&guest.node) => {
            Err(ApiError(StatusCode::FORBIDDEN, app.waiting_for_owner()))
        }
        caller => Ok(caller),
    }
}

pub fn unless_already_seen(asked: &HeaderMap, body: &Value) -> Response {
    let text = body.to_string();
    let tag = content_tag(&text);
    unless_tag_seen(
        asked,
        tag,
        "no-store",
        ([(header::CONTENT_TYPE, "application/json")], text),
    )
}

pub async fn data(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Query(asks): Asks,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let name = hub_name(&app, host);
    let caller = admitted(&app, from).await?;
    let owner = caller.is_owner();
    let mut accounts: Vec<_> = app
        .store
        .all()
        .iter()
        .filter(|e| e.credentials().generation > 0)
        .map(|e| account_view(&app, e))
        .collect();
    let mut machines = app.fleet();
    let mut state = json!(app.hub_state.get());
    if !owner {
        state = json!({ "state": state["state"] });
        let now = chrono::Utc::now();
        for account in &mut accounts {
            let trusted = account.usage.is_fresh(now) || account.credit_mode.is_some();
            account.serves_past_limit &= trusted && account.usage.exhausted(now);
            account.email = None;
            account.usage.credits = None;
            account.usage.reset_expiries.clear();
            account.usage.extra_usage = None;
            account.usage.overage_in_use = false;
            account.credit_mode = None;
            account.auto_reset = None;
            account.keep_rolling = None;
            account.allow_overage = false;
            if account.state == AccountState::CreditsOnly {
                account.state = AccountState::Ready;
            }
        }
        let own = match &caller {
            Caller::Peer(identity) => Some(&identity.node),
            Caller::Local | Caller::Unknown => None,
        };
        machines.retain(|m| m.role == "hub" || (own.is_some() && m.id.as_ref() == own));
        for m in &mut machines {
            m.outdated &= m.role != "hub";
        }
    }
    let mut core = json!({
        "hub": { "name": name, "port": app.cfg.port, "version": update::CURRENT, "state": state },
        "guest": !owner,
        "latest_version": app.updater.latest(),
        "accounts": accounts,
        "machines": machines,
        "add_machine": owner.then(|| add_machine(&name)),
        "backup": owner.then(|| app.backup_view()).flatten(),
    });
    if asks.get("usage").is_some_and(|v| v == "1") {
        core["usage_written_at"] = json!(owner.then(|| app.requests.ledger().written_at()).flatten());
    }
    Ok(unless_already_seen(&headers, &core))
}

pub async fn history(
    State(app): State<Arc<App>>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    admitted(&app, from).await?;
    let listed = |id: &String| app.store.get(id).is_some_and(|e| e.credentials().generation > 0);
    let history: BTreeMap<_, _> = app.usage.history().into_iter().filter(|(id, _)| listed(id)).collect();
    Ok(unless_already_seen(&headers, &json!({ "usage_history": history })))
}

pub async fn requests(State(app): State<Arc<App>>, Query(asks): Asks, headers: HeaderMap) -> Response {
    let changes = app.requests.changes(asks.get("after").map(String::as_str));
    let log = json!({
        "requests": changes.requests,
        "cursor": changes.cursor,
        "full": changes.full,
        "requests_hour": app.requests.last_hour(),
    });
    unless_already_seen(&headers, &log)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_has_no_external_assets() {
        assert!(!PAGE.contains("https://"));
        assert!(PAGE.contains("/conflux/api/dashboard"));
    }
}
