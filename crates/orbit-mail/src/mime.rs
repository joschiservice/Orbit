//! MIME parsing with Stalwart's `mail-parser`: headers (RFC 2047 decoded), the text body
//! (text/plain, or HTML converted to text), attachments, and attachment text for PDFs
//! (`pdf-extract`, size and time capped) and `text/*` parts.

use mail_parser::{MessageParser, MessagePart, MimeHeaders, PartType};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Text body indexed per message.
pub const MAX_BODY_CHARS: usize = 200_000;
/// Attachment text indexed per message.
pub const MAX_ATTACHMENT_TEXT_CHARS: usize = 200_000;
/// PDFs larger than this are not text-extracted.
pub const MAX_PDF_BYTES: usize = 15 * 1024 * 1024;
pub const PDF_TIMEOUT: Duration = Duration::from_secs(20);
/// Stuck PDF extractions (which cannot be killed) allowed before new ones are skipped.
const MAX_PDF_THREADS: usize = 2;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Addr {
    pub name: String,
    pub address: String,
}

impl Addr {
    pub fn display(&self) -> String {
        if self.name.is_empty() {
            self.address.clone()
        } else if self.address.is_empty() {
            self.name.clone()
        } else {
            format!("{} <{}>", self.name, self.address)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    pub index: usize,
    pub filename: String,
    pub mime: String,
    pub size: usize,
    #[serde(default)]
    pub inline: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedMail {
    /// Without angle brackets.
    pub message_id: Option<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub subject: String,
    pub from: Addr,
    pub to: Vec<Addr>,
    pub cc: Vec<Addr>,
    pub date_ms: Option<i64>,
    pub text: String,
    pub attachments: Vec<AttachmentInfo>,
}

impl ParsedMail {
    /// Attachments a user would call attachments (named, not inline images).
    pub fn has_attachments(&self) -> bool {
        self.attachments
            .iter()
            .any(|a| !(a.inline && a.mime.starts_with("image/")))
    }
    pub fn attachment_names(&self) -> Vec<String> {
        self.attachments
            .iter()
            .filter(|a| !a.filename.is_empty())
            .map(|a| a.filename.clone())
            .collect()
    }
}

fn addrs(list: Option<&mail_parser::Address<'_>>) -> Vec<Addr> {
    let Some(list) = list else { return vec![] };
    list.iter()
        .map(|m| Addr {
            name: header_text(m.name().unwrap_or_default()),
            address: m.address().unwrap_or_default().trim().to_lowercase(),
        })
        .filter(|a| !a.name.is_empty() || !a.address.is_empty())
        .collect()
}

/// A decoded header value, trimmed. Some (mostly Japanese) senders put raw 7-bit
/// ISO-2022-JP in headers instead of encoded words; those escape sequences are decoded here.
pub fn header_text(s: &str) -> String {
    let s = s.trim();
    if s.contains("\x1b$B") || s.contains("\x1b$@") || s.contains("\x1b(J") {
        let (text, _, had_errors) = encoding_rs::ISO_2022_JP.decode(s.as_bytes());
        if !had_errors {
            return text.trim().to_string();
        }
    }
    s.to_string()
}

fn strip_id(s: &str) -> String {
    s.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string()
}

fn id_list(v: &mail_parser::HeaderValue<'_>) -> Vec<String> {
    let all: Vec<String> = match v {
        mail_parser::HeaderValue::Text(t) => vec![strip_id(t)],
        mail_parser::HeaderValue::TextList(l) => l.iter().map(|t| strip_id(t)).collect(),
        _ => vec![],
    };
    all.into_iter().filter(|s| !s.is_empty()).collect()
}

fn mime_of(p: &MessagePart<'_>) -> String {
    match p.content_type() {
        Some(ct) => match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub).to_ascii_lowercase(),
            None => ct.ctype().to_ascii_lowercase(),
        },
        None => match &p.body {
            PartType::Message(_) => "message/rfc822".into(),
            PartType::Html(_) => "text/html".into(),
            PartType::Text(_) => "text/plain".into(),
            _ => "application/octet-stream".into(),
        },
    }
}

fn is_inline(p: &MessagePart<'_>) -> bool {
    matches!(p.body, PartType::InlineBinary(_))
        || p.content_disposition()
            .map(|d| d.is_inline())
            .unwrap_or(false)
}

fn attachment_info(index: usize, p: &MessagePart<'_>) -> AttachmentInfo {
    let mime = mime_of(p);
    let mut filename = p.attachment_name().unwrap_or_default().trim().to_string();
    if filename.is_empty() {
        if let PartType::Message(m) = &p.body {
            let subj = m.subject().unwrap_or("message").trim();
            filename = format!(
                "{}.eml",
                sanitize_filename(if subj.is_empty() { "message" } else { subj })
            );
        }
    }
    let size = match &p.body {
        PartType::Message(_) => p.offset_end.saturating_sub(p.offset_body) as usize,
        _ => p.len(),
    };
    AttachmentInfo {
        index,
        filename,
        mime,
        size,
        inline: is_inline(p),
    }
}

/// Text of a text/* or HTML part (HTML converted).
fn part_text(p: &MessagePart<'_>) -> Option<String> {
    match &p.body {
        PartType::Text(t) => Some(t.to_string()),
        PartType::Html(h) => Some(html_to_text(h)),
        _ => None,
    }
}

/// A filename safe to use on disk / in uploads.
pub fn sanitize_filename(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let out: String = out.trim().trim_matches('.').chars().take(120).collect();
    if out.is_empty() {
        "file".into()
    } else {
        out
    }
}

/// Collapse whitespace and cut to `max` chars.
pub fn preview(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(max.min(text.len()));
    let mut n = 0;
    for w in text.split_whitespace() {
        if n > 0 {
            out.push(' ');
            n += 1;
        }
        for c in w.chars() {
            if n >= max {
                return out;
            }
            out.push(c);
            n += 1;
        }
        if n >= max {
            break;
        }
    }
    out
}

pub fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Parse a raw message. Never fails: unparsable input yields empty fields.
pub fn parse(raw: &[u8]) -> ParsedMail {
    let Some(m) = MessageParser::default().parse(raw) else {
        return ParsedMail::default();
    };
    let mut text = String::new();
    for i in 0..m.text_body_count() {
        let t = match m.text_part(i as u32).map(|p| &p.body) {
            Some(PartType::Text(t)) => t.to_string(),
            // mail-parser drops <head> but not a <style> or <script> inside <body>.
            Some(PartType::Html(h)) => mail_parser::decoders::html::html_to_text(&strip_blocks(h)),
            _ => continue,
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&t);
        if text.len() > MAX_BODY_CHARS * 4 {
            break;
        }
    }
    let text = truncate_chars(text.trim(), MAX_BODY_CHARS).to_string();
    let attachments = m
        .attachments()
        .enumerate()
        .map(|(i, p)| attachment_info(i, p))
        .collect();
    ParsedMail {
        message_id: m.message_id().map(strip_id).filter(|s| !s.is_empty()),
        in_reply_to: id_list(m.in_reply_to()),
        references: id_list(m.references()),
        subject: header_text(m.subject().unwrap_or_default()),
        from: addrs(m.from()).into_iter().next().unwrap_or_default(),
        to: addrs(m.to()),
        cc: addrs(m.cc()),
        date_ms: m
            .date()
            .filter(|d| d.is_valid())
            .map(|d| d.to_timestamp() * 1000),
        text,
        attachments,
    }
}

/// Attachment `index` (as listed by [`parse`]) with its decoded bytes.
pub fn attachment(raw: &[u8], index: usize) -> Option<(AttachmentInfo, Vec<u8>)> {
    let m = MessageParser::default().parse(raw)?;
    let p = m.attachments().nth(index)?;
    let info = attachment_info(index, p);
    let bytes = match &p.body {
        // Nested messages are served as .eml.
        PartType::Message(_) => raw
            .get(p.offset_body as usize..p.offset_end as usize)
            .unwrap_or_default()
            .to_vec(),
        _ => p.contents().to_vec(),
    };
    Some((info, bytes))
}

static PDF_RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Extract text from a PDF on a separate thread, giving up after `timeout` (the thread
/// cannot be killed; at most [`MAX_PDF_THREADS`] may be stuck before PDFs are skipped).
pub fn pdf_text(bytes: Vec<u8>, timeout: Duration) -> Option<String> {
    if bytes.len() > MAX_PDF_BYTES
        || !bytes.starts_with(b"%PDF") && !bytes.windows(4).take(1024).any(|w| w == b"%PDF")
    {
        return None;
    }
    if PDF_RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_PDF_THREADS {
        PDF_RUNNING.fetch_sub(1, Ordering::SeqCst);
        tracing::warn!("skipping PDF text extraction: earlier extractions are still running");
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("pdf-extract".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(&bytes).ok())
                .ok()
                .flatten();
            PDF_RUNNING.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(r);
        });
    if spawned.is_err() {
        PDF_RUNNING.fetch_sub(1, Ordering::SeqCst);
        return None;
    }
    match rx.recv_timeout(timeout) {
        Ok(r) => r.map(|t| preview_lines(&t)),
        Err(_) => {
            tracing::warn!("PDF text extraction timed out");
            None
        }
    }
}

/// Normalize extracted text: trim lines, drop empty runs.
fn preview_lines(t: &str) -> String {
    t.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text of all attachments worth indexing: PDFs, `text/*` parts and nested messages.
/// Blocking (PDF extraction); call from `spawn_blocking`.
pub fn attachment_text(raw: &[u8]) -> String {
    let Some(m) = MessageParser::default().parse(raw) else {
        return String::new();
    };
    let mut out = String::new();
    for (i, p) in m.attachments().enumerate() {
        if out.chars().count() >= MAX_ATTACHMENT_TEXT_CHARS {
            break;
        }
        let info = attachment_info(i, p);
        let lower = info.filename.to_ascii_lowercase();
        let text = if info.mime == "application/pdf" || lower.ends_with(".pdf") {
            pdf_text(p.contents().to_vec(), PDF_TIMEOUT)
        } else if let PartType::Message(nested) = &p.body {
            nested.body_text(0).map(|t| t.into_owned())
        } else if info.size <= 2 * 1024 * 1024
            && (info.mime.starts_with("text/")
                || matches!(p.body, PartType::Text(_) | PartType::Html(_)))
        {
            part_text(p)
        } else {
            None
        };
        if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(t.trim());
        }
    }
    truncate_chars(&out, MAX_ATTACHMENT_TEXT_CHARS).to_string()
}

/// HTML without its `<style>` and `<script>` blocks (an unclosed one drops the rest).
fn strip_blocks(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while let Some(j) = ["<style", "<script"]
        .iter()
        .filter_map(|t| lower[i..].find(t).map(|j| (j, *t)))
        .min()
    {
        let (j, tag) = j;
        out.push_str(&html[i..i + j]);
        let close = if tag == "<style" {
            "</style>"
        } else {
            "</script>"
        };
        match lower[i + j..].find(close) {
            Some(k) => i += j + k + close.len(),
            None => return out,
        }
    }
    out.push_str(&html[i..]);
    out
}

/// Crude HTML → text for HTML attachments (bodies use mail-parser's conversion).
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !in_tag && (lower[i..].starts_with("<script") || lower[i..].starts_with("<style")) {
            let close = if lower[i..].starts_with("<script") {
                "</script>"
            } else {
                "</style>"
            };
            match lower[i..].find(close) {
                Some(j) => i += j + close.len(),
                None => break,
            }
            continue;
        }
        let c = html[i..].chars().next().unwrap();
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
        i += c.len_utf8();
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A tiny but valid PDF with one page of text (tests and fixtures).
pub fn make_test_pdf(text: &str) -> Vec<u8> {
    let content = format!(
        "BT /F1 18 Tf 72 720 Td ({}) Tj ET",
        text.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    );
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{}\nendstream", content.len(), content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![];
    for (i, o) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, o).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            xref
        )
        .as_bytes(),
    );
    pdf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn japanese_charsets() {
        // Raw ISO-2022-JP in the Subject (no encoded word), an encoded-word sender name
        // and an ISO-2022-JP body.
        let raw = b"From: =?ISO-2022-JP?B?GyRCRWw1fhsoQg==?= <shop@example.jp>\r\n\
Subject: \x1b$BCmJ8\x1b(B\r\n\
Content-Type: text/plain; charset=ISO-2022-JP\r\n\
\r\n\
\x1b$B$*CN$i$;\x1b(B\r\n";
        let m = parse(raw);
        assert_eq!(m.subject, "\u{6CE8}\u{6587}");
        assert_eq!(m.from.name, "\u{6771}\u{4EAC}");
        assert_eq!(m.text, "\u{304A}\u{77E5}\u{3089}\u{305B}");
        assert_eq!(header_text("  plain  "), "plain");
        // A <style> inside <body> is not text.
        let html = b"Content-Type: text/html\r\n\r\n<html><body><STYLE>@media screen { .c { x: 1 } }</style><p>Hello</p><script>a()</script> there</body></html>";
        let text = parse(html).text;
        assert!(
            text.contains("Hello")
                && text.contains("there")
                && !text.contains("@media")
                && !text.contains("a()"),
            "{text}"
        );
    }

    #[test]
    fn multipart_alternative() {
        let m = parse(&fixture("alternative.eml"));
        assert_eq!(m.subject, "Quarterly report");
        assert_eq!(
            m.from,
            Addr {
                name: "Alice Example".into(),
                address: "alice@example.com".into()
            }
        );
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.to[1].address, "carol@example.org");
        assert_eq!(m.cc[0].address, "dave@example.net");
        assert_eq!(m.message_id.as_deref(), Some("report-1@example.com"));
        assert_eq!(m.in_reply_to, vec!["root-0@example.com"]);
        assert_eq!(m.references, vec!["root-0@example.com"]);
        // text/plain wins over the HTML alternative.
        assert!(m.text.contains("plain text version"), "{}", m.text);
        assert!(!m.text.contains("<b>"));
        assert!(!m.text.contains("HTML version"));
        assert!(m.attachments.is_empty());
        assert_eq!(m.date_ms, Some(1_727_776_800_000));
    }

    #[test]
    fn html_only() {
        let m = parse(&fixture("html_only.eml"));
        assert!(m.text.contains("Your order 4711 has shipped"), "{}", m.text);
        assert!(!m.text.contains("<p>"));
        assert!(!m.text.contains("color:red"), "style dropped: {}", m.text);
    }

    #[test]
    fn german_rfc2047_umlauts() {
        let m = parse(&fixture("german.eml"));
        assert_eq!(m.subject, "Kündigungsfristen für Ihre Wohnung");
        assert_eq!(m.from.name, "Hausverwaltung Müller");
        assert_eq!(m.to[0].name, "Jürgen Weiß");
        assert!(
            m.text.contains("Kündigungsfrist beträgt drei Monate"),
            "{}",
            m.text
        );
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].filename, "Mietvertrag Änderung.pdf");
    }

    #[test]
    fn attachment_heavy() {
        let raw = fixture("attachments.eml");
        let m = parse(&raw);
        let names = m.attachment_names();
        assert_eq!(
            names,
            vec![
                "invoice-4711.pdf",
                "notes.txt",
                "photo.png",
                "forwarded.eml"
            ],
            "{:?}",
            m.attachments
        );
        assert!(m.has_attachments());
        assert_eq!(m.attachments[0].mime, "application/pdf");
        assert_eq!(m.attachments[2].mime, "image/png");
        let (info, bytes) = attachment(&raw, 1).unwrap();
        assert_eq!(info.filename, "notes.txt");
        assert_eq!(
            String::from_utf8(bytes).unwrap().trim(),
            "Remember the zebra crossing."
        );
        let (_, pdf) = attachment(&raw, 0).unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        let text = attachment_text(&raw);
        assert!(text.contains("Invoice 4711 total 99 EUR"), "{text}");
        assert!(text.contains("zebra crossing"), "{text}");
        assert!(text.contains("forwarded body text"), "{text}");
    }

    #[test]
    fn pdf_generation_and_extraction() {
        let pdf = make_test_pdf("Hello Orbit PDF");
        let t = pdf_text(pdf, PDF_TIMEOUT).unwrap();
        assert!(t.contains("Hello Orbit PDF"), "{t:?}");
        assert!(pdf_text(b"not a pdf".to_vec(), PDF_TIMEOUT).is_none());
    }

    #[test]
    fn helpers() {
        assert_eq!(preview("  a \n\n b   c ", 100), "a b c");
        assert_eq!(preview("abcdef", 3), "abc");
        assert_eq!(sanitize_filename("a/b:c?.pdf"), "a_b_c_.pdf");
        assert_eq!(
            html_to_text("<style>x{}</style><p>Hi&nbsp;there</p><script>evil()</script>"),
            "Hi there"
        );
        let garbage = parse(b"\x00\x01\x02");
        assert!(garbage.subject.is_empty());
    }
}
