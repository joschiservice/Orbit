//! Gmail-like query language.
//!
//! ```text
//! from:alice  to:bob  cc:carol  subject:invoice  label:work  in:inbox  account:me
//! has:attachment  filename:pdf  before:2024/01/31  after:2024-01-01
//! newer_than:7d  older_than:1y  (d, w, m, y, h)
//! "quoted phrase"  -excluded  a OR b  (grouping)
//! ```
//!
//! Terms are ANDed. `OR` (upper case) binds tighter than the implicit AND, like Gmail.
//! The AST is translated to Tantivy queries (`index.rs`) and, for light-mode server
//! fallback, to IMAP `SEARCH` criteria ([`to_imap_search`]) or Gmail `X-GM-RAW`.

use chrono::{NaiveDate, TimeZone};

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Term(Term),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Term {
    /// Free text word (BM25 over all text fields).
    Text(String),
    /// Quoted phrase.
    Phrase(String),
    From(String),
    To(String),
    Cc(String),
    Subject(String),
    Label(String),
    Account(String),
    Filename(String),
    HasAttachment,
    /// Inclusive lower bound (ms since epoch).
    After(i64),
    /// Exclusive upper bound (ms since epoch).
    Before(i64),
    /// `is:deleted` (archived copies of mail deleted on the server).
    Deleted,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("invalid query: {0}")]
pub struct QueryError(pub String);

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LParen,
    RParen,
    Or,
    Neg,
    /// (field, value, quoted)
    Word(Option<String>, String, bool),
}

fn lex(q: &str) -> Result<Vec<Tok>, QueryError> {
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    let read_quoted = |i: &mut usize| -> Result<String, QueryError> {
        // chars[*i] == '"'
        *i += 1;
        let mut s = String::new();
        while *i < chars.len() && chars[*i] != '"' {
            s.push(chars[*i]);
            *i += 1;
        }
        if *i >= chars.len() {
            return Err(QueryError("unterminated quote".into()));
        }
        *i += 1;
        Ok(s)
    };
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' | '{' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' | '}' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '-' if i + 1 < chars.len() && !chars[i + 1].is_whitespace() => {
                out.push(Tok::Neg);
                i += 1;
            }
            '"' => {
                let s = read_quoted(&mut i)?;
                out.push(Tok::Word(None, s, true));
            }
            _ => {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '(' | ')' | '"' | '{' | '}')
                {
                    if chars[i] == ':' {
                        break;
                    }
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if i < chars.len()
                    && chars[i] == ':'
                    && !word.is_empty()
                    && i + 1 < chars.len()
                    && !chars[i + 1].is_whitespace()
                {
                    i += 1;
                    let field = word.to_ascii_lowercase();
                    if chars[i] == '"' {
                        let v = read_quoted(&mut i)?;
                        out.push(Tok::Word(Some(field), v, true));
                    } else {
                        let vs = i;
                        while i < chars.len()
                            && !chars[i].is_whitespace()
                            && !matches!(chars[i], '(' | ')' | '"' | '{' | '}')
                        {
                            i += 1;
                        }
                        let v: String = chars[vs..i].iter().collect();
                        out.push(Tok::Word(Some(field), v, false));
                    }
                } else {
                    // A ':' not followed by a value stays part of the word.
                    let mut w = word;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], '(' | ')' | '"' | '{' | '}')
                    {
                        w.push(chars[i]);
                        i += 1;
                    }
                    if w == "OR" || w == "|" {
                        out.push(Tok::Or);
                    } else if w == "AND" {
                        // implicit
                    } else {
                        out.push(Tok::Word(None, w, false));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Parse a date `YYYY/MM/DD`, `YYYY-MM-DD`, `YYYY/M/D` or a unix timestamp (seconds).
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    if s.chars().all(|c| c.is_ascii_digit()) && s.len() >= 9 {
        return chrono::DateTime::from_timestamp(s.parse().ok()?, 0).map(|d| d.date_naive());
    }
    let parts: Vec<&str> = s.split(['/', '-', '.']).collect();
    if parts.len() != 3 {
        return None;
    }
    NaiveDate::from_ymd_opt(
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    )
}

/// Start of a local calendar day in ms.
pub fn day_start_ms(d: NaiveDate) -> i64 {
    let naive = d.and_hms_opt(0, 0, 0).expect("midnight");
    match chrono::Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            t.timestamp_millis()
        }
        chrono::LocalResult::None => naive.and_utc().timestamp_millis(),
    }
}

/// `7d`, `2w`, `3m`, `1y`, `12h` → milliseconds.
pub fn parse_age(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    let day = 86_400_000i64;
    let ms = match unit {
        "h" => 3_600_000,
        "d" => day,
        "w" => 7 * day,
        "m" => 30 * day,
        "y" => 365 * day,
        _ => return None,
    };
    n.checked_mul(ms)
}

fn term_for(
    field: Option<&str>,
    value: &str,
    quoted: bool,
    now_ms: i64,
) -> Result<Node, QueryError> {
    let v = value.trim().to_string();
    // `*` (models write it for "all mail") matches everything: newest first.
    if field.is_none() && !quoted && !v.is_empty() && v.chars().all(|c| c == '*') {
        return Ok(Node::And(vec![]));
    }
    let t = match field {
        None => {
            if quoted {
                Term::Phrase(v)
            } else {
                Term::Text(v)
            }
        }
        Some("from") => Term::From(v),
        Some("to") => Term::To(v),
        Some("cc") => Term::Cc(v),
        Some("subject") => Term::Subject(v),
        Some("label") | Some("in") | Some("folder") => Term::Label(v),
        Some("account") => Term::Account(v),
        Some("filename") => Term::Filename(v),
        Some("has") => match v.to_ascii_lowercase().as_str() {
            "attachment" | "attachments" => Term::HasAttachment,
            other => {
                return Err(QueryError(format!(
                    "unsupported has:{other} (only has:attachment)"
                )))
            }
        },
        Some("is") => match v.to_ascii_lowercase().as_str() {
            "deleted" => Term::Deleted,
            other => {
                return Err(QueryError(format!(
                    "unsupported is:{other} (only is:deleted)"
                )))
            }
        },
        Some("before") | Some("after") => {
            let d = parse_date(&v).ok_or_else(|| {
                QueryError(format!("bad date {v:?} (use YYYY/MM/DD or YYYY-MM-DD)"))
            })?;
            if field == Some("before") {
                Term::Before(day_start_ms(d))
            } else {
                Term::After(day_start_ms(d))
            }
        }
        Some("newer_than") | Some("newer") => Term::After(
            now_ms
                - parse_age(&v).ok_or_else(|| {
                    QueryError(format!("bad age {v:?} (use e.g. 7d, 2w, 3m, 1y)"))
                })?,
        ),
        Some("older_than") | Some("older") => Term::Before(
            now_ms
                - parse_age(&v).ok_or_else(|| {
                    QueryError(format!("bad age {v:?} (use e.g. 7d, 2w, 3m, 1y)"))
                })?,
        ),
        // Unknown operator: search the literal text.
        Some(f) => Term::Text(format!("{f}:{v}")),
    };
    Ok(Node::Term(t))
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    now_ms: i64,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn and_expr(&mut self, depth: usize) -> Result<Node, QueryError> {
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            if *t == Tok::RParen {
                if depth == 0 {
                    self.pos += 1; // stray ')'
                    continue;
                }
                break;
            }
            items.push(self.or_expr(depth)?);
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Node::And(items)
        })
    }
    fn or_expr(&mut self, depth: usize) -> Result<Node, QueryError> {
        let mut items = vec![self.unary(depth)?];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            if matches!(self.peek(), None | Some(Tok::RParen)) {
                break;
            }
            items.push(self.unary(depth)?);
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Node::Or(items)
        })
    }
    fn unary(&mut self, depth: usize) -> Result<Node, QueryError> {
        match self.peek().cloned() {
            Some(Tok::Neg) => {
                self.pos += 1;
                Ok(Node::Not(Box::new(self.unary(depth)?)))
            }
            Some(Tok::LParen) => {
                self.pos += 1;
                let inner = self.and_expr(depth + 1)?;
                if self.peek() == Some(&Tok::RParen) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            Some(Tok::Word(f, v, q)) => {
                self.pos += 1;
                term_for(f.as_deref(), &v, q, self.now_ms)
            }
            Some(Tok::Or) => {
                // Leading OR: treat as the word "or".
                self.pos += 1;
                Ok(Node::Term(Term::Text("or".into())))
            }
            Some(Tok::RParen) | None => Ok(Node::And(vec![])),
        }
    }
}

/// Parse a query; `now_ms` anchors `newer_than`/`older_than`.
pub fn parse_at(q: &str, now_ms: i64) -> Result<Node, QueryError> {
    let toks = lex(q)?;
    let mut p = Parser {
        toks,
        pos: 0,
        now_ms,
    };
    Ok(simplify(p.and_expr(0)?))
}

pub fn parse(q: &str) -> Result<Node, QueryError> {
    parse_at(q, orbit_core::now_ms())
}

fn simplify(n: Node) -> Node {
    match n {
        Node::And(v) => {
            let mut out = Vec::new();
            for c in v.into_iter().map(simplify) {
                match c {
                    Node::And(inner) => out.extend(inner),
                    other => out.push(other),
                }
            }
            if out.len() == 1 {
                out.pop().unwrap()
            } else {
                Node::And(out)
            }
        }
        Node::Or(v) => {
            let v: Vec<Node> = v
                .into_iter()
                .map(simplify)
                .filter(|c| *c != Node::And(vec![]))
                .collect();
            match v.len() {
                0 => Node::And(vec![]),
                1 => v.into_iter().next().unwrap(),
                _ => Node::Or(v),
            }
        }
        Node::Not(b) => Node::Not(Box::new(simplify(*b))),
        t => t,
    }
}

impl Node {
    pub fn is_empty(&self) -> bool {
        matches!(self, Node::And(v) if v.is_empty())
    }

    /// Visit every term with its polarity (`true` = positive).
    pub fn walk(&self, f: &mut impl FnMut(&Term, bool)) {
        fn rec(n: &Node, pos: bool, f: &mut impl FnMut(&Term, bool)) {
            match n {
                Node::And(v) | Node::Or(v) => v.iter().for_each(|c| rec(c, pos, f)),
                Node::Not(b) => rec(b, !pos, f),
                Node::Term(t) => f(t, pos),
            }
        }
        rec(self, true, f)
    }

    /// Positive free-text terms/phrases (decide BM25 vs date ordering, fuzzy retries).
    pub fn has_free_text(&self) -> bool {
        let mut any = false;
        self.walk(&mut |t, pos| {
            if pos && matches!(t, Term::Text(_) | Term::Phrase(_)) {
                any = true
            }
        });
        any
    }

    /// The positive free-text words and phrases, for semantic search.
    pub fn free_text(&self) -> String {
        let mut out: Vec<String> = vec![];
        self.walk(&mut |t, pos| {
            if let (true, Term::Text(w) | Term::Phrase(w)) = (pos, t) {
                out.push(w.clone())
            }
        });
        out.join(" ")
    }

    /// The query without its positive free text: the filters (sender, dates, labels,
    /// exclusions …) that semantic matches must also satisfy. An `OR` that involves free
    /// text is dropped as a whole.
    pub fn without_free_text(&self) -> Node {
        fn strip(n: &Node) -> Option<Node> {
            match n {
                Node::Term(Term::Text(_) | Term::Phrase(_)) => None,
                Node::Term(_) | Node::Not(_) => Some(n.clone()),
                Node::And(v) => Some(Node::And(v.iter().filter_map(strip).collect())),
                Node::Or(v) => {
                    let kept: Vec<Node> = v.iter().filter_map(strip).collect();
                    (kept.len() == v.len()).then_some(Node::Or(kept))
                }
            }
        }
        simplify(strip(self).unwrap_or(Node::And(vec![])))
    }

    /// Account ids named by top-level positive `account:` terms.
    pub fn accounts(&self) -> Vec<String> {
        let mut out = Vec::new();
        let top: Vec<&Node> = match self {
            Node::And(v) => v.iter().collect(),
            n => vec![n],
        };
        for n in top {
            match n {
                Node::Term(Term::Account(a)) => out.push(a.to_ascii_lowercase()),
                Node::Or(v) => {
                    for c in v {
                        if let Node::Term(Term::Account(a)) = c {
                            out.push(a.to_ascii_lowercase())
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// The query's lower date bound from top-level positive `after:`/`newer_than:` terms.
    pub fn lower_date_bound(&self) -> Option<i64> {
        let top: Vec<&Node> = match self {
            Node::And(v) => v.iter().collect(),
            n => vec![n],
        };
        top.iter()
            .filter_map(|n| match n {
                Node::Term(Term::After(ms)) => Some(*ms),
                _ => None,
            })
            .max()
    }
}

fn imap_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%d-%b-%Y")
                .to_string()
        })
        .unwrap_or_default()
}

/// Translate to IMAP `SEARCH` criteria (RFC 3501). Terms without an IMAP equivalent
/// (`label:`, `account:`, `has:attachment`, `filename:`) are dropped; returns `None` when
/// nothing searchable remains. `literal_plus` enables `{n+}` literals for non-ASCII text.
pub fn to_imap_search(n: &Node, literal_plus: bool) -> Option<String> {
    fn s(v: &str, lp: bool) -> String {
        crate::imap::search_string(v, lp)
    }
    fn rec(n: &Node, lp: bool) -> Option<String> {
        match n {
            Node::And(v) => {
                let parts: Vec<String> = v.iter().filter_map(|c| rec(c, lp)).collect();
                match parts.len() {
                    0 => None,
                    1 => parts.into_iter().next(),
                    _ => Some(format!("({})", parts.join(" "))),
                }
            }
            Node::Or(v) => {
                let parts: Vec<String> = v.iter().filter_map(|c| rec(c, lp)).collect();
                if parts.len() != v.len() {
                    // An untranslatable branch would make OR too narrow; widen to "any".
                    return None;
                }
                let mut it = parts.into_iter();
                let first = it.next()?;
                Some(it.fold(first, |acc, p| format!("OR {acc} {p}")))
            }
            Node::Not(b) => rec(b, lp).map(|c| format!("NOT {c}")),
            Node::Term(t) => match t {
                Term::Text(w) | Term::Phrase(w) => Some(format!("TEXT {}", s(w, lp))),
                Term::From(w) => Some(format!("FROM {}", s(w, lp))),
                Term::To(w) => Some(format!("OR TO {} CC {}", s(w, lp), s(w, lp))),
                Term::Cc(w) => Some(format!("CC {}", s(w, lp))),
                Term::Subject(w) => Some(format!("SUBJECT {}", s(w, lp))),
                Term::After(ms) => Some(format!("SINCE {}", imap_date(*ms))),
                Term::Before(ms) => Some(format!("BEFORE {}", imap_date(*ms))),
                Term::Label(_)
                | Term::Account(_)
                | Term::HasAttachment
                | Term::Filename(_)
                | Term::Deleted => None,
            },
        }
    }
    let c = rec(n, literal_plus)?;
    let c = c
        .strip_prefix('(')
        .and_then(|x| x.strip_suffix(')'))
        .filter(|_| matches!(n, Node::And(_)))
        .map(String::from)
        .unwrap_or(c);
    let needs_charset = !c.is_ascii();
    Some(if needs_charset {
        format!("CHARSET UTF-8 {c}")
    } else {
        c
    })
}

/// The query as Gmail's own search syntax (`X-GM-RAW`): the user's text minus the
/// Orbit-only `account:` operator.
pub fn to_gmail_raw(q: &str) -> String {
    q.split_whitespace()
        .filter(|w| !w.to_ascii_lowercase().starts_with("account:"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_760_000_000_000;

    fn p(q: &str) -> Node {
        parse_at(q, NOW).unwrap()
    }
    fn t(x: Term) -> Node {
        Node::Term(x)
    }

    #[test]
    fn free_text_split() {
        let q = p("kaution \"neue wohnung\" from:vermieter newer_than:1y -werbung");
        assert_eq!(q.free_text(), "kaution neue wohnung");
        let f = q.without_free_text();
        assert!(!f.has_free_text());
        assert_eq!(f.free_text(), "");
        assert!(matches!(&f, Node::And(v) if v.len() == 3), "{f:?}");
        assert!(p("rent OR miete").without_free_text().is_empty());
        assert!(p("").without_free_text().is_empty());
    }

    #[test]
    fn free_text_and_phrases() {
        assert_eq!(p("hello"), t(Term::Text("hello".into())));
        assert_eq!(
            p("hello world"),
            Node::And(vec![
                t(Term::Text("hello".into())),
                t(Term::Text("world".into()))
            ])
        );
        assert_eq!(
            p("\"tax return\" 2024"),
            Node::And(vec![
                t(Term::Phrase("tax return".into())),
                t(Term::Text("2024".into()))
            ])
        );
        assert!(p("").is_empty());
        assert!(p("*").is_empty());
        assert_eq!(p("* from:anna"), t(Term::From("anna".into())));
        assert_eq!(p("\"*\""), t(Term::Phrase("*".into())));
        assert!(parse_at("\"open", NOW).is_err());
    }

    #[test]
    fn gmail_operators() {
        assert_eq!(
            p("from:alice@example.com subject:\"Ihre Rechnung\" has:attachment label:Work/Clients"),
            Node::And(vec![
                t(Term::From("alice@example.com".into())),
                t(Term::Subject("Ihre Rechnung".into())),
                t(Term::HasAttachment),
                t(Term::Label("Work/Clients".into())),
            ])
        );
        assert_eq!(p("in:inbox"), t(Term::Label("inbox".into())));
        assert_eq!(
            p("filename:pdf account:me"),
            Node::And(vec![
                t(Term::Filename("pdf".into())),
                t(Term::Account("me".into()))
            ])
        );
        assert_eq!(p("To:bob"), t(Term::To("bob".into())));
        assert_eq!(p("cc:carol"), t(Term::Cc("carol".into())));
        // Unknown operators are plain text.
        assert_eq!(p("foo:bar"), t(Term::Text("foo:bar".into())));
        // A trailing colon stays in the word.
        assert_eq!(p("note:"), t(Term::Text("note:".into())));
        assert!(parse_at("has:spaceship", NOW).is_err());
    }

    #[test]
    fn dates() {
        let a = day_start_ms(NaiveDate::from_ymd_opt(2024, 1, 31).unwrap());
        assert_eq!(p("after:2024/01/31"), t(Term::After(a)));
        assert_eq!(p("after:2024-01-31"), t(Term::After(a)));
        assert_eq!(p("before:2024/1/31"), t(Term::Before(a)));
        assert_eq!(p("newer_than:7d"), t(Term::After(NOW - 7 * 86_400_000)));
        assert_eq!(p("older_than:1y"), t(Term::Before(NOW - 365 * 86_400_000)));
        assert_eq!(p("newer_than:12h"), t(Term::After(NOW - 12 * 3_600_000)));
        assert!(parse_at("after:yesterday", NOW).is_err());
        assert!(parse_at("newer_than:7x", NOW).is_err());
        assert_eq!(
            parse_date("1388552400"),
            NaiveDate::from_ymd_opt(2014, 1, 1)
        );
    }

    #[test]
    fn negation_or_grouping() {
        assert_eq!(
            p("-spam"),
            Node::Not(Box::new(t(Term::Text("spam".into()))))
        );
        assert_eq!(
            p("-from:noreply"),
            Node::Not(Box::new(t(Term::From("noreply".into()))))
        );
        assert_eq!(
            p("a OR b"),
            Node::Or(vec![t(Term::Text("a".into())), t(Term::Text("b".into()))])
        );
        // OR binds tighter than AND.
        assert_eq!(
            p("x a OR b y"),
            Node::And(vec![
                t(Term::Text("x".into())),
                Node::Or(vec![t(Term::Text("a".into())), t(Term::Text("b".into()))]),
                t(Term::Text("y".into())),
            ])
        );
        assert_eq!(
            p("(from:a OR from:b) -label:spam"),
            Node::And(vec![
                Node::Or(vec![t(Term::From("a".into())), t(Term::From("b".into()))]),
                Node::Not(Box::new(t(Term::Label("spam".into())))),
            ])
        );
        // lower-case "or" is a word; a hyphen inside a word is kept.
        assert_eq!(
            p("this or that"),
            Node::And(vec![
                t(Term::Text("this".into())),
                t(Term::Text("or".into())),
                t(Term::Text("that".into()))
            ])
        );
        assert_eq!(p("e-mail"), t(Term::Text("e-mail".into())));
        assert_eq!(
            p("a - b"),
            Node::And(vec![
                t(Term::Text("a".into())),
                t(Term::Text("-".into())),
                t(Term::Text("b".into()))
            ])
        );
        assert!(p("unbalanced ) (x").has_free_text());
    }

    #[test]
    fn helpers() {
        let n = p("account:Work invoice newer_than:30d");
        assert_eq!(n.accounts(), vec!["work"]);
        assert!(n.has_free_text());
        assert_eq!(n.lower_date_bound(), Some(NOW - 30 * 86_400_000));
        assert!(!p("from:x -foo").has_free_text());
        assert_eq!(
            to_gmail_raw("account:me from:bob has:attachment"),
            "from:bob has:attachment"
        );
    }

    #[test]
    fn imap_translation() {
        assert_eq!(
            to_imap_search(&p("invoice"), false).unwrap(),
            "TEXT \"invoice\""
        );
        assert_eq!(
            to_imap_search(&p("from:bob subject:report"), false).unwrap(),
            "FROM \"bob\" SUBJECT \"report\""
        );
        assert_eq!(
            to_imap_search(&p("a OR b"), false).unwrap(),
            "OR TEXT \"a\" TEXT \"b\""
        );
        assert_eq!(
            to_imap_search(&p("a OR b OR c"), false).unwrap(),
            "OR OR TEXT \"a\" TEXT \"b\" TEXT \"c\""
        );
        assert_eq!(
            to_imap_search(&p("-spam x"), false).unwrap(),
            "NOT TEXT \"spam\" TEXT \"x\""
        );
        let d = to_imap_search(&p("after:2024/01/31 before:2024/03/01"), false).unwrap();
        assert_eq!(d, "SINCE 31-Jan-2024 BEFORE 01-Mar-2024");
        assert_eq!(
            to_imap_search(&p("to:bob"), false).unwrap(),
            "OR TO \"bob\" CC \"bob\""
        );
        assert_eq!(to_imap_search(&p("label:x has:attachment"), false), None);
        assert_eq!(to_imap_search(&p("label:x OR foo"), false), None);
        assert_eq!(
            to_imap_search(&p("Kündigung"), true).unwrap(),
            "CHARSET UTF-8 TEXT {10+}\r\nKündigung"
        );
        assert_eq!(
            to_imap_search(&p("(a b) c"), false).unwrap(),
            "TEXT \"a\" TEXT \"b\" TEXT \"c\""
        );
        assert_eq!(
            to_imap_search(&p("x (a OR b c)"), false).unwrap(),
            "TEXT \"x\" OR TEXT \"a\" TEXT \"b\" TEXT \"c\""
        );
    }
}
