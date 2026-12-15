//! Elasticsearch: the indices a build writes, the bulk indexer that fills them, the search templates, and the
//! alias switch that makes a build live.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, bail};
use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use rand::Rng;
use reqwest::blocking::Client;
use serde_json::{Value, json};

use crate::container::{ContainerIndex, ContainerRecord};

const NIQQUD_PATTERN: &str = "[\\u05B0-\\u05C7]";
const APOSTROPHES_PATTERN: &str = "[\\u0027\\u2018\\u2019\\u02BC]";
const DASHES_PATTERN: &str = "[\\u002D\\u05BE\\u2010-\\u2015\\u2212]";
const COMMON_CHAR_FILTERS: [&str; 5] = [
    "dashes_to_space",
    "hebrew_niqqud",
    "hebrew_matres_vav",
    "hebrew_matres_yod",
    "latin_apostrophes",
];

#[derive(Clone)]
pub struct Es {
    pub base: String,
    pub http: Client,
}

impl Es {
    pub fn new(address: &str) -> Self {
        Self {
            base: address.trim_end_matches('/').to_owned(),
            http: Client::builder()
                .timeout(Duration::from_secs(300))
                .build()
                .expect("an HTTP client"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }

    fn send(&self, req: reqwest::blocking::RequestBuilder) -> anyhow::Result<Value> {
        let resp = req.send()?;
        let status = resp.status();
        let text = resp.text()?;
        if !status.is_success() {
            bail!("Elasticsearch answered {status}: {text}");
        }
        Ok(if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)?
        })
    }

    fn exists(&self, path: &str) -> anyhow::Result<bool> {
        Ok(self.http.head(self.url(path)).send()?.status().is_success())
    }

    pub fn alias_exists(&self, alias: &str) -> anyhow::Result<bool> {
        self.exists(&format!("_alias/{alias}"))
    }

    /// `alias1`, or `alias2` when the alias already points at `alias1`.
    fn target_index_name(&self, alias: &str) -> anyhow::Result<String> {
        let one = format!("{alias}1");
        if !self.alias_exists(alias)? {
            return Ok(one);
        }
        let current = self.send(self.http.get(self.url(&format!("_alias/{alias}"))))?;
        Ok(if current.get(&one).is_some() {
            format!("{alias}2")
        } else {
            one
        })
    }

    fn recreate(&self, index: &str, body: Value) -> anyhow::Result<()> {
        if self.exists(index)? {
            self.send(self.http.delete(self.url(index)))?;
        }
        self.send(self.http.put(self.url(index)).json(&body))?;
        Ok(())
    }

    pub fn create_points_index(&self, alias: &str, languages: &[String]) -> anyhow::Result<String> {
        let target = self.target_index_name(alias)?;
        let mut analysis = common_analysis();
        analysis["filter"] =
            json!({"edge_ngram_1_15": {"type": "edge_ngram", "min_gram": 1, "max_gram": 15}});
        analysis["analyzer"]["prefix_index_analyzer"] = json!({"type": "custom", "char_filter": COMMON_CHAR_FILTERS,
            "tokenizer": "standard", "filter": ["asciifolding", "lowercase", "edge_ngram_1_15"]});
        analysis["analyzer"]["prefix_search_analyzer"] = json!({"type": "custom", "char_filter": COMMON_CHAR_FILTERS,
            "tokenizer": "standard", "filter": ["asciifolding", "lowercase"]});
        let name_field = json!({"type": "text", "analyzer": "universal_analyzer", "fields": {
            "keyword": {"type": "keyword", "normalizer": "universal_normalizer"},
            "prefix": {"type": "text", "analyzer": "prefix_index_analyzer", "search_analyzer": "prefix_search_analyzer"}}});
        let mut props = serde_json::Map::new();
        for lang in all_languages(languages) {
            props.insert(format!("name.{lang}"), name_field.clone());
            props.insert(format!("alt_names.{lang}"), name_field.clone());
            props.insert(
                format!("poiParentNames.{lang}"),
                json!({"type": "text", "analyzer": "universal_analyzer"}),
            );
            props.insert(format!("poiContainer.{lang}"), json!({"type": "keyword"}));
            props.insert(format!("poiCountry.{lang}"), json!({"type": "keyword"}));
        }
        props.insert("location".into(), json!({"type": "geo_point"}));
        props.insert("poiProminence".into(), json!({"type": "float"}));
        props.insert("population".into(), json!({"type": "integer"}));
        props.insert(
            "poiAreaNormalized".into(),
            json!({"type": "float", "index": false}),
        );
        props.insert(
            "intermittent".into(),
            json!({"type": "boolean", "index": false}),
        );
        self.recreate(&target, json!({"settings": common_settings(analysis), "mappings": {"properties": dotted(props)}}))?;
        Ok(target)
    }

    pub fn create_bbox_index(&self, alias: &str, languages: &[String]) -> anyhow::Result<String> {
        let target = self.target_index_name(alias)?;
        let mut props = serde_json::Map::new();
        for lang in all_languages(languages) {
            props.insert(
                format!("name.{lang}"),
                json!({"type": "text", "analyzer": "universal_analyzer",
                "fields": {"keyword": {"type": "keyword", "normalizer": "universal_normalizer"}}}),
            );
        }
        props.insert("bbox".into(), json!({"type": "geo_shape"}));
        props.insert("area".into(), json!({"type": "float"}));
        props.insert("center".into(), json!({"type": "geo_point"}));
        props.insert("adminLevel".into(), json!({"type": "integer"}));
        self.recreate(&target, json!({"settings": common_settings(common_analysis()), "mappings": {"properties": dotted(props)}}))?;
        Ok(target)
    }

    pub fn refresh(&self, indices: &[&str]) -> anyhow::Result<()> {
        self.send(
            self.http
                .post(self.url(&format!("{}/_refresh", indices.join(",")))),
        )?;
        Ok(())
    }

    pub fn switch_alias(&self, alias: &str, target: &str) -> anyhow::Result<()> {
        let mut actions = Vec::new();
        if self.alias_exists(alias)? {
            actions.push(json!({"remove": {"index": "*", "alias": alias}}));
        }
        actions.push(json!({"add": {"index": target, "alias": alias}}));
        self.send(
            self.http
                .post(self.url("_aliases"))
                .json(&json!({"actions": actions})),
        )?;
        Ok(())
    }

    /// Stores every search template, so they are swapped together with the index they were built for.
    pub fn register_templates(&self, all_languages: &[String]) -> anyhow::Result<()> {
        for (id, source) in render_templates(all_languages) {
            self.send(
                self.http
                    .put(self.url(&format!("_scripts/{id}")))
                    .json(&json!({"script": {"lang": "mustache", "source": source}})),
            )?;
        }
        Ok(())
    }

    /// Loads the previous build's containers from the bbox alias; no alias yet gives an empty index.
    pub fn load_containers(&self, alias: &str) -> anyhow::Result<ContainerIndex> {
        if !self.alias_exists(alias)? {
            log::info!("Container index: no '{alias}' index yet — this build tags no points");
            return Ok(ContainerIndex::new(Vec::new()));
        }
        let mut records: Vec<ContainerRecord> = Vec::new();
        let mut resp = self.send(
            self.http
                .post(self.url(&format!("{alias}/_search?scroll=2m")))
                .json(&json!({"size": 2000, "query": {"match_all": {}}})),
        )?;
        loop {
            let hits = resp["hits"]["hits"].as_array().cloned().unwrap_or_default();
            if hits.is_empty() {
                break;
            }
            records.extend(
                hits.iter()
                    .filter_map(|h| ContainerIndex::record_from_source(&h["_source"])),
            );
            let scroll_id = resp["_scroll_id"]
                .as_str()
                .context("a scroll id")?
                .to_owned();
            resp = self.send(
                self.http
                    .post(self.url("_search/scroll"))
                    .json(&json!({"scroll": "2m", "scroll_id": scroll_id})),
            )?;
        }
        if let Some(id) = resp["_scroll_id"].as_str() {
            let _ = self.send(
                self.http
                    .delete(self.url("_search/scroll"))
                    .json(&json!({"scroll_id": id})),
            );
        }
        log::info!(
            "Container index: loaded {} containers from '{alias}'",
            records.len()
        );
        Ok(ContainerIndex::new(records))
    }
}

/// The supported languages and "default", which holds a feature's unsuffixed name.
pub fn all_languages(languages: &[String]) -> Vec<String> {
    std::iter::once("default".to_owned())
        .chain(languages.iter().cloned())
        .collect()
}

fn common_settings(analysis: Value) -> Value {
    json!({"index": {"refresh_interval": "-1", "number_of_replicas": "0"}, "analysis": analysis})
}

fn common_analysis() -> Value {
    let pr = |pattern: &str, replacement: &str| json!({"type": "pattern_replace", "pattern": pattern, "replacement": replacement});
    json!({
        "char_filter": {
            "dashes_to_space": pr(DASHES_PATTERN, " "),
            "hebrew_niqqud": pr(NIQQUD_PATTERN, ""),
            "hebrew_matres_vav": pr("\\u05D5\\u05D5", "ו"),
            "hebrew_matres_yod": pr("\\u05D9\\u05D9", "י"),
            "latin_apostrophes": pr(APOSTROPHES_PATTERN, ""),
        },
        "normalizer": {"universal_normalizer": {"type": "custom", "char_filter": COMMON_CHAR_FILTERS, "filter": ["asciifolding", "lowercase"]}},
        "analyzer": {"universal_analyzer": {"type": "custom", "char_filter": COMMON_CHAR_FILTERS, "tokenizer": "standard", "filter": ["asciifolding", "lowercase"]}},
    })
}

/// Nests dotted property names (`name.en`) into objects, as the Java client's mapping builder sends them.
fn dotted(props: serde_json::Map<String, Value>) -> Value {
    let mut root = serde_json::Map::new();
    for (key, mapping) in props {
        let mut parts = key.split('.').peekable();
        let mut node = &mut root;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.insert(part.to_owned(), mapping.clone());
            } else {
                let child = node
                    .entry(part.to_owned())
                    .or_insert_with(|| json!({"properties": {}}));
                node = child["properties"]
                    .as_object_mut()
                    .expect("an object mapping");
            }
        }
    }
    Value::Object(root)
}

const TEMPLATES: [(&str, &str); 4] = [
    (
        "points_search",
        include_str!(
            "../resources/search-templates/points_search.json"
        ),
    ),
    (
        "points_search_exact",
        include_str!(
            "../resources/search-templates/points_search_exact.json"
        ),
    ),
    (
        "bbox_container",
        include_str!(
            "../resources/search-templates/bbox_container.json"
        ),
    ),
    (
        "bbox_contains",
        include_str!(
            "../resources/search-templates/bbox_contains.json"
        ),
    ),
];

/// Every template with its `[[#languages]]` blocks repeated once per language, joined by commas.
pub fn render_templates(all_languages: &[String]) -> Vec<(&'static str, String)> {
    let block = regex::Regex::new(r"(?s)\[\[#languages\]\](.*?)\[\[/languages\]\]").unwrap();
    TEMPLATES
        .iter()
        .map(|(id, source)| {
            let rendered = block.replace_all(source, |c: &regex::Captures| {
                all_languages
                    .iter()
                    .map(|l| c[1].replace("[[lang]]", l))
                    .collect::<Vec<_>>()
                    .join(",")
            });
            (*id, rendered.into_owned())
        })
        .collect()
}

/// One document for the bulk API.
struct Op {
    index: std::sync::Arc<str>,
    id: String,
    source: String,
}

/// Saves a document Elasticsearch rejected as `<id>.json` in the folder `PS_DUMP_REJECTED` names, so the
/// geometry or field that failed can be inspected and replayed; does nothing when the variable is unset.
fn dump_rejected(op: &Op) {
    if let Some(dir) = std::env::var_os("PS_DUMP_REJECTED") {
        let path = std::path::Path::new(&dir).join(format!("{}.json", op.id));
        if let Err(e) = std::fs::write(&path, &op.source) {
            log::warn!("Could not save rejected document {}: {e}", path.display());
        }
    }
}

#[derive(Default)]
struct Stats {
    emitted: AtomicU64,
    indexed: AtomicU64,
    failed: AtomicU64,
}

const MAX_OPERATIONS: usize = 5_000;
const MAX_BYTES: usize = 5 * 1024 * 1024;
const CONCURRENT_REQUESTS: usize = 4;
const MAX_RETRY_ATTEMPTS: u32 = 5;

/// `BulkIndexer`: batches documents by count and size, sends up to four batches at once, retries what failed
/// transiently with backoff, and counts what was emitted, indexed and failed per index.
pub struct BulkIndexer {
    tx: Option<Sender<Op>>,
    batcher: Option<JoinHandle<()>>,
    stats: std::sync::Arc<Mutex<HashMap<String, std::sync::Arc<Stats>>>>,
}

impl BulkIndexer {
    pub fn new(es: Es) -> Self {
        let (tx, rx) = bounded::<Op>(MAX_OPERATIONS * 2);
        let stats: std::sync::Arc<Mutex<HashMap<String, std::sync::Arc<Stats>>>> =
            Default::default();
        let (batch_tx, batch_rx) = bounded::<Vec<Op>>(0);
        let senders: Vec<_> = (0..CONCURRENT_REQUESTS)
            .map(|_| {
                let (es, rx, stats) = (es.clone(), batch_rx.clone(), stats.clone());
                thread::spawn(move || sender(&es, &rx, &stats))
            })
            .collect();
        let batcher = thread::spawn(move || {
            batch(&rx, &batch_tx);
            drop(batch_tx);
            for s in senders {
                let _ = s.join();
            }
        });
        Self {
            tx: Some(tx),
            batcher: Some(batcher),
            stats,
        }
    }

    fn stats_for(&self, index: &str) -> std::sync::Arc<Stats> {
        self.stats
            .lock()
            .entry(index.to_owned())
            .or_default()
            .clone()
    }

    pub fn add(&self, index: &std::sync::Arc<str>, id: String, source: String) {
        self.stats_for(index).emitted.fetch_add(1, Relaxed);
        self.tx
            .as_ref()
            .expect("open")
            .send(Op {
                index: index.clone(),
                id,
                source,
            })
            .expect("the batcher runs");
    }

    pub fn record_failure(&self, index: &str) {
        self.stats_for(index).failed.fetch_add(1, Relaxed);
    }

    /// Sends what is left and waits for every batch, retries included, then logs the counts.
    pub fn close(&mut self) {
        drop(self.tx.take());
        if let Some(b) = self.batcher.take() {
            let _ = b.join();
        }
        let mut entries: Vec<_> = self
            .stats
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (index, s) in entries {
            let (e, i, f) = (
                s.emitted.load(Relaxed),
                s.indexed.load(Relaxed),
                s.failed.load(Relaxed),
            );
            let line =
                format!("Indexing finished for {index}: emitted={e} indexed={i} failed={f}.");
            if f > 0 {
                log::warn!("{line}")
            } else {
                log::info!("{line}")
            }
        }
    }
}

fn batch(rx: &Receiver<Op>, out: &Sender<Vec<Op>>) {
    let mut current = Vec::with_capacity(MAX_OPERATIONS);
    let mut bytes = 0;
    for op in rx {
        bytes += op.source.len() + op.id.len() + op.index.len() + 40;
        current.push(op);
        if current.len() >= MAX_OPERATIONS || bytes >= MAX_BYTES {
            let _ = out.send(std::mem::replace(
                &mut current,
                Vec::with_capacity(MAX_OPERATIONS),
            ));
            bytes = 0;
        }
    }
    if !current.is_empty() {
        let _ = out.send(current);
    }
}

fn is_retryable_status(status: u64) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

fn backoff(attempt: u32) -> Duration {
    let capped = (1_000u64 << (attempt - 1)).min(16_000);
    let half = capped / 2;
    Duration::from_millis(half + rand::rng().random_range(0..=half))
}

fn sender(es: &Es, rx: &Receiver<Vec<Op>>, stats: &Mutex<HashMap<String, std::sync::Arc<Stats>>>) {
    let stat = |index: &str| stats.lock().entry(index.to_owned()).or_default().clone();
    for ops in rx {
        let mut pending = ops;
        for attempt in 0..=MAX_RETRY_ATTEMPTS {
            if attempt > 0 {
                thread::sleep(backoff(attempt));
            }
            let mut body = String::with_capacity(pending.iter().map(|o| o.source.len() + 80).sum());
            for op in &pending {
                body.push_str(&json!({"index": {"_index": &*op.index, "_id": op.id}}).to_string());
                body.push('\n');
                body.push_str(&op.source);
                body.push('\n');
            }
            let resp = es
                .http
                .post(es.url("_bulk"))
                .header("Content-Type", "application/x-ndjson")
                .body(body)
                .send();
            let resp = match resp {
                Ok(r) if is_retryable_status(u64::from(r.status().as_u16())) => continue,
                Ok(r) if !r.status().is_success() => {
                    log::error!(
                        "Bulk request failed non-retryably ({}); counting {} op(s) as failed.",
                        r.status(),
                        pending.len()
                    );
                    pending.iter().for_each(|o| {
                        stat(&o.index).failed.fetch_add(1, Relaxed);
                    });
                    pending.clear();
                    break;
                }
                Ok(r) => r,
                Err(e) => {
                    log::warn!("Bulk request failed transiently ({e}); retrying with backoff.");
                    continue;
                }
            };
            let Ok(v) = resp.json::<Value>() else {
                continue;
            };
            let items = v["items"].as_array().cloned().unwrap_or_default();
            let mut retry = Vec::new();
            for (i, op) in pending.into_iter().enumerate() {
                let item = items.get(i).map(|it| &it["index"]);
                match item {
                    None => retry.push(op),
                    Some(it)
                        if it.get("error").is_some()
                            && is_retryable_status(it["status"].as_u64().unwrap_or(0)) =>
                    {
                        retry.push(op)
                    }
                    Some(it) if it.get("error").is_none() => {
                        stat(&op.index).indexed.fetch_add(1, Relaxed);
                    }
                    Some(it) => {
                        stat(&op.index).failed.fetch_add(1, Relaxed);
                        log::warn!("Failed to index id={} into {}: {}", op.id, op.index, it["error"]);
                        dump_rejected(&op);
                    }
                }
            }
            pending = retry;
            if pending.is_empty() {
                break;
            }
        }
        if !pending.is_empty() {
            log::warn!(
                "Bulk request exhausted retries; counting {} op(s) as failed.",
                pending.len()
            );
            pending.iter().for_each(|o| {
                stat(&o.index).failed.fetch_add(1, Relaxed);
            });
        }
    }
}
