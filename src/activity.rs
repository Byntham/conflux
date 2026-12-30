use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::analytics::{Ledger, still_shared};
use crate::api::ApiError;
use crate::app::App;
use crate::dashboard;

const COPY_EVERY: Duration = Duration::from_secs(5);
const ANSWER_LIMIT: Duration = Duration::from_secs(30);

type Sizes = BTreeMap<String, u64>;

#[derive(Deserialize)]
pub struct From {
    from: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Part {
    from: u64,
    rows: String,
}

async fn on<T: Send + 'static>(
    ledger: &Arc<Ledger>,
    work: impl FnOnce(&Ledger) -> Result<T> + Send + 'static,
) -> Result<T> {
    let ledger = ledger.clone();
    tokio::task::spawn_blocking(move || work(&ledger)).await?
}

fn failed(e: anyhow::Error) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

pub async fn sizes(State(app): State<Arc<App>>, headers: HeaderMap) -> Result<Response, ApiError> {
    let sizes = on(&app.requests.ledger(), |l| Ok(l.sizes()?)).await.map_err(failed)?;
    Ok(dashboard::unless_already_seen(&headers, &json!(sizes)))
}

pub async fn part(
    State(app): State<Arc<App>>,
    Path(file): Path<String>,
    Query(asked): Query<From>,
) -> Result<Vec<u8>, ApiError> {
    on(&app.requests.ledger(), move |l| Ok(l.part(&file, asked.from)?))
        .await
        .map_err(failed)
}

pub async fn extend(
    State(app): State<Arc<App>>,
    Path(file): Path<String>,
    Json(part): Json<Part>,
) -> Result<StatusCode, ApiError> {
    let rows = STANDARD
        .decode(part.rows)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
    let added = on(&app.requests.ledger(), move |l| l.extend(&file, part.from, &rows))
        .await
        .map_err(failed)?;
    Ok(if added { StatusCode::OK } else { StatusCode::CONFLICT })
}

pub async fn keep_copying(ledger: Arc<Ledger>, hub: String) {
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(ANSWER_LIMIT)
        .build()
        .expect("build activity client");
    let mut hub_has = None;
    let mut last_error = None;
    loop {
        let failure = copy(&ledger, &http, &hub, &mut hub_has)
            .await
            .err()
            .map(|e| format!("{e:#}"));
        if let Some(e) = &failure
            && last_error.as_ref() != Some(e)
        {
            tracing::warn!("could not copy activity to and from the hub: {e}");
        }
        last_error = failure;
        tokio::time::sleep(COPY_EVERY).await;
    }
}

async fn copy(
    ledger: &Arc<Ledger>,
    http: &reqwest::Client,
    hub: &str,
    hub_has: &mut Option<(HeaderValue, Sizes)>,
) -> Result<()> {
    let url = format!("{hub}/conflux/api/activity");
    let mut asked = http.get(&url);
    if let Some((tag, _)) = hub_has {
        asked = asked.header(header::IF_NONE_MATCH, tag.clone());
    }
    let answer = asked.send().await?;
    match answer.status() {
        StatusCode::NOT_FOUND => return Ok(()),
        StatusCode::NOT_MODIFIED => {}
        _ => {
            let answer = answer.error_for_status()?;
            let tag = answer.headers().get(header::ETAG).context("no tag")?.clone();
            *hub_has = Some((tag, answer.json().await?));
        }
    }
    let Some((_, theirs)) = hub_has else {
        return Ok(());
    };
    let ours = on(ledger, |l| Ok(l.sizes()?)).await?;
    let pulled = pull(ledger, http, &url, theirs, &ours).await;
    pulled.and(push(ledger, http, &url, theirs, &ours).await)
}

async fn pull(ledger: &Arc<Ledger>, http: &reqwest::Client, url: &str, theirs: &Sizes, ours: &Sizes) -> Result<()> {
    for (file, &size) in theirs.iter().filter(|(file, _)| still_shared(file)) {
        let mut held = ours.get(file).copied().unwrap_or(0);
        while held < size {
            let asked = http.get(format!("{url}/{file}?from={held}"));
            let rows = asked.send().await?.error_for_status()?;
            let rows = rows.bytes().await?;
            let (name, from, added) = (file.clone(), held, rows.len() as u64);
            if added == 0 || !on(ledger, move |l| l.extend(&name, from, &rows)).await? {
                break;
            }
            held += added;
        }
    }
    Ok(())
}

async fn push(ledger: &Arc<Ledger>, http: &reqwest::Client, url: &str, theirs: &Sizes, ours: &Sizes) -> Result<()> {
    for (file, &size) in ours.iter().filter(|(file, _)| still_shared(file)) {
        let mut held = theirs.get(file).copied().unwrap_or(0);
        while held < size {
            let (name, from) = (file.clone(), held);
            let rows = on(ledger, move |l| Ok(l.part(&name, from)?)).await?;
            if rows.is_empty() {
                break;
            }
            let part = Part {
                from,
                rows: STANDARD.encode(&rows),
            };
            let sent = http.post(format!("{url}/{file}")).json(&part);
            let answer = sent.send().await?;
            if answer.status() == StatusCode::CONFLICT {
                break;
            }
            answer.error_for_status()?;
            held += rows.len() as u64;
        }
    }
    Ok(())
}
