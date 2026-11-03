//! Minimal robots.txt (RFC 9309) parser and matcher.

#[derive(Debug, Clone, Default)]
struct Group {
    agents: Vec<String>,
    /// (allow, pattern)
    rules: Vec<(bool, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Robots {
    groups: Vec<Group>,
}

impl Robots {
    /// Allow everything (robots.txt missing).
    pub fn allow_all() -> Self {
        Robots::default()
    }

    /// Disallow everything (robots.txt unreachable with a server error, per RFC 9309).
    pub fn disallow_all() -> Self {
        Robots {
            groups: vec![Group {
                agents: vec!["*".into()],
                rules: vec![(false, "/".into())],
            }],
        }
    }

    pub fn parse(txt: &str) -> Self {
        let mut groups: Vec<Group> = Vec::new();
        let mut cur: Option<Group> = None;
        let mut last_was_agent = false;
        for raw in txt.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "user-agent" => {
                    if !last_was_agent {
                        if let Some(g) = cur.take() {
                            groups.push(g);
                        }
                        cur = Some(Group::default());
                    }
                    if let Some(g) = cur.as_mut() {
                        g.agents.push(val.to_ascii_lowercase());
                    }
                    last_was_agent = true;
                }
                "allow" | "disallow" => {
                    last_was_agent = false;
                    if let Some(g) = cur.as_mut() {
                        if !val.is_empty() {
                            g.rules.push((key == "allow", val.to_string()));
                        }
                    }
                }
                _ => {
                    // sitemap, crawl-delay, ... do not end a group's agent list per se,
                    // but treat them as rule lines for grouping purposes.
                    if cur.is_some() {
                        last_was_agent = false;
                    }
                }
            }
        }
        if let Some(g) = cur.take() {
            groups.push(g);
        }
        Robots { groups }
    }

    /// Is `path` (path plus optional `?query`) allowed for the product token `agent`
    /// (e.g. "OrbitBot")?
    pub fn allowed(&self, agent: &str, path: &str) -> bool {
        if path == "/robots.txt" {
            return true;
        }
        let agent = agent.to_ascii_lowercase();
        let specific: Vec<&Group> = self
            .groups
            .iter()
            .filter(|g| {
                g.agents
                    .iter()
                    .any(|a| a != "*" && agent.starts_with(a.as_str()))
            })
            .collect();
        let groups = if specific.is_empty() {
            self.groups
                .iter()
                .filter(|g| g.agents.iter().any(|a| a == "*"))
                .collect()
        } else {
            specific
        };
        let mut best: Option<(usize, bool)> = None;
        for g in groups {
            for (allow, pat) in &g.rules {
                if pattern_matches(pat, path) {
                    let len = pat.len();
                    best = match best {
                        None => Some((len, *allow)),
                        Some((bl, ba)) if len > bl || (len == bl && *allow && !ba) => {
                            Some((len, *allow))
                        }
                        b => b,
                    };
                }
            }
        }
        best.map(|(_, a)| a).unwrap_or(true)
    }
}

/// robots.txt pattern: prefix match with `*` wildcards and optional trailing `$`.
fn pattern_matches(pat: &str, path: &str) -> bool {
    let (pat, anchored) = match pat.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pat, false),
    };
    fn rec(p: &[u8], t: &[u8], anchored: bool) -> bool {
        match p.first() {
            None => !anchored || t.is_empty(),
            Some(b'*') => (0..=t.len()).any(|i| rec(&p[1..], &t[i..], anchored)),
            Some(c) => t.first() == Some(c) && rec(&p[1..], &t[1..], anchored),
        }
    }
    rec(pat.as_bytes(), path.as_bytes(), anchored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_precedence() {
        let r = Robots::parse(
            "# comment\nUser-agent: *\nDisallow: /private\nAllow: /private/ok\n\nUser-agent: OrbitBot\nUser-agent: other\nDisallow: /nobots\nDisallow: /*.pdf$\n",
        );
        // OrbitBot has its own group: only its rules apply.
        assert!(r.allowed("OrbitBot", "/private/x"));
        assert!(!r.allowed("OrbitBot", "/nobots/a"));
        assert!(!r.allowed("orbitbot", "/files/a.pdf"));
        assert!(r.allowed("OrbitBot", "/files/a.pdf?x=1"));
        // Others fall back to *.
        assert!(!r.allowed("SomeBot", "/private/x"));
        assert!(r.allowed("SomeBot", "/private/ok/1"));
        assert!(r.allowed("SomeBot", "/"));
        assert!(r.allowed("SomeBot", "/robots.txt"));
    }

    #[test]
    fn empty_and_disallow_all() {
        assert!(Robots::parse("").allowed("OrbitBot", "/x"));
        assert!(Robots::parse("User-agent: *\nDisallow:\n").allowed("OrbitBot", "/x"));
        assert!(!Robots::parse("User-agent: *\nDisallow: /\n").allowed("OrbitBot", "/x"));
        assert!(!Robots::disallow_all().allowed("OrbitBot", "/x"));
        // Equal length: allow wins.
        assert!(Robots::parse("User-agent: *\nDisallow: /a\nAllow: /a\n").allowed("OrbitBot", "/a"));
        assert!(
            !Robots::parse("User-agent: *\nDisallow: /*/secret\n").allowed("OrbitBot", "/x/secret")
        );
    }
}
