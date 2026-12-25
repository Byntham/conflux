use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rand::RngCore;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::accounts::Provider;
use crate::config::Endpoints;

pub const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const CLAUDE_REDIRECT_URI: &str = "http://localhost:54545/callback";
pub const CLAUDE_AUTHORIZE_SCOPE: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const CLAUDE_REFRESH_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_DEVICE_VERIFY_URL: &str = "https://auth.openai.com/codex/device";
pub const CODEX_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";

pub const GROK_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const GROK_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access conversations:read conversations:write workspaces:read workspaces:write";
pub const MUSE_CLIENT_ID: &str = "1031625952748946";
pub const MUSE_KEY_TTL_SECS: i64 = 7 * 24 * 3600;
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

pub fn control_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("build reqwest client")
}

fn random_b64(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

#[derive(Clone, Debug)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

impl Pkce {
    pub fn new() -> Self {
        let verifier = random_b64(96);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self { verifier, challenge }
    }
}

pub fn new_state() -> String {
    random_b64(32)
}

fn jwt_seconds_left(token: &str) -> Option<i64> {
    Some(jwt_claims(token)?["exp"].as_i64()? - Utc::now().timestamp())
}

pub fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexIdentity {
    pub chatgpt_account_id: Option<String>,
    pub email: Option<String>,
    pub plan_type: Option<String>,
}

pub fn codex_identity(id_token: &str) -> CodexIdentity {
    let Some(claims) = jwt_claims(id_token) else {
        return CodexIdentity::default();
    };
    let auth = &claims["https://api.openai.com/auth"];
    let s = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    CodexIdentity {
        chatgpt_account_id: s(&auth["chatgpt_account_id"]),
        email: s(&claims["email"]),
        plan_type: s(&auth["chatgpt_plan_type"]),
    }
}

pub fn claude_authorize_url(ep: &Endpoints, pkce: &Pkce, state: &str) -> String {
    let mut url = url::Url::parse(&ep.claude_authorize).expect("valid authorize url");
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", CLAUDE_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", CLAUDE_REDIRECT_URI)
        .append_pair("scope", CLAUDE_AUTHORIZE_SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url.to_string()
}

pub fn parse_claude_code(pasted: &str) -> (String, Option<String>) {
    let pasted = pasted.trim();
    if let Ok(u) = url::Url::parse(pasted) {
        let mut code = None;
        let mut state = None;
        for (k, v) in u.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.to_string()),
                "state" => state = Some(v.to_string()),
                _ => {}
            }
        }
        if let Some(c) = code {
            return (c, state);
        }
    }
    match pasted.split_once('#') {
        Some((c, s)) => (c.to_string(), Some(s.to_string())),
        None => (pasted.to_string(), None),
    }
}

#[derive(Clone, Debug)]
pub struct LoginTokens {
    pub provider: Provider,
    pub identity: String,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub id_token: Option<String>,
}

fn claude_headers(rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    rb.header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header("User-Agent", "axios/1.15.2")
}

pub async fn claude_exchange(
    http: &reqwest::Client,
    ep: &Endpoints,
    pasted: &str,
    pkce: &Pkce,
    issued_state: &str,
) -> Result<LoginTokens> {
    let (code, state) = parse_claude_code(pasted);
    let state = state.unwrap_or_else(|| issued_state.to_string());
    if state != issued_state {
        bail!("the pasted code belongs to a different login attempt (state mismatch)");
    }
    let body = format!(
        r#"{{"grant_type":"authorization_code","code":{},"redirect_uri":{},"client_id":{},"code_verifier":{},"state":{}}}"#,
        json!(code),
        json!(CLAUDE_REDIRECT_URI),
        json!(CLAUDE_CLIENT_ID),
        json!(pkce.verifier),
        json!(state)
    );
    let resp = claude_headers(http.post(&ep.claude_token)).body(body).send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("Claude token exchange failed (HTTP {status}): {}", truncate(&text, 300));
    }
    let v: Value = serde_json::from_str(&text).context("parse Claude token response")?;
    let access = v["access_token"].as_str().context("no access_token")?.to_string();
    let refresh = v["refresh_token"].as_str().context("no refresh_token")?.to_string();
    let expires_in = v["expires_in"].as_i64().unwrap_or(3600);
    let account_uuid = v["account"]["uuid"].as_str().unwrap_or_default();
    let org_uuid = v["organization"]["uuid"].as_str().unwrap_or_default();
    if account_uuid.is_empty() {
        bail!("Claude token response has no account uuid");
    }
    Ok(LoginTokens {
        provider: Provider::Claude,
        identity: format!("{account_uuid}:{org_uuid}"),
        email: v["account"]["email_address"].as_str().map(str::to_string),
        plan: None,
        chatgpt_account_id: None,
        access_token: access,
        refresh_token: refresh,
        expires_at: Utc::now() + chrono::Duration::seconds(expires_in),
        id_token: None,
    })
}

#[derive(Clone, Debug, Deserialize)]
pub struct DeviceStart {
    pub device_auth_id: String,
    pub user_code: String,
    pub interval_secs: u64,
}

pub async fn codex_device_start(http: &reqwest::Client, ep: &Endpoints) -> Result<DeviceStart> {
    let url = format!("{}/api/accounts/deviceauth/usercode", ep.openai_auth);
    let resp = http
        .post(url)
        .header("Accept", "application/json")
        .json(&json!({ "client_id": CODEX_CLIENT_ID }))
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!(
            "Codex device code request failed (HTTP {status}): {}",
            truncate(&text, 300)
        );
    }
    let v: Value = serde_json::from_str(&text)?;
    let user_code = v["user_code"]
        .as_str()
        .or_else(|| v["usercode"].as_str())
        .context("no user_code")?;
    let interval = match &v["interval"] {
        Value::Number(n) => n.as_u64().unwrap_or(5),
        Value::String(s) => s.parse().unwrap_or(5),
        _ => 5,
    };
    Ok(DeviceStart {
        device_auth_id: v["device_auth_id"].as_str().context("no device_auth_id")?.to_string(),
        user_code: user_code.to_string(),
        interval_secs: interval.max(1),
    })
}

async fn poll_reply(req: reqwest::RequestBuilder) -> reqwest::Result<(StatusCode, String)> {
    let resp = req.send().await?;
    Ok((resp.status(), resp.text().await?))
}

fn temporary(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

pub enum DevicePoll {
    Pending,
    Retry(anyhow::Error),
    Done {
        authorization_code: String,
        code_verifier: String,
    },
}

pub async fn codex_device_poll(http: &reqwest::Client, ep: &Endpoints, start: &DeviceStart) -> Result<DevicePoll> {
    let url = format!("{}/api/accounts/deviceauth/token", ep.openai_auth);
    let req = http
        .post(url)
        .header("Accept", "application/json")
        .json(&json!({ "device_auth_id": start.device_auth_id, "user_code": start.user_code }));
    let (status, text) = match poll_reply(req).await {
        Ok(reply) => reply,
        Err(e) => return Ok(DevicePoll::Retry(e.into())),
    };
    if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND {
        return Ok(DevicePoll::Pending);
    }
    if !status.is_success() {
        let e = anyhow!("Codex device poll failed (HTTP {status}): {}", truncate(&text, 300));
        return if temporary(status) {
            Ok(DevicePoll::Retry(e))
        } else {
            Err(e)
        };
    }
    let v: Value = serde_json::from_str(&text)?;
    Ok(DevicePoll::Done {
        authorization_code: v["authorization_code"]
            .as_str()
            .context("no authorization_code")?
            .to_string(),
        code_verifier: v["code_verifier"].as_str().context("no code_verifier")?.to_string(),
    })
}

pub async fn codex_exchange(
    http: &reqwest::Client,
    ep: &Endpoints,
    authorization_code: &str,
    code_verifier: &str,
) -> Result<LoginTokens> {
    let url = format!("{}/oauth/token", ep.openai_auth);
    let resp = http
        .post(url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_CLIENT_ID),
            ("code", authorization_code),
            ("redirect_uri", CODEX_DEVICE_REDIRECT_URI),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("Codex token exchange failed (HTTP {status}): {}", truncate(&text, 300));
    }
    let v: Value = serde_json::from_str(&text)?;
    let id_token = v["id_token"].as_str().context("no id_token")?.to_string();
    let ident = codex_identity(&id_token);
    let account_id = ident
        .chatgpt_account_id
        .clone()
        .ok_or_else(|| anyhow!("id_token has no chatgpt_account_id"))?;
    Ok(LoginTokens {
        provider: Provider::Codex,
        identity: account_id.clone(),
        email: ident.email,
        plan: ident.plan_type,
        chatgpt_account_id: Some(account_id),
        access_token: v["access_token"].as_str().context("no access_token")?.to_string(),
        refresh_token: v["refresh_token"].as_str().context("no refresh_token")?.to_string(),
        expires_at: Utc::now() + chrono::Duration::seconds(v["expires_in"].as_i64().unwrap_or(864_000)),
        id_token: Some(id_token),
    })
}

#[derive(Clone, Debug)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verify_url: String,
    pub interval_secs: u64,
}

pub enum DeviceToken {
    Pending,
    SlowDown,
    Retry(anyhow::Error),
    Done(Value),
}

const DEVICE_USER_AGENT: &str = concat!("conflux/", env!("CARGO_PKG_VERSION"));

async fn device_code_start(http: &reqwest::Client, url: &str, form: &[(&str, &str)], name: &str) -> Result<DeviceCode> {
    let resp = http
        .post(url)
        .header("Accept", "application/json")
        .header("User-Agent", DEVICE_USER_AGENT)
        .form(form)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!(
            "{name} device code request failed (HTTP {status}): {}",
            truncate(&text, 300)
        );
    }
    let v: Value = serde_json::from_str(&text)?;
    let verify_url = v["verification_uri_complete"]
        .as_str()
        .or_else(|| v["verification_uri"].as_str())
        .context("no verification_uri")?;
    Ok(DeviceCode {
        device_code: v["device_code"].as_str().context("no device_code")?.to_string(),
        user_code: v["user_code"].as_str().context("no user_code")?.to_string(),
        verify_url: verify_url.to_string(),
        interval_secs: v["interval"].as_u64().unwrap_or(5).max(1),
    })
}

async fn device_code_poll(
    http: &reqwest::Client,
    url: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DeviceToken> {
    let req = http
        .post(url)
        .header("Accept", "application/json")
        .header("User-Agent", DEVICE_USER_AGENT)
        .form(&[
            ("grant_type", DEVICE_CODE_GRANT),
            ("device_code", device_code),
            ("client_id", client_id),
        ]);
    let (status, text) = match poll_reply(req).await {
        Ok(reply) => reply,
        Err(e) => return Ok(DeviceToken::Retry(e.into())),
    };
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(DeviceToken::Done(v));
    }
    match v["error"].as_str() {
        Some("authorization_pending") => Ok(DeviceToken::Pending),
        Some("slow_down") => Ok(DeviceToken::SlowDown),
        _ => {
            let e = anyhow!("device login failed (HTTP {status}): {}", truncate(&text, 300));
            if temporary(status) {
                Ok(DeviceToken::Retry(e))
            } else {
                Err(e)
            }
        }
    }
}

pub async fn grok_device_start(http: &reqwest::Client, ep: &Endpoints) -> Result<DeviceCode> {
    let url = format!("{}/oauth2/device/code", ep.xai_auth);
    device_code_start(
        http,
        &url,
        &[("client_id", GROK_CLIENT_ID), ("scope", GROK_SCOPE)],
        "Grok",
    )
    .await
}

pub async fn grok_device_poll(http: &reqwest::Client, ep: &Endpoints, device_code: &str) -> Result<DeviceToken> {
    let url = format!("{}/oauth2/token", ep.xai_auth);
    device_code_poll(http, &url, GROK_CLIENT_ID, device_code).await
}

async fn grok_userinfo_email(http: &reqwest::Client, ep: &Endpoints, access: &str) -> Option<String> {
    let resp = http
        .get(format!("{}/oauth2/userinfo", ep.xai_auth))
        .bearer_auth(access)
        .send()
        .await
        .ok()?;
    let v: Value = resp.error_for_status().ok()?.json().await.ok()?;
    v["email"].as_str().map(str::to_string)
}

pub async fn grok_tokens(http: &reqwest::Client, ep: &Endpoints, v: &Value) -> Result<LoginTokens> {
    let access = v["access_token"].as_str().context("no access_token")?.to_string();
    let refresh = v["refresh_token"].as_str().context("no refresh_token")?.to_string();
    let sub = |token: &str| {
        jwt_claims(token)
            .and_then(|c| c["sub"].as_str().map(str::to_string))
            .filter(|s| !s.is_empty())
    };
    let user = sub(&access)
        .or_else(|| v["id_token"].as_str().and_then(sub))
        .context("the Grok login names no user")?;
    let mut email = v["id_token"]
        .as_str()
        .and_then(jwt_claims)
        .and_then(|c| c["email"].as_str().map(str::to_string));
    if email.is_none() {
        email = grok_userinfo_email(http, ep, &access).await;
    }
    let expires_in = v["expires_in"]
        .as_i64()
        .filter(|n| *n > 0)
        .or_else(|| jwt_seconds_left(&access).filter(|n| *n > 0))
        .unwrap_or(6 * 3600);
    Ok(LoginTokens {
        provider: Provider::Grok,
        identity: user,
        email,
        plan: None,
        chatgpt_account_id: None,
        access_token: access,
        refresh_token: refresh,
        expires_at: Utc::now() + chrono::Duration::seconds(expires_in),
        id_token: v["id_token"].as_str().map(str::to_string),
    })
}

pub async fn muse_device_start(http: &reqwest::Client, ep: &Endpoints) -> Result<DeviceCode> {
    let url = format!("{}/oidc/device/authorization/", ep.meta_auth);
    device_code_start(http, &url, &[("client_id", MUSE_CLIENT_ID)], "Muse").await
}

pub async fn muse_device_poll(http: &reqwest::Client, ep: &Endpoints, device_code: &str) -> Result<DeviceToken> {
    let url = format!("{}/oidc/device/token/", ep.meta_auth);
    device_code_poll(http, &url, MUSE_CLIENT_ID, device_code).await
}

pub fn muse_mint(http: &reqwest::Client, ep: &Endpoints, oauth_token: &str) -> reqwest::RequestBuilder {
    http.post(format!("{}/muse-code/key", ep.meta_api))
        .bearer_auth(oauth_token)
        .header("x-api-version", "1.0.0")
        .json(&json!({ "onboard": false }))
}

fn retry_after_secs(h: &reqwest::header::HeaderMap) -> Option<u64> {
    h.get("retry-after")?.to_str().ok()?.trim().parse().ok()
}

async fn muse_key(http: &reqwest::Client, ep: &Endpoints, oauth_token: &str, wait: &mut u64) -> Result<Value> {
    let resp = muse_mint(http, ep, oauth_token).send().await?;
    let status = resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        *wait = retry_after_secs(resp.headers()).unwrap_or(0).max(*wait);
    }
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("Muse key request failed (HTTP {status}): {}", truncate(&text, 300));
    }
    serde_json::from_str(&text).context("parse Muse key response")
}

pub async fn muse_tokens(http: &reqwest::Client, ep: &Endpoints, v: &Value) -> Result<LoginTokens> {
    let oauth_token = v["access_token"].as_str().context("no access_token")?.to_string();
    let mut attempt = 0;
    let key = loop {
        attempt += 1;
        let mut wait = 2;
        match muse_key(http, ep, &oauth_token, &mut wait).await {
            Ok(key) => break key,
            Err(e) if attempt >= 3 || wait > 60 => return Err(e),
            Err(e) => tracing::warn!("Muse key request failed, trying again: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    };
    let api_key = key["api_key"]
        .as_str()
        .filter(|k| !k.is_empty())
        .context("no api_key")?
        .to_string();
    let email = key["user_email"]
        .as_str()
        .filter(|e| !e.is_empty())
        .context("the Muse key response names no user")?
        .to_string();
    Ok(LoginTokens {
        provider: Provider::Muse,
        identity: email.to_lowercase(),
        email: Some(email),
        plan: key["subs_tier_name"].as_str().map(str::to_string),
        chatgpt_account_id: None,
        access_token: api_key,
        refresh_token: oauth_token,
        expires_at: Utc::now() + chrono::Duration::seconds(MUSE_KEY_TTL_SECS),
        id_token: None,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    pub id_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RefreshOutcome {
    Ok(RefreshedTokens),
    Rejected(String),
    RetryAfter(Duration),
    NotSent(String),
    Unknown(String),
}

const MAX_RETRY_AFTER_SECS: u64 = 24 * 3600;

const TERMINAL_MARKERS: &[&str] = &[
    "invalid_grant",
    "refresh_token_reused",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "token_revoked",
    "invalid_client",
];

pub async fn refresh(
    http: &reqwest::Client,
    ep: &Endpoints,
    provider: Provider,
    refresh_token: &str,
) -> RefreshOutcome {
    let req = match provider {
        Provider::Claude => {
            let body = json!({
                "client_id": CLAUDE_CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "scope": CLAUDE_REFRESH_SCOPE,
            });
            claude_headers(http.post(&ep.claude_token)).body(body.to_string())
        }
        Provider::Codex => http
            .post(format!("{}/oauth/token", ep.openai_auth))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", CODEX_CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("scope", "openid profile email"),
            ]),
        Provider::Grok => http
            .post(format!("{}/oauth2/token", ep.xai_auth))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", GROK_CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ]),
        Provider::Muse => muse_mint(http, ep, refresh_token),
    };
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return RefreshOutcome::NotSent(e.to_string()),
        Err(e) => return RefreshOutcome::Unknown(format!("transport: {e}")),
    };
    let status = resp.status().as_u16();
    let retry_after = retry_after_secs(resp.headers());
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => return RefreshOutcome::Unknown(format!("read body: {e}")),
    };
    classify_refresh(provider, status, retry_after, &text)
}

pub fn classify_refresh(provider: Provider, status: u16, retry_after: Option<u64>, body: &str) -> RefreshOutcome {
    if provider == Provider::Muse {
        return classify_muse_mint(status, retry_after, body);
    }
    if status == 200 {
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            return RefreshOutcome::Unknown("undecodable 200 body".into());
        };
        let access = v["access_token"].as_str().filter(|s| !s.trim().is_empty());
        let expires_in = v["expires_in"]
            .as_i64()
            .or_else(|| access.and_then(jwt_seconds_left))
            .filter(|n| *n > 0);
        let refresh = v["refresh_token"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        let (Some(access), Some(expires_in)) = (access, expires_in) else {
            return RefreshOutcome::Unknown("200 body missing access_token or expires_in".into());
        };
        if provider == Provider::Codex && refresh.is_none() {
            return RefreshOutcome::Unknown("Codex 200 body has no refresh_token".into());
        }
        return RefreshOutcome::Ok(RefreshedTokens {
            access_token: access.to_string(),
            refresh_token: refresh,
            expires_in,
            id_token: v["id_token"].as_str().map(str::to_string),
        });
    }
    let lower = body.to_lowercase();
    if (status == 400 || status == 401) && TERMINAL_MARKERS.iter().any(|m| lower.contains(m)) {
        return RefreshOutcome::Rejected(truncate(body, 200));
    }
    if provider == Provider::Codex && status == 401 {
        return RefreshOutcome::Rejected(truncate(body, 200));
    }
    if matches!(provider, Provider::Claude | Provider::Grok) && status == 429 {
        return RefreshOutcome::RetryAfter(Duration::from_secs(retry_after.unwrap_or(30).min(MAX_RETRY_AFTER_SECS)));
    }
    RefreshOutcome::Unknown(format!("HTTP {status}: {}", truncate(body, 200)))
}

fn classify_muse_mint(status: u16, retry_after: Option<u64>, body: &str) -> RefreshOutcome {
    if status == 429 {
        return RefreshOutcome::RetryAfter(Duration::from_secs(retry_after.unwrap_or(0).min(MAX_RETRY_AFTER_SECS)));
    }
    if status == 401 {
        return RefreshOutcome::Rejected(truncate(body, 200));
    }
    let key = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["api_key"].as_str().filter(|k| !k.is_empty()).map(str::to_string));
    match key {
        Some(api_key) if (200..300).contains(&status) => RefreshOutcome::Ok(RefreshedTokens {
            access_token: api_key,
            refresh_token: None,
            expires_in: MUSE_KEY_TTL_SECS,
            id_token: None,
        }),
        _ => RefreshOutcome::Unknown(format!("HTTP {status}: {}", truncate(body, 200))),
    }
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut end = n;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pasted_codes() {
        assert_eq!(parse_claude_code("abc#xyz"), ("abc".into(), Some("xyz".into())));
        assert_eq!(parse_claude_code(" abc "), ("abc".into(), None));
        assert_eq!(
            parse_claude_code("http://localhost:54545/callback?code=c1&state=s1"),
            ("c1".into(), Some("s1".into()))
        );
    }

    #[test]
    fn codex_identity_reads_nested_claim() {
        let payload = json!({
            "email": "me@example.com",
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1", "chatgpt_plan_type": "pro"}
        });
        let tok = format!("x.{}.y", URL_SAFE_NO_PAD.encode(payload.to_string()));
        let id = codex_identity(&tok);
        assert_eq!(id.chatgpt_account_id.as_deref(), Some("acct-1"));
        assert_eq!(id.email.as_deref(), Some("me@example.com"));
        assert_eq!(id.plan_type.as_deref(), Some("pro"));
    }

    #[test]
    fn refresh_classification() {
        use Provider::*;
        let ok = r#"{"access_token":"a","refresh_token":"r","expires_in":3600}"#;
        assert!(matches!(classify_refresh(Claude, 200, None, ok), RefreshOutcome::Ok(_)));
        let no_rt = r#"{"access_token":"a","expires_in":3600}"#;
        match classify_refresh(Claude, 200, None, no_rt) {
            RefreshOutcome::Ok(t) => assert_eq!(t.refresh_token, None),
            o => panic!("{o:?}"),
        }
        assert!(matches!(
            classify_refresh(Codex, 200, None, no_rt),
            RefreshOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_refresh(Claude, 200, None, "nope"),
            RefreshOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_refresh(Claude, 400, None, r#"{"error":"invalid_grant"}"#),
            RefreshOutcome::Rejected(_)
        ));
        assert!(matches!(
            classify_refresh(Codex, 401, None, "{}"),
            RefreshOutcome::Rejected(_)
        ));
        assert_eq!(
            classify_refresh(Claude, 429, Some(7), ""),
            RefreshOutcome::RetryAfter(Duration::from_secs(7))
        );
        assert!(matches!(
            classify_refresh(Codex, 429, None, ""),
            RefreshOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_refresh(Claude, 503, None, "busy"),
            RefreshOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_refresh(Claude, 400, None, "bad request"),
            RefreshOutcome::Unknown(_)
        ));
    }
}
