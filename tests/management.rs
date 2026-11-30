mod common;

use common::{Harness, Reply};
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
            "url": "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
            "header": {"Authorization": "Bearer $TOKEN$", "Content-Type": "application/json"},
            "data": "{\"credit_id\":\"x\"}"
        }),
    )
    .await;
    assert_eq!(r.status(), 200);
    let hit = h.fake.hits.lock().unwrap().last().cloned().unwrap();
    assert_eq!(hit.0, "/backend-api/wham/rate-limit-reset-credits/consume");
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

async fn use_weekly_reset(http: reqwest::Client, url: String) -> StatusCode {
    let body = json!({"reset": "weekly_2"});
    http.post(url).json(&body).send().await.unwrap().status()
}

fn sent_to(h: &Harness, path: &str) -> Vec<(String, Value)> {
    let sent = h.fake.sent.lock().unwrap();
    let to_path = sent.iter().filter(|(to, _)| to.split('?').next() == Some(path));
    to_path
        .map(|(to, body)| (to.clone(), serde_json::from_str(body).unwrap_or(Value::Null)))
        .collect()
}

#[tokio::test]
async fn resets_clear_cooldowns() {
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

    let org = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    let claude = h.add_as(Provider::Claude, "a", &format!("acct-a:{org}")).await;
    let grant = |id: &str, label: &str, left: u64, usable: bool| {
        json!({"id": id, "label": label, "resets_total": 2, "resets_left": left, "ends_at": "2030-03-08T00:00:00Z",
               "clears": ["five_hour", "seven_day"], "paused": false, "usable_now": usable, "use_requires_limit": true,
               "percent_used": {}, "blocking": if usable { json!([]) } else { json!(["five_hour"]) },
               "type": "weekly", "gives_back_weekly": false, "unavailable_reason": null})
    };
    let usage = |grants: Vec<Value>| {
        let body = json!({"five_hour": {"utilization": 100.0}, "seven_day": {"utilization": 40.0},
            "cedar_ember": {"eligible": true, "at_limit": true, "exhausted": ["five_hour"], "grants": grants,
                            "next_grant_id": "weekly_1", "weekly_resets_at": null, "cooldown_until": null}});
        Reply::Json(200, vec![], body.to_string())
    };
    h.reply(
        "at-a",
        usage(vec![
            grant("weekly_1", "Weekly reset", 2, true),
            grant("fable_1", "Fable reset", 1, false),
            grant("spent_1", "Weekly reset", 0, true),
            grant("../x", "Weekly reset", 1, true),
        ]),
    );
    let accounts = format!("/conflux/api/accounts/{claude}");
    let (status, v) = owner(&h, &format!("{accounts}/usage"), json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(
        v["usage"]["resets"],
        json!([
            {"id": "weekly_1", "label": "Weekly reset", "left": 2, "expires_at": "2030-03-08T00:00:00Z", "blocked": null},
            {"id": "fable_1", "label": "Fable reset", "left": 1, "expires_at": "2030-03-08T00:00:00Z",
             "blocked": "blocked while the 5-hour limit is reached"}
        ]),
        "spent grants and IDs Anthropic would refuse are left out"
    );
    assert_eq!(
        sent_to(&h, "/api/oauth/usage")[0].0,
        "/api/oauth/usage?cedar_ember=1&skip_spend=1"
    );

    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "../x"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let claims = format!("/api/organizations/{org}/reset_rate_limits");
    assert!(
        sent_to(&h, &claims).is_empty(),
        "a reset the hub never listed is not sent"
    );

    cool(&h, &claude);
    h.reply(
        "at-a",
        Reply::Json(
            200,
            vec![],
            json!({"result": "not_limited", "reason": "not_limited", "resets_left": 2, "cleared": []}).to_string(),
        ),
    );
    h.reply("at-a", usage(vec![grant("weekly_1", "Weekly reset", 2, true)]));
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_1"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("not at a limit"), "{v}");
    assert_eq!(
        h.app.router.cooldowns(&claude).len(),
        1,
        "an unused reset keeps the cooldown"
    );

    h.reply(
        "at-a",
        Reply::Json(
            200,
            vec![],
            json!({"result": "reset", "reason": null, "resets_left": 1, "cleared": ["five_hour", "seven_day"]})
                .to_string(),
        ),
    );
    h.reply("at-a", usage(vec![grant("weekly_1", "Weekly reset", 1, true)]));
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    h.app.router.cool(&claude, "model:fable", until, "x");
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_1"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        v["message"],
        "Used the Weekly reset. It cleared the 5-hour limit and weekly limit. 1 left."
    );
    assert_eq!(
        v["account"]["usage"]["resets"][0]["left"], 1,
        "the hub polls again after a reset"
    );
    let cooling: Vec<_> = h.app.router.cooldowns(&claude).into_iter().map(|c| c.scope).collect();
    assert_eq!(cooling, ["model:fable"], "a reset lifts only the account-wide cooldown");
    let sent = sent_to(&h, &claims);
    assert_eq!(sent.len(), 2);
    let (first, second) = (&sent[0].1, &sent[1].1);
    assert_eq!(
        (&first["program"], &first["grant_id"]),
        (&json!("cedar_ember"), &json!("weekly_1"))
    );
    let request_id = second["request_id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(request_id).is_ok());
    assert_ne!(first["request_id"], second["request_id"], "each use is a new request");
    let headers = h.fake.http_headers.lock().unwrap().clone();
    let claim = headers.iter().rev().nth(1).unwrap();
    assert_eq!(claim["anthropic-beta"], "oauth-2025-04-20");

    let slow = |reply: Reply| Reply::Delayed(std::time::Duration::from_millis(400), Box::new(reply));
    h.reply("at-a", slow(usage(vec![grant("weekly_1", "Weekly reset", 1, true)])));
    let entry = h.app.store.get(&claude).unwrap();
    let usage_app = h.app.clone();
    let early_poll = tokio::spawn(async move { usage_app.usage.poll(&entry).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let unsettled = json!({"result": "unavailable", "reason": "reset_unconfirmed", "resets_left": null, "cleared": []});
    h.reply("at-a", Reply::Json(200, vec![], unsettled.to_string()));
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_1"})).await;
    assert_eq!(
        status,
        StatusCode::GATEWAY_TIMEOUT,
        "Anthropic may still settle an unavailable claim: {v}"
    );
    assert!(v["error"].as_str().unwrap().contains("which had 1 left"), "{v}");
    assert!(
        early_poll.await.unwrap().is_err(),
        "a poll that started before the spend is dropped"
    );
    let (status, _) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_1"})).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unconfirmed reset is not offered again until a poll succeeds"
    );
    assert_eq!(sent_to(&h, &claims).len(), 3);
    h.reply("at-a", usage(vec![grant("weekly_1", "Weekly reset", 1, true)]));
    let (_, v) = owner(&h, &format!("{accounts}/usage"), json!({})).await;
    assert!(
        v["usage"]["resets"].is_null(),
        "a poll with the same count still hides a reset that may be settling: {v}"
    );

    h.reply("at-a", usage(vec![grant("weekly_2", "Weekly reset", 1, true)]));
    owner(&h, &format!("{accounts}/usage"), json!({})).await;
    h.reply("at-a", slow(Reply::Json(502, vec![], "{}".into())));
    let first = tokio::spawn(use_weekly_reset(h.http.clone(), format!("{}{accounts}/reset", h.base)));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_2"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "one reset per account at a time: {v}");
    h.reply("at-a", usage(vec![grant("weekly_2", "Weekly reset", 1, true)]));
    assert!(
        h.app.usage.poll(&h.app.store.get(&claude).unwrap()).await.is_err(),
        "a poll that ends while a spend runs is dropped"
    );
    assert_eq!(first.await.unwrap(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(sent_to(&h, &claims).len(), 4);

    h.reply("at-a", usage(vec![grant("weekly_3", "Weekly reset", 1, true)]));
    owner(&h, &format!("{accounts}/usage"), json!({})).await;
    h.app.usage.set_paused(true);
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_3"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no spend during a handoff: {v}");
    assert_eq!(sent_to(&h, &claims).len(), 4);
    h.app.usage.set_paused(false);
    h.reply(
        "at-a",
        Reply::Json(307, vec![("location", claims.clone())], "{}".into()),
    );
    let (status, _) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "weekly_3"})).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        sent_to(&h, &claims).len(),
        5,
        "a redirect does not send the spend again"
    );

    let codex = h.add(Provider::Codex, "d").await;
    let credit = |id: &str, expires: &str| {
        json!({"id": id, "reset_type": "codex_rate_limits", "status": "available", "granted_at": "2029-01-01T00:00:00Z",
               "expires_at": expires, "title": "Full reset (Weekly + 5 hr)", "description": "Ready to redeem"})
    };
    let windows = json!({"rate_limit": {"primary_window": {"used_percent": 100, "reset_at": 1900000000, "limit_window_seconds": 18000}},
                         "rate_limit_reset_credits": {"available_count": 2}});
    h.reply("at-d", Reply::Json(200, vec![], windows.to_string()));
    let credits = json!({"credits": [credit("credit-late", "2030-06-01T00:00:00Z"), credit("credit-soon", "2030-02-01T00:00:00Z"),
                                     {"id": "credit-used", "reset_type": "codex_rate_limits", "status": "redeemed", "granted_at": "2029-01-01T00:00:00Z"}],
                         "available_count": 2});
    h.reply("at-d", Reply::Json(500, vec![], "{}".into()));
    let accounts = format!("/conflux/api/accounts/{codex}");
    let (status, v) = owner(&h, &format!("{accounts}/usage"), json!({})).await;
    assert_eq!(status, 200, "a failed credit list still saves the usage");
    assert_eq!(v["usage"]["resets_unread"], true, "unread credits are not zero credits");
    h.reply("at-d", Reply::Json(200, vec![], windows.to_string()));
    h.reply("at-d", Reply::Json(200, vec![], credits.to_string()));
    let (_, v) = owner(&h, &format!("{accounts}/usage"), json!({})).await;
    assert_eq!(
        v["usage"]["resets"],
        json!([{"id": "credit-soon", "label": "Full reset (Weekly + 5 hr)", "left": 2,
                "expires_at": "2030-02-01T00:00:00Z", "blocked": null}]),
        "credits with the same title count together, and the one that expires first is used first"
    );
    cool(&h, &codex);
    h.reply(
        "at-d",
        Reply::Json(200, vec![], json!({"code": "reset", "windows_reset": 2}).to_string()),
    );
    let (status, v) = owner(&h, &format!("{accounts}/reset"), json!({"reset": "credit-soon"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        v["message"],
        "Used the Full reset (Weekly + 5 hr). It reset 2 usage limits."
    );
    assert!(h.app.router.cooldowns(&codex).is_empty());
    let consumed = &sent_to(&h, "/backend-api/wham/rate-limit-reset-credits/consume")[0].1;
    assert_eq!(consumed["credit_id"], "credit-soon");
    assert!(uuid::Uuid::parse_str(consumed["redeem_request_id"].as_str().unwrap()).is_ok());

    let unknown_org = h.add(Provider::Claude, "b").await;
    h.reply("at-b", usage(vec![grant("weekly_1", "Weekly reset", 2, true)]));
    owner(&h, &format!("/conflux/api/accounts/{unknown_org}/usage"), json!({})).await;
    let (status, v) = owner(
        &h,
        &format!("/conflux/api/accounts/{unknown_org}/reset"),
        json!({"reset": "weekly_1"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("organization"), "{v}");
}
