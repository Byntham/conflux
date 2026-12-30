use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::accounts::Provider;
use crate::app::App;
use crate::fsutil;
use crate::pricing::{Cost, ModelRate, Table};
use crate::requests::{RequestRecord, TokenUsage};

const KEEP_DAYS: i64 = 92;
const MAX_BUCKETS: usize = 400;
const PART_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    pub at: DateTime<Utc>,
    pub machine: String,
    pub provider: Provider,
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub model: Option<String>,
    pub session: Option<String>,
    pub usage: TokenUsage,
}

impl From<&RequestRecord> for Row {
    fn from(r: &RequestRecord) -> Self {
        Self {
            at: r.at,
            machine: r.machine.clone(),
            provider: r.provider,
            account: r.account.clone(),
            email: r.email.clone(),
            model: r.model.clone(),
            session: r.session.clone(),
            usage: r.usage,
        }
    }
}

pub struct Ledger {
    dir: PathBuf,
    own: Uuid,
    writing: Mutex<()>,
    last_error: Mutex<Option<String>>,
    written_at: AtomicI64,
}

fn file_name(day: NaiveDate, writer: Option<Uuid>) -> String {
    match writer {
        Some(writer) => format!("{day}.{writer}.jsonl"),
        None => format!("{day}.jsonl"),
    }
}

fn parse_name(name: &str) -> Option<(NaiveDate, Option<Uuid>)> {
    let stem = name.strip_suffix(".jsonl")?;
    let (day, writer) = match stem.split_once('.') {
        Some((day, writer)) => (day, Some(Uuid::parse_str(writer).ok()?)),
        None => (stem, None),
    };
    let day = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    (file_name(day, writer) == name).then_some((day, writer))
}

fn oldest_kept(now: DateTime<Utc>) -> NaiveDate {
    (now - Duration::days(KEEP_DAYS)).date_naive()
}

pub fn still_shared(name: &str) -> bool {
    parse_name(name).is_some_and(|(day, _)| day > oldest_kept(Utc::now()))
}

fn unless_missing<T>(found: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn ends_mid_line(path: &Path) -> std::io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

impl Ledger {
    pub fn open(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            own: Uuid::new_v4(),
            writing: Mutex::new(()),
            last_error: Mutex::new(None),
            written_at: AtomicI64::new(0),
        })
    }

    pub fn written_at(&self) -> Option<i64> {
        Some(self.written_at.load(Ordering::Relaxed)).filter(|&ms| ms > 0)
    }

    pub fn append(&self, row: &Row) {
        let failure = self.try_append(row).err().map(|e| format!("{e:#}"));
        let mut last = self.last_error.lock().unwrap();
        if let Some(e) = &failure
            && last.as_ref() != Some(e)
        {
            tracing::warn!("could not record usage: {e}");
        }
        *last = failure;
    }

    fn try_append(&self, row: &Row) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(row)?;
        line.push(b'\n');
        let path = self.dir.join(file_name(row.at.date_naive(), Some(self.own)));
        let _writing = self.writing.lock().unwrap();
        if !path.exists() {
            fsutil::ensure_private_dir(&self.dir)?;
            self.prune(row.at);
        } else if ends_mid_line(&path)? {
            line.insert(0, b'\n');
        }
        fsutil::open_private_append(&path)?.write_all(&line)?;
        self.written_at.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
        Ok(())
    }

    fn days(&self) -> std::io::Result<Vec<(NaiveDate, Option<Uuid>)>> {
        let mut days = Vec::new();
        for entry in unless_missing(std::fs::read_dir(&self.dir))?.into_iter().flatten() {
            days.extend(entry?.file_name().to_str().and_then(parse_name));
        }
        Ok(days)
    }

    fn prune(&self, now: DateTime<Utc>) {
        let oldest = oldest_kept(now);
        for (day, writer) in self.days().unwrap_or_default() {
            if day < oldest {
                let _ = std::fs::remove_file(self.dir.join(file_name(day, writer)));
            }
        }
    }

    pub fn read(&self, since: DateTime<Utc>, until: DateTime<Utc>) -> std::io::Result<Vec<Row>> {
        let asked = since.date_naive()..=until.date_naive();
        let mut rows = Vec::new();
        for (day, writer) in self.days()? {
            if !asked.contains(&day) {
                continue;
            }
            let Some(file) = unless_missing(std::fs::File::open(self.dir.join(file_name(day, writer))))? else {
                continue;
            };
            for line in BufReader::new(file).split(b'\n') {
                if let Ok(r) = serde_json::from_slice::<Row>(&line?)
                    && r.at >= since
                    && r.at <= until
                {
                    rows.push(r);
                }
            }
        }
        rows.sort_by_key(|r| r.at);
        Ok(rows)
    }

    fn name_writer(&self, day: NaiveDate) -> std::io::Result<Uuid> {
        let unnamed = self.dir.join(file_name(day, None));
        let mut first_row = Vec::new();
        BufReader::new(std::fs::File::open(&unnamed)?).read_until(b'\n', &mut first_row)?;
        let writer = Uuid::from_slice(&Sha256::digest(&first_row)[..16]).expect("16 bytes");
        std::fs::rename(unnamed, self.dir.join(file_name(day, Some(writer))))?;
        Ok(writer)
    }

    pub fn sizes(&self) -> std::io::Result<BTreeMap<String, u64>> {
        let oldest = oldest_kept(Utc::now());
        let mut sizes = BTreeMap::new();
        for (day, writer) in self.days()? {
            if day < oldest {
                let _ = std::fs::remove_file(self.dir.join(file_name(day, writer)));
                continue;
            }
            let Some(writer) = unless_missing(writer.map_or_else(|| self.name_writer(day), Ok))? else {
                continue;
            };
            let name = file_name(day, Some(writer));
            if let Some(found) = unless_missing(std::fs::metadata(self.dir.join(&name)))? {
                sizes.insert(name, found.len());
            }
        }
        Ok(sizes)
    }

    pub fn part(&self, name: &str, from: u64) -> std::io::Result<Vec<u8>> {
        if !matches!(parse_name(name), Some((_, Some(_)))) {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let mut file = std::fs::File::open(self.dir.join(name))?;
        file.seek(SeekFrom::Start(from))?;
        let mut part = Vec::new();
        file.take(PART_BYTES).read_to_end(&mut part)?;
        Ok(part)
    }

    pub fn extend(&self, name: &str, from: u64, part: &[u8]) -> anyhow::Result<bool> {
        let now = Utc::now();
        match parse_name(name) {
            Some((day, Some(writer))) if day >= oldest_kept(now) && writer != self.own => {}
            _ => return Ok(false),
        }
        let one_copier = fsutil::open_lock_file(&self.dir.join(".lock"))?;
        one_copier.lock()?;
        let path = self.dir.join(name);
        let held = unless_missing(std::fs::metadata(&path))?.map_or(0, |m| m.len());
        if held != from {
            return Ok(false);
        }
        fsutil::open_private_append(&path)?.write_all(part)?;
        self.written_at.store(now.timestamp_millis(), Ordering::Relaxed);
        Ok(true)
    }
}

#[derive(Default)]
struct Group {
    requests: u64,
    sessions: HashSet<u64>,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
    cost: Cost,
    priced_tokens: u64,
    unpriced_tokens: u64,
}

fn tokens(u: &TokenUsage) -> u64 {
    u.input + u.cache_read + u.cache_write + u.output
}

impl Group {
    fn add(&mut self, row: &Row, session: Option<u64>, cost: Option<&Cost>) {
        let u = &row.usage;
        let n = tokens(u);
        self.requests += 1;
        if let Some(s) = session {
            self.sessions.insert(s);
        }
        self.input += u.input;
        self.cache_read += u.cache_read;
        self.cache_write += u.cache_write;
        self.output += u.output;
        match cost {
            Some(c) => {
                self.cost.add(c);
                self.priced_tokens += n;
            }
            None => self.unpriced_tokens += n,
        }
    }

    fn view(&self) -> Value {
        let cost = (self.priced_tokens > 0 || self.unpriced_tokens == 0).then(|| {
            json!({
                "total": self.cost.total(),
                "input": self.cost.input,
                "cache_read": self.cost.cache_read,
                "cache_write": self.cost.cache_write,
                "output": self.cost.output,
                "fast": self.cost.fast,
                "savings": self.cost.savings,
            })
        });
        json!({
            "requests": self.requests,
            "sessions": self.sessions.len(),
            "input": self.input,
            "cache_read": self.cache_read,
            "cache_write": self.cache_write,
            "output": self.output,
            "tokens": self.input + self.cache_read + self.cache_write + self.output,
            "unpriced_tokens": self.unpriced_tokens,
            "cost": cost,
        })
    }
}

fn grouped<K: Ord>(groups: BTreeMap<K, Group>, mut fields: impl FnMut(&K) -> Value) -> Vec<Value> {
    let mut out: Vec<(f64, u64, Value)> = groups
        .into_iter()
        .map(|(k, g)| {
            let mut v = g.view();
            if let (Value::Object(v), Value::Object(f)) = (&mut v, fields(&k)) {
                v.extend(f);
            }
            (g.cost.total(), g.input + g.cache_read + g.cache_write + g.output, v)
        })
        .collect();
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    out.into_iter().map(|(_, _, v)| v).collect()
}

fn summarize(
    rows: &[Row],
    prices: &Table,
    machine: Option<&str>,
    provider: Option<Provider>,
    starts: &[DateTime<Utc>],
    emails: &HashMap<String, Option<String>>,
) -> Value {
    let mut machines = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut total = Group::default();
    let mut by_provider: BTreeMap<Provider, Group> = BTreeMap::new();
    let mut by_model: BTreeMap<(Provider, &str), Group> = BTreeMap::new();
    let mut by_account: BTreeMap<(Provider, &str), Group> = BTreeMap::new();
    let mut by_machine: BTreeMap<&str, Group> = BTreeMap::new();
    let mut buckets: BTreeMap<(usize, Provider), (u64, f64, u64)> = BTreeMap::new();
    let mut rates: HashMap<(Provider, &str), Option<&ModelRate>> = HashMap::new();
    let mut unpriced_models = BTreeSet::new();
    let mut recorded_emails: HashMap<&str, &str> = HashMap::new();
    for row in rows {
        if let Some(e) = &row.email {
            recorded_emails.insert(row.account.as_str(), e.as_str());
        }
        machines.insert(row.machine.as_str());
        providers.insert(row.provider);
        if machine.is_some_and(|m| m != row.machine) || provider.is_some_and(|p| p != row.provider) {
            continue;
        }
        let model = row.model.as_deref().unwrap_or("unknown");
        let rate = *rates
            .entry((row.provider, model))
            .or_insert_with(|| prices.rate(row.provider, model));
        let cost = rate.map(|rate| rate.cost(&row.usage));
        if cost.is_none() && tokens(&row.usage) > 0 {
            unpriced_models.insert(model);
        }
        let session = row.session.as_deref().map(|s| {
            let mut h = DefaultHasher::new();
            (row.provider, s).hash(&mut h);
            h.finish()
        });
        let cost = cost.as_ref();
        total.add(row, session, cost);
        by_provider.entry(row.provider).or_default().add(row, session, cost);
        by_model
            .entry((row.provider, model))
            .or_default()
            .add(row, session, cost);
        by_account
            .entry((row.provider, row.account.as_str()))
            .or_default()
            .add(row, session, cost);
        by_machine
            .entry(row.machine.as_str())
            .or_default()
            .add(row, session, cost);
        if let Some(i) = starts.partition_point(|s| *s <= row.at).checked_sub(1) {
            let bucket = buckets.entry((i, row.provider)).or_default();
            bucket.0 += tokens(&row.usage);
            match cost {
                Some(c) => bucket.1 += c.total(),
                None => bucket.2 += tokens(&row.usage),
            }
        }
    }
    json!({
        "machines": machines,
        "providers": providers,
        "unpriced_models": unpriced_models,
        "total": total.view(),
        "by_provider": grouped(by_provider, |p| json!({ "provider": p })),
        "by_model": grouped(by_model, |(p, m)| json!({ "provider": p, "model": m })),
        "by_account": grouped(by_account, |(p, a)| json!({ "provider": p, "account": a, "email": emails.get(*a).cloned().flatten().or_else(|| recorded_emails.get(a).map(|e| e.to_string())) })),
        "by_machine": grouped(by_machine, |m| json!({ "machine": m })),
        "buckets": buckets
            .into_iter()
            .map(|((i, provider), (tokens, cost, unpriced))| {
                json!({ "i": i, "provider": provider, "tokens": tokens, "cost": cost, "unpriced_tokens": unpriced })
            })
            .collect::<Vec<_>>(),
    })
}

#[derive(Deserialize)]
pub struct UsageQuery {
    buckets: String,
    machine: Option<String>,
    provider: Option<String>,
}

fn bucket_starts(raw: &str, now: DateTime<Utc>) -> Option<Vec<DateTime<Utc>>> {
    let starts: Vec<DateTime<Utc>> = raw
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<i64>()
                .ok()
                .and_then(|t| DateTime::from_timestamp(t, 0))
        })
        .collect::<Option<_>>()?;
    let ordered = starts.windows(2).all(|w| w[0] < w[1]);
    let (first, last) = (*starts.first()?, *starts.last()?);
    let recent = first >= now - Duration::days(KEEP_DAYS) && last <= now + Duration::hours(1);
    (ordered && starts.len() <= MAX_BUCKETS && recent).then_some(starts)
}

pub async fn usage(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    let now = Utc::now();
    let Some(starts) = bucket_starts(&q.buckets, now) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "buckets must be up to 400 increasing Unix times from the last 92 days"})),
        )
            .into_response();
    };
    let provider = match q.provider.as_deref().filter(|p| !p.is_empty()) {
        None => None,
        Some(p) => match serde_json::from_value::<Provider>(json!(p)) {
            Ok(p) => Some(p),
            Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"error": "unknown provider"}))).into_response(),
        },
    };
    let ledger = app.requests.ledger();
    let since = starts[0];
    let prices = app.prices.table();
    let fetched_at = prices.fetched_at;
    let emails: HashMap<String, Option<String>> = app
        .store
        .all()
        .iter()
        .map(|e| (e.id.clone(), e.credentials().email))
        .collect();
    let machine = q.machine.filter(|m| !m.is_empty());
    let summary = tokio::task::spawn_blocking(move || {
        let rows = ledger.read(since, now)?;
        Ok::<_, std::io::Error>(summarize(
            &rows,
            &prices,
            machine.as_deref(),
            provider,
            &starts,
            &emails,
        ))
    })
    .await;
    match summary {
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("the hub could not read its usage history: {e}")})),
        )
            .into_response(),
        Ok(Ok(mut v)) => {
            v["now"] = json!(now);
            v["prices_fetched_at"] = json!(fetched_at);
            Json(v).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_line_does_not_swallow_the_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path().join("analytics"));
        let at = Utc::now();
        let row = |machine: &str| Row {
            at,
            machine: machine.into(),
            provider: Provider::Claude,
            account: "claude-a".into(),
            email: None,
            model: None,
            session: None,
            usage: TokenUsage::default(),
        };
        ledger.append(&row("first"));
        let path = dir
            .path()
            .join("analytics")
            .join(file_name(at.date_naive(), Some(ledger.own)));
        let mut file = fsutil::open_private_append(&path).unwrap();
        file.write_all(br#"{"at":"2026-01-0"#).unwrap();
        ledger.append(&row("second"));
        ledger.append(&row("third"));
        let machines: Vec<_> = ledger.read(at, at).unwrap().into_iter().map(|r| r.machine).collect();
        assert_eq!(machines, ["first", "second", "third"]);
    }
}
