//! Small line/sentence-level text diff for change notifications.

/// Maximum output length of [`text_diff`] in chars.
pub const DIFF_MAX_CHARS: usize = 2000;
const MAX_UNITS: usize = 2000;

/// Diff two texts at line/sentence granularity.
///
/// Each line is split into sentences, whitespace is collapsed and empty units dropped.
/// The result lists removed units as `- ...` and added units as `+ ...` in document
/// order (no context lines), capped at ~2k chars with a trailing `… (N more changes)`.
/// Returns an empty string when there is no textual change.
pub fn text_diff(old: &str, new: &str) -> String {
    let a = units(old);
    let b = units(new);
    let ops = diff_units(&a, &b);
    let mut out = String::new();
    let total = ops.len();
    for (i, (sign, text)) in ops.iter().enumerate() {
        let line = format!("{sign} {text}\n");
        if out.chars().count() + line.chars().count() > DIFF_MAX_CHARS {
            let remaining = total - i;
            if out.is_empty() {
                // A single huge unit: include a truncated version.
                out.push_str(&crate::common::truncate_chars(&line, DIFF_MAX_CHARS - 40));
                out.push_str("…\n");
                if remaining > 1 {
                    out.push_str(&format!("… ({} more changes)\n", remaining - 1));
                }
            } else {
                out.push_str(&format!("… ({remaining} more changes)\n"));
            }
            break;
        }
        out.push_str(&line);
    }
    out.trim_end().to_string()
}

fn units(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            continue;
        }
        let mut start = 0;
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        for (k, &(i, c)) in chars.iter().enumerate() {
            if matches!(c, '.' | '!' | '?')
                && chars.get(k + 1).map(|&(_, n)| n == ' ').unwrap_or(false)
            {
                let s = line[start..i + c.len_utf8()].trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
                start = i + c.len_utf8();
            }
        }
        let s = line[start..].trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    out
}

/// Returns ('-'|'+', unit) operations in order.
fn diff_units(a: &[String], b: &[String]) -> Vec<(char, String)> {
    // Trim common prefix and suffix.
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf]
    {
        suf += 1;
    }
    let a = &a[pre..a.len() - suf];
    let b = &b[pre..b.len() - suf];
    if a.len() > MAX_UNITS || b.len() > MAX_UNITS {
        // Too large for LCS: fall back to set difference in order.
        let bs: std::collections::HashSet<&String> = b.iter().collect();
        let as_: std::collections::HashSet<&String> = a.iter().collect();
        let mut ops: Vec<(char, String)> = a
            .iter()
            .filter(|x| !bs.contains(x))
            .map(|x| ('-', x.clone()))
            .collect();
        ops.extend(
            b.iter()
                .filter(|x| !as_.contains(x))
                .map(|x| ('+', x.clone())),
        );
        return ops;
    }
    let (n, m) = (a.len(), b.len());
    // lcs[i][j] = LCS length of a[i..], b[j..]
    let mut lcs = vec![0u32; (n + 1) * (m + 1)];
    let idx = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[idx(i, j)] = if a[i] == b[j] {
                lcs[idx(i + 1, j + 1)] + 1
            } else {
                lcs[idx(i + 1, j)].max(lcs[idx(i, j + 1)])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut ops = Vec::new();
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[idx(i + 1, j)] >= lcs[idx(i, j + 1)]) {
            ops.push(('-', a[i].clone()));
            i += 1;
        } else {
            ops.push(('+', b[j].clone()));
            j += 1;
        }
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_change_is_empty() {
        assert_eq!(text_diff("a\nb", "a\n  b  \n\n"), "");
    }

    #[test]
    fn added_and_removed_lines() {
        let old = "Price: 10 EUR\nIn stock\nShipping 2 days";
        let new = "Price: 12 EUR\nIn stock\nShipping 2 days\nNew colour available";
        let d = text_diff(old, new);
        assert_eq!(
            d,
            "- Price: 10 EUR\n+ Price: 12 EUR\n+ New colour available"
        );
    }

    #[test]
    fn sentence_level() {
        let old = "The shop is open. Delivery takes three days. Call us.";
        let new = "The shop is open. Delivery takes five days. Call us.";
        assert_eq!(
            text_diff(old, new),
            "- Delivery takes three days.\n+ Delivery takes five days."
        );
    }

    #[test]
    fn capped() {
        let old = "";
        let new: String = (0..500)
            .map(|i| format!("line number {i} with some padding text\n"))
            .collect();
        let d = text_diff(old, &new);
        assert!(d.chars().count() <= DIFF_MAX_CHARS + 40, "{}", d.len());
        assert!(d.ends_with("more changes)"));
        let huge = "x".repeat(10_000);
        let d = text_diff("", &huge);
        assert!(d.chars().count() <= DIFF_MAX_CHARS);
    }
}
