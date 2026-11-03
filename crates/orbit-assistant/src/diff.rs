//! Minimal line diff (LCS) for web watches: `- old line` / `+ new line`.

/// Lines removed (`- `) and added (`+ `), in order; unchanged lines are omitted.
/// Inputs are capped to keep the LCS table small.
pub fn line_diff(old: &str, new: &str) -> String {
    const MAX_LINES: usize = 2000;
    let a: Vec<&str> = old
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(MAX_LINES)
        .collect();
    let b: Vec<&str> = new
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(MAX_LINES)
        .collect();
    // Trim common prefix/suffix first (cheap and covers most page changes).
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
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(format!("- {}", a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| format!("- {l}")));
    out.extend(b[j..].iter().map(|l| format!("+ {l}")));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs() {
        assert_eq!(line_diff("a\nb\nc", "a\nb\nc"), "");
        assert_eq!(
            line_diff("Item\nSold out\nFooter", "Item\nIn stock\nFooter"),
            "- Sold out\n+ In stock"
        );
        assert_eq!(line_diff("", "new"), "+ new");
        assert_eq!(line_diff("old", ""), "- old");
        assert_eq!(line_diff("a\nb\nc\nd", "a\nc\nd\ne"), "- b\n+ e");
        assert_eq!(
            line_diff("x  \n\n\ny", "x\ny"),
            "",
            "trailing whitespace and blank lines are ignored"
        );
    }
}
