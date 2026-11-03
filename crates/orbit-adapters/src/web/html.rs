//! HTML → readable text.

use scraper::{ElementRef, Html, Node, Selector};

const SKIP: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "canvas", "iframe", "object", "embed", "nav",
    "head", "select", "link", "meta",
];

const BLOCK: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "tr",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "aside",
    "pre",
    "blockquote",
    "hr",
    "form",
    "figure",
    "figcaption",
    "address",
    "details",
    "summary",
    "fieldset",
    "legend",
    "caption",
    "body",
    "html",
    "label",
];

fn skip(el: &ElementRef) -> bool {
    let v = el.value();
    if SKIP.contains(&v.name()) {
        return true;
    }
    v.attr("hidden").is_some()
        || v.attr("aria-hidden")
            .map(|a| a.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        || v.attr("role")
            .map(|r| r.eq_ignore_ascii_case("navigation"))
            .unwrap_or(false)
}

fn walk(el: ElementRef, out: &mut String, pre: bool) {
    for child in el.children() {
        match child.value() {
            Node::Text(t) if pre => out.push_str(t),
            // Whitespace (including newlines) inside text is a plain space in HTML.
            Node::Text(t) => out.extend(t.chars().map(|c| if c.is_whitespace() { ' ' } else { c })),
            Node::Element(_) => {
                if let Some(ce) = ElementRef::wrap(child) {
                    if skip(&ce) {
                        continue;
                    }
                    let name = ce.value().name();
                    let block = BLOCK.contains(&name);
                    if block {
                        out.push('\n');
                    } else if name == "td" || name == "th" {
                        out.push(' ');
                    }
                    walk(ce, out, pre || name == "pre");
                    if block {
                        out.push('\n');
                    }
                }
            }
            _ => {}
        }
    }
}

/// Collapse whitespace within lines and drop empty lines.
pub fn normalize_lines(s: &str) -> String {
    s.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn element_text(el: ElementRef) -> String {
    let mut raw = String::new();
    walk(el, &mut raw, false);
    normalize_lines(&raw)
}

pub struct Extracted {
    pub title: String,
    pub text: String,
    /// `None` when no selector was given.
    pub region: Option<String>,
}

/// Parse a CSS selector (validates user input).
pub fn parse_selector(sel: &str) -> Result<Selector, String> {
    Selector::parse(sel).map_err(|e| format!("{e:?}"))
}

pub fn extract(html: &str, selector: Option<&Selector>) -> Extracted {
    let doc = Html::parse_document(html);
    let title_sel = Selector::parse("title").expect("static selector");
    let h1_sel = Selector::parse("h1").expect("static selector");
    let mut title = doc
        .select(&title_sel)
        .next()
        .map(|t| {
            t.text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if title.is_empty() {
        title = doc
            .select(&h1_sel)
            .next()
            .map(element_text)
            .unwrap_or_default()
            .replace('\n', " ");
    }
    let text = element_text(doc.root_element());
    let region = selector.map(|s| {
        doc.select(s)
            .map(element_text)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    });
    Extracted {
        title,
        text,
        region,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_text() {
        let html = r#"<html><head><title> My  Page </title><style>.x{}</style><script>var a=1;</script></head>
        <body><nav><a href="/">Home</a> <a>About</a></nav>
        <h1>Hello</h1><p>First   para with <b>bold</b>
        text.</p><div hidden>secret</div><ul><li>one</li><li>two</li></ul>
        <table><tr><td>a</td><td>b</td></tr></table>
        <div id="price"><span>12,99</span> EUR</div></body></html>"#;
        let sel = parse_selector("#price").unwrap();
        let e = extract(html, Some(&sel));
        assert_eq!(e.title, "My Page");
        assert_eq!(
            e.text,
            "Hello\nFirst para with bold text.\none\ntwo\na b\n12,99 EUR"
        );
        assert_eq!(e.region.as_deref(), Some("12,99 EUR"));
        assert!(parse_selector("##bad[").is_err());
    }
}
