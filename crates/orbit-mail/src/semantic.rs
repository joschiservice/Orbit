//! Semantic search over mail. Messages are split into a few chunks (header + cleaned
//! body), embedded through the local agent's OpenAI-compatible endpoint (`/v1/embeddings`
//! on the LLM gateway, which routes to Local AI wherever it runs), and stored as int8
//! vectors (first [`DIMS`] dimensions, L2-normalised) in `state.db`. All vectors are held
//! in memory and scanned per query, which is a few milliseconds for tens of thousands of
//! chunks. [`run`] embeds the newest mail first and keeps up with new mail; searches fuse
//! these matches with the keyword index (see `Service::search`).

use crate::db::MessageRow;
use crate::service::Service;
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Stored dimensions (Qwen3-Embedding is trained so a prefix of its vector still works).
pub const DIMS: usize = 512;
/// Chunks per message: the start of a mail carries what it is about, and embedding cost
/// grows with every chunk (LM Studio embeds ~15 chunks/s on an M-series Mac).
pub const MAX_CHUNKS: usize = 2;
const CHUNK_CHARS: usize = 1200;
const OVERLAP_CHARS: usize = 150;
/// Messages per indexing batch.
const BATCH: usize = 16;
pub const DEFAULT_GATEWAY: &str = "http://127.0.0.1:7481";
pub const GATEWAY_TOKEN_SECRET: &str = "llm_gateway_token";

// ---------------------------------------------------------------- embedder

#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    /// Local AI, its embedding model or the gateway is not there (yet): wait and retry.
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
}

#[derive(Clone)]
pub enum TokenSource {
    Fixed(String),
    /// Read `llm_gateway_token` from this `secrets.toml` on every call (the agent creates it).
    Secrets(PathBuf),
}

/// Client for the agent's `/v1/embeddings`.
#[derive(Clone)]
pub struct Embedder {
    base: String,
    token: TokenSource,
    http: reqwest::Client,
}

impl Embedder {
    pub fn new(base: &str, token: TokenSource) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(300))
            .build()
            .expect("http client");
        Embedder {
            base: base.trim_end_matches('/').to_string(),
            token,
            http,
        }
    }

    fn token(&self) -> Option<String> {
        match &self.token {
            TokenSource::Fixed(t) => Some(t.clone()),
            TokenSource::Secrets(p) => orbit_core::paths::Secrets::load(p)
                .ok()?
                .get(GATEWAY_TOKEN_SECRET)
                .map(String::from),
        }
        .filter(|t| !t.is_empty())
    }

    /// Vectors for `texts` (`kind` "document" or "query") and the model that made them.
    pub async fn embed(
        &self,
        texts: &[String],
        kind: &str,
    ) -> Result<(String, Vec<Vec<f32>>), EmbedError> {
        let token = self.token().ok_or_else(|| {
            EmbedError::Unavailable("the agent has not created its Local AI token yet".into())
        })?;
        let resp = self
            .http
            .post(format!("{}/v1/embeddings", self.base))
            .bearer_auth(token)
            .json(&serde_json::json!({ "input": texts, "input_type": kind }))
            .send()
            .await
            .map_err(|e| {
                EmbedError::Unavailable(format!("the Orbit agent is not reachable: {e}"))
            })?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await.unwrap_or_default();
        let msg = v["error"]["message"].as_str().unwrap_or("").to_string();
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            || status == reqwest::StatusCode::UNAUTHORIZED
        {
            return Err(EmbedError::Unavailable(if msg.is_empty() {
                format!("Local AI answered {status}")
            } else {
                msg
            }));
        }
        if !status.is_success() {
            return Err(EmbedError::Failed(if msg.is_empty() {
                format!("embedding failed ({status})")
            } else {
                msg
            }));
        }
        let mut rows: Vec<(usize, Vec<f32>)> = v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let idx = d["index"].as_u64().map(|x| x as usize).unwrap_or(i);
                        (
                            idx,
                            d["embedding"]
                                .as_array()
                                .map(|e| {
                                    e.iter()
                                        .filter_map(|x| x.as_f64())
                                        .map(|x| x as f32)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by_key(|r| r.0);
        if rows.len() != texts.len() || rows.iter().any(|r| r.1.is_empty()) {
            return Err(EmbedError::Failed(format!(
                "got {} vectors for {} texts",
                rows.len(),
                texts.len()
            )));
        }
        Ok((
            v["model"].as_str().unwrap_or("").to_string(),
            rows.into_iter().map(|r| r.1).collect(),
        ))
    }
}

// ---------------------------------------------------------------- vectors

/// First [`DIMS`] dimensions, L2-normalised.
pub fn normalize(v: &[f32]) -> Vec<f32> {
    let v = &v[..v.len().min(DIMS)];
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    v.iter().map(|x| x / norm).collect()
}

/// Normalised vector as int8 plus its scale (`value ≈ i8 * scale`).
pub fn quantize(v: &[f32]) -> (f32, Vec<i8>) {
    let n = normalize(v);
    let max = n.iter().fold(0f32, |m, x| m.max(x.abs())).max(1e-12);
    let scale = max / 127.0;
    (
        scale,
        n.iter()
            .map(|x| (x / scale).round().clamp(-127.0, 127.0) as i8)
            .collect(),
    )
}

/// One message's chunk vectors: `(scale, int8 vector)` each.
pub type Chunks = Vec<(f32, Vec<i8>)>;

/// All chunk vectors of one model, scanned per query.
#[derive(Default)]
pub struct VecIndex {
    pub model: String,
    dims: usize,
    owners: Vec<Arc<str>>,
    scales: Vec<f32>,
    data: Vec<i8>,
    messages: HashSet<Arc<str>>,
}

impl VecIndex {
    pub fn new(model: &str) -> Self {
        VecIndex {
            model: model.into(),
            ..Default::default()
        }
    }

    pub fn chunks(&self) -> usize {
        self.owners.len()
    }
    pub fn messages(&self) -> usize {
        self.messages.len()
    }

    /// Add a message's chunks (replacing earlier ones).
    pub fn insert(&mut self, message: &str, chunks: &[(f32, Vec<i8>)]) {
        if self.messages.contains(message) {
            self.remove(message);
        }
        let owner: Arc<str> = Arc::from(message);
        for (scale, v) in chunks {
            if self.dims == 0 {
                self.dims = v.len();
            }
            if v.len() != self.dims {
                continue;
            }
            self.owners.push(owner.clone());
            self.scales.push(*scale);
            self.data.extend_from_slice(v);
        }
        self.messages.insert(owner);
    }

    pub fn remove(&mut self, message: &str) {
        let keep: Vec<bool> = self.owners.iter().map(|o| &**o != message).collect();
        let d = self.dims;
        let mut i = 0;
        self.data.retain(|_| {
            let k = keep[i / d.max(1)];
            i += 1;
            k
        });
        let mut j = 0;
        self.scales.retain(|_| {
            let k = keep[j];
            j += 1;
            k
        });
        self.owners.retain(|o| &**o != message);
        self.messages.remove(message);
    }

    /// The `k` messages whose best chunk is most similar to `query` (cosine).
    pub fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        let mut out = self.similarities(query);
        out.truncate(k);
        out
    }

    /// Every message's best-chunk similarity to `query`, highest first.
    pub fn similarities(&self, query: &[f32]) -> Vec<(String, f32)> {
        let q = normalize(query);
        if self.dims == 0 || q.len() != self.dims {
            return vec![];
        }
        let mut best: HashMap<&Arc<str>, f32> = HashMap::new();
        for (i, owner) in self.owners.iter().enumerate() {
            let row = &self.data[i * self.dims..(i + 1) * self.dims];
            let dot: f32 =
                row.iter().zip(&q).map(|(a, b)| *a as f32 * b).sum::<f32>() * self.scales[i];
            let e = best.entry(owner).or_insert(f32::MIN);
            if dot > *e {
                *e = dot;
            }
        }
        let mut out: Vec<(String, f32)> =
            best.into_iter().map(|(m, s)| (m.to_string(), s)).collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out
    }
}

// ---------------------------------------------------------------- chunks

/// Bump when [`chunks`] changes what it produces: stored vectors of older versions are
/// rebuilt (the version is part of the stored model key, see [`model_key`]).
pub const CHUNKS_VERSION: u32 = 2;

/// Key under which vectors are stored: embedding model + chunker version.
pub fn model_key(model: &str) -> String {
    format!("{model}@{CHUNKS_VERSION}")
}

/// Newsletter noise that only costs tokens: invisible padding, leftover entities, URLs,
/// CSS. Returns the line without it (empty when nothing readable is left).
fn denoise(line: &str) -> String {
    let t = line.trim();
    // CSS from <style> blocks and inline style dumps.
    if t.starts_with('@')
        || t.ends_with('{')
        || t == "}"
        || (t.contains('{') && t.contains('}') && t.contains(':'))
        || t.contains("!important")
    {
        return String::new();
    }
    let mut s = t.to_string();
    for (ent, rep) in [
        ("&zwnj;", ""),
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
    ] {
        s = s.replace(ent, rep);
    }
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| {
            let w = w.trim_matches(|c: char| "()<>[]\"'".contains(c));
            !(w.starts_with("http://")
                || w.starts_with("https://")
                || w.starts_with("www.")
                || w.starts_with("mailto:"))
        })
        .collect();
    words
        .join(" ")
        .chars()
        .filter(|c| !matches!(c, '\u{00AD}' | '\u{034F}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The message body without quoted replies, forwarded history, the signature and
/// newsletter noise (see [`denoise`]).
pub fn clean_body(body: &str) -> String {
    let mut out: Vec<String> = vec![];
    for line in body.lines() {
        let t = line.trim();
        let quote_header = (t.starts_with("On ") && t.ends_with("wrote:"))
            || (t.starts_with("Am ") && t.contains("schrieb") && t.ends_with(':'))
            || t.starts_with("-----Original Message")
            || t.starts_with("-----Ursprüngliche Nachricht")
            || t.starts_with("________________________________");
        if line == "-- " || t == "--" || quote_header {
            break;
        }
        if t.starts_with('>') {
            continue;
        }
        let clean = denoise(t);
        // Lines of pure noise (or punctuation left from it) are dropped like blank ones.
        let clean = if clean.chars().any(|c| c.is_alphanumeric()) {
            clean
        } else {
            String::new()
        };
        if clean.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(clean);
    }
    out.join("\n").trim().to_string()
}

/// Texts to embed for a message: a header (subject, sender, date) on every chunk, then
/// up to [`MAX_CHUNKS`] overlapping pieces of the cleaned body.
pub fn chunks(m: &MessageRow, body: &str) -> Vec<String> {
    let date = chrono::DateTime::from_timestamp_millis(m.date_ms)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let from = if m.from.name.is_empty() {
        m.from.address.clone()
    } else {
        format!("{} <{}>", m.from.name, m.from.address)
    };
    let header = format!("Subject: {}\nFrom: {from}\nDate: {date}", m.subject.trim());
    let body: Vec<char> = clean_body(body).chars().collect();
    if body.is_empty() {
        return vec![header];
    }
    let mut out = vec![];
    let mut start = 0;
    while start < body.len() && out.len() < MAX_CHUNKS {
        let mut end = (start + CHUNK_CHARS).min(body.len());
        if end < body.len() {
            // End on whitespace when one is near.
            if let Some(ws) = (end.saturating_sub(200)..end)
                .rev()
                .find(|&i| body[i].is_whitespace())
            {
                end = ws;
            }
        }
        let piece: String = body[start..end].iter().collect();
        out.push(format!("{header}\n\n{}", piece.trim()));
        if end >= body.len() {
            break;
        }
        start = end.saturating_sub(OVERLAP_CHARS).max(start + 1);
    }
    out
}

// ---------------------------------------------------------------- service side

/// `GET /v1/accounts` → `semantic`.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SemanticStatus {
    /// waiting (Local AI or its embedding model not available) | indexing | ready | error
    pub state: String,
    pub model: String,
    /// Messages with vectors / all messages. `model` is the embedding model (without the
    /// chunker version).
    pub done: u64,
    pub total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct Semantic {
    pub embedder: Embedder,
    pub index: RwLock<VecIndex>,
    pub status: Mutex<SemanticStatus>,
    pub wake: tokio::sync::Notify,
}

impl Semantic {
    pub fn new(embedder: Embedder) -> Arc<Self> {
        Arc::new(Semantic {
            embedder,
            index: RwLock::new(VecIndex::default()),
            status: Mutex::new(SemanticStatus {
                state: "waiting".into(),
                ..Default::default()
            }),
            wake: tokio::sync::Notify::new(),
        })
    }

    pub fn status(&self) -> SemanticStatus {
        self.status.lock().unwrap().clone()
    }

    fn set(&self, f: impl FnOnce(&mut SemanticStatus)) {
        f(&mut self.status.lock().unwrap())
    }
}

/// Keep the vectors of `svc`'s messages complete: load what is stored, then embed what is
/// missing (newest first), then wait for new mail. Backs off while Local AI is away.
pub async fn run(svc: Arc<Service>, sem: Arc<Semantic>) {
    let s = svc.clone();
    let loaded = tokio::task::spawn_blocking(move || -> Result<VecIndex> {
        let Some(model) = s.db.embedding_model()? else {
            return Ok(VecIndex::default());
        };
        let mut idx = VecIndex::new(&model);
        let mut cur: Option<(String, Chunks)> = None;
        for (m, scale, v) in s.db.all_embeddings(&model)? {
            match &mut cur {
                Some((id, chunks)) if *id == m => chunks.push((scale, v)),
                _ => {
                    if let Some((id, chunks)) = cur.take() {
                        idx.insert(&id, &chunks);
                    }
                    cur = Some((m, vec![(scale, v)]));
                }
            }
        }
        if let Some((id, chunks)) = cur {
            idx.insert(&id, &chunks);
        }
        Ok(idx)
    })
    .await;
    match loaded {
        Ok(Ok(idx)) => {
            tracing::info!(model = %idx.model, messages = idx.messages(), chunks = idx.chunks(), "semantic index loaded");
            *sem.index.write().unwrap() = idx;
        }
        Ok(Err(e)) => tracing::warn!("semantic index load failed: {e:#}"),
        Err(e) => tracing::warn!("semantic index load failed: {e}"),
    }

    let mut backoff = Duration::from_secs(15);
    loop {
        // Which model Local AI embeds with right now (a switch rebuilds the vectors).
        let model = match sem.embedder.embed(&["ping".to_string()], "document").await {
            Ok((m, _)) => model_key(&m),
            Err(e) => {
                let state = if matches!(e, EmbedError::Unavailable(_)) {
                    "waiting"
                } else {
                    "error"
                };
                sem.set(|st| {
                    st.state = state.into();
                    st.error = Some(e.to_string());
                });
                tokio::select! {
                    _ = sem.wake.notified() => {}
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(300));
                continue;
            }
        };
        backoff = Duration::from_secs(15);
        if sem.index.read().unwrap().model != model {
            let s = svc.clone();
            let m = model.clone();
            if let Ok(Ok(n)) =
                tokio::task::spawn_blocking(move || s.db.drop_embeddings_except(&m)).await
            {
                if n > 0 {
                    tracing::info!(model = %model, dropped = n, "embedding model changed: rebuilding the semantic index");
                }
            }
            *sem.index.write().unwrap() = VecIndex::new(&model);
        }
        if let Err(e) = index_missing(&svc, &sem, &model).await {
            let state = if matches!(
                e.downcast_ref::<EmbedError>(),
                Some(EmbedError::Unavailable(_))
            ) {
                "waiting"
            } else {
                "error"
            };
            tracing::warn!("semantic indexing paused: {e:#}");
            sem.set(|st| {
                st.state = state.into();
                st.error = Some(format!("{e:#}"));
            });
            tokio::time::sleep(backoff).await;
            continue;
        }
        tokio::select! {
            _ = sem.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(600)) => {}
        }
    }
}

async fn index_missing(svc: &Arc<Service>, sem: &Arc<Semantic>, model: &str) -> Result<()> {
    loop {
        let s = svc.clone();
        let m = model.to_string();
        let (batch, (done, total)) = tokio::task::spawn_blocking(move || -> Result<_> {
            let batch = s.db.unembedded(&m, BATCH)?;
            let texts: Vec<(MessageRow, Vec<String>)> = batch
                .into_iter()
                .map(|row| {
                    let body = s.body_text(&row);
                    let c = chunks(&row, &body);
                    (row, c)
                })
                .collect();
            Ok((texts, s.db.embedding_counts(&m)?))
        })
        .await??;
        sem.set(|st| {
            st.model = model
                .rsplit_once('@')
                .map(|m| m.0)
                .unwrap_or(model)
                .to_string();
            st.done = done;
            st.total = total;
            st.error = None;
            st.state = if batch.is_empty() {
                "ready"
            } else {
                "indexing"
            }
            .into();
        });
        if batch.is_empty() {
            return Ok(());
        }
        let texts: Vec<String> = batch.iter().flat_map(|(_, c)| c.iter().cloned()).collect();
        let mut vectors = Vec::with_capacity(texts.len());
        for part in texts.chunks(orbit_core::EMBED_MAX_TEXTS) {
            let (got_model, v) = sem.embedder.embed(part, "document").await?;
            if !got_model.is_empty() && model_key(&got_model) != model {
                anyhow::bail!(EmbedError::Unavailable(format!(
                    "embedding model changed to {got_model}"
                )));
            }
            vectors.extend(v);
        }
        let mut it = vectors.into_iter();
        let mut rows = vec![];
        for (row, c) in &batch {
            let q: Vec<(f32, Vec<i8>)> = it.by_ref().take(c.len()).map(|v| quantize(&v)).collect();
            rows.push((row.id.clone(), q));
        }
        let s = svc.clone();
        let m = model.to_string();
        let rows2 = rows.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            for (id, q) in &rows2 {
                s.db.put_embeddings(id, &m, q)?;
            }
            Ok(())
        })
        .await??;
        {
            let mut idx = sem.index.write().unwrap();
            for (id, q) in &rows {
                idx.insert(id, q);
            }
        }
        // Leave Local AI room for chats.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Bonus for the keyword hit at rank 0 (rank r gets `KEYWORD_BOOST / (r + 1)`); hits of
/// the typo-tolerant retry get half.
pub const KEYWORD_BOOST: f32 = 0.12;

/// Rank the union of keyword hits and matches by meaning: each message's similarity to the
/// query plus a bonus for its keyword rank. Keyword hits without a vector yet (backfill
/// still running) count as `floor`.
pub fn rank(
    keyword: &[String],
    keyword_fuzzy: bool,
    meaning: &[(String, f32)],
    sims: &HashMap<String, f32>,
    floor: f32,
) -> Vec<(String, f32)> {
    let boost = if keyword_fuzzy {
        KEYWORD_BOOST / 2.0
    } else {
        KEYWORD_BOOST
    };
    let mut score: HashMap<&str, f32> = HashMap::new();
    for (id, s) in meaning {
        score.insert(id, *s);
    }
    for (r, id) in keyword.iter().enumerate() {
        let base = sims.get(id).copied().unwrap_or(floor);
        *score.entry(id).or_insert(base) += boost / (r as f32 + 1.0);
    }
    let mut out: Vec<(String, f32)> = score
        .into_iter()
        .map(|(id, s)| (id.to_string(), s))
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::Addr;

    #[test]
    fn model_keys_carry_the_chunker_version() {
        assert_eq!(model_key("qwen"), format!("qwen@{CHUNKS_VERSION}"));
    }

    #[test]
    fn quantized_cosine() {
        let a = vec![1.0, 2.0, 3.0, 0.5];
        let (s, q) = quantize(&a);
        let mut idx = VecIndex::new("m");
        idx.insert("a", &[(s, q)]);
        let (s2, q2) = quantize(&[-3.0, 0.0, 1.0, 0.0]);
        idx.insert("b", &[(s2, q2.clone()), quantize(&[1.0, 2.0, 1.5, 1.0])]);
        let hits = idx.search(&a, 10);
        assert_eq!(hits[0].0, "a");
        assert!((hits[0].1 - 1.0).abs() < 0.02, "{hits:?}");
        // b counts with its best chunk (the second).
        assert!(hits[1].1 > 0.8 && hits[1].1 < 0.97, "{hits:?}");
        idx.remove("a");
        assert_eq!((idx.messages(), idx.chunks()), (1, 2));
        assert_eq!(idx.search(&a, 10)[0].0, "b");
        idx.insert("b", &[(s2, q2)]);
        assert_eq!(idx.chunks(), 1);
        // A vector of another length is ignored.
        idx.insert("c", &[quantize(&[1.0, 0.0])]);
        assert_eq!(idx.chunks(), 1);
    }

    #[test]
    fn body_cleanup_and_chunks() {
        let body = "Hallo,\n\ndie Kaution kommt nächste Woche.\n\n\n\nGruß\n-- \nMax Mustermann\nTel 0123\n";
        assert_eq!(
            clean_body(body),
            "Hallo,\n\ndie Kaution kommt nächste Woche.\n\nGruß"
        );
        let reply =
            "Sounds good.\n\nOn Tue, 3 Jun 2025 at 10:00, Anna <a@x.de> wrote:\n> old text\n> more";
        assert_eq!(clean_body(reply), "Sounds good.");
        assert_eq!(clean_body("ok\n> quoted\nalso"), "ok\nalso");
        // Newsletter noise.
        let news = "body, table, td { font-family: Arial !important; }\n@media (prefers-color-scheme: dark){\n\
                    Last Minute Deals fallen wie Blätter \u{200C} \u{200C} \u{034F} \u{00AD}\n\
                    &zwnj;&nbsp;&zwnj;\nJetzt ansehen (https://www.coolblue.de/angebot?x=1) oder www.example.com\n\u{034F} \u{034F}";
        assert_eq!(
            clean_body(news),
            "Last Minute Deals fallen wie Blätter\n\nJetzt ansehen oder"
        );

        let m = MessageRow {
            subject: "Mietkaution".into(),
            from: Addr {
                name: "Vermieter".into(),
                address: "v@example.com".into(),
            },
            date_ms: 1_760_000_000_000,
            ..Default::default()
        };
        assert_eq!(
            chunks(&m, ""),
            vec![
                "Subject: Mietkaution\nFrom: Vermieter <v@example.com>\nDate: 2025-10-09"
                    .to_string()
            ]
        );
        let long = "wort ".repeat(2000);
        let c = chunks(&m, &long);
        assert_eq!(c.len(), MAX_CHUNKS);
        assert!(c.iter().all(
            |x| x.starts_with("Subject: Mietkaution") && x.chars().count() < CHUNK_CHARS + 120
        ));
    }

    #[test]
    fn meaning_first_ranking() {
        let sims: HashMap<String, f32> = [
            ("junk", 0.2),
            ("target", 0.71),
            ("related", 0.58),
            ("exact", 0.45),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let meaning = vec![("target".to_string(), 0.71), ("related".to_string(), 0.58)];
        // A weak keyword hit doesn't beat a strong match by meaning.
        let r = rank(&["junk".into()], false, &meaning, &sims, 0.3);
        assert_eq!(
            r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            ["target", "related", "junk"]
        );
        // A keyword hit that also means something close moves up (0.45 + 0.12 > 0.56).
        let r = rank(
            &["exact".into()],
            false,
            &[("related".to_string(), 0.56)],
            &sims,
            0.3,
        );
        assert_eq!(r[0].0, "exact");
        // Fuzzy hits get half the bonus; unembedded hits count as the floor.
        let r = rank(&["new".into()], true, &[], &sims, 0.3);
        assert!((r[0].1 - (0.3 + KEYWORD_BOOST / 2.0)).abs() < 1e-6);
    }
}
