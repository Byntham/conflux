#![cfg(target_os = "linux")]

mod common;

use std::process::Stdio;

use common::{Harness, LIMIT, Reply, Socket, eventually, poll_until};
use conflux::accounts::Provider;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;

struct Browser {
    socket: Socket,
    session: Option<String>,
    calls: u64,
    errors: Vec<String>,
    process: Child,
    _profile: tempfile::TempDir,
}

impl Browser {
    async fn open() -> Self {
        let chrome = std::env::var("CHROME").unwrap_or_else(|_| "google-chrome".into());
        let profile = tempfile::tempdir().unwrap();
        let mut process = Command::new(&chrome)
            .args(["--headless=new", "--remote-debugging-port=0", "--no-first-run"])
            .args(["--disable-background-networking", "--disable-component-update"])
            .env("TMPDIR", profile.path())
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap_or_else(|e| panic!("{chrome}: {e}. Install Google Chrome, or set CHROME to a Chromium binary."));
        let mut lines = BufReader::new(process.stderr.take().unwrap()).lines();
        let mut said = String::new();
        let address = tokio::time::timeout(LIMIT, async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some(address) = line.strip_prefix("DevTools listening on ") {
                    return address.to_string();
                }
                said.push_str(&line);
            }
            panic!("{chrome} stopped before it was ready: {said}");
        });
        let address = address.await.expect("Chrome starts in time");
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        let (socket, _) = tokio_tungstenite::connect_async(address).await.unwrap();
        let mut browser = Self {
            socket,
            session: None,
            calls: 0,
            errors: Vec::new(),
            process,
            _profile: profile,
        };
        let tab = browser
            .call("Target.createTarget", json!({ "url": "about:blank" }))
            .await;
        let attached = json!({ "targetId": tab["targetId"], "flatten": true });
        let attached = browser.call("Target.attachToTarget", attached).await;
        browser.session = attached["sessionId"].as_str().map(str::to_string);
        browser.call("Page.enable", json!({})).await;
        browser.call("Runtime.enable", json!({})).await;
        browser
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.calls += 1;
        let mut message = json!({ "id": self.calls, "method": method, "params": params });
        if let Some(session) = &self.session {
            message["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
        loop {
            let frame = tokio::time::timeout(LIMIT, self.socket.next()).await;
            let frame = frame.expect("Chrome answers in time").expect("Chrome is open").unwrap();
            let Ok(mut answer) = serde_json::from_str::<Value>(frame.to_text().unwrap_or("")) else {
                continue;
            };
            if answer["method"] == "Runtime.exceptionThrown" {
                let details = &answer["params"]["exceptionDetails"];
                let what = details["exception"]["description"]
                    .as_str()
                    .or(details["text"].as_str());
                let line = details["lineNumber"].as_u64().unwrap_or_default() + 1;
                self.errors.push(format!("line {line}: {}", what.unwrap_or("unknown")));
            }
            if answer["id"] == self.calls {
                assert!(answer["error"].is_null(), "{method}: {}", answer["error"]);
                return answer["result"].take();
            }
        }
    }

    async fn run(&mut self, script: &str) {
        let ran = self.call("Runtime.evaluate", json!({ "expression": script })).await;
        assert!(
            ran["exceptionDetails"].is_null(),
            "{script}: {}",
            ran["exceptionDetails"]
        );
    }

    async fn shows(&mut self, step: &str, selector: &str, expected: &[&str]) {
        let read = json!({ "expression": format!("document.querySelector({selector:?})?.innerText ?? ''") });
        let (shown, _) = poll_until(
            async || {
                let answer = self.call("Runtime.evaluate", read.clone()).await;
                let text = answer["result"]["value"].as_str().unwrap_or_default().to_string();
                (text, !self.errors.is_empty())
            },
            |(text, failed)| *failed || expected.iter().all(|e| text.contains(e)),
        )
        .await;
        assert!(self.errors.is_empty(), "{step}: {:#?}", self.errors);
        for text in expected {
            assert!(shown.contains(text), "{step} never showed {text:?}, only:\n{shown}");
        }
    }

    async fn close(mut self) {
        self.run("0").await;
        assert!(self.errors.is_empty(), "before closing: {:#?}", self.errors);
        self.session = None;
        self.call("Browser.close", json!({})).await;
        let closed = tokio::time::timeout(LIMIT, self.process.wait()).await;
        closed.expect("Chrome closes in time").unwrap();
    }
}

async fn hub_with_a_spent_account() -> Harness {
    let hub = Harness::new().await;
    for (name, used) in [("ready", 20), ("spent", 100)] {
        let id = hub.add(Provider::Claude, name).await;
        let window = json!({ "utilization": used, "resets_at": "2099-01-01T00:00:00Z" });
        let usage = json!({ "five_hour": window, "seven_day": window });
        hub.reply(&format!("at-{name}"), Reply::Json(200, vec![], usage.to_string()));
        let account = hub.app.store.get(&id).unwrap();
        hub.app.usage.poll(&account).await.unwrap();
    }
    let answer = json!({ "usage": { "input_tokens": 1000, "output_tokens": 500 } });
    hub.reply("at-ready", Reply::Json(200, vec![], answer.to_string()));
    let turn = hub
        .claude(json!({ "model": "claude-sonnet-5-5" }))
        .send()
        .await
        .unwrap();
    assert_eq!(turn.status(), 200);
    turn.bytes().await.unwrap();
    eventually(|| (!hub.ledger().is_empty()).then_some(())).await;
    hub
}

#[tokio::test]
async fn every_dashboard_view_renders() {
    let hub = hub_with_a_spent_account().await;
    let mut browser = Browser::open().await;
    for (view, expected) in [
        ("#overview", ["1 of 2", "Out of quota"]),
        ("#activity", ["Recent requests", "claude-sonnet-5-5"]),
        ("#usage", ["Close report", "Processed tokens"]),
        ("#machines", ["Machines", "hub-under-test"]),
    ] {
        let url = format!("{}/{view}", hub.base);
        browser.call("Page.navigate", json!({ "url": url })).await;
        browser.shows(view, "main", &expected).await;
    }
    browser
        .run("document.querySelector('[data-view=overview]').click()")
        .await;
    browser.shows("overview link", "main", &["Out of quota"]).await;
    browser
        .run("document.querySelector('#accounts [data-menu]').click()")
        .await;
    browser
        .shows("account menu", "#menu:not([hidden])", &["Check usage now"])
        .await;
    browser.close().await;
}

#[tokio::test]
async fn the_tray_page_renders_the_hubs_accounts() {
    let hub = hub_with_a_spent_account().await;
    let dashboard = hub.get("/conflux/api/dashboard").await.to_string();
    let windows = format!(
        "window.ipc = {{ postMessage(text) {{
            const {{ id, op, path }} = JSON.parse(text);
            const answers = {{
                routing: {{ ok: false, output: 'no permission' }},
                local: {{ role: 'hub', routing: true, serviceInstalled: true }},
                get: path === '/conflux/api/dashboard' ? {{ status: 200, body: {dashboard:?} }} : {{ status: 404, body: '' }},
            }};
            queueMicrotask(() => window.conflux.reply(id, answers[op] ?? null));
        }} }};"
    );
    let page = hub.dir.path().join("tray.html");
    std::fs::write(&page, include_str!("../src/tray.html")).unwrap();
    let mut browser = Browser::open().await;
    browser
        .call("Page.addScriptToEvaluateOnNewDocument", json!({ "source": windows }))
        .await;
    let url = format!("file://{}", page.display());
    browser.call("Page.navigate", json!({ "url": url })).await;
    let expected = ["Claude", "Next refill", "This PC is the hub", "1 of 2 ready"];
    browser.shows("tray page", "#panel", &expected).await;
    browser.run("conflux.tick(); conflux.shown()").await;
    browser
        .run("document.querySelector('[data-action=toggleRouting]').click()")
        .await;
    browser
        .shows("refused routing change", "#panel", &["no permission"])
        .await;
    browser.close().await;
}
