//! OAuth 2.0 for Gmail with the user's own Google Cloud OAuth client (type "Desktop app"):
//! installed-app flow with PKCE and a loopback redirect on 127.0.0.1, refresh tokens, and
//! the SASL XOAUTH2 initial response.
//!
//! The consent screen must be "In production": in "Testing" mode Google expires refresh
//! tokens after 7 days. An unverified app shows a one-time warning, which is fine for a
//! personal client.

use base64::Engine;
use serde::Deserialize;
use sha2::Digest;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Full IMAP access needs the broad Gmail scope.
pub const GMAIL_SCOPE: &str = "https://mail.google.com/";

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("oauth: token endpoint unreachable: {0}")]
    Http(String),
    #[error("oauth: {error}: {description}{hint}")]
    Rejected {
        error: String,
        description: String,
        hint: String,
    },
    #[error("oauth: invalid token response: {0}")]
    Invalid(String),
    #[error("oauth: {0}")]
    Flow(String),
}

/// PKCE verifier and S256 challenge (RFC 7636).
#[derive(Debug, Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn new() -> Self {
        use rand::Rng;
        const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
        let mut rng = rand::thread_rng();
        let verifier: String = (0..64)
            .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
            .collect();
        Self::from_verifier(verifier)
    }
    pub fn from_verifier(verifier: String) -> Self {
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(sha2::Sha256::digest(verifier.as_bytes()));
        Pkce {
            verifier,
            challenge,
        }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Self::new()
    }
}

/// Random `state` parameter.
pub fn random_state() -> String {
    use rand::Rng;
    let b: [u8; 16] = rand::thread_rng().gen();
    hex::encode(b)
}

/// Google's consent URL for the installed-app flow.
pub fn consent_url(
    client_id: &str,
    redirect_uri: &str,
    pkce: &Pkce,
    state: &str,
    login_hint: &str,
) -> String {
    let mut u = url::Url::parse(GOOGLE_AUTH_URL).expect("static url");
    u.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", GMAIL_SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        // A refresh token is only issued with offline access; prompt=consent makes Google
        // issue a new one even if the user consented before.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    if !login_hint.is_empty() {
        u.query_pairs_mut().append_pair("login_hint", login_hint);
    }
    u.to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
}

async fn token_request(
    http: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse, OAuthError> {
    let resp = http
        .post(token_url)
        .form(form)
        .send()
        .await
        .map_err(|e| OAuthError::Http(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| OAuthError::Http(e.to_string()))?;
    if !status.is_success() {
        #[derive(Deserialize, Default)]
        struct Err {
            #[serde(default)]
            error: String,
            #[serde(default)]
            error_description: String,
        }
        let e: Err = serde_json::from_str(&text).unwrap_or_default();
        let error = if e.error.is_empty() {
            format!("HTTP {status}")
        } else {
            e.error
        };
        let hint = if error == "invalid_grant" {
            " (the refresh token expired or was revoked; if the OAuth consent screen is in \"Testing\" mode Google expires refresh tokens after 7 days: set it to \"In production\" and run `orbit mail account add … --oauth` again)".to_string()
        } else if error == "invalid_client" {
            " (check the OAuth client id and secret; the client must be of type \"Desktop app\")"
                .to_string()
        } else {
            String::new()
        };
        return Err(OAuthError::Rejected {
            error,
            description: e.error_description,
            hint,
        });
    }
    let t: TokenResponse =
        serde_json::from_str(&text).map_err(|e| OAuthError::Invalid(e.to_string()))?;
    if t.access_token.is_empty() {
        return Err(OAuthError::Invalid("no access_token".into()));
    }
    Ok(t)
}

/// Exchange an authorization code (with the PKCE verifier) for tokens.
pub async fn exchange_code(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, OAuthError> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", client_id),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret));
    }
    token_request(http, token_url, &form).await
}

/// Get a fresh access token from a refresh token.
pub async fn refresh(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse, OAuthError> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret));
    }
    token_request(http, token_url, &form).await
}

/// SASL XOAUTH2 initial client response (before base64; the IMAP client encodes it).
pub fn xoauth2_string(user: &str, access_token: &str) -> String {
    format!("user={user}\x01auth=Bearer {access_token}\x01\x01")
}

/// Caches an access token and refreshes it shortly before it expires.
pub struct TokenSource {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub token_url: String,
    http: reqwest::Client,
    cached: tokio::sync::Mutex<Option<(String, Instant)>>,
}

impl TokenSource {
    pub fn new(creds: &crate::account::OAuthCreds) -> Self {
        TokenSource {
            client_id: creds.client_id.clone(),
            client_secret: creds.client_secret.clone(),
            refresh_token: creds.refresh_token.clone(),
            token_url: if creds.token_url.is_empty() {
                GOOGLE_TOKEN_URL.into()
            } else {
                creds.token_url.clone()
            },
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            cached: tokio::sync::Mutex::new(None),
        }
    }

    /// A valid access token (refreshed when missing or expiring within 2 minutes).
    pub async fn access_token(&self) -> Result<String, OAuthError> {
        let mut g = self.cached.lock().await;
        if let Some((t, exp)) = g.as_ref() {
            if *exp > Instant::now() + Duration::from_secs(120) {
                return Ok(t.clone());
            }
        }
        let t = refresh(
            &self.http,
            &self.token_url,
            &self.client_id,
            &self.client_secret,
            &self.refresh_token,
        )
        .await?;
        let exp = Instant::now() + Duration::from_secs(t.expires_in.unwrap_or(3600));
        *g = Some((t.access_token.clone(), exp));
        Ok(t.access_token)
    }

    /// Drop the cached token (after the server rejected it).
    pub async fn invalidate(&self) {
        *self.cached.lock().await = None;
    }
}

/// A one-shot loopback HTTP listener for the OAuth redirect.
pub struct Loopback {
    listener: tokio::net::TcpListener,
    pub redirect_uri: String,
}

impl Loopback {
    /// Bind 127.0.0.1 on a free port (or `port`).
    pub async fn bind(port: u16) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let port = listener.local_addr()?.port();
        Ok(Loopback {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}"),
        })
    }

    /// Wait for the browser's redirect and return the authorization code. Requests whose
    /// `state` does not match are answered with an error page and ignored.
    pub async fn wait_for_code(
        &self,
        state: &str,
        timeout: Duration,
    ) -> Result<String, OAuthError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let accepted = tokio::time::timeout_at(deadline, self.listener.accept())
                .await
                .map_err(|_| {
                    OAuthError::Flow(
                        "timed out waiting for the browser (no redirect received)".into(),
                    )
                })?;
            let (mut sock, _) = accepted.map_err(|e| OAuthError::Flow(e.to_string()))?;
            let mut buf = vec![0u8; 8192];
            let n = match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                _ => continue,
            };
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_string();
            let u = match url::Url::parse(&format!("http://127.0.0.1{target}")) {
                Ok(u) => u,
                Err(_) => continue,
            };
            let q: std::collections::HashMap<String, String> =
                u.query_pairs().into_owned().collect();
            let (ok, body, result) = if let Some(err) = q.get("error") {
                (
                    false,
                    format!("Authorization failed: {err}. You can close this tab."),
                    Some(Err(OAuthError::Flow(format!(
                        "authorization denied: {err}"
                    )))),
                )
            } else if q.get("state").map(String::as_str) != Some(state) {
                (
                    false,
                    "Unexpected request (state mismatch).".to_string(),
                    None,
                )
            } else if let Some(code) = q.get("code") {
                (
                    true,
                    "Orbit received the authorization. You can close this tab.".to_string(),
                    Some(Ok(code.clone())),
                )
            } else {
                (
                    false,
                    "No authorization code in the request.".to_string(),
                    None,
                )
            };
            let status = if ok { "200 OK" } else { "400 Bad Request" };
            let html = format!("<!doctype html><meta charset=utf-8><title>Orbit</title><p style=\"font-family:sans-serif\">{body}</p>");
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
            if let Some(r) = result {
                return r;
            }
        }
    }
}

/// The whole installed-app flow: bind a loopback port, show/open the consent URL, wait
/// for the redirect, exchange the code (PKCE). `show_url` receives the consent URL (print
/// it and try to open a browser). Fails if Google returns no refresh token.
pub async fn installed_app_flow(
    client_id: &str,
    client_secret: &str,
    login_hint: &str,
    token_url: &str,
    timeout: Duration,
    show_url: impl FnOnce(&str),
) -> Result<TokenResponse, OAuthError> {
    let lb = Loopback::bind(0)
        .await
        .map_err(|e| OAuthError::Flow(format!("cannot listen on 127.0.0.1: {e}")))?;
    let pkce = Pkce::new();
    let state = random_state();
    show_url(&consent_url(
        client_id,
        &lb.redirect_uri,
        &pkce,
        &state,
        login_hint,
    ));
    let code = lb.wait_for_code(&state, timeout).await?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| OAuthError::Http(e.to_string()))?;
    let url = if token_url.is_empty() {
        GOOGLE_TOKEN_URL
    } else {
        token_url
    };
    let t = exchange_code(
        &http,
        url,
        client_id,
        client_secret,
        &code,
        &pkce.verifier,
        &lb.redirect_uri,
    )
    .await?;
    if t.refresh_token.as_deref().unwrap_or("").is_empty() {
        return Err(OAuthError::Flow(
            "Google returned no refresh token. Remove Orbit's access at https://myaccount.google.com/permissions and run the command again.".into(),
        ));
    }
    Ok(t)
}

/// Client id and secret from a Google "Desktop app" client JSON (`{"installed": {...}}`)
/// or a file that only contains the secret.
pub fn parse_client_file(text: &str) -> (Option<String>, String) {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
        let inner = v.get("installed").or_else(|| v.get("web")).unwrap_or(&v);
        let id = inner
            .get("client_id")
            .and_then(|x| x.as_str())
            .map(String::from);
        let secret = inner
            .get("client_secret")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        return (id, secret);
    }
    (None, text.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method, path};

    #[test]
    fn client_files() {
        let j = r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"GOCSPX-abc","redirect_uris":["http://localhost"]}}"#;
        assert_eq!(
            parse_client_file(j),
            (
                Some("123.apps.googleusercontent.com".into()),
                "GOCSPX-abc".into()
            )
        );
        assert_eq!(
            parse_client_file("GOCSPX-xyz\n"),
            (None, "GOCSPX-xyz".into())
        );
    }

    #[tokio::test]
    async fn full_installed_flow_against_mock_token_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=4%2Fgranted"))
            .and(body_string_contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.a", "expires_in": 3599, "refresh_token": "1//r", "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        // Play the browser: follow the consent URL's redirect_uri with a code.
        let t = installed_app_flow(
            "cid",
            "sec",
            "me@gmail.com",
            &format!("{}/token", server.uri()),
            Duration::from_secs(10),
            |consent| {
                let u = url::Url::parse(consent).unwrap();
                let q: std::collections::HashMap<String, String> =
                    u.query_pairs().into_owned().collect();
                let redirect = format!(
                    "{}/?code=4%2Fgranted&state={}",
                    q["redirect_uri"], q["state"]
                );
                tokio::spawn(async move {
                    let _ = reqwest::get(redirect).await;
                });
            },
        )
        .await
        .unwrap();
        assert_eq!(t.refresh_token.as_deref(), Some("1//r"));
        assert_eq!(t.access_token, "ya29.a");
    }
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn pkce_rfc7636_vector() {
        // RFC 7636 appendix B.
        let p = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(Pkce::new().verifier.len(), 64);
    }

    #[test]
    fn xoauth2() {
        let s = xoauth2_string(
            "someuser@example.com",
            "ya29.vF9dft4qmTc2Nvb3RlckBhdHRhdmlzdGEuY29tCg",
        );
        assert_eq!(s, "user=someuser@example.com\x01auth=Bearer ya29.vF9dft4qmTc2Nvb3RlckBhdHRhdmlzdGEuY29tCg\x01\x01");
        // The example from Google's XOAUTH2 documentation, base64-encoded.
        let b64 = base64::engine::general_purpose::STANDARD.encode(s);
        assert_eq!(
            b64,
            "dXNlcj1zb21ldXNlckBleGFtcGxlLmNvbQFhdXRoPUJlYXJlciB5YTI5LnZGOWRmdDRxbVRjMk52YjNSbGNrQmhkSFJoZG1semRHRXVZMjl0Q2cBAQ=="
        );
    }

    #[test]
    fn consent() {
        let p = Pkce::from_verifier("v".repeat(43));
        let u = consent_url(
            "cid.apps.googleusercontent.com",
            "http://127.0.0.1:5555",
            &p,
            "st",
            "me@gmail.com",
        );
        let parsed = url::Url::parse(&u).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["scope"], "https://mail.google.com/");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5555");
        assert_eq!(q["login_hint"], "me@gmail.com");
        assert!(u.starts_with(GOOGLE_AUTH_URL));
    }

    #[tokio::test]
    async fn code_exchange_and_refresh_against_mock() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=4%2Fcode"))
            .and(body_string_contains("code_verifier=verif"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.first", "expires_in": 3599, "refresh_token": "1//refresh",
                "scope": "https://mail.google.com/", "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=1%2F%2Frefresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.second", "expires_in": 3599, "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let url = format!("{}/token", server.uri());
        let t = exchange_code(
            &http,
            &url,
            "cid",
            "csecret",
            "4/code",
            "verif",
            "http://127.0.0.1:1",
        )
        .await
        .unwrap();
        assert_eq!(t.refresh_token.as_deref(), Some("1//refresh"));
        let src = TokenSource::new(&crate::account::OAuthCreds {
            client_id: "cid".into(),
            client_secret: "csecret".into(),
            refresh_token: "1//refresh".into(),
            token_url: url.clone(),
        });
        assert_eq!(src.access_token().await.unwrap(), "ya29.second");
        // Cached: the mock expects exactly one refresh call.
        assert_eq!(src.access_token().await.unwrap(), "ya29.second");
    }

    #[tokio::test]
    async fn invalid_grant_explains_testing_mode() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        let e = refresh(
            &reqwest::Client::new(),
            &format!("{}/token", server.uri()),
            "c",
            "s",
            "r",
        )
        .await
        .unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("invalid_grant")
                && msg.contains("7 days")
                && msg.contains("In production"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn loopback_receives_code() {
        let lb = Loopback::bind(0).await.unwrap();
        let uri = lb.redirect_uri.clone();
        let t = tokio::spawn(async move {
            // A request with the wrong state is ignored.
            let _ = reqwest::get(format!("{uri}/?state=wrong&code=x")).await;
            reqwest::get(format!("{uri}/?state=s1&code=4%2Fabc&scope=x"))
                .await
                .unwrap()
                .status()
        });
        let code = lb
            .wait_for_code("s1", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(code, "4/abc");
        assert_eq!(t.await.unwrap(), 200);
    }
}
