mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DurationRound, TimeDelta, Timelike, Utc};
use common::{Harness, Reply, fake_tailscale};
use conflux::accounts::Provider;
use conflux::requests::{RequestRecord, TokenUsage};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const PROVIDERS: [Provider; 4] = [Provider::Claude, Provider::Codex, Provider::Grok, Provider::Muse];
const MACHINES: [&str; 3] = ["studio", "laptop", "build-box"];
const RESET: i64 = 1_893_456_000;
const GREW: &str = "src/dashboard.html grew, and every browser downloads it again after an update.";

#[derive(Default)]
struct Limits(Vec<(&'static str, usize, usize, String)>);

impl Limits {
    fn check(&mut self, action: &'static str, observed: usize, limit: usize, broken_by: impl Into<String>) {
        self.0.push((action, observed, limit, broken_by.into()));
    }

    fn finish(self) {
        let mut table = String::from("| Action | Observed | Limit |\n|---|---:|---:|\n");
        for (action, observed, limit, _) in &self.0 {
            println!("{action:<62} {observed:>9} {limit:>9}");
            table += &format!("| {action} | {observed} | {limit} |\n");
        }
        if cfg!(target_os = "linux")
            && let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY")
            && let Ok(mut summary) = std::fs::OpenOptions::new().append(true).open(path)
        {
            let _ = writeln!(summary, "### Traffic limits\n\n{table}");
        }
        let broken: Vec<_> = self
            .0
            .iter()
            .filter(|(_, observed, limit, _)| observed > limit)
            .map(|(action, observed, limit, why)| format!("{action} is {observed}, limit {limit}. {why}"))
            .collect();
        assert!(broken.is_empty(), "{}", broken.join("\n"));
    }
}

fn request(h: &Harness, provider: Provider) -> reqwest::RequestBuilder {
    let post = |path: &str, agent: &str| {
        h.http
            .post(format!("{}{path}", h.base))
            .header("user-agent", agent)
            .header("authorization", "Bearer conflux")
    };
    let token = format!("at-{}-1", provider.as_str());
    let quota = |headers: &[(&'static str, &str)]| {
        let headers = headers.iter().map(|(k, v)| (*k, v.to_string())).collect();
        h.reply(&token, Reply::Json(200, headers, "{}".into()));
    };
    match provider {
        Provider::Claude => {
            quota(&[
                ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
                ("anthropic-ratelimit-unified-5h-reset", &RESET.to_string()),
            ]);
            h.claude(json!({"model": "claude-sonnet-5-5"}))
        }
        Provider::Codex => {
            quota(&[
                ("x-codex-primary-used-percent", "33"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-after-seconds", "100"),
            ]);
            post("/v1/responses", "codex_cli_rs/0.200.0").json(&json!({"model": "gpt-6.1-sol"}))
        }
        Provider::Grok => post("/grok/v1/responses", "grok-shell/1.0.88 (linux; x86_64)")
            .header("x-grok-session-id", "s1")
            .json(&json!({"model": "grok-4.7", "stream": true})),
        Provider::Muse => {
            let usage = json!({"type": "response.subscription_usage", "subscription": {
                "window": {"used_percent": 30, "resets_at": RESET, "window_duration_mins": 300}}});
            let sse = format!("event: response.subscription_usage\ndata: {usage}\n\n");
            h.reply(
                &token,
                Reply::Raw(vec![("content-type", "text/event-stream".into())], sse.into_bytes()),
            );
            post(
                "/muse/v1/responses",
                "muse-build/1.4.23 (non-interactive; linux-x86_64)",
            )
            .header("x-tbh-session-id", "s1")
            .json(&json!({"model": "muse-wonder-1.0", "stream": true}))
        }
    }
}

async fn get(h: &Harness, path: &str, seen: &str) -> reqwest::Response {
    let r = h.http.get(format!("{}{path}", h.base)).header("if-none-match", seen);
    r.send().await.unwrap()
}

async fn text(h: &Harness, path: &str) -> String {
    get(h, path, "").await.text().await.unwrap()
}

async fn tag(h: &Harness) -> http::HeaderValue {
    get(h, "/conflux/api/dashboard", "").await.headers()["etag"].clone()
}

#[tokio::test]
async fn the_hub_sends_its_clients_no_more_than_the_limits() {
    let status = Arc::new(Mutex::new(json!({ "Self": { "UserID": 1 } })));
    let tailscale = fake_tailscale(status, Arc::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h = Harness::on_tailnet(listener, tailscale, "false").await;
    let mut ids = BTreeMap::new();
    for provider in PROVIDERS {
        for n in 1..=2 {
            ids.insert(
                (provider.as_str(), n),
                h.add(provider, &format!("{}-{n}", provider.as_str())).await,
            );
        }
        let spare = format!("{}/conflux/api/accounts/{}", h.base, ids[&(provider.as_str(), 2)]);
        let disabled = h.http.patch(spare).json(&json!({"enabled": false})).send();
        assert_eq!(disabled.await.unwrap().status(), 200);
    }
    let latest = Utc::now().duration_trunc(TimeDelta::minutes(15)).unwrap();
    let samples: Vec<_> = (0..672)
        .rev()
        .map(|k| json!({"at": latest - TimeDelta::minutes(15 * k), "used": {"five_hour": (k * 7 % 100) as f64, "seven_day": (k / 7) as f64}}))
        .collect();
    let history: BTreeMap<_, _> = ids.values().map(|id| (id, &samples)).collect();
    let reset = |id: &str, label: &str, blocked: Value| json!({"id": id, "label": label, "left": 1, "expires_at": "2030-03-08T00:00:00Z", "blocked": blocked});
    let resets = BTreeMap::from([
        (
            &ids[&("claude", 1)],
            vec![
                reset("weekly_1", "Weekly reset", Value::Null),
                reset(
                    "fable_1",
                    "Fable reset",
                    json!("usable only once the account reaches a limit it clears"),
                ),
            ],
        ),
        (
            &ids[&("codex", 1)],
            vec![
                reset("credit-0001", "Full reset (Weekly + 5 hr)", Value::Null),
                reset("credit-0002", "Full reset (Weekly + 5 hr)", Value::Null),
            ],
        ),
    ]);
    let snaps: BTreeMap<_, _> = resets
        .iter()
        .map(|(id, resets)| (id, json!({"windows": [], "overage_in_use": false, "resets": resets})))
        .collect();
    h.app.usage.import(&json!({ "history": history, "snaps": snaps }));

    let report = |name: &str| {
        let report = json!({"hostname": name, "version": conflux::update::CURRENT,
            "routing": true, "update": null, "has_battery": false, "ask": null});
        Message::Text(report.to_string().into())
    };
    let mut machines = Vec::new();
    for name in MACHINES {
        let url = format!("ws://127.0.0.1:{}/conflux/control", h.port);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        socket.send(report(name)).await.unwrap();
        machines.push(socket);
    }
    let mut req = format!("ws://127.0.0.1:{}/v1/responses", h.port)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", "codex_cli_rs/0.200.0".parse().unwrap());
    let (mut codex, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let turn = json!({"type": "response.create", "model": "gpt-6.1-sol", "input": []}).to_string();
    let mut tags = Vec::new();
    while h.app.machines.list().len() < MACHINES.len() || Utc::now().second() > 45 {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for round in 0..4 {
        if round == 1 {
            tags = vec![tag(&h).await];
        }
        for provider in PROVIDERS {
            let r = request(&h, provider).send().await.unwrap();
            assert_eq!(r.status(), 200, "{provider:?}");
            r.bytes().await.unwrap();
            tags.push(tag(&h).await);
        }
        codex.send(Message::Text(turn.clone().into())).await.unwrap();
        while let Some(Ok(frame)) = codex.next().await {
            if frame.to_text().unwrap_or("").contains("response.completed") {
                break;
            }
        }
        for (socket, name) in machines.iter_mut().zip(MACHINES) {
            socket.send(report(name)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        tags.push(tag(&h).await);
    }
    let mut limits = Limits::default();
    limits.check(
        "dashboard tag changes over 15 requests and 9 reports that keep quota",
        tags.windows(2).filter(|pair| pair[0] != pair[1]).count(),
        0,
        "A field that changes on every request or report, such as a timestamp below the minute, turns every 304 into a full answer.",
    );
    let idle = get(&h, "/conflux/api/dashboard", tags.last().unwrap().to_str().unwrap()).await;
    let missed = usize::from(idle.status() != 304);
    limits.check(
        "idle dashboard polls answered in full",
        missed,
        0,
        "A poll with the current tag gets a 304.",
    );
    let idle_bytes = idle.headers().iter().map(|(k, v)| k.as_str().len() + v.len() + 4).sum();
    limits.check(
        "idle dashboard poll, header bytes",
        idle_bytes,
        110,
        "A header added to every answer costs every idle poll.",
    );

    let at = Utc::now().duration_trunc(TimeDelta::seconds(1)).unwrap() + TimeDelta::nanoseconds(123_456_789);
    for i in 0..500u64 {
        let provider = PROVIDERS[i as usize % 4];
        h.app.requests.add(RequestRecord {
            id: 0,
            at: at - TimeDelta::seconds(7 * (500 - i as i64)),
            machine: MACHINES[i as usize % 3].into(),
            provider,
            account: ids[&(provider.as_str(), 1)].clone(),
            email: Some(format!("{}-1@example.com", provider.as_str())),
            model: Some(["claude-sonnet-5-5", "gpt-6.1-sol", "grok-4.7", "muse-wonder-1.0"][i as usize % 4].into()),
            session: Some(format!("{i:08x}-4d2a-9c1e-5b7f-{:012x}", i * 7919)),
            transport: if i % 3 == 0 { "ws" } else { "http" }.into(),
            status: if i % 50 == 0 { 429 } else { 200 },
            latency_ms: 1000 + i * 37 % 9000,
            usage: TokenUsage {
                input: 1200 + i * 13,
                cache_read: 40_000 + i * 97,
                cache_write: 2000,
                output: 300 + i,
                ..Default::default()
            },
            streaming: false,
            revision: 0,
        });
    }
    let dashboard = text(&h, "/conflux/api/dashboard").await;
    limits.check(
        "dashboard full answer, decoded bytes",
        dashboard.len(),
        5600,
        "Every poller downloads it again whenever the tag changes.",
    );
    let log = text(&h, "/conflux/api/dashboard/requests").await;
    let full = log.len();
    let cursor = serde_json::from_str::<Value>(&log).unwrap()["cursor"].clone();
    limits.check(
        "request log, 500 rows, decoded bytes",
        full,
        220_000,
        "A new field on each row costs 500 times its size.",
    );
    let r = h.claude(json!({"model": "claude-sonnet-5-5"})).send().await.unwrap();
    r.bytes().await.unwrap();
    let since = text(
        &h,
        &format!("/conflux/api/dashboard/requests?after={}", cursor.as_str().unwrap()),
    )
    .await;
    let rows = serde_json::from_str::<Value>(&since).unwrap()["requests"]
        .as_array()
        .unwrap()
        .len();
    let since = since.len();
    let without = format!("Without the `after` cursor it is about {full} bytes.");
    limits.check("request log after one new row, rows", rows, 1, without.clone());
    limits.check("request log after one new row, decoded bytes", since, 4800, without);
    let history = text(&h, "/conflux/api/dashboard/history").await;
    limits.check(
        "quota history, 8 accounts over 7 days, decoded bytes",
        history.len(),
        420_000,
        "Every Overview load downloads it. More samples or more keys per sample grow it.",
    );

    let packed = reqwest::Client::builder().no_gzip().build().unwrap();
    let page = packed
        .get(format!("{}/", h.base))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(page.headers()["content-encoding"], "gzip");
    let page_tag = page.headers()["etag"].clone();
    limits.check("/ gzip bytes", page.bytes().await.unwrap().len(), 49_000, GREW);
    let page = text(&h, "/").await;
    limits.check("/ decoded bytes", page.len(), 181_000, GREW);
    let reload = get(&h, "/", page_tag.to_str().unwrap()).await;
    let missed = usize::from(reload.status() != 304);
    limits.check(
        "/ reloads answered in full",
        missed,
        0,
        "A reload of the same build gets a 304.",
    );

    let (mut frames, mut bytes) = (0, 0);
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_millis(200), machines[0].next()).await {
        if let Message::Text(text) = frame {
            frames += 1;
            bytes += text.len();
        }
    }
    let why = "The hub tells a machine its providers when they change, never in answer to a report.";
    limits.check("control frames to one machine over 5 reports", frames, 1, why);
    limits.check("control frame bytes to one machine over 5 reports", bytes, 80, why);
    limits.finish();
}
