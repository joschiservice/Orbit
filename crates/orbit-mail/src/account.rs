//! Account definitions as pushed by the `mail` adapter (`PUT /v1/accounts`).
//!
//! The non-secret part lives in the replicated Orbit config (`adapters.mail.settings.accounts`);
//! the adapter resolves the secrets from the node's `secrets.toml` and sends the complete
//! definition. orbit-mail keeps it in memory only: secrets never touch its disk.

use serde::{Deserialize, Serialize};
use std::fmt;

pub const GMAIL_HOST: &str = "imap.gmail.com";
pub const DEFAULT_LIGHT_DAYS: u32 = 90;
/// Default daily download cap per account. Gmail allows ~2.5 GB/day of IMAP downloads;
/// staying at 1 GB leaves room for the user's other clients.
pub const DEFAULT_MAX_DOWNLOAD_MB_PER_DAY: u64 = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Gmail,
    Imap,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// Implicit TLS (port 993).
    #[default]
    Tls,
    /// Plain connection upgraded with STARTTLS (port 143).
    Starttls,
    /// No TLS at all. Only for local test servers; refused for non-loopback hosts unless
    /// `allow_insecure` is set.
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// Gmail app password (IMAP LOGIN over TLS).
    #[default]
    AppPassword,
    /// OAuth 2.0 (SASL XOAUTH2) with the user's own Google Cloud client.
    Oauth,
    /// Plain IMAP password (generic providers).
    Password,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Download and index everything (raw messages archived as blobs).
    #[default]
    Full,
    /// Headers + a ~2 KB text snippet for the last `light_days`; older mail via server search.
    Light,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Full => "full",
            Mode::Light => "light",
        }
    }
}

/// OAuth credentials (resolved secrets).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OAuthCreds {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    /// Token endpoint (default Google's); tests point it at a mock server.
    pub token_url: String,
}

impl fmt::Debug for OAuthCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCreds")
            .field("client_id", &self.client_id)
            .field("client_secret", &redact(&self.client_secret))
            .field("refresh_token", &redact(&self.refresh_token))
            .field("token_url", &self.token_url)
            .finish()
    }
}

fn redact(s: &str) -> &'static str {
    if s.is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

/// One mail account (`PUT /v1/accounts` element).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSpec {
    /// Stable id: `[a-z0-9_-]{1,40}`.
    pub id: String,
    pub email: String,
    pub provider: Provider,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: Option<TlsMode>,
    pub auth: AuthKind,
    pub mode: Mode,
    pub light_days: Option<u32>,
    /// Generic IMAP only: folders to sync (default INBOX + the SPECIAL-USE `\Sent` folder).
    pub folders: Option<Vec<String>>,
    /// IMAP login name (default: `email`).
    pub username: Option<String>,
    /// Daily download cap for the backfill (MB).
    pub max_download_mb_per_day: Option<u64>,
    /// Permit `tls: none` for non-loopback hosts.
    pub allow_insecure: bool,
    /// Resolved password / app password (secret; memory only).
    pub password: Option<String>,
    /// Resolved OAuth credentials (secret; memory only).
    pub oauth: Option<OAuthCreds>,
    /// A configuration problem the adapter found (e.g. a missing secret); shown as the
    /// account's error instead of trying to log in.
    pub config_error: Option<String>,
}

impl fmt::Debug for AccountSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountSpec")
            .field("id", &self.id)
            .field("email", &self.email)
            .field("provider", &self.provider)
            .field("host", &self.host())
            .field("port", &self.port())
            .field("tls", &self.tls())
            .field("auth", &self.auth)
            .field("mode", &self.mode)
            .field("password", &self.password.as_deref().map(redact))
            .field("oauth", &self.oauth)
            .finish()
    }
}

impl AccountSpec {
    pub fn host(&self) -> String {
        match (&self.host, self.provider) {
            (Some(h), _) if !h.trim().is_empty() => h.trim().to_string(),
            (_, Provider::Gmail) => GMAIL_HOST.into(),
            _ => String::new(),
        }
    }
    pub fn tls(&self) -> TlsMode {
        self.tls.unwrap_or(TlsMode::Tls)
    }
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.tls() {
            TlsMode::Tls => 993,
            TlsMode::Starttls | TlsMode::None => 143,
        })
    }
    pub fn username(&self) -> String {
        self.username
            .clone()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| self.email.clone())
    }
    pub fn light_days(&self) -> u32 {
        self.light_days.unwrap_or(DEFAULT_LIGHT_DAYS).max(1)
    }
    pub fn max_download_bytes_per_day(&self) -> u64 {
        self.max_download_mb_per_day
            .unwrap_or(DEFAULT_MAX_DOWNLOAD_MB_PER_DAY)
            .max(1)
            * 1024
            * 1024
    }
    pub fn is_gmail(&self) -> bool {
        self.provider == Provider::Gmail
    }

    /// Fingerprint of everything that affects the sync connection (including secrets),
    /// used to decide whether a running account must be restarted.
    pub fn fingerprint(&self) -> String {
        use sha2::Digest;
        let json = serde_json::to_vec(self).unwrap_or_default();
        hex::encode(&sha2::Sha256::digest(&json)[..12])
    }

    /// Checks the definition (not the credentials).
    pub fn validate(&self) -> Result<(), String> {
        if !valid_id(&self.id) {
            return Err(format!(
                "invalid account id {:?}: use 1-40 of a-z 0-9 _ -",
                self.id
            ));
        }
        if !self.email.contains('@') {
            return Err(format!(
                "account {}: invalid email {:?}",
                self.id, self.email
            ));
        }
        if self.host().is_empty() {
            return Err(format!(
                "account {}: host is required for provider imap",
                self.id
            ));
        }
        if self.tls() == TlsMode::None && !self.allow_insecure && !is_loopback(&self.host()) {
            return Err(format!(
                "account {}: tls \"none\" is only allowed for loopback hosts (set allow_insecure to override)",
                self.id
            ));
        }
        match self.auth {
            AuthKind::Oauth => {
                if self
                    .oauth
                    .as_ref()
                    .map(|o| o.refresh_token.is_empty() || o.client_id.is_empty())
                    .unwrap_or(true)
                    && self.config_error.is_none()
                {
                    return Err(format!(
                        "account {}: oauth needs client_id and a refresh token",
                        self.id
                    ));
                }
            }
            AuthKind::AppPassword | AuthKind::Password => {}
        }
        Ok(())
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Account id derived from an email address: `jane.doe@gmail.com` → `jane-doe-gmail`.
pub fn id_from_email(email: &str) -> String {
    let (local, domain) = email.split_once('@').unwrap_or((email, ""));
    let domain = domain.split('.').next().unwrap_or("");
    let raw = if domain.is_empty() {
        local.to_string()
    } else {
        format!("{local}-{domain}")
    };
    let mut out = String::new();
    for c in raw.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(40).collect();
    if out.is_empty() {
        "mail".into()
    } else {
        out.trim_end_matches('-').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let a = AccountSpec {
            id: "me".into(),
            email: "me@gmail.com".into(),
            ..Default::default()
        };
        assert_eq!(a.host(), "imap.gmail.com");
        assert_eq!(a.port(), 993);
        assert_eq!(a.username(), "me@gmail.com");
        assert_eq!(a.light_days(), 90);
        assert!(a.validate().is_ok());
        let b = AccountSpec {
            id: "x".into(),
            email: "x@example.org".into(),
            provider: Provider::Imap,
            host: Some("mail.example.org".into()),
            tls: Some(TlsMode::Starttls),
            ..Default::default()
        };
        assert_eq!(b.port(), 143);
        let c = AccountSpec {
            tls: Some(TlsMode::None),
            ..b.clone()
        };
        assert!(c.validate().is_err());
        let d = AccountSpec {
            host: Some("127.0.0.1".into()),
            ..c
        };
        assert!(d.validate().is_ok());
        assert!(AccountSpec {
            provider: Provider::Imap,
            host: None,
            ..b
        }
        .validate()
        .is_err());
    }

    #[test]
    fn ids() {
        assert_eq!(id_from_email("Jane.Doe@gmail.com"), "jane-doe-gmail");
        assert_eq!(
            id_from_email("jane.doe.home@gmail.com"),
            "jane-doe-home-gmail"
        );
        assert!(valid_id(&id_from_email("a+b@x.y")));
        assert!(!valid_id("A"));
    }

    #[test]
    fn debug_redacts() {
        let a = AccountSpec {
            id: "me".into(),
            email: "me@gmail.com".into(),
            password: Some("hunter2".into()),
            oauth: Some(OAuthCreds {
                refresh_token: "1//rt".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let s = format!("{a:?}");
        assert!(!s.contains("hunter2") && !s.contains("1//rt"), "{s}");
    }
}
