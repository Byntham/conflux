mod common;

use common::{Harness, Hold, Reply};
use conflux::accounts::Provider;
use http::StatusCode;
use serde_json::{Value, json};

fn key(h: &Harness) -> String {
    format!("Bearer {}", h.app.management_key)
}

async fn post(h: &Harness, path: &str, body: Value) -> reqwest::Response {
    h.http
        .post(format!("{}/v0/management/{path}", h.base))
        .header("authorization", key(h))
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn rejects_a_missing_or_wrong_key() {
    let h = Harness::new().await;
    let r = h
        .http
        .get(format!("{}/v0/management/auth-files", h.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = h
        .http
        .get(format!("{}/v0/management/auth-files", h.base))
        .header("authorization", "Bearer nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_files_match_what_t3_decodes() {
    let h = Harness::new().await;
    let claude = h.add(Provider::Claude, "a").await;
    let codex = h.add(Provider::Codex, "c").await;
    let grok = h.add(Provider::Grok, "g").await;
    h.app
        .store
        .get(&claude)
        .unwrap()
        .update_settings(|s| s.enabled = false)
        .unwrap();
    let v: Value = h
        .http
        .get(format!("{}/v0/management/auth-files", h.base))
        .header("authorization", key(&h))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let packed = reqwest::Client::builder()
        .no_gzip()
        .build()
        .unwrap()
        .get(format!("{}/v0/management/auth-files", h.base))
        .header("authorization", key(&h))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(packed.headers()["content-encoding"], "gzip");
    let files = v["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    let g = files.iter().find(|f| f["id"] == grok.as_str()).unwrap();
    assert_eq!(g["provider"], "xai", "T3 reads Grok usage only for provider xai");
    let c = files.iter().find(|f| f["id"] == codex.as_str()).unwrap();
    assert_eq!(c["auth_index"], codex.as_str());
    assert_eq!(c["provider"], "codex");
    assert_eq!(c["id_token"]["chatgpt_account_id"], "acct-c");
    assert!(
        c["id_token"].get("plan_type").is_none(),
        "T3 rejects nulls in optional fields"
    );
    let a = files.iter().find(|f| f["id"] == claude.as_str()).unwrap();
    assert_eq!(a["provider"], "claude");
    assert_eq!(a["disabled"], true);
    assert!(a["auth_index"].is_string());
}

#[tokio::test]
async fn api_call_substitutes_the_token_and_wraps_status() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    h.reply("at-a", Reply::Json(429, vec![], json!({"limited": true}).to_string()));
    let r = post(
        &h,
        "api-call",
        json!({
            "auth_index": id,
            "method": "GET",
            "url": "https://api.anthropic.com/api/oauth/usage",
            "header": {"Authorization": "Bearer $TOKEN$", "anthropic-beta": "oauth-2025-04-20"}
        }),
    )
    .await;
    assert_eq!(r.status(), 200, "upstream status travels inside the envelope");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["status_code"], 429);
    assert!(v["body"].is_string());
    assert_eq!(
        serde_json::from_str::<Value>(v["body"].as_str().unwrap()).unwrap()["limited"],
        true
    );
    let hit = h.fake.hits.lock().unwrap().last().cloned().unwrap();
    assert_eq!(hit, ("/api/oauth/usage".to_string(), "at-a".to_string()));
}

#[tokio::test]
async fn api_call_refuses_other_urls_and_wrong_provider() {
    let h = Harness::new().await;
    let id = h.add(Provider::Claude, "a").await;
    let r = post(
        &h,
        "api-call",
        json!({"auth_index": id, "method": "GET", "url": "https://api.anthropic.com/v1/messages"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = post(
        &h,
        "api-call",
        json!({"auth_index": id, "method": "GET", "url": "https://chatgpt.com/backend-api/wham/usage"}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(h.hits_for("at-a"), 0);
}

#[tokio::test]
async fn consume_sends_the_body_with_the_token_replaced() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    let r = post(
        &h,
        "api-call",
        json!({
            "auth_index": id,
            "method": "POST",
            "url": CONSUME_URL,
            "header": {"Authorization": "Bearer $TOKEN$", "Content-Type": "application/json"},
            "data": "{\"credit_id\":\"x\"}"
        }),
    )
    .await;
    assert_eq!(r.status(), 200);
    let hits = h.fake.hits.lock().unwrap().clone();
    let consumed: Vec<_> = hits.iter().filter(|(path, _)| path == CONSUME).collect();
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].1, "at-c", "the token placeholder is replaced");
    assert_eq!(sent_to(&h, CONSUME)[0]["credit_id"], "x", "the body arrives as sent");
}

#[tokio::test]
async fn api_call_reads_grok_billing_with_the_grok_token() {
    let h = Harness::new().await;
    let id = h.add(Provider::Grok, "g").await;
    let r = post(
        &h,
        "api-call",
        json!({
            "auth_index": id,
            "method": "GET",
            "url": "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
            "header": {"Authorization": "Bearer $TOKEN$", "x-xai-token-auth": "xai-grok-cli"}
        }),
    )
    .await;
    assert_eq!(r.status(), 200);
    let hit = h.fake.hits.lock().unwrap().last().cloned().unwrap();
    assert_eq!(hit, ("/grok-api/billing".to_string(), "at-g".to_string()));
    let headers = h.fake.http_headers.lock().unwrap().last().cloned().unwrap();
    assert_eq!(headers["x-xai-token-auth"], "xai-grok-cli");
}

#[tokio::test]
async fn reset_quota_clears_cooldowns() {
    let h = Harness::new().await;
    let id = h.add(Provider::Codex, "c").await;
    cool(&h, &id);
    let r = post(&h, "reset-quota", json!({"auth_index": id})).await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["auth_index"], id.as_str());
    assert!(h.app.router.cooldowns(&id).is_empty());
    let r = post(&h, "reset-quota", json!({"auth_index": "missing"})).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

const ORG: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

fn cool(h: &Harness, id: &str) {
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    h.app.router.cool(id, conflux::router::ACCOUNT, until, "x");
    assert_eq!(h.app.router.cooldowns(id).len(), 1);
}

async fn owner(h: &Harness, path: &str, body: Value) -> (StatusCode, Value) {
    let r = h
        .http
        .post(format!("{}{path}", h.base))
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status(), r.json().await.unwrap())
}

fn sent_to(h: &Harness, path: &str) -> Vec<Value> {
    let sent = h.fake.sent.lock().unwrap();
    let to_path = sent.iter().filter(|(to, _)| to.split('?').next() == Some(path));
    to_path
        .map(|(_, body)| serde_json::from_str(body).unwrap_or(Value::Null))
        .collect()
}

fn grant(id: &str, label: &str, left: u64, usable: bool) -> Value {
    json!({"id": id, "label": label, "resets_total": 3, "resets_left": left, "ends_at": "2030-03-08T00:00:00Z",
           "clears": ["five_hour", "seven_day"], "paused": false, "usable_now": usable, "use_requires_limit": true,
           "percent_used": {}, "blocking": if usable { json!([]) } else { json!(["five_hour"]) },
           "type": "weekly", "gives_back_weekly": false, "unavailable_reason": null})
}

fn usage(grants: Vec<Value>) -> Reply {
    let body = json!({"five_hour": {"utilization": 100.0}, "seven_day": {"utilization": 40.0},
        "cedar_ember": {"eligible": true, "at_limit": true, "exhausted": ["five_hour"], "grants": grants,
                        "next_grant_id": null, "weekly_resets_at": null, "cooldown_until": null}});
    Reply::Json(200, vec![], body.to_string())
}

fn claim(result: &str) -> Reply {
    let body = json!({"result": result, "reason": null, "resets_left": null, "cleared": ["five_hour", "seven_day"]});
    Reply::Json(200, vec![], body.to_string())
}

fn credits(ids: &[(&str, &str)]) -> (Reply, Reply) {
    let windows = json!({"rate_limit": {"primary_window": {"used_percent": 100, "reset_at": 1900000000, "limit_window_seconds": 18000}},
                         "rate_limit_reset_credits": {"available_count": ids.len()}});
    let list: Vec<Value> = ids
        .iter()
        .map(|(id, expires)| {
            json!({"id": id, "reset_type": "codex_rate_limits", "status": "available", "granted_at": "2029-01-01T00:00:00Z",
                   "expires_at": expires, "title": "Full reset (Weekly + 5 hr)", "description": "Ready to redeem"})
        })
        .collect();
    (
        Reply::Json(200, vec![], windows.to_string()),
        Reply::Json(
            200,
            vec![],
            json!({"credits": list, "available_count": ids.len()}).to_string(),
        ),
    )
}

struct Account {
    id: String,
    token: String,
    path: String,
}

async fn claude(h: &Harness, name: &str) -> Account {
    let id = h.add_as(Provider::Claude, name, &format!("acct-{name}:{ORG}")).await;
    Account {
        path: format!("/conflux/api/accounts/{id}"),
        token: format!("at-{name}"),
        id,
    }
}

async fn codex(h: &Harness, name: &str) -> Account {
    let id = h.add(Provider::Codex, name).await;
    Account {
        path: format!("/conflux/api/accounts/{id}"),
        token: format!("at-{name}"),
        id,
    }
}

impl Account {
    async fn list(&self, h: &Harness, reply: Reply) -> Value {
        h.reply(&self.token, reply);
        let (status, v) = owner(h, &format!("{}/usage", self.path), json!({})).await;
        assert_eq!(status, 200, "{v}");
        v["usage"]["resets"].clone()
    }

    async fn spend(&self, h: &Harness, reset: &str) -> StatusCode {
        owner(h, &format!("{}/reset", self.path), json!({ "reset": reset }))
            .await
            .0
    }
}

fn claims(h: &Harness) -> Vec<Value> {
    sent_to(h, &format!("/api/organizations/{ORG}/reset_rate_limits"))
}

const CONSUME: &str = "/backend-api/wham/rate-limit-reset-credits/consume";
const CONSUME_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

#[tokio::test]
async fn limit_resets_are_listed_and_spent() {
    let h = Harness::new().await;
    let a = claude(&h, "a").await;
    let mut paused = grant("paused_1", "Weekly reset", 1, true);
    paused["paused"] = json!(true);
    let resets = a
        .list(
            &h,
            usage(vec![
                grant("weekly_1", "Weekly reset", 2, true),
                grant("fable_1", "Fable reset", 1, false),
                grant("spent_1", "Weekly reset", 0, true),
                grant("../x", "Weekly reset", 1, true),
                paused,
            ]),
        )
        .await;
    let ids: Vec<_> = resets.as_array().unwrap().iter().map(|r| r["id"].clone()).collect();
    assert_eq!(
        ids,
        ["weekly_1", "fable_1", "paused_1"],
        "spent grants and unsafe IDs are left out"
    );
    assert!(resets[0]["blocked"].is_null());
    assert!(
        resets[1]["blocked"].is_string() && resets[2]["blocked"].is_string(),
        "a grant that is paused or not usable now says why"
    );
    let polled = h.fake.sent.lock().unwrap()[0].0.clone();
    assert_eq!(polled, "/api/oauth/usage?cedar_ember=1&skip_spend=1");

    assert_eq!(a.spend(&h, "../x").await, StatusCode::BAD_REQUEST);
    assert!(claims(&h).is_empty(), "a reset the hub never listed is not sent");

    cool(&h, &a.id);
    h.reply(&a.token, claim("not_limited"));
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 2, true)]));
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::CONFLICT);
    assert_eq!(
        h.app.router.cooldowns(&a.id).len(),
        1,
        "an unused reset keeps the cooldown"
    );

    h.reply(&a.token, claim("reset"));
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 1, true)]));
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    h.app.router.cool(&a.id, "model:fable", until, "x");
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::OK);
    let scopes: Vec<_> = h.app.router.cooldowns(&a.id).into_iter().map(|c| c.scope).collect();
    assert_eq!(scopes, ["model:fable"], "a reset lifts only the account-wide cooldown");
    assert_eq!(
        h.app.usage.get(&a.id).resets[0].left,
        1,
        "the hub polls again after a reset"
    );
    let sent = claims(&h);
    assert_eq!(sent.len(), 2);
    assert_eq!(
        (&sent[1]["program"], &sent[1]["grant_id"]),
        (&json!("cedar_ember"), &json!("weekly_1"))
    );
    assert!(uuid::Uuid::parse_str(sent[1]["request_id"].as_str().unwrap()).is_ok());
    assert_ne!(
        sent[0]["request_id"], sent[1]["request_id"],
        "a settled attempt is not reused"
    );
    let headers = h.fake.http_headers.lock().unwrap().clone();
    assert_eq!(
        headers.iter().rev().nth(1).unwrap()["anthropic-beta"],
        "oauth-2025-04-20"
    );

    let d = codex(&h, "d").await;
    let (windows, list) = credits(&[
        ("credit-late", "2030-06-01T00:00:00Z"),
        ("credit-soon", "2030-02-01T00:00:00Z"),
    ]);
    h.reply(&d.token, windows.clone());
    h.reply(&d.token, Reply::Json(500, vec![], "{}".into()));
    let (status, v) = owner(&h, &format!("{}/usage", d.path), json!({})).await;
    assert_eq!(status, 200, "a failed credit list still saves the usage");
    assert_eq!(v["usage"]["resets_unread"], true, "unread credits are not zero credits");
    let rowless = json!({"credits": [{"id": "credit-soon", "title": "Full reset"}], "available_count": 1});
    h.reply(&d.token, windows.clone());
    h.reply(&d.token, Reply::Json(200, vec![], rowless.to_string()));
    let (_, v) = owner(&h, &format!("{}/usage", d.path), json!({})).await;
    assert_eq!(
        v["usage"]["resets_unread"], true,
        "a credit row without a status is not a full list"
    );
    h.reply(&d.token, windows.clone());
    let resets = d.list(&h, list.clone()).await;
    let ids: Vec<_> = resets.as_array().unwrap().iter().map(|r| r["id"].clone()).collect();
    assert_eq!(
        ids,
        ["credit-soon", "credit-late"],
        "each credit is its own reset, soonest first"
    );
    cool(&h, &d.id);
    h.reply(
        &d.token,
        Reply::Json(200, vec![], json!({"code": "reset", "windows_reset": 2}).to_string()),
    );
    assert_eq!(d.spend(&h, "credit-soon").await, StatusCode::OK);
    assert!(h.app.router.cooldowns(&d.id).is_empty());
    let consumed = &sent_to(&h, CONSUME)[0];
    assert_eq!(consumed["credit_id"], "credit-soon");
    assert!(uuid::Uuid::parse_str(consumed["redeem_request_id"].as_str().unwrap()).is_ok());

    let r = h
        .http
        .delete(format!("{}{}", h.base, a.path))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let again = claude(&h, "a").await;
    assert_eq!(again.id, a.id);
    assert!(
        h.app.usage.get(&a.id).resets.is_empty(),
        "an account added again does not inherit the removed one's resets"
    );

    let no_org = h.add(Provider::Claude, "b").await;
    h.reply("at-b", usage(vec![grant("weekly_1", "Weekly reset", 2, true)]));
    owner(&h, &format!("/conflux/api/accounts/{no_org}/usage"), json!({})).await;
    let (status, _) = owner(
        &h,
        &format!("/conflux/api/accounts/{no_org}/reset"),
        json!({"reset": "weekly_1"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an account with no known organization sends nothing"
    );
    assert_eq!(claims(&h).len(), 2);
}

fn attempt_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(attempt_files(&path));
        } else if entry.file_name().to_string_lossy().starts_with("spend-") {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn an_unconfirmed_spend_is_retried_with_the_same_request_id() {
    let h = Harness::new().await;
    let a = claude(&h, "a").await;
    let weekly = |left: u64| usage(vec![grant("weekly_1", "Weekly reset", left, true)]);
    let bad_gateway = || Reply::Json(502, vec![], "{}".into());
    a.list(&h, weekly(2)).await;
    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, weekly(2));
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::GATEWAY_TIMEOUT);
    assert!(
        h.app.usage.get(&a.id).resets[0].unconfirmed,
        "a poll with the same count lists the reset as unconfirmed"
    );

    let stale = json!({"reset": "weekly_1", "seen": {"left": 2, "unconfirmed": false}});
    let (status, _) = owner(&h, &format!("{}/reset", a.path), stale).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a click on a reset that changed since the owner looked sends nothing"
    );
    assert_eq!(claims(&h).len(), 1);

    h.reply(&a.token, claim("cooldown"));
    h.reply(&a.token, weekly(2));
    let retry = json!({"reset": "weekly_1", "seen": {"left": 2, "unconfirmed": true}});
    let (status, _) = owner(&h, &format!("{}/reset", a.path), retry.clone()).await;
    assert_eq!(
        status,
        StatusCode::GATEWAY_TIMEOUT,
        "a retry answered cooldown stays unconfirmed"
    );
    assert!(
        h.app.usage.get(&a.id).resets[0].unconfirmed,
        "a retry the provider does not count as used keeps the attempt"
    );
    let file = attempt_files(h.dir.path()).pop().unwrap();
    let kept = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let sent = claims(&h).len();
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::BAD_REQUEST,
        "a reset listed as not confirmed whose record is gone sends nothing"
    );
    assert_eq!(claims(&h).len(), sent);
    std::fs::write(&file, "{").unwrap();
    let r = h
        .http
        .delete(format!("{}{}", h.base, a.path))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "an unreadable record still blocks removal"
    );
    std::fs::write(&file, kept).unwrap();

    let r = h
        .http
        .delete(format!("{}{}", h.base, a.path))
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "an account with an unconfirmed attempt is not removed"
    );
    assert!(h.app.store.get(&a.id).is_some());
    let rowless = json!({"five_hour": {"utilization": 100.0}, "cedar_ember": {"eligible": true,
        "grants": [{"id": "weekly_1", "label": "Weekly reset"}]}});
    h.reply(&a.token, Reply::Json(200, vec![], rowless.to_string()));
    owner(&h, &format!("{}/usage", a.path), json!({})).await;
    assert_eq!(
        attempt_files(h.dir.path()).len(),
        1,
        "a grant row without a count settles nothing"
    );
    let idless = json!({"five_hour": {"utilization": 100.0}, "cedar_ember": {"eligible": true,
        "grants": [{"label": "Weekly reset", "resets_left": 2}, {"id": "", "resets_left": 2}]}});
    h.reply(&a.token, Reply::Json(200, vec![], idless.to_string()));
    owner(&h, &format!("{}/usage", a.path), json!({})).await;
    assert_eq!(
        attempt_files(h.dir.path()).len(),
        1,
        "a grant row without an ID settles nothing"
    );
    a.list(&h, weekly(2)).await;

    let restarted = conflux::app::App::new(
        conflux::config::Config::default(),
        &conflux::config::Paths::under(h.dir.path()),
        conflux::config::Endpoints::all_at(&h.fake_base),
    )
    .unwrap();
    let entry = restarted.store.get(&a.id).unwrap();
    h.reply(&a.token, weekly(2));
    restarted.usage.poll(&entry).await.unwrap();
    assert!(
        restarted.usage.get(&a.id).resets[0].unconfirmed,
        "a restarted hub reads the attempt from disk"
    );
    h.reply(&a.token, claim("already_used"));
    let retried = restarted.usage.spend_reset(&entry, "weekly_1", None, || true).await;
    assert!(
        retried.is_ok_and(|spent| spent.used),
        "the retry learns the first try used it"
    );
    let sent = claims(&h);
    assert_eq!(sent.len(), 3);
    assert!(
        sent.iter().all(|c| c["request_id"] == sent[0]["request_id"]),
        "every retry repeats the first request ID"
    );
    let resets = a.list(&h, weekly(1)).await;
    assert!(resets[0]["unconfirmed"].is_null(), "{resets}");

    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, weekly(1));
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::GATEWAY_TIMEOUT);
    h.reply(&a.token, Reply::Json(429, vec![], "{}".into()));
    h.reply(&a.token, weekly(1));
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::GATEWAY_TIMEOUT,
        "a refused retry stays unconfirmed"
    );
    cool(&h, &a.id);
    h.reply(&a.token, claim("cooldown"));
    h.reply(&a.token, usage(vec![]));
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::OK,
        "a retry answered cooldown counts as used once the count went down"
    );
    assert!(h.app.router.cooldowns(&a.id).is_empty());
    a.list(&h, weekly(1)).await;

    cool(&h, &a.id);
    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, usage(vec![]));
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::OK,
        "a usage check that no longer lists the reset reports it as used"
    );
    assert!(h.app.router.cooldowns(&a.id).is_empty());
    assert!(attempt_files(h.dir.path()).is_empty());

    let second = |left: u64| usage(vec![grant("weekly_2", "Weekly reset", left, true)]);
    a.list(&h, second(3)).await;
    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, second(3));
    assert_eq!(a.spend(&h, "weekly_2").await, StatusCode::GATEWAY_TIMEOUT);
    let file = attempt_files(h.dir.path()).pop().unwrap();
    let mut attempt: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let sent = claims(&h).len();
    std::fs::write(&file, "{").unwrap();
    assert_eq!(
        a.spend(&h, "weekly_2").await,
        StatusCode::BAD_REQUEST,
        "an attempt the hub cannot read sends nothing"
    );
    attempt["at"] = json!(chrono::Utc::now() - chrono::Duration::minutes(11));
    std::fs::write(&file, attempt.to_string()).unwrap();
    assert_eq!(
        a.spend(&h, "weekly_2").await,
        StatusCode::BAD_REQUEST,
        "an attempt older than 10 minutes is not repeated"
    );
    assert_eq!(claims(&h).len(), sent);
    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, second(3));
    assert_eq!(a.spend(&h, "weekly_2").await, StatusCode::GATEWAY_TIMEOUT);
    assert_ne!(
        claims(&h).last().unwrap()["request_id"],
        attempt["request_id"],
        "after that, using the reset is a new request"
    );
    let resets = a.list(&h, second(2)).await;
    assert!(
        resets[0]["unconfirmed"].is_null(),
        "a lower count settles the attempt: {resets}"
    );
    assert!(attempt_files(h.dir.path()).is_empty());

    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, second(2));
    assert_eq!(a.spend(&h, "weekly_2").await, StatusCode::GATEWAY_TIMEOUT);
    let partial = json!({"five_hour": {"utilization": 100.0}, "cedar_ember": {"eligible": true}});
    h.reply(&a.token, Reply::Json(200, vec![], partial.to_string()));
    owner(&h, &format!("{}/usage", a.path), json!({})).await;
    assert_eq!(
        attempt_files(h.dir.path()).len(),
        1,
        "an answer without a grant list settles nothing"
    );
    a.list(&h, second(2)).await;
    let hold = Hold::default();
    h.reply(&a.token, Reply::Held(hold.clone(), Box::new(bad_gateway())));
    h.reply(&a.token, second(2));
    let url = format!("{}{}/reset", h.base, a.path);
    let late = tokio::spawn(h.http.post(url).json(&json!({"reset": "weekly_2"})).send());
    hold.reached().await;
    let file = attempt_files(h.dir.path()).pop().unwrap();
    let mut attempt: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    attempt["at"] = json!(chrono::Utc::now() - chrono::Duration::minutes(11));
    std::fs::write(&file, attempt.to_string()).unwrap();
    hold.let_go();
    assert_eq!(
        late.await.unwrap().unwrap().status(),
        StatusCode::GATEWAY_TIMEOUT,
        "an attempt that only aged out during the retry is not reported as used"
    );
    a.list(&h, second(2)).await;
    h.reply(&a.token, bad_gateway());
    h.reply(&a.token, second(2));
    assert_eq!(a.spend(&h, "weekly_2").await, StatusCode::GATEWAY_TIMEOUT);
    let hold = Hold::default();
    h.reply(&a.token, Reply::Held(hold.clone(), Box::new(bad_gateway())));
    h.reply(&a.token, Reply::Json(200, vec![], partial.to_string()));
    let url = format!("{}{}/reset", h.base, a.path);
    let late = tokio::spawn(h.http.post(url).json(&json!({"reset": "weekly_2"})).send());
    hold.reached().await;
    let file = attempt_files(h.dir.path()).pop().unwrap();
    let mut attempt: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    attempt["at"] = json!(chrono::Utc::now() - chrono::Duration::minutes(11));
    std::fs::write(&file, attempt.to_string()).unwrap();
    hold.let_go();
    assert_eq!(
        late.await.unwrap().unwrap().status(),
        StatusCode::GATEWAY_TIMEOUT,
        "a follow-up answer without a grant list is no evidence of use"
    );

    let d = codex(&h, "d").await;
    let (windows, list) = credits(&[("credit-1", "2030-02-01T00:00:00Z")]);
    h.reply(&d.token, windows.clone());
    d.list(&h, list.clone()).await;
    let redeemed = || {
        Reply::Json(
            200,
            vec![],
            json!({"code": "already_redeemed", "windows_reset": 0}).to_string(),
        )
    };
    h.reply(&d.token, redeemed());
    h.reply(&d.token, windows.clone());
    h.reply(&d.token, list.clone());
    assert_eq!(
        d.spend(&h, "credit-1").await,
        StatusCode::CONFLICT,
        "on a first try, already_redeemed means something else used the credit"
    );
    h.reply(&d.token, Reply::Json(504, vec![], "{}".into()));
    h.reply(&d.token, windows.clone());
    h.reply(&d.token, list.clone());
    assert_eq!(d.spend(&h, "credit-1").await, StatusCode::GATEWAY_TIMEOUT);
    h.reply(&d.token, redeemed());
    assert_eq!(
        d.spend(&h, "credit-1").await,
        StatusCode::OK,
        "on a retry, already_redeemed means this request used it"
    );
    let consumed = sent_to(&h, CONSUME);
    assert_eq!(consumed[1]["redeem_request_id"], consumed[2]["redeem_request_id"]);
    assert_ne!(consumed[0]["redeem_request_id"], consumed[1]["redeem_request_id"]);
}

#[tokio::test]
async fn spends_on_one_account_take_turns() {
    let h = Harness::new().await;
    let a = claude(&h, "a").await;
    a.list(&h, usage(vec![grant("weekly_1", "Weekly reset", 4, true)]))
        .await;

    let hold = Hold::default();
    h.reply(&a.token, Reply::Held(hold.clone(), Box::new(claim("reset"))));
    let url = format!("{}{}/reset", h.base, a.path);
    let first = tokio::spawn(h.http.post(url).json(&json!({"reset": "weekly_1"})).send());
    hold.reached().await;
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::CONFLICT,
        "one spend per account at a time"
    );
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 4, true)]));
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 3, true)]));
    let usage_app = h.app.clone();
    let entry = h.app.store.get(&a.id).unwrap();
    let during = tokio::spawn(async move { usage_app.usage.poll(&entry).await });
    hold.let_go();
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
    assert!(
        during.await.unwrap().is_err(),
        "a poll that overlaps a spend is dropped"
    );
    assert_eq!(claims(&h).len(), 1);

    let hold = Hold::default();
    h.reply(
        &a.token,
        Reply::Held(
            hold.clone(),
            Box::new(usage(vec![grant("weekly_1", "Weekly reset", 3, true)])),
        ),
    );
    let usage_app = h.app.clone();
    let entry = h.app.store.get(&a.id).unwrap();
    let early = tokio::spawn(async move { usage_app.usage.poll(&entry).await });
    hold.reached().await;
    h.reply(&a.token, claim("reset"));
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 2, true)]));
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::OK);
    hold.let_go();
    assert!(
        early.await.unwrap().is_err(),
        "a poll that started before a spend is dropped"
    );
    assert_eq!(h.app.usage.get(&a.id).resets[0].left, 2);

    let hold = Hold::default();
    h.reply(&a.token, claim("reset"));
    h.reply(
        &a.token,
        Reply::Held(
            hold.clone(),
            Box::new(usage(vec![grant("weekly_1", "Weekly reset", 1, true)])),
        ),
    );
    let url = format!("{}{}/reset", h.base, a.path);
    let used = tokio::spawn(h.http.post(url).json(&json!({"reset": "weekly_1"})).send());
    hold.reached().await;
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::BAD_REQUEST,
        "a used reset is not offered again until the hub has read the new count"
    );
    hold.let_go();
    assert_eq!(used.await.unwrap().unwrap().status(), StatusCode::OK);
    assert_eq!(claims(&h).len(), 3);

    h.app.usage.set_paused(true);
    assert_eq!(
        a.spend(&h, "weekly_1").await,
        StatusCode::BAD_REQUEST,
        "no spend during a handoff"
    );
    h.reply(&a.token, usage(vec![]));
    assert!(
        h.app.usage.poll(&h.app.store.get(&a.id).unwrap()).await.is_err(),
        "a poll during a handoff saves nothing"
    );
    assert_eq!(h.app.usage.get(&a.id).resets.len(), 1);
    h.app.usage.set_paused(false);
    h.reply(
        &a.token,
        Reply::Json(307, vec![("location", "/elsewhere".into())], "{}".into()),
    );
    h.reply(&a.token, usage(vec![grant("weekly_1", "Weekly reset", 1, true)]));
    assert_eq!(a.spend(&h, "weekly_1").await, StatusCode::GATEWAY_TIMEOUT);
    assert!(sent_to(&h, "/elsewhere").is_empty(), "a spend never follows a redirect");
    assert_eq!(claims(&h).len(), 4);

    let d = codex(&h, "d").await;
    let (windows, list) = credits(&[("credit-1", "2030-02-01T00:00:00Z")]);
    h.reply(&d.token, windows);
    d.list(&h, list).await;
    let hold = Hold::default();
    let reset = Reply::Json(200, vec![], json!({"code": "reset", "windows_reset": 2}).to_string());
    h.reply(&d.token, Reply::Held(hold.clone(), Box::new(reset.clone())));
    let url = format!("{}{}/reset", h.base, d.path);
    let spend = tokio::spawn(h.http.post(url).json(&json!({"reset": "credit-1"})).send());
    hold.reached().await;
    let consume = json!({
        "auth_index": d.id, "method": "POST",
        "url": CONSUME_URL,
        "header": {"Authorization": "Bearer $TOKEN$"}, "data": "{\"credit_id\":\"credit-1\"}"
    });
    let r = post(&h, "api-call", consume.clone()).await;
    assert_eq!(r.status(), StatusCode::CONFLICT, "T3 Code's consume waits its turn too");
    hold.let_go();
    spend.await.unwrap().unwrap();
    let (windows, list) = credits(&[("credit-1", "2030-02-01T00:00:00Z")]);
    h.reply(&d.token, windows);
    d.list(&h, list).await;
    h.app.usage.set_paused(true);
    let r = post(&h, "api-call", consume.clone()).await;
    assert_eq!(
        r.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "T3 Code's consume is refused during a handoff too"
    );
    h.app.usage.set_paused(false);
    h.reply(&d.token, reset);
    let r = post(&h, "api-call", consume).await;
    assert_eq!(r.status(), 200);
    assert!(
        h.app.usage.get(&d.id).resets.is_empty(),
        "a consume from T3 Code forgets the listed credits"
    );
    assert_eq!(sent_to(&h, CONSUME).len(), 2);
}
