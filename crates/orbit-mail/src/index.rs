//! Tantivy full-text index.
//!
//! Text fields are indexed with a lowercase + ASCII-folding tokenizer (`mail_fold`).
//! Subjects additionally go into German- and English-stemmed fields; bodies and
//! attachment text into the stemmed field of the language `whatlang` detects (both when
//! detection is unreliable). Queries search every variant with boosts
//! subject > from > body > attachments, BM25 scored; when a query with free text finds
//! fewer than [`FUZZY_THRESHOLD`] messages it is retried with fuzzy terms
//! (Levenshtein distance 1 for terms of 5+ characters).

use crate::mime::Addr;
use crate::query::{Node, Term as Q};
use anyhow::{Context, Result};
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, DisjunctionMaxQuery, EmptyQuery, FuzzyTermQuery, Occur,
    PhraseQuery, Query, RangeQuery, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    Facet, FacetOptions, Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value,
    FAST, INDEXED, STORED, STRING,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, SimpleTokenizer, Stemmer,
    TextAnalyzer,
};
use tantivy::{
    DocAddress, Index, IndexReader, IndexWriter, Order, ReloadPolicy, Score, TantivyDocument, Term,
};

/// Writer heap budget.
pub const WRITER_MEMORY: usize = 50_000_000;
/// Retry with fuzzy terms when fewer hits than this.
pub const FUZZY_THRESHOLD: usize = 3;
/// Minimum term length (chars) for fuzzy matching.
pub const FUZZY_MIN_LEN: usize = 5;
/// Minimum term length for prefix matching in the fallback (compound words).
pub const PREFIX_MIN_LEN: usize = 4;
/// Body text stored for snippets.
const STORED_BODY_CHARS: usize = 100_000;
const SNIPPET_CHARS: usize = 220;

/// (total, [(score, date_ms, doc)], the query that ran)
type RunResult = (usize, Vec<(f32, i64, DocAddress)>, Box<dyn Query>);

#[derive(Clone, Copy)]
pub struct Fields {
    pub id: Field,
    pub account: Field,
    pub thread: Field,
    pub date: Field,
    pub from: Field,
    pub from_addr: Field,
    pub to: Field,
    pub cc: Field,
    pub subject: Field,
    pub subject_de: Field,
    pub subject_en: Field,
    pub body: Field,
    pub body_de: Field,
    pub body_en: Field,
    pub attachment_names: Field,
    pub attachment_text: Field,
    pub attachment_text_de: Field,
    pub attachment_text_en: Field,
    pub labels: Field,
    pub has_attachment: Field,
    pub folder: Field,
    pub deleted: Field,
}

fn text(tokenizer: &str, stored: bool) -> TextOptions {
    let o = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(tokenizer)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    if stored {
        o.set_stored()
    } else {
        o
    }
}

pub fn schema() -> (Schema, Fields) {
    let mut s = Schema::builder();
    let f = Fields {
        id: s.add_text_field("id", STRING | STORED),
        account: s.add_text_field("account", STRING | STORED | FAST),
        thread: s.add_text_field("thread", STRING | STORED),
        date: s.add_i64_field("date", INDEXED | FAST | STORED),
        from: s.add_text_field("from", text("mail_fold", false)),
        from_addr: s.add_text_field("from_addr", STRING),
        to: s.add_text_field("to", text("mail_fold", false)),
        cc: s.add_text_field("cc", text("mail_fold", false)),
        subject: s.add_text_field("subject", text("mail_fold", false)),
        subject_de: s.add_text_field("subject_de", text("mail_de", false)),
        subject_en: s.add_text_field("subject_en", text("mail_en", false)),
        body: s.add_text_field("body", text("mail_fold", true)),
        body_de: s.add_text_field("body_de", text("mail_de", false)),
        body_en: s.add_text_field("body_en", text("mail_en", false)),
        attachment_names: s.add_text_field("attachment_names", text("mail_fold", false)),
        attachment_text: s.add_text_field("attachment_text", text("mail_fold", false)),
        attachment_text_de: s.add_text_field("attachment_text_de", text("mail_de", false)),
        attachment_text_en: s.add_text_field("attachment_text_en", text("mail_en", false)),
        labels: s.add_facet_field("labels", FacetOptions::default()),
        has_attachment: s.add_bool_field("has_attachment", INDEXED | FAST),
        folder: s.add_text_field("folder", STRING),
        deleted: s.add_bool_field("deleted", INDEXED | FAST),
    };
    (s.build(), f)
}

fn analyzer(lang: Option<Language>) -> TextAnalyzer {
    let b = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(64))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter);
    match lang {
        Some(l) => b.filter(Stemmer::new(l)).build(),
        None => b.build(),
    }
}

fn register_tokenizers(index: &Index) {
    let t = index.tokenizers();
    t.register("mail_fold", analyzer(None));
    t.register("mail_de", analyzer(Some(Language::German)));
    t.register("mail_en", analyzer(Some(Language::English)));
}

/// "de", "en", or `None` (unknown / unreliable → index both stemmed variants).
pub fn detect_lang(text: &str) -> Option<&'static str> {
    let sample = crate::mime::truncate_chars(text, 3000);
    let info = whatlang::detect(sample)?;
    if !info.is_reliable() {
        return None;
    }
    match info.lang() {
        whatlang::Lang::Deu => Some("de"),
        whatlang::Lang::Eng => Some("en"),
        _ => None,
    }
}

/// Facet for a label: lower-cased, leading `\` removed, `/` as hierarchy separator
/// (`\Inbox` → `/inbox`, `Work/Clients` → `/work/clients`).
pub fn label_facet(label: &str) -> Option<Facet> {
    let l = label.trim().trim_start_matches('\\').to_lowercase();
    let parts: Vec<&str> = l
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(Facet::from_path(parts))
    }
}

/// What gets indexed for one message.
#[derive(Debug, Clone, Default)]
pub struct IndexDoc {
    pub id: String,
    pub account: String,
    pub thread: String,
    pub date_ms: i64,
    pub from: Addr,
    pub to: Vec<Addr>,
    pub cc: Vec<Addr>,
    pub subject: String,
    pub body: String,
    pub attachment_names: Vec<String>,
    pub attachment_text: String,
    pub labels: Vec<String>,
    pub has_attachment: bool,
    pub folders: Vec<String>,
    pub deleted: bool,
    /// "de" | "en" | None (both)
    pub lang: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    /// Accounts that may appear in results (configured + active).
    pub accounts: Vec<String>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexHit {
    pub id: String,
    pub score: f32,
    pub date_ms: i64,
    /// Plain-text fragment around the best match.
    pub snippet: String,
    /// Same fragment with matches in `<b>…</b>` (HTML-escaped).
    pub snippet_html: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub total: usize,
    pub hits: Vec<IndexHit>,
    /// The fuzzy retry produced these results.
    pub fuzzy: bool,
}

pub struct MailIndex {
    index: Index,
    reader: IndexReader,
    /// `None` when opened read-only or after [`close`](Self::close).
    writer: Mutex<Option<IndexWriter>>,
    pub f: Fields,
    pending: AtomicUsize,
    /// The on-disk index was unusable and recreated: the caller should reindex.
    pub recreated: bool,
}

impl MailIndex {
    /// Open without a writer (e.g. `orbit-mail stats` while the service runs).
    pub fn open_readonly(dir: &Path) -> Result<Self> {
        let (schema, f) = schema();
        let d = tantivy::directory::MmapDirectory::open(dir)?;
        let index = Index::open_or_create(d, schema)?;
        register_tokenizers(&index);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;
        Ok(MailIndex {
            index,
            reader,
            writer: Mutex::new(None),
            f,
            pending: AtomicUsize::new(0),
            recreated: false,
        })
    }

    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let (schema, f) = schema();
        let open = |dir: &Path| -> Result<Index> {
            let d = tantivy::directory::MmapDirectory::open(dir)?;
            Ok(Index::open_or_create(d, schema.clone())?)
        };
        let (index, recreated) = match open(dir) {
            Ok(i) => (i, false),
            Err(e) => {
                let backup = dir.with_file_name(format!("index.broken-{}", orbit_core::now_ms()));
                tracing::warn!(error = %e, backup = %backup.display(), "index unusable (schema change?): recreating it; run a reindex");
                std::fs::rename(dir, &backup).context("moving the old index away")?;
                std::fs::create_dir_all(dir)?;
                (open(dir)?, true)
            }
        };
        Self::from_index(index, f, recreated)
    }

    pub fn open_in_ram() -> Result<Self> {
        let (schema, f) = schema();
        Self::from_index(Index::create_in_ram(schema), f, false)
    }

    fn from_index(index: Index, f: Fields, recreated: bool) -> Result<Self> {
        register_tokenizers(&index);
        let writer = index
            .writer_with_num_threads(1, WRITER_MEMORY)
            .context("opening the index writer (is another orbit-mail running?)")?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()?;
        Ok(MailIndex {
            index,
            reader,
            writer: Mutex::new(Some(writer)),
            f,
            pending: AtomicUsize::new(0),
            recreated,
        })
    }

    fn w(&self) -> std::sync::MutexGuard<'_, Option<IndexWriter>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Commit and release the writer (and its directory lock).
    pub fn close(&self) -> Result<()> {
        if let Some(mut w) = self.w().take() {
            w.commit()?;
            w.wait_merging_threads()?;
        }
        Ok(())
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    fn to_doc(&self, d: &IndexDoc) -> TantivyDocument {
        let f = &self.f;
        let mut doc = TantivyDocument::default();
        doc.add_text(f.id, &d.id);
        doc.add_text(f.account, &d.account);
        doc.add_text(f.thread, &d.thread);
        doc.add_i64(f.date, d.date_ms);
        doc.add_text(f.from, format!("{} {}", d.from.name, d.from.address));
        if !d.from.address.is_empty() {
            doc.add_text(f.from_addr, d.from.address.to_lowercase());
        }
        for a in &d.to {
            doc.add_text(f.to, a.display());
        }
        for a in &d.cc {
            doc.add_text(f.cc, a.display());
        }
        doc.add_text(f.subject, &d.subject);
        doc.add_text(f.subject_de, &d.subject);
        doc.add_text(f.subject_en, &d.subject);
        let body = crate::mime::truncate_chars(&d.body, STORED_BODY_CHARS);
        doc.add_text(f.body, body);
        let (de, en) = match d.lang.as_deref() {
            Some("de") => (true, false),
            Some("en") => (false, true),
            _ => (true, true),
        };
        if de {
            doc.add_text(f.body_de, &d.body);
        }
        if en {
            doc.add_text(f.body_en, &d.body);
        }
        if !d.attachment_names.is_empty() {
            doc.add_text(f.attachment_names, d.attachment_names.join("\n"));
        }
        if !d.attachment_text.is_empty() {
            doc.add_text(f.attachment_text, &d.attachment_text);
            let alang = detect_lang(&d.attachment_text);
            if alang != Some("en") {
                doc.add_text(f.attachment_text_de, &d.attachment_text);
            }
            if alang != Some("de") {
                doc.add_text(f.attachment_text_en, &d.attachment_text);
            }
        }
        for l in &d.labels {
            if let Some(facet) = label_facet(l) {
                doc.add_facet(f.labels, facet);
            }
        }
        doc.add_bool(f.has_attachment, d.has_attachment);
        for fo in &d.folders {
            doc.add_text(f.folder, fo);
        }
        doc.add_bool(f.deleted, d.deleted);
        doc
    }

    /// Add or replace (by id). Visible after the next [`commit`](Self::commit).
    pub fn upsert(&self, d: &IndexDoc) -> Result<()> {
        let doc = self.to_doc(d);
        let g = self.w();
        let w = g.as_ref().context("the index is closed or read-only")?;
        w.delete_term(Term::from_field_text(self.f.id, &d.id));
        w.add_document(doc)?;
        self.pending.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn delete(&self, id: &str) {
        if let Some(w) = self.w().as_ref() {
            w.delete_term(Term::from_field_text(self.f.id, id));
            self.pending.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn delete_all(&self) -> Result<()> {
        self.w()
            .as_mut()
            .context("the index is closed or read-only")?
            .delete_all_documents()?;
        self.pending.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Commit pending changes and make them visible to searches.
    pub fn commit(&self) -> Result<()> {
        if self.pending.swap(0, Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(w) = self.w().as_mut() {
            w.commit()?;
        }
        self.reader.reload()?;
        Ok(())
    }

    pub fn num_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    pub fn contains(&self, id: &str) -> bool {
        let s = self.reader.searcher();
        s.search(
            &TermQuery::new(
                Term::from_field_text(self.f.id, id),
                IndexRecordOption::Basic,
            ),
            &Count,
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    }

    // ------------------------------------------------------------ query building

    fn analyze(&self, field: Field, text: &str) -> Vec<(usize, String)> {
        let Ok(mut a) = self.index.tokenizer_for_field(field) else {
            return vec![];
        };
        let mut ts = a.token_stream(text);
        let mut out = vec![];
        while ts.advance() {
            let t = ts.token();
            out.push((t.position, t.text.clone()));
        }
        out
    }

    /// Term or phrase query for `text` in one field (analyzed with the field's tokenizer).
    fn field_query(&self, field: Field, text: &str, fuzzy: bool) -> Option<Box<dyn Query>> {
        let toks = self.analyze(field, text);
        match toks.len() {
            0 => None,
            1 => {
                let term = Term::from_field_text(field, &toks[0].1);
                let exact: Box<dyn Query> =
                    Box::new(TermQuery::new(term.clone(), IndexRecordOption::WithFreqs));
                let len = toks[0].1.chars().count();
                if !fuzzy || len < PREFIX_MIN_LEN {
                    return Some(exact);
                }
                let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Should, exact)];
                if len >= FUZZY_MIN_LEN {
                    clauses.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(
                            Box::new(FuzzyTermQuery::new(term.clone(), 1, true)),
                            0.5,
                        )),
                    ));
                }
                // Prefix: German compounds ("heizung" → "heizungswartung").
                clauses.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(FuzzyTermQuery::new_prefix(term, 0, false)),
                        0.4,
                    )),
                ));
                Some(Box::new(BooleanQuery::new(clauses)))
            }
            _ => {
                let terms = toks
                    .into_iter()
                    .map(|(p, t)| (p, Term::from_field_text(field, &t)))
                    .collect();
                Some(Box::new(PhraseQuery::new_with_offset(terms)))
            }
        }
    }

    /// Best of several fields (dismax with a small tie breaker), each boosted.
    fn multi(&self, fields: &[(Field, Score, bool)], text: &str, fuzzy: bool) -> Box<dyn Query> {
        let subs: Vec<Box<dyn Query>> = fields
            .iter()
            .filter_map(|(f, boost, fuzzable)| {
                self.field_query(*f, text, fuzzy && *fuzzable)
                    .map(|q| Box::new(BoostQuery::new(q, *boost)) as Box<dyn Query>)
            })
            .collect();
        if subs.is_empty() {
            // Nothing indexable (e.g. only punctuation): matches nothing rather than all.
            return Box::new(EmptyQuery);
        }
        Box::new(DisjunctionMaxQuery::with_tie_breaker(subs, 0.2))
    }

    fn text_fields(&self) -> Vec<(Field, Score, bool)> {
        let f = &self.f;
        vec![
            (f.subject, 3.0, true),
            (f.subject_de, 2.6, false),
            (f.subject_en, 2.6, false),
            (f.from, 2.0, true),
            (f.to, 1.2, false),
            (f.cc, 1.0, false),
            (f.body, 1.0, true),
            (f.body_de, 0.9, false),
            (f.body_en, 0.9, false),
            (f.attachment_names, 0.8, true),
            (f.attachment_text, 0.6, true),
            (f.attachment_text_de, 0.5, false),
            (f.attachment_text_en, 0.5, false),
        ]
    }

    fn term_query(&self, t: &Q, fuzzy: bool) -> Box<dyn Query> {
        let f = &self.f;
        match t {
            Q::Text(w) => self.multi(&self.text_fields(), w, fuzzy),
            Q::Phrase(p) => self.multi(&self.text_fields(), p, false),
            Q::From(v) => {
                let mut subs: Vec<Box<dyn Query>> = vec![];
                if let Some(q) = self.field_query(f.from, v, false) {
                    subs.push(q);
                }
                subs.push(Box::new(TermQuery::new(
                    Term::from_field_text(f.from_addr, &v.to_lowercase()),
                    IndexRecordOption::Basic,
                )));
                Box::new(BooleanQuery::new(
                    subs.into_iter().map(|q| (Occur::Should, q)).collect(),
                ))
            }
            Q::To(v) => self.multi(&[(f.to, 1.0, false), (f.cc, 0.8, false)], v, false),
            Q::Cc(v) => self.multi(&[(f.cc, 1.0, false)], v, false),
            Q::Subject(v) => self.multi(
                &[
                    (f.subject, 1.0, false),
                    (f.subject_de, 0.9, false),
                    (f.subject_en, 0.9, false),
                ],
                v,
                false,
            ),
            Q::Filename(v) => self.multi(&[(f.attachment_names, 1.0, false)], v, false),
            Q::Label(l) => match label_facet(l) {
                Some(facet) => Box::new(TermQuery::new(
                    Term::from_facet(f.labels, &facet),
                    IndexRecordOption::Basic,
                )),
                None => Box::new(EmptyQuery),
            },
            Q::Account(a) => Box::new(TermQuery::new(
                Term::from_field_text(f.account, &a.to_lowercase()),
                IndexRecordOption::Basic,
            )),
            Q::HasAttachment => Box::new(TermQuery::new(
                Term::from_field_bool(f.has_attachment, true),
                IndexRecordOption::Basic,
            )),
            Q::Deleted => Box::new(TermQuery::new(
                Term::from_field_bool(f.deleted, true),
                IndexRecordOption::Basic,
            )),
            Q::After(ms) => Box::new(RangeQuery::new(
                Bound::Included(Term::from_field_i64(f.date, *ms)),
                Bound::Unbounded,
            )),
            Q::Before(ms) => Box::new(RangeQuery::new(
                Bound::Unbounded,
                Bound::Excluded(Term::from_field_i64(f.date, *ms)),
            )),
        }
    }

    /// Translate the query AST.
    pub fn build_query(&self, n: &Node, fuzzy: bool) -> Box<dyn Query> {
        match n {
            Node::Term(t) => self.term_query(t, fuzzy),
            Node::Not(inner) => Box::new(BooleanQuery::new(vec![
                (Occur::Must, Box::new(AllQuery)),
                (Occur::MustNot, self.build_query(inner, fuzzy)),
            ])),
            Node::Or(v) => Box::new(BooleanQuery::new(
                v.iter()
                    .map(|c| (Occur::Should, self.build_query(c, fuzzy)))
                    .collect(),
            )),
            Node::And(v) => {
                if v.is_empty() {
                    return Box::new(AllQuery);
                }
                let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![];
                for c in v {
                    match c {
                        Node::Not(inner) => {
                            clauses.push((Occur::MustNot, self.build_query(inner, fuzzy)))
                        }
                        other => clauses.push((Occur::Must, self.build_query(other, fuzzy))),
                    }
                }
                if !clauses.iter().any(|(o, _)| *o == Occur::Must) {
                    clauses.push((Occur::Must, Box::new(AllQuery)));
                }
                Box::new(BooleanQuery::new(clauses))
            }
        }
    }

    fn with_account_filter(&self, q: Box<dyn Query>, accounts: &[String]) -> Box<dyn Query> {
        let filter: Vec<(Occur, Box<dyn Query>)> = accounts
            .iter()
            .map(|a| {
                (
                    Occur::Should,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.f.account, a),
                        IndexRecordOption::Basic,
                    )) as Box<dyn Query>,
                )
            })
            .collect();
        // The filter must not contribute to the score.
        Box::new(BooleanQuery::new(vec![
            (Occur::Must, q),
            (
                Occur::Must,
                Box::new(BoostQuery::new(Box::new(BooleanQuery::new(filter)), 0.0)),
            ),
        ]))
    }

    fn run(&self, q: &Node, opts: &SearchOpts, fuzzy: bool) -> Result<RunResult> {
        let searcher = self.reader.searcher();
        let query = self.with_account_filter(self.build_query(q, fuzzy), &opts.accounts);
        let limit = opts.limit.max(1);
        let date_of = |addr: DocAddress| -> i64 {
            searcher
                .doc::<TantivyDocument>(addr)
                .ok()
                .and_then(|d| d.get_first(self.f.date).and_then(|v| v.as_i64()))
                .unwrap_or(0)
        };
        if q.has_free_text() {
            let (n, top) = searcher.search(
                &query,
                &(
                    Count,
                    TopDocs::with_limit(limit)
                        .and_offset(opts.offset)
                        .order_by_score(),
                ),
            )?;
            Ok((
                n,
                top.into_iter().map(|(s, a)| (s, date_of(a), a)).collect(),
                query,
            ))
        } else {
            let (n, top) = searcher.search(
                &query,
                &(
                    Count,
                    TopDocs::with_limit(limit)
                        .and_offset(opts.offset)
                        .order_by_fast_field::<i64>("date", Order::Desc),
                ),
            )?;
            Ok((
                n,
                top.into_iter()
                    .map(|(d, a)| (1.0, d.unwrap_or(0), a))
                    .collect(),
                query,
            ))
        }
    }

    /// Which of `ids` match `filter` (no free text) within `accounts`.
    pub fn filter_ids(
        &self,
        filter: &Node,
        accounts: &[String],
        ids: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        if ids.is_empty() || accounts.is_empty() {
            return Ok(Default::default());
        }
        let terms: Vec<Term> = ids
            .iter()
            .map(|id| Term::from_field_text(self.f.id, id))
            .collect();
        let q = BooleanQuery::new(vec![
            (Occur::Must, self.build_query(filter, false)),
            (Occur::Must, Box::new(TermSetQuery::new(terms))),
        ]);
        let query = self.with_account_filter(Box::new(q), accounts);
        let searcher = self.reader.searcher();
        let top = searcher.search(&query, &TopDocs::with_limit(ids.len()).order_by_score())?;
        let mut out = std::collections::HashSet::new();
        for (_, addr) in top {
            let doc: TantivyDocument = searcher.doc(addr)?;
            if let Some(id) = doc.get_first(self.f.id).and_then(|v| v.as_str()) {
                out.insert(id.to_string());
            }
        }
        Ok(out)
    }

    /// Search. Results are BM25-ranked when the query has free text, else newest first.
    pub fn search(&self, q: &Node, opts: &SearchOpts) -> Result<SearchResult> {
        self.search_fuzzy(q, opts, true)
    }

    /// [`MailIndex::search`]; `allow_fuzzy: false` skips the typo-tolerant retry (used
    /// when matches by meaning cover loose queries; its loose hits would only add noise).
    pub fn search_fuzzy(
        &self,
        q: &Node,
        opts: &SearchOpts,
        allow_fuzzy: bool,
    ) -> Result<SearchResult> {
        if opts.accounts.is_empty() {
            return Ok(SearchResult::default());
        }
        let (mut total, mut top, mut query) = self.run(q, opts, false)?;
        let mut fuzzy = false;
        if allow_fuzzy && total < FUZZY_THRESHOLD && q.has_free_text() {
            let (t2, top2, q2) = self.run(q, opts, true)?;
            if t2 > total {
                (total, top, query, fuzzy) = (t2, top2, q2, true);
            }
        }
        let searcher = self.reader.searcher();
        let gens: Vec<SnippetGenerator> = [self.f.body, self.f.body_de, self.f.body_en]
            .iter()
            .filter_map(|f| {
                SnippetGenerator::create(&searcher, query.as_ref(), *f)
                    .ok()
                    .map(|mut g| {
                        g.set_max_num_chars(SNIPPET_CHARS);
                        g
                    })
            })
            .collect();
        let mut hits = Vec::with_capacity(top.len());
        for (score, date_ms, addr) in top {
            let doc: TantivyDocument = searcher.doc(addr)?;
            let id = doc
                .get_first(self.f.id)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let body = doc
                .get_first(self.f.body)
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let mut snippet = None;
            for g in &gens {
                let s = g.snippet(body);
                if !s.highlighted().is_empty() {
                    snippet = Some(s);
                    break;
                }
            }
            let (plain, html) = match snippet {
                Some(s) => (
                    s.fragment().trim().to_string(),
                    s.to_html().trim().to_string(),
                ),
                None => {
                    let p = crate::mime::preview(body, SNIPPET_CHARS);
                    let h = p
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    (p, h)
                }
            };
            hits.push(IndexHit {
                id,
                score,
                date_ms,
                snippet: crate::mime::preview(&plain, SNIPPET_CHARS + 20),
                snippet_html: html,
            });
        }
        Ok(SearchResult { total, hits, fuzzy })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::parse_at;

    const NOW: i64 = 1_760_000_000_000;
    const DAY: i64 = 86_400_000;

    fn addr(name: &str, a: &str) -> Addr {
        Addr {
            name: name.into(),
            address: a.into(),
        }
    }

    fn doc(id: &str, subject: &str, body: &str) -> IndexDoc {
        IndexDoc {
            id: id.into(),
            account: "acc".into(),
            thread: format!("t-{id}"),
            date_ms: NOW - DAY,
            from: addr("Someone", "someone@example.com"),
            subject: subject.into(),
            body: body.into(),
            lang: detect_lang(&format!("{subject}\n{body}")).map(String::from),
            ..Default::default()
        }
    }

    fn index(docs: &[IndexDoc]) -> MailIndex {
        let ix = MailIndex::open_in_ram().unwrap();
        for d in docs {
            ix.upsert(d).unwrap();
        }
        ix.commit().unwrap();
        ix
    }

    fn ids(ix: &MailIndex, q: &str) -> Vec<String> {
        let opts = SearchOpts {
            accounts: vec!["acc".into(), "other".into()],
            limit: 20,
            offset: 0,
        };
        let mut v: Vec<String> = ix
            .search(&parse_at(q, NOW).unwrap(), &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn german_stemming() {
        let ix = index(&[
            doc(
                "de1",
                "Mietvertrag",
                "Sehr geehrte Damen und Herren, die Kündigungsfristen für Ihre Wohnung haben sich geändert. Bitte beachten Sie die neuen Fristen und die Hinweise zur Wohnungsübergabe.",
            ),
            doc("x", "Unrelated", "Nothing to see here, just some words about the weather today."),
        ]);
        assert_eq!(detect_lang("Sehr geehrte Damen und Herren, die Kündigungsfristen für Ihre Wohnung haben sich geändert."), Some("de"));
        assert_eq!(ids(&ix, "Kündigungsfrist"), vec!["de1"]);
        assert_eq!(ids(&ix, "kundigungsfrist"), vec!["de1"], "ascii folding");
        assert_eq!(ids(&ix, "Kündigungsfristen"), vec!["de1"]);
    }

    #[test]
    fn english_stemming() {
        let ix = index(&[
            doc("en1", "Your monthly statement", "Hello, please find attached all invoices for the last quarter. Payment is due within thirty days of receipt."),
            doc("en2", "Lunch", "Shall we meet for lunch tomorrow at the usual place near the office?"),
        ]);
        assert_eq!(ids(&ix, "invoice"), vec!["en1"]);
        assert_eq!(ids(&ix, "invoices"), vec!["en1"]);
        assert_eq!(ids(&ix, "payments"), vec!["en1"], "payments -> payment");
    }

    #[test]
    fn operators_and_boosts() {
        let mut a = doc("a", "Invoice March", "see attachment");
        a.from = addr("ACME Billing", "billing@acme.example");
        a.has_attachment = true;
        a.attachment_names = vec!["invoice-03.pdf".into()];
        a.labels = vec!["\\Inbox".into(), "Finance/Taxes".into()];
        a.date_ms = NOW - 40 * DAY;
        let mut b = doc("b", "Re: lunch", "we talked about the invoice yesterday");
        b.from = addr("Bob", "bob@example.com");
        b.to = vec![addr("Alice", "alice@example.com")];
        b.labels = vec!["\\Sent".into()];
        b.date_ms = NOW - 2 * DAY;
        let mut c = doc("c", "Party", "come over");
        c.account = "other".into();
        c.cc = vec![addr("Carol", "carol@example.org")];
        let ix = index(&[a, b, c]);

        assert_eq!(ids(&ix, "from:acme"), vec!["a"]);
        assert_eq!(ids(&ix, "from:billing@acme.example"), vec!["a"]);
        assert_eq!(ids(&ix, "to:alice"), vec!["b"]);
        assert_eq!(ids(&ix, "to:carol"), vec!["c"], "to: includes cc");
        assert_eq!(ids(&ix, "cc:carol"), vec!["c"]);
        assert_eq!(ids(&ix, "subject:invoice"), vec!["a"]);
        assert_eq!(ids(&ix, "has:attachment"), vec!["a"]);
        assert_eq!(ids(&ix, "filename:pdf"), vec!["a"]);
        assert_eq!(ids(&ix, "label:inbox"), vec!["a"]);
        assert_eq!(ids(&ix, "label:finance"), vec!["a"], "parent facet");
        assert_eq!(ids(&ix, "label:Finance/Taxes"), vec!["a"]);
        assert_eq!(ids(&ix, "in:sent"), vec!["b"]);
        assert_eq!(ids(&ix, "account:other"), vec!["c"]);
        assert_eq!(ids(&ix, "newer_than:7d"), vec!["b", "c"]);
        assert_eq!(ids(&ix, "older_than:30d"), vec!["a"]);
        assert_eq!(ids(&ix, "invoice -from:bob"), vec!["a"]);
        assert_eq!(ids(&ix, "-invoice"), vec!["c"]);
        assert_eq!(ids(&ix, "party OR lunch"), vec!["b", "c"]);
        assert_eq!(ids(&ix, "\"talked about the invoice\""), vec!["b"]);
        assert_eq!(ids(&ix, "\"invoice talked\""), Vec::<String>::new());
        assert_eq!(ids(&ix, ""), vec!["a", "b", "c"]);
        let before = crate::query::day_start_ms(
            chrono::DateTime::from_timestamp_millis(NOW - 10 * DAY)
                .unwrap()
                .date_naive(),
        );
        let date = chrono::DateTime::from_timestamp_millis(before)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y/%m/%d")
            .to_string();
        assert_eq!(ids(&ix, &format!("before:{date}")), vec!["a"]);
        assert_eq!(ids(&ix, &format!("after:{date}")), vec!["b", "c"]);

        // Subject outranks body for the same word.
        let opts = SearchOpts {
            accounts: vec!["acc".into()],
            limit: 10,
            offset: 0,
        };
        let r = ix
            .search(&parse_at("invoice", NOW).unwrap(), &opts)
            .unwrap();
        assert_eq!(
            r.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(r.total, 2);
        // Account filter: "other" is not allowed here.
        assert!(ix
            .search(&parse_at("party", NOW).unwrap(), &opts)
            .unwrap()
            .hits
            .is_empty());
        // Without free text: newest first.
        let r = ix
            .search(&parse_at("label:inbox OR label:sent", NOW).unwrap(), &opts)
            .unwrap();
        assert_eq!(
            r.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["b", "a"]
        );
        // `*`: everything, newest first.
        let r = ix.search(&parse_at("*", NOW).unwrap(), &opts).unwrap();
        assert_eq!(
            (r.total, r.hits.first().map(|h| h.id.as_str())),
            (2, Some("b"))
        );
        // Offset.
        let r = ix
            .search(
                &parse_at("", NOW).unwrap(),
                &SearchOpts {
                    offset: 1,
                    ..opts.clone()
                },
            )
            .unwrap();
        assert_eq!(r.hits.len(), 1);
        assert_eq!(r.total, 2);
    }

    #[test]
    fn fuzzy_fallback() {
        let ix = index(&[
            doc(
                "f1",
                "Appointment confirmation",
                "Your appointment with the dentist is confirmed for Monday.",
            ),
            doc("f2", "Other", "Nothing related here at all."),
        ]);
        let opts = SearchOpts {
            accounts: vec!["acc".into()],
            limit: 10,
            offset: 0,
        };
        let r = ix
            .search(&parse_at("apointment", NOW).unwrap(), &opts)
            .unwrap();
        assert!(r.fuzzy);
        assert_eq!(
            r.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["f1"]
        );
        // Short terms are not fuzzed.
        let r = ix.search(&parse_at("dentst", NOW).unwrap(), &opts).unwrap();
        assert_eq!(r.hits.len(), 1, "6 chars, distance 1");
        let r = ix.search(&parse_at("mondy", NOW).unwrap(), &opts).unwrap();
        assert_eq!(r.hits.len(), 1);
        let r = ix.search(&parse_at("hre", NOW).unwrap(), &opts).unwrap();
        assert!(r.hits.is_empty(), "3 chars: no fuzzy");
        // Prefix fallback for German compounds.
        let ix2 = index(&[doc(
            "c1",
            "Heizungswartung am Montag",
            "Die jährliche Wartung findet statt.",
        )]);
        let r = ix2
            .search(&parse_at("heizung", NOW).unwrap(), &opts)
            .unwrap();
        assert_eq!(r.hits.len(), 1);
        assert!(r.fuzzy);
        // Exact hits do not trigger fuzzy.
        let r = ix
            .search(&parse_at("dentist", NOW).unwrap(), &opts)
            .unwrap();
        assert!(!r.fuzzy);
    }

    #[test]
    fn snippets_are_highlighted() {
        let long = format!(
            "{} The parcel tracking number is ZX123 and the courier arrives tomorrow. {}",
            "Lorem ipsum dolor sit amet. ".repeat(30),
            "Filler text. ".repeat(30)
        );
        let ix = index(&[doc("s1", "Delivery", &long), doc("s2", "Wohnung", "Die Kündigungsfristen stehen im Vertrag. Weitere Informationen folgen in Kürze, bitte haben Sie etwas Geduld.")]);
        let opts = SearchOpts {
            accounts: vec!["acc".into()],
            limit: 10,
            offset: 0,
        };
        let r = ix
            .search(&parse_at("courier", NOW).unwrap(), &opts)
            .unwrap();
        let h = &r.hits[0];
        assert!(h.snippet.contains("courier arrives"), "{}", h.snippet);
        assert!(
            h.snippet_html.contains("<b>courier</b>"),
            "{}",
            h.snippet_html
        );
        assert!(h.snippet.len() < 400);
        // Highlighting through the stemmed field.
        let r = ix
            .search(&parse_at("Kündigungsfrist", NOW).unwrap(), &opts)
            .unwrap();
        assert!(
            r.hits[0].snippet_html.contains("<b>Kündigungsfristen</b>"),
            "{}",
            r.hits[0].snippet_html
        );
    }

    #[test]
    fn upsert_replaces_and_delete() {
        let ix = index(&[doc("u1", "First", "alpha")]);
        ix.upsert(&doc("u1", "Second", "beta")).unwrap();
        ix.commit().unwrap();
        assert_eq!(ix.num_docs(), 1);
        assert_eq!(ids(&ix, "beta"), vec!["u1"]);
        assert!(ids(&ix, "alpha").is_empty());
        ix.delete("u1");
        ix.commit().unwrap();
        assert_eq!(ix.num_docs(), 0);
        assert!(!ix.contains("u1"));
    }

    #[test]
    fn labels() {
        assert_eq!(label_facet("\\Inbox").unwrap().to_string(), "/inbox");
        assert_eq!(
            label_facet("Work/Clients").unwrap().to_string(),
            "/work/clients"
        );
        assert!(label_facet("  ").is_none());
    }
}
