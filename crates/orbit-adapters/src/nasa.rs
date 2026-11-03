//! `nasa` adapter: a small rotation of NASA photos for ambient mode (runs on the anchor).
//!
//! Settings:
//!
//! * `api_key_secret`: secret name of an api.nasa.gov key (falls back to `DEMO_KEY`).
//! * `queries`: NASA Image and Video Library search terms, one used per day in turn
//!   (default [`DEFAULT_QUERIES`]).
//! * `rotation_size` (default 12), `max_dim` (default 3840 px, longest side).
//! * `apod_url` / `library_url`: API base URLs (tests point them at a mock server).
//! * `startup_delay_secs` (default 60): wait before the first background refresh.
//! * `max_download_mb` (default 25): larger originals are skipped.
//!
//! Sources, refreshed at most once per calendar day (anchor-local), each part retried
//! hourly until it succeeds:
//!
//! * APOD (`<apod_url>?api_key=…&thumbs=true`): used when `media_type` is `image`
//!   (prefers `hdurl`); credit is `copyright`, else "NASA / APOD".
//! * Library (`<library_url>/search?q=<query>&media_type=image`, then
//!   `<library_url>/asset/<nasa_id>`): the query rotates by day number, ids already
//!   cached or picked before are skipped, `~orig` is preferred over `~large` unless it
//!   exceeds the download cap; landscape images at least 1920 px wide are preferred
//!   (up to [`LIBRARY_CANDIDATES`] candidates are tried). Credit: `photographer`, else
//!   `secondary_creator`, else "NASA/<center>", else "NASA".
//!
//! Images are downscaled to `max_dim`, re-encoded as JPEG (quality 85) and stored as
//! `<id>.jpg` with `index.json` in `AdapterContext::cache_dir/<instance id>/`
//! (`ORBIT_HOME/cache/nasa/`), pruned to `rotation_size`. Everything is served from that
//! cache, so the adapter works offline.
//!
//! `fact`: initially the first sentence of the explanation (≤ ~200 chars). After a
//! refresh a background job asks `llm.chat` (quick tier) once per image for one plain
//! sentence and caches the answer in `index.json`.

use crate::common::{
    self, intent, json_response, map_reqwest, map_status, parse_input, strip_tags, truncate_chars,
};
use async_trait::async_trait;
use base64::Engine;
use chrono::{Datelike, NaiveDate};
use orbit_core::{
    now_ms, Adapter, AdapterContext, AdapterFactory, ChatMessage, ChatRequest, ChatResponse,
    Glance, IntentCtx, IntentDef, OrbitError, Permission, Result, Tier,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub const KIND: &str = "nasa";
pub const DEFAULT_QUERIES: &[&str] = &[
    "webb nebula",
    "hubble galaxy",
    "earth from iss",
    "aurora iss",
    "mars perseverance",
    "saturn cassini",
];
pub const DEFAULT_APOD_URL: &str = "https://api.nasa.gov/planetary/apod";
pub const DEFAULT_LIBRARY_URL: &str = "https://images-api.nasa.gov";
pub const DEFAULT_ROTATION_SIZE: usize = 12;
pub const DEFAULT_MAX_DIM: u32 = 3840;
/// Library results tried per day (each costs an asset lookup and a download).
pub const LIBRARY_CANDIDATES: usize = 3;
/// Preferred minimum width of a library pick.
pub const MIN_WIDTH: u32 = 1920;
const USER_AGENT: &str = "Orbit/0.1 (personal ambient display)";
const JPEG_QUALITY: u8 = 85;
/// Refresh at startup when the newest image is older than this.
const STALE_AFTER_MS: i64 = 20 * 3600 * 1000;
const CHECK_EVERY: Duration = Duration::from_secs(3600);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// JSON API calls (APOD can be slow).
const API_TIMEOUT: Duration = Duration::from_secs(60);
const LLM_TIMEOUT: Duration = Duration::from_secs(90);
const FACT_MAX_CHARS: usize = 200;
/// Resized `nasa.image` variants kept in memory.
const VARIANT_CACHE: usize = 16;
/// Ids remembered as already picked (so pruned images are not picked again).
const SEEN_MAX: usize = 1000;

pub struct NasaFactory;

impl AdapterFactory for NasaFactory {
    fn kind(&self) -> &str {
        KIND
    }
    fn build(&self, ctx: AdapterContext) -> anyhow::Result<Arc<dyn Adapter>> {
        Ok(NasaAdapter::new(ctx)?)
    }
}

/// One cached image (the `NasaImage` of ARCHITECTURE.md "Ambient mode").
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NasaImage {
    pub id: String,
    /// "apod" | "library"
    pub source: String,
    /// APOD date, or the day a library image was picked ("YYYY-MM-DD").
    pub date: String,
    pub title: String,
    pub credit: String,
    pub explanation: String,
    pub fact: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub sha256: String,
}

/// index.json entry: the image plus bookkeeping that is not part of the API.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    #[serde(flatten)]
    image: NasaImage,
    added_ms: i64,
    /// `llm.chat` was asked for the fact (at most once per image).
    fact_tried: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Index {
    /// Newest first.
    images: Vec<Entry>,
    /// Day (anchor-local) the APOD part last succeeded.
    apod_day: String,
    /// Day the library part last succeeded.
    library_day: String,
    /// Image ids picked before (newest last).
    seen: Vec<String>,
    last_refresh_ms: i64,
}

impl Index {
    fn contains(&self, id: &str) -> bool {
        self.images.iter().any(|e| e.image.id == id)
    }
}

struct Processed {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
    orig_width: u32,
    orig_height: u32,
}

/// What a refresh did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RefreshReport {
    pub added: usize,
    pub errors: Vec<String>,
}

type Variant = (u32, u32, Arc<Vec<u8>>);

pub struct NasaAdapter {
    ctx: AdapterContext,
    me: Weak<NasaAdapter>,
    dir: PathBuf,
    api_key: String,
    queries: Vec<String>,
    rotation_size: usize,
    max_dim: u32,
    apod_url: String,
    library_url: String,
    startup_delay: Duration,
    max_download: usize,
    http: reqwest::Client,
    index: Mutex<Index>,
    refresh_lock: tokio::sync::Mutex<()>,
    fact_lock: tokio::sync::Mutex<()>,
    variants: Mutex<VecDeque<((String, u32), Variant)>>,
}

fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

impl NasaAdapter {
    pub fn new(ctx: AdapterContext) -> anyhow::Result<Arc<Self>> {
        let s = &ctx.config.settings;
        let api_key = common::settings_str(s, "api_key_secret")
            .and_then(|name| ctx.secrets.get_or_env(&name))
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| "DEMO_KEY".into());
        let queries: Vec<String> = match s.get("queries") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|q| q.as_str())
                .map(|q| q.trim().to_string())
                .filter(|q| !q.is_empty())
                .collect(),
            Some(Value::String(q)) => q
                .split(',')
                .map(|q| q.trim().to_string())
                .filter(|q| !q.is_empty())
                .collect(),
            _ => vec![],
        };
        let queries = if queries.is_empty() {
            DEFAULT_QUERIES.iter().map(|q| q.to_string()).collect()
        } else {
            queries
        };
        let rotation_size = common::settings_u64(s, "rotation_size")
            .unwrap_or(DEFAULT_ROTATION_SIZE as u64)
            .clamp(1, 500) as usize;
        let max_dim = common::settings_u64(s, "max_dim")
            .unwrap_or(DEFAULT_MAX_DIM as u64)
            .clamp(256, 16384) as u32;
        let apod_url = common::base_url(
            &common::settings_str(s, "apod_url").unwrap_or_else(|| DEFAULT_APOD_URL.into()),
            "nasa",
        )?;
        let library_url = common::base_url(
            &common::settings_str(s, "library_url").unwrap_or_else(|| DEFAULT_LIBRARY_URL.into()),
            "nasa",
        )?;
        let startup_delay =
            Duration::from_secs(common::settings_u64(s, "startup_delay_secs").unwrap_or(60));
        let max_download = (common::settings_u64(s, "max_download_mb")
            .unwrap_or(25)
            .max(1) as usize)
            * 1024
            * 1024;
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .timeout(DOWNLOAD_TIMEOUT)
            .build()?;
        let dir = ctx.cache_dir.join(&ctx.id);
        let index = load_index(&dir);
        Ok(Arc::new_cyclic(|me| NasaAdapter {
            ctx,
            me: me.clone(),
            dir,
            api_key,
            queries,
            rotation_size,
            max_dim,
            apod_url,
            library_url,
            startup_delay,
            max_download,
            http,
            index: Mutex::new(index),
            refresh_lock: tokio::sync::Mutex::new(()),
            fact_lock: tokio::sync::Mutex::new(()),
            variants: Mutex::new(VecDeque::new()),
        }))
    }

    /// Cache directory (`<cache_dir>/<instance id>`).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The cached images, newest first.
    pub fn rotation(&self) -> Vec<NasaImage> {
        self.index
            .lock()
            .unwrap()
            .images
            .iter()
            .map(|e| e.image.clone())
            .collect()
    }

    /// Today's APOD if it is cached (dated today or yesterday, APOD days follow US time),
    /// else the newest library pick, else the newest image.
    pub fn today(&self) -> Option<NasaImage> {
        let idx = self.index.lock().unwrap();
        let t = today();
        let recent = [
            t.to_string(),
            t.pred_opt().map(|d| d.to_string()).unwrap_or_default(),
        ];
        idx.images
            .iter()
            .find(|e| e.image.source == "apod" && recent.contains(&e.image.date))
            .or_else(|| idx.images.iter().find(|e| e.image.source == "library"))
            .or_else(|| idx.images.first())
            .map(|e| e.image.clone())
    }

    fn save_index(&self) -> Result<()> {
        let text = serde_json::to_vec_pretty(&*self.index.lock().unwrap())?;
        std::fs::create_dir_all(&self.dir)?;
        write_atomic(&self.dir.join("index.json"), &text)?;
        Ok(())
    }

    fn file_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jpg"))
    }

    /// Daily refresh. Parts that already succeeded today are skipped unless `force`.
    /// Fact generation is started in the background afterwards.
    pub async fn refresh(&self, force: bool) -> RefreshReport {
        let _g = self.refresh_lock.lock().await;
        let day = today();
        let day_s = day.to_string();
        let mut report = RefreshReport::default();
        let (apod_done, lib_done) = {
            let idx = self.index.lock().unwrap();
            (idx.apod_day == day_s, idx.library_day == day_s)
        };
        if force || !apod_done {
            match self.refresh_apod().await {
                Ok(added) => {
                    if let Some(e) = added {
                        self.insert(e).await;
                        report.added += 1;
                    }
                    self.index.lock().unwrap().apod_day = day_s.clone();
                }
                Err(e) => report.errors.push(format!("apod: {}", e.message)),
            }
        }
        if force || !lib_done {
            match self.refresh_library(day).await {
                Ok(added) => {
                    if let Some(e) = added {
                        self.insert(e).await;
                        report.added += 1;
                    }
                    self.index.lock().unwrap().library_day = day_s.clone();
                }
                Err(e) => report.errors.push(format!("library: {}", e.message)),
            }
        }
        self.index.lock().unwrap().last_refresh_ms = now_ms();
        if let Err(e) = self.save_index() {
            report.errors.push(format!("saving index: {}", e.message));
        }
        if report.errors.is_empty() {
            tracing::info!(adapter = %self.ctx.id, added = report.added, "nasa: refreshed");
        } else {
            tracing::warn!(adapter = %self.ctx.id, added = report.added, errors = ?report.errors, "nasa: refresh incomplete (retrying next hour)");
        }
        self.spawn_facts();
        report
    }

    /// Insert a new image (newest first), prune to `rotation_size` and persist.
    async fn insert(&self, e: Entry) {
        let removed: Vec<String> = {
            let mut idx = self.index.lock().unwrap();
            idx.images.retain(|x| x.image.id != e.image.id);
            idx.seen.retain(|s| s != &e.image.id);
            idx.seen.push(e.image.id.clone());
            let n = idx.seen.len();
            if n > SEEN_MAX {
                idx.seen.drain(..n - SEEN_MAX);
            }
            idx.images.insert(0, e);
            let keep = self.rotation_size;
            if idx.images.len() > keep {
                idx.images.drain(keep..).map(|x| x.image.id).collect()
            } else {
                vec![]
            }
        };
        for id in &removed {
            let _ = tokio::fs::remove_file(self.file_of(id)).await;
            self.variants
                .lock()
                .unwrap()
                .retain(|((vid, _), _)| vid != id);
            tracing::debug!(id = %id, "nasa: pruned");
        }
        if let Err(e) = self.save_index() {
            tracing::warn!("nasa: saving index failed: {}", e.message);
        }
    }

    fn mark_seen(&self, id: &str) {
        let mut idx = self.index.lock().unwrap();
        if !idx.seen.iter().any(|s| s == id) {
            idx.seen.push(id.to_string());
        }
    }

    async fn refresh_apod(&self) -> Result<Option<Entry>> {
        let resp = self
            .http
            .get(&self.apod_url)
            .query(&[("api_key", self.api_key.as_str()), ("thumbs", "true")])
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| map_reqwest("nasa", e))?;
        let v = json_response("nasa", resp).await?;
        let media = v.get("media_type").and_then(Value::as_str).unwrap_or("");
        if media != "image" {
            tracing::info!(
                media_type = media,
                "nasa: today's APOD is not a still image, skipping"
            );
            return Ok(None);
        }
        let date = v
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let date = if NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_ok() {
            date
        } else {
            today().to_string()
        };
        let id = format!("apod-{date}");
        {
            // Cached, or picked before and pruned since (forced refreshes).
            let idx = self.index.lock().unwrap();
            if idx.contains(&id) || idx.seen.contains(&id) {
                return Ok(None);
            }
        }
        let urls: Vec<String> = ["hdurl", "url"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect();
        if urls.is_empty() {
            return Err(OrbitError::internal("nasa: APOD response has no image url"));
        }
        let mut raw = None;
        for u in &urls {
            match self.download(u).await? {
                Some(b) => {
                    raw = Some(b);
                    break;
                }
                None => {
                    tracing::info!(url = %u, "nasa: APOD image over the download cap, trying the next size")
                }
            }
        }
        let raw = raw.ok_or_else(|| {
            OrbitError::unavailable("nasa: APOD image is larger than the download cap")
        })?;
        let p = self.process(raw, self.max_dim).await?;
        let explanation = clean_text(v.get("explanation").and_then(Value::as_str).unwrap_or(""));
        let title = clean_text(v.get("title").and_then(Value::as_str).unwrap_or(""));
        let image = NasaImage {
            id: id.clone(),
            source: "apod".into(),
            date,
            credit: apod_credit(&v),
            fact: fallback_fact(&explanation, &title),
            title: if title.is_empty() {
                "Astronomy Picture of the Day".into()
            } else {
                title
            },
            explanation,
            ..Default::default()
        };
        Ok(Some(self.store(image, p).await?))
    }

    async fn refresh_library(&self, day: NaiveDate) -> Result<Option<Entry>> {
        let query =
            &self.queries[(day.num_days_from_ce().unsigned_abs() as usize) % self.queries.len()];
        let resp = self
            .http
            .get(format!("{}/search", self.library_url))
            .query(&[("q", query.as_str()), ("media_type", "image")])
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| map_reqwest("nasa", e))?;
        let v = json_response("nasa", resp).await?;
        let items = v
            .pointer("/collection/items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let candidates: Vec<Value> = {
            let idx = self.index.lock().unwrap();
            items
                .iter()
                .filter_map(|it| it.pointer("/data/0").cloned())
                .filter(|d| {
                    d.get("media_type")
                        .and_then(Value::as_str)
                        .is_none_or(|m| m == "image")
                })
                .filter(|d| {
                    let Some(nid) = d.get("nasa_id").and_then(Value::as_str) else {
                        return false;
                    };
                    let id = library_id(nid);
                    !idx.contains(&id) && !idx.seen.contains(&id)
                })
                .take(LIBRARY_CANDIDATES)
                .collect()
        };
        if candidates.is_empty() {
            tracing::info!(query = %query, "nasa: no new library images for today's query");
            return Ok(None);
        }
        let mut fallback: Option<(Value, Processed)> = None;
        let mut last_err = None;
        for d in candidates {
            let nasa_id = d
                .get("nasa_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let raw = match self.library_download(&nasa_id).await {
                Ok(Some(r)) => r,
                Ok(None) => {
                    self.mark_seen(&library_id(&nasa_id));
                    continue;
                }
                Err(e) => {
                    tracing::info!(nasa_id = %nasa_id, "nasa: library candidate failed: {}", e.message);
                    last_err = Some(e);
                    continue;
                }
            };
            let p = match self.process(raw, self.max_dim).await {
                Ok(p) => p,
                Err(e) => {
                    self.mark_seen(&library_id(&nasa_id));
                    last_err = Some(e);
                    continue;
                }
            };
            let good = p.orig_width >= MIN_WIDTH && p.orig_width > p.orig_height;
            if good {
                return Ok(Some(self.store_library(&d, day, p).await?));
            }
            self.mark_seen(&library_id(&nasa_id));
            let better = match &fallback {
                None => true,
                Some((_, f)) => rank(&p) > rank(f),
            };
            if better {
                fallback = Some((d, p));
            }
        }
        match fallback {
            Some((d, p)) => Ok(Some(self.store_library(&d, day, p).await?)),
            None => match last_err {
                Some(e) => Err(e),
                None => Ok(None),
            },
        }
    }

    async fn store_library(&self, d: &Value, day: NaiveDate, p: Processed) -> Result<Entry> {
        let nasa_id = d.get("nasa_id").and_then(Value::as_str).unwrap_or_default();
        let title = clean_text(d.get("title").and_then(Value::as_str).unwrap_or(""));
        let explanation = clean_text(&strip_tags(
            d.get("description")
                .and_then(Value::as_str)
                .or_else(|| d.get("description_508").and_then(Value::as_str))
                .unwrap_or(""),
        ));
        let image = NasaImage {
            id: library_id(nasa_id),
            source: "library".into(),
            date: day.to_string(),
            credit: library_credit(d),
            fact: fallback_fact(&explanation, &title),
            title: if title.is_empty() {
                nasa_id.to_string()
            } else {
                title
            },
            explanation,
            ..Default::default()
        };
        self.store(image, p).await
    }

    /// The asset list of a library item → best JPEG/PNG (`~orig`, then `~large`).
    /// `Ok(None)`: no usable size under the download cap.
    async fn library_download(&self, nasa_id: &str) -> Result<Option<Vec<u8>>> {
        let mut u = url::Url::parse(&self.library_url)
            .map_err(|e| OrbitError::internal(format!("nasa: {e}")))?;
        u.path_segments_mut()
            .map_err(|_| OrbitError::internal("nasa: bad library_url"))?
            .pop_if_empty()
            .push("asset")
            .push(nasa_id);
        let resp = self
            .http
            .get(u)
            .timeout(API_TIMEOUT)
            .send()
            .await
            .map_err(|e| map_reqwest("nasa", e))?;
        let v = json_response("nasa", resp).await?;
        let hrefs: Vec<String> = v
            .pointer("/collection/items")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|i| i.get("href").and_then(Value::as_str))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        for size in ["~orig.", "~large."] {
            let Some(href) = hrefs.iter().find(|h| {
                let l = h.to_ascii_lowercase();
                l.contains(size)
                    && (l.ends_with(".jpg") || l.ends_with(".jpeg") || l.ends_with(".png"))
            }) else {
                continue;
            };
            match self.download(&upgrade_https(href)).await? {
                Some(b) => return Ok(Some(b)),
                None => {
                    tracing::info!(href = %href, "nasa: over the download cap, trying a smaller size")
                }
            }
        }
        Ok(None)
    }

    /// GET a file, capped at `max_download` bytes (`Ok(None)` when it is larger).
    async fn download(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let mut resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| map_reqwest("nasa", e))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(map_status("nasa", status, &body));
        }
        if resp
            .content_length()
            .is_some_and(|n| n as usize > self.max_download)
        {
            return Ok(None);
        }
        let mut out = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| map_reqwest("nasa", e))? {
            if out.len() + chunk.len() > self.max_download {
                return Ok(None);
            }
            out.extend_from_slice(&chunk);
        }
        Ok(Some(out))
    }

    async fn process(&self, raw: Vec<u8>, max_dim: u32) -> Result<Processed> {
        tokio::task::spawn_blocking(move || process_image(&raw, max_dim))
            .await
            .map_err(|e| OrbitError::internal(format!("nasa: {e}")))?
            .map_err(|e| OrbitError::internal(format!("nasa: cannot decode image: {e}")))
    }

    async fn store(&self, mut image: NasaImage, p: Processed) -> Result<Entry> {
        tokio::fs::create_dir_all(&self.dir).await?;
        image.width = p.width;
        image.height = p.height;
        image.bytes = p.jpeg.len() as u64;
        image.sha256 = hex::encode(sha2::Sha256::digest(&p.jpeg));
        let path = self.file_of(&image.id);
        let jpeg = p.jpeg;
        tokio::task::spawn_blocking(move || write_atomic(&path, &jpeg))
            .await
            .map_err(|e| OrbitError::internal(e.to_string()))??;
        tracing::info!(id = %image.id, w = image.width, h = image.height, bytes = image.bytes, "nasa: stored image");
        Ok(Entry {
            image,
            added_ms: now_ms(),
            fact_tried: false,
        })
    }

    fn spawn_facts(&self) {
        if let Some(me) = self.me.upgrade() {
            tokio::spawn(async move {
                me.fill_facts().await;
            });
        }
    }

    /// Ask `llm.chat` (quick tier) for a fact for every image that has not been tried
    /// yet. Returns how many facts came from the model.
    pub async fn fill_facts(&self) -> usize {
        let _g = self.fact_lock.lock().await;
        let todo: Vec<NasaImage> = {
            let mut idx = self.index.lock().unwrap();
            idx.images
                .iter_mut()
                .filter(|e| !e.fact_tried)
                .map(|e| {
                    e.fact_tried = true;
                    e.image.clone()
                })
                .collect()
        };
        if todo.is_empty() {
            return 0;
        }
        let mut n = 0;
        for img in todo {
            match tokio::time::timeout(LLM_TIMEOUT, self.llm_fact(&img)).await {
                Ok(Ok(fact)) => {
                    if let Some(e) = self
                        .index
                        .lock()
                        .unwrap()
                        .images
                        .iter_mut()
                        .find(|e| e.image.id == img.id)
                    {
                        e.image.fact = fact;
                        n += 1;
                    }
                }
                Ok(Err(e)) => {
                    tracing::debug!(id = %img.id, "nasa: no model fact ({}), keeping the explanation's first sentence", e.message)
                }
                Err(_) => tracing::debug!(id = %img.id, "nasa: model fact timed out"),
            }
        }
        if let Err(e) = self.save_index() {
            tracing::warn!("nasa: saving index failed: {}", e.message);
        }
        n
    }

    async fn llm_fact(&self, img: &NasaImage) -> Result<String> {
        let req = ChatRequest {
            tier: Some(Tier::Quick),
            messages: vec![
                ChatMessage::system(
                    "You write the caption line of a calm photo display. Reply with exactly one plain sentence \
                     (at most 30 words) telling a general audience one interesting fact about the pictured subject. \
                     No preamble, no quotes, no markdown, no emoji.",
                ),
                ChatMessage::user(format!(
                    "Title: {}\nCredit: {}\nDescription: {}",
                    img.title,
                    img.credit,
                    truncate_chars(&img.explanation, 2000)
                )),
            ],
            temperature: Some(0.3),
            max_tokens: Some(120),
            ..Default::default()
        };
        let out = self
            .ctx
            .invoker
            .invoke(IntentCtx::system(), "llm.chat", serde_json::to_value(req)?)
            .await?;
        let resp: ChatResponse = serde_json::from_value(out)?;
        clean_fact(&resp.content).ok_or_else(|| OrbitError::internal("nasa: empty model fact"))
    }

    fn find(&self, id: &str) -> Result<NasaImage> {
        self.index
            .lock()
            .unwrap()
            .images
            .iter()
            .find(|e| e.image.id == id)
            .map(|e| e.image.clone())
            .ok_or_else(|| OrbitError::not_found(format!("nasa: no cached image {id}")))
    }

    /// `nasa.image`: the stored JPEG, or a smaller variant (cached in memory).
    pub async fn image(&self, id: &str, max_dim: Option<u32>) -> Result<Value> {
        let img = self.find(id)?;
        let longest = img.width.max(img.height);
        let (w, h, bytes) = match max_dim.map(|d| d.max(16)) {
            Some(d) if d < longest => {
                let key = (id.to_string(), d);
                let hit = self
                    .variants
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone());
                match hit {
                    Some(v) => v,
                    None => {
                        let raw = tokio::fs::read(self.file_of(id))
                            .await
                            .map_err(|e| self.missing(id, e))?;
                        let p = self.process(raw, d).await?;
                        let v: Variant = (p.width, p.height, Arc::new(p.jpeg));
                        let mut cache = self.variants.lock().unwrap();
                        cache.push_back((key, v.clone()));
                        while cache.len() > VARIANT_CACHE {
                            cache.pop_front();
                        }
                        v
                    }
                }
            }
            _ => {
                let raw = tokio::fs::read(self.file_of(id))
                    .await
                    .map_err(|e| self.missing(id, e))?;
                (img.width, img.height, Arc::new(raw))
            }
        };
        Ok(json!({
            "id": id,
            "mime": "image/jpeg",
            "width": w,
            "height": h,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(&*bytes),
        }))
    }

    fn missing(&self, id: &str, e: std::io::Error) -> OrbitError {
        OrbitError::not_found(format!("nasa: image file for {id} is missing: {e}"))
    }

    fn newest_age_ms(&self) -> Option<i64> {
        self.index
            .lock()
            .unwrap()
            .images
            .iter()
            .map(|e| e.added_ms)
            .max()
            .map(|t| now_ms() - t)
    }

    fn due_today(&self) -> bool {
        let d = today().to_string();
        let idx = self.index.lock().unwrap();
        idx.apod_day != d || idx.library_day != d
    }

    fn defs(&self) -> Vec<IntentDef> {
        let id = &self.ctx.id;
        let node = &self.ctx.node_name;
        vec![
            intent(
                "nasa.today",
                "Today's NASA image",
                "Today's NASA image for ambient mode: the Astronomy Picture of the Day when it is a still image, \
                 otherwise the newest NASA Image Library pick. Served from the local cache.",
                Permission::Read,
                json!({"type": "object", "properties": {}, "additionalProperties": false}),
                nasa_image_schema(),
                id,
                node,
                false,
            ),
            intent(
                "nasa.rotation",
                "NASA image rotation",
                "The cached NASA images (APOD and library picks), newest first.",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {"limit": {"type": "integer", "minimum": 1, "description": "Maximum images (default all)"}},
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {"images": {"type": "array", "items": nasa_image_schema()}},
                    "required": ["images"],
                }),
                id,
                node,
                false,
            ),
            intent(
                "nasa.image",
                "NASA image bytes",
                "A cached NASA image as base64 JPEG, downscaled so its longest side is at most max_dim. \
                 Clients cache by the image's sha256.",
                Permission::Read,
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "minLength": 1, "description": "NasaImage id"},
                        "max_dim": {"type": "integer", "minimum": 16, "description": "Longest side in px (default: stored size)"},
                    },
                    "required": ["id"],
                    "additionalProperties": false,
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "mime": {"type": "string", "const": "image/jpeg"},
                        "width": {"type": "integer"},
                        "height": {"type": "integer"},
                        "content_base64": {"type": "string", "contentEncoding": "base64", "contentMediaType": "image/jpeg"},
                    },
                    "required": ["id", "mime", "width", "height", "content_base64"],
                }),
                id,
                node,
                false,
            ),
            intent(
                "nasa.refresh",
                "Refresh NASA images",
                "Fetch today's APOD and one more NASA Image Library pick now (normally done once a day).",
                Permission::Write,
                json!({"type": "object", "properties": {}, "additionalProperties": false}),
                json!({
                    "type": "object",
                    "properties": {"added": {"type": "integer", "minimum": 0, "description": "Images added to the rotation"}},
                    "required": ["added"],
                }),
                id,
                node,
                false,
            ),
        ]
    }
}

pub fn nasa_image_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "source": {"type": "string", "enum": ["apod", "library"]},
            "date": {"type": "string", "format": "date", "description": "YYYY-MM-DD"},
            "title": {"type": "string"},
            "credit": {"type": "string", "minLength": 1},
            "explanation": {"type": "string"},
            "fact": {"type": "string", "description": "One plain sentence about the image"},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "bytes": {"type": "integer"},
            "sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
        },
        "required": ["id", "source", "date", "title", "credit", "explanation", "fact", "width", "height", "bytes", "sha256"],
    })
}

fn load_index(dir: &Path) -> Index {
    let path = dir.join("index.json");
    let Ok(text) = std::fs::read(&path) else {
        return Index::default();
    };
    match serde_json::from_slice::<Index>(&text) {
        Ok(mut idx) => {
            // Drop entries whose file vanished.
            idx.images
                .retain(|e| dir.join(format!("{}.jpg", e.image.id)).exists());
            idx
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), "nasa: ignoring unreadable index.json: {e}");
            Index::default()
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Decode, downscale to `max_dim` (longest side) and re-encode as JPEG.
fn process_image(raw: &[u8], max_dim: u32) -> anyhow::Result<Processed> {
    use image::GenericImageView;
    let img = image::ImageReader::new(std::io::Cursor::new(raw))
        .with_guessed_format()?
        .decode()?;
    let (ow, oh) = img.dimensions();
    let img = if ow.max(oh) > max_dim {
        img.resize(max_dim, max_dim, image::imageops::FilterType::CatmullRom)
    } else {
        img
    };
    let rgb = img.to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&rgb)?;
    Ok(Processed {
        jpeg,
        width: rgb.width(),
        height: rgb.height(),
        orig_width: ow,
        orig_height: oh,
    })
}

/// Fallback ordering of library candidates: landscape first, then width.
fn rank(p: &Processed) -> (bool, u32) {
    (p.orig_width > p.orig_height, p.orig_width)
}

/// `lib-<nasa_id>` with anything but `[A-Za-z0-9_-]` replaced (safe as a file name).
pub fn library_id(nasa_id: &str) -> String {
    let s: String = nasa_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("lib-{}", truncate_chars(&s, 120))
}

fn upgrade_https(href: &str) -> String {
    match href.strip_prefix("http://") {
        Some(rest)
            if rest
                .split('/')
                .next()
                .is_some_and(|h| h.ends_with("nasa.gov")) =>
        {
            format!("https://{rest}")
        }
        _ => href.to_string(),
    }
}

fn clean_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// APOD credit: `copyright` when present, else "NASA / APOD".
pub fn apod_credit(v: &Value) -> String {
    let c = clean_text(v.get("copyright").and_then(Value::as_str).unwrap_or(""));
    if c.is_empty() {
        "NASA / APOD".into()
    } else {
        c
    }
}

/// Library credit: photographer, else secondary_creator, else "NASA/<center>", else "NASA".
pub fn library_credit(d: &Value) -> String {
    for k in ["photographer", "secondary_creator"] {
        let c = clean_text(d.get(k).and_then(Value::as_str).unwrap_or(""));
        if !c.is_empty() {
            return c;
        }
    }
    let center = clean_text(d.get("center").and_then(Value::as_str).unwrap_or(""));
    if center.is_empty() {
        "NASA".into()
    } else if center.to_ascii_uppercase().contains("NASA") {
        center
    } else {
        format!("NASA/{center}")
    }
}

/// The first sentence of `text`, at most ~`max` chars (cut on a word boundary with "…").
pub fn first_sentence(text: &str, max: usize) -> String {
    let t = clean_text(text);
    let chars: Vec<char> = t.chars().collect();
    let mut end = chars.len();
    for i in 0..chars.len() {
        if matches!(chars[i], '.' | '!' | '?') {
            // Closing quotes/brackets belong to the sentence.
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j], '"' | '\'' | '”' | '’' | ')') {
                j += 1;
            }
            let boundary = match (chars.get(j), chars.get(j + 1)) {
                (None, _) => true,
                (Some(' '), Some(c)) => {
                    c.is_uppercase() || c.is_ascii_digit() || matches!(c, '"' | '\'' | '“')
                }
                _ => false,
            };
            // "U.S." / "e.g." style abbreviations: a single letter before the period.
            let abbrev = chars[i] == '.'
                && i >= 1
                && chars[i - 1].is_alphabetic()
                && (i < 2 || !chars[i - 2].is_alphanumeric());
            if boundary && !abbrev {
                end = j;
                break;
            }
        }
    }
    let s: String = chars[..end].iter().collect();
    if s.chars().count() <= max {
        return s;
    }
    let cut = truncate_chars(&s, max);
    let cut = match cut.rfind(' ') {
        Some(i) if i > max / 2 => cut[..i].to_string(),
        _ => cut,
    };
    format!("{}…", cut.trim_end_matches([',', ';', ':', ' ']))
}

fn fallback_fact(explanation: &str, title: &str) -> String {
    let f = first_sentence(explanation, FACT_MAX_CHARS);
    if !f.is_empty() {
        return f;
    }
    if title.is_empty() {
        "A picture from NASA.".into()
    } else {
        format!("{title}.")
    }
}

/// Model output → one clean sentence (first non-empty line, quotes stripped).
fn clean_fact(s: &str) -> Option<String> {
    let line = s.lines().map(str::trim).find(|l| !l.is_empty())?;
    let strip = |s: &str| {
        s.trim_matches(|c: char| matches!(c, '"' | '“' | '”' | '*' | '\'' | '`'))
            .trim()
            .to_string()
    };
    let f = strip(&first_sentence(&strip(line), 300));
    (!f.is_empty()).then_some(f)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotationIn {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageIn {
    id: String,
    #[serde(default)]
    max_dim: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyIn {}

#[async_trait]
impl Adapter for NasaAdapter {
    fn id(&self) -> &str {
        &self.ctx.id
    }
    fn kind(&self) -> &str {
        KIND
    }
    fn intents(&self) -> Vec<IntentDef> {
        self.defs()
    }

    async fn invoke(&self, _ctx: &IntentCtx, intent: &str, input: Value) -> Result<Value> {
        match intent {
            "nasa.today" => {
                let _: EmptyIn = parse_input(intent, input)?;
                let img = self.today().ok_or_else(|| {
                    OrbitError::unavailable(
                        "nasa: no images cached yet (the first refresh is pending)",
                    )
                })?;
                Ok(serde_json::to_value(img)?)
            }
            "nasa.rotation" => {
                let i: RotationIn = parse_input(intent, input)?;
                let mut images = self.rotation();
                if let Some(l) = i.limit {
                    images.truncate(l.max(1));
                }
                Ok(json!({ "images": images }))
            }
            "nasa.image" => {
                let i: ImageIn = parse_input(intent, input)?;
                self.image(&i.id, i.max_dim).await
            }
            "nasa.refresh" => {
                let _: EmptyIn = parse_input(intent, input)?;
                let r = self.refresh(true).await;
                if r.added == 0 && !r.errors.is_empty() {
                    return Err(OrbitError::unavailable(format!(
                        "nasa: refresh failed: {}",
                        r.errors.join("; ")
                    )));
                }
                Ok(json!({ "added": r.added }))
            }
            _ => Err(OrbitError::not_found(format!(
                "nasa: unknown intent {intent}"
            ))),
        }
    }

    async fn glance(&self) -> Option<Glance> {
        let mut g = Glance {
            service: self
                .ctx
                .service
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            adapter: self.ctx.id.clone(),
            title: "NASA image".into(),
            updated_ms: self.index.lock().unwrap().last_refresh_ms,
            ..Default::default()
        };
        match self.today() {
            Some(img) => {
                g.level = "ok".into();
                g.summary = format!("{} · {}", img.title, img.credit);
                g.metrics = vec![
                    orbit_core::GlanceMetric {
                        label: "Source".into(),
                        value: img.source.clone(),
                    },
                    orbit_core::GlanceMetric {
                        label: "In rotation".into(),
                        value: self.rotation().len().to_string(),
                    },
                ];
            }
            None => {
                g.level = "warn".into();
                g.summary = "no images cached yet".into();
            }
        }
        Some(g)
    }

    async fn run(self: Arc<Self>) {
        tokio::time::sleep(self.startup_delay).await;
        if self.newest_age_ms().is_none_or(|age| age > STALE_AFTER_MS) {
            self.refresh(false).await;
        } else {
            self.spawn_facts();
        }
        loop {
            tokio::time::sleep(CHECK_EVERY).await;
            if self.due_today() {
                self.refresh(false).await;
            }
        }
    }
}

#[cfg(test)]
mod tests;
