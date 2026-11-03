//! IMAP plumbing on async-imap + tokio-rustls: connect (TLS / STARTTLS / plain for local
//! tests), LOGIN or AUTHENTICATE XOAUTH2, capability probing, folder listing, and raw
//! `UID FETCH` / `UID SEARCH` that expose every attribute (including the Gmail extensions
//! `X-GM-MSGID`, `X-GM-THRID`, `X-GM-LABELS`, which async-imap's `Fetch` only partly
//! exposes).
//!
//! Everything here is read-only: callers use EXAMINE and `BODY.PEEK[]`, never STORE.

use crate::account::{AccountSpec, AuthKind, Provider, TlsMode};
use async_imap::imap_proto::{self, AttributeValue, MailboxDatum, NameAttribute, Response, Status};
use futures::TryStreamExt;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone, thiserror::Error)]
pub enum ImapError {
    #[error("cannot connect to {0}")]
    Connect(String),
    #[error("TLS: {0}")]
    Tls(String),
    /// Login rejected; the message explains the likely cause.
    #[error("{0}")]
    Auth(String),
    /// The server asked us to slow down (`[THROTTLED]`, too many connections, BYE).
    #[error("throttled by the server: {0}")]
    Throttled(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("{0}")]
    Protocol(String),
}

impl ImapError {
    pub fn is_auth(&self) -> bool {
        matches!(self, ImapError::Auth(_))
    }
    pub fn is_throttled(&self) -> bool {
        matches!(self, ImapError::Throttled(_))
    }
}

fn throttle_hint(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("[throttled]")
        || m.contains("too many simultaneous")
        || m.contains("bandwidth")
        || m.contains("[overquota]")
}

impl From<async_imap::error::Error> for ImapError {
    fn from(e: async_imap::error::Error) -> Self {
        let s = e.to_string();
        if throttle_hint(&s) {
            ImapError::Throttled(s)
        } else {
            ImapError::Protocol(s)
        }
    }
}

impl From<std::io::Error> for ImapError {
    fn from(e: std::io::Error) -> Self {
        ImapError::Protocol(format!("io: {e}"))
    }
}

/// Apply a timeout to an IMAP operation.
pub async fn timed<T, E: Into<ImapError>>(
    what: &str,
    dur: Duration,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, ImapError> {
    match tokio::time::timeout(dur, fut).await {
        Ok(r) => r.map_err(Into::into),
        Err(_) => Err(ImapError::Timeout(what.to_string())),
    }
}

/// Turn a server's login rejection into an actionable message (common Gmail cases).
pub fn classify_login_error(provider: Provider, auth: AuthKind, raw: &str) -> ImapError {
    let m = raw.to_ascii_lowercase();
    if throttle_hint(raw) {
        return ImapError::Throttled(raw.to_string());
    }
    let gmail = provider == Provider::Gmail;
    let msg = if m.contains("application-specific password required")
        || m.contains("app password") && m.contains("required")
    {
        "Gmail requires an app password for IMAP: turn on 2-Step Verification for the Google account \
         (myaccount.google.com/security), then create an app password at https://myaccount.google.com/apppasswords \
         and use it instead of your Google password."
            .to_string()
    } else if m.contains("not enabled for imap")
        || m.contains("imap access is disabled")
        || m.contains("imap is disabled")
    {
        "IMAP is disabled for this account. Google Workspace: an administrator must allow IMAP \
         (Admin console → Apps → Google Workspace → Gmail → End User Access → POP and IMAP access). \
         Personal Gmail: Settings → See all settings → Forwarding and POP/IMAP → Enable IMAP."
            .to_string()
    } else if m.contains("web login required")
        || m.contains("log in via your web browser")
        || m.contains("webloginrequired")
    {
        "Google blocked the sign-in and wants a browser login first: sign in once at https://mail.google.com \
         (and confirm any security prompt), then try again."
            .to_string()
    } else if gmail && auth == AuthKind::Oauth {
        format!(
            "Gmail rejected the OAuth token ({raw}). Check that the OAuth client has the scope https://mail.google.com/ \
             and that the refresh token was not revoked; re-run `orbit mail account add … --oauth`."
        )
    } else if gmail && (m.contains("authenticationfailed") || m.contains("invalid credentials")) {
        "Gmail rejected the login: the app password is wrong or was revoked (your normal Google password does not \
         work over IMAP). Create a new one at https://myaccount.google.com/apppasswords — it needs 2-Step Verification. \
         For Google Workspace accounts, also check that IMAP is allowed for your domain."
            .to_string()
    } else if m.contains("authenticationfailed")
        || m.contains("invalid credentials")
        || m.contains("login failed")
        || m.contains("authentication failed")
    {
        format!("login rejected: wrong user name or password ({raw})")
    } else {
        format!("login rejected: {raw}")
    };
    ImapError::Auth(msg)
}

// ---------------------------------------------------------------- stream

/// Plain TCP or TLS; one type so sessions have a single concrete type.
pub enum MailStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl std::fmt::Debug for MailStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MailStream::Plain(_) => f.write_str("MailStream::Plain"),
            MailStream::Tls(_) => f.write_str("MailStream::Tls"),
        }
    }
}

impl AsyncRead for MailStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MailStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MailStream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MailStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            MailStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MailStream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MailStream::Plain(s) => Pin::new(s).poll_flush(cx),
            MailStream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MailStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MailStream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

pub type Client = async_imap::Client<MailStream>;
pub type Session = async_imap::Session<MailStream>;

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

async fn tls_wrap(host: &str, tcp: TcpStream) -> Result<MailStream, ImapError> {
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| ImapError::Tls(format!("invalid server name {host}: {e}")))?;
    let tls = tokio_rustls::TlsConnector::from(tls_config())
        .connect(name, tcp)
        .await
        .map_err(|e| ImapError::Tls(format!("{host}: {e}")))?;
    Ok(MailStream::Tls(Box::new(tls)))
}

/// Connect and read the greeting (STARTTLS upgrades before returning).
pub async fn connect(host: &str, port: u16, tls: TlsMode) -> Result<Client, ImapError> {
    let addr = format!("{host}:{port}");
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| ImapError::Connect(format!("{addr} (timed out)")))?
        .map_err(|e| ImapError::Connect(format!("{addr}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let stream = match tls {
        TlsMode::Tls => tls_wrap(host, tcp).await?,
        TlsMode::None | TlsMode::Starttls => MailStream::Plain(tcp),
    };
    let mut client = async_imap::Client::new(stream);
    let greeting = timed("greeting", CONNECT_TIMEOUT, async {
        client.read_response().await.map_err(ImapError::from)
    })
    .await?;
    if greeting.is_none() {
        return Err(ImapError::Connect(format!(
            "{addr}: connection closed before the greeting"
        )));
    }
    if tls != TlsMode::Starttls {
        return Ok(client);
    }
    timed(
        "STARTTLS",
        CONNECT_TIMEOUT,
        client.run_command_and_check_ok("STARTTLS", None),
    )
    .await?;
    let MailStream::Plain(tcp) = client.into_inner() else {
        unreachable!("plain before STARTTLS")
    };
    Ok(async_imap::Client::new(tls_wrap(host, tcp).await?))
}

/// What the server needs for login.
#[derive(Clone)]
pub enum Creds {
    Password(String),
    /// OAuth access token (XOAUTH2).
    AccessToken(String),
}

struct XOAuth2 {
    initial: Option<String>,
}

impl async_imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> String {
        // First continuation: the initial response. If the server rejects the token it
        // sends a JSON error as a second challenge; an empty answer makes it finish with NO.
        self.initial.take().unwrap_or_default()
    }
}

/// LOGIN or AUTHENTICATE XOAUTH2. Errors are classified (see [`classify_login_error`]).
pub async fn login(
    client: Client,
    spec: &AccountSpec,
    creds: &Creds,
) -> Result<Session, ImapError> {
    let user = spec.username();
    let res = match creds {
        Creds::Password(p) => tokio::time::timeout(COMMAND_TIMEOUT, client.login(&user, p))
            .await
            .map_err(|_| ImapError::Timeout("LOGIN".into()))?,
        Creds::AccessToken(t) => {
            let auth = XOAuth2 {
                initial: Some(crate::oauth::xoauth2_string(&user, t)),
            };
            tokio::time::timeout(COMMAND_TIMEOUT, client.authenticate("XOAUTH2", auth))
                .await
                .map_err(|_| ImapError::Timeout("AUTHENTICATE".into()))?
        }
    };
    match res {
        Ok(s) => Ok(s),
        Err((e, _)) => Err(classify_login_error(
            spec.provider,
            spec.auth,
            &e.to_string(),
        )),
    }
}

/// Server capabilities that matter for syncing.
#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    pub caps: HashSet<String>,
}

impl ServerInfo {
    pub fn has(&self, c: &str) -> bool {
        self.caps.contains(&c.to_ascii_uppercase())
    }
    pub fn idle(&self) -> bool {
        self.has("IDLE")
    }
    pub fn condstore(&self) -> bool {
        self.has("CONDSTORE") || self.has("QRESYNC")
    }
    pub fn gmail(&self) -> bool {
        self.has("X-GM-EXT-1")
    }
    pub fn literal_plus(&self) -> bool {
        self.has("LITERAL+") || self.has("LITERAL-")
    }
}

pub async fn server_info(sess: &mut Session) -> Result<ServerInfo, ImapError> {
    let caps = timed("CAPABILITY", COMMAND_TIMEOUT, sess.capabilities()).await?;
    let mut set = HashSet::new();
    for c in caps.iter() {
        match c {
            async_imap::types::Capability::Imap4rev1 => {
                set.insert("IMAP4REV1".to_string());
            }
            async_imap::types::Capability::Auth(a) => {
                set.insert(format!("AUTH={}", a.to_ascii_uppercase()));
            }
            async_imap::types::Capability::Atom(a) => {
                set.insert(a.to_ascii_uppercase());
            }
        }
    }
    Ok(ServerInfo { caps: set })
}

/// Enable CONDSTORE so EXAMINE reports HIGHESTMODSEQ (RFC 7162 §3.1). Ignored on failure.
pub async fn enable_condstore(sess: &mut Session) -> bool {
    timed(
        "ENABLE",
        COMMAND_TIMEOUT,
        sess.run_command_and_check_ok("ENABLE CONDSTORE"),
    )
    .await
    .is_ok()
}

// ---------------------------------------------------------------- folders

#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
    pub name: String,
    /// Lowercase attributes, e.g. `\all`, `\sent`, `\noselect`.
    pub attrs: Vec<String>,
}

impl Folder {
    pub fn has_attr(&self, a: &str) -> bool {
        self.attrs.iter().any(|x| x.eq_ignore_ascii_case(a))
    }
    pub fn selectable(&self) -> bool {
        !self.has_attr("\\noselect") && !self.has_attr("\\nonexistent")
    }
}

fn attr_name(a: &NameAttribute<'_>) -> String {
    match a {
        NameAttribute::NoInferiors => "\\noinferiors".into(),
        NameAttribute::NoSelect => "\\noselect".into(),
        NameAttribute::Marked => "\\marked".into(),
        NameAttribute::Unmarked => "\\unmarked".into(),
        NameAttribute::All => "\\all".into(),
        NameAttribute::Archive => "\\archive".into(),
        NameAttribute::Drafts => "\\drafts".into(),
        NameAttribute::Flagged => "\\flagged".into(),
        NameAttribute::Junk => "\\junk".into(),
        NameAttribute::Sent => "\\sent".into(),
        NameAttribute::Trash => "\\trash".into(),
        NameAttribute::Extension(s) => s.to_ascii_lowercase(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

pub async fn list_folders(sess: &mut Session) -> Result<Vec<Folder>, ImapError> {
    let fut = async {
        let stream = sess.list(Some(""), Some("*")).await?;
        let names: Vec<async_imap::types::Name> = stream.try_collect().await?;
        Ok::<_, async_imap::error::Error>(
            names
                .iter()
                .map(|n| Folder {
                    name: n.name().to_string(),
                    attrs: n.attributes().iter().map(attr_name).collect(),
                })
                .collect(),
        )
    };
    timed("LIST", COMMAND_TIMEOUT, fut).await
}

/// The folder with a SPECIAL-USE attribute (e.g. `\All`, `\Sent`).
pub fn special_use<'a>(folders: &'a [Folder], attr: &str) -> Option<&'a Folder> {
    folders.iter().find(|f| f.has_attr(attr) && f.selectable())
}

/// Fallback names for the sent folder on servers without SPECIAL-USE.
pub const SENT_NAMES: &[&str] = &[
    "Sent",
    "Sent Items",
    "Sent Messages",
    "Sent Mail",
    "INBOX.Sent",
    "Gesendet",
    "Gesendete Elemente",
    "Gesendete Objekte",
];

pub fn sent_folder(folders: &[Folder]) -> Option<String> {
    special_use(folders, "\\sent")
        .map(|f| f.name.clone())
        .or_else(|| {
            SENT_NAMES.iter().find_map(|n| {
                folders
                    .iter()
                    .find(|f| f.name.eq_ignore_ascii_case(n) && f.selectable())
                    .map(|f| f.name.clone())
            })
        })
}

/// Gmail's All Mail folder, found by its `\All` attribute (the name is localized, e.g.
/// "[Gmail]/Alle Nachrichten"). Falls back to "[Gmail]/All Mail" / "[Google Mail]/All Mail".
pub fn all_mail_folder(folders: &[Folder]) -> Option<String> {
    special_use(folders, "\\all")
        .map(|f| f.name.clone())
        .or_else(|| {
            ["[Gmail]/All Mail", "[Google Mail]/All Mail"]
                .iter()
                .find_map(|n| {
                    folders
                        .iter()
                        .find(|f| f.name == *n)
                        .map(|f| f.name.clone())
                })
        })
}

/// Quote a mailbox name for a command (async-imap does the same for its own commands).
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// An IMAP string argument for SEARCH: quoted when ASCII, otherwise a non-synchronizing
/// literal (`{n+}`) when the server supports LITERAL+/-, else a quoted UTF-8 string.
pub fn search_string(s: &str, literal_plus: bool) -> String {
    let s = s.replace(['\r', '\n'], " ");
    if s.is_ascii() || !literal_plus {
        quote(&s)
    } else {
        format!("{{{}+}}\r\n{}", s.len(), s)
    }
}

// ---------------------------------------------------------------- fetch

/// One `FETCH` response with the attributes we use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchedMsg {
    pub seq: u32,
    pub uid: Option<u32>,
    pub flags: Vec<String>,
    pub size: Option<u32>,
    pub modseq: Option<u64>,
    pub internal_date_ms: Option<i64>,
    pub gm_msgid: Option<u64>,
    pub gm_thrid: Option<u64>,
    pub gm_labels: Option<Vec<String>>,
    /// `BODY[]` (or a partial `BODY[]<0>`).
    pub body: Option<Vec<u8>>,
    /// `BODY[HEADER...]` / `RFC822.HEADER`.
    pub header: Option<Vec<u8>>,
}

pub fn parse_internal_date(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_str(s.trim(), "%d-%b-%Y %H:%M:%S %z")
        .ok()
        .map(|d| d.timestamp_millis())
}

/// Extract a [`FetchedMsg`] from a parsed `FETCH` response.
pub fn fetched_from_response(r: &Response<'_>) -> Option<FetchedMsg> {
    let Response::Fetch(seq, attrs) = r else {
        return None;
    };
    let mut m = FetchedMsg {
        seq: *seq,
        ..Default::default()
    };
    for a in attrs {
        match a {
            AttributeValue::Uid(u) => m.uid = Some(*u),
            AttributeValue::Flags(f) => m.flags = f.iter().map(|x| x.to_string()).collect(),
            AttributeValue::Rfc822Size(s) => m.size = Some(*s),
            AttributeValue::ModSeq(s) => m.modseq = Some(*s),
            AttributeValue::InternalDate(d) => m.internal_date_ms = parse_internal_date(d),
            AttributeValue::GmailMsgId(id) => m.gm_msgid = Some(*id),
            AttributeValue::GmailThrId(id) => m.gm_thrid = Some(*id),
            AttributeValue::GmailLabels(l) => {
                m.gm_labels = Some(l.iter().map(|x| x.to_string()).collect())
            }
            AttributeValue::BodySection { section, data, .. } => {
                let bytes = data.as_ref().map(|d| d.to_vec()).unwrap_or_default();
                if section.is_none() {
                    m.body = Some(bytes);
                } else {
                    m.header = Some(bytes);
                }
            }
            AttributeValue::Rfc822(d) => m.body = d.as_ref().map(|d| d.to_vec()),
            AttributeValue::Rfc822Header(d) => m.header = d.as_ref().map(|d| d.to_vec()),
            _ => {}
        }
    }
    Some(m)
}

fn status_error(status: &Status, outcome: &imap_proto::Outcome<'_>) -> ImapError {
    let info = outcome.information.as_deref().unwrap_or("").to_string();
    let code = outcome
        .code
        .as_ref()
        .map(|c| format!("{c:?} "))
        .unwrap_or_default();
    let msg = format!("{status:?}: {code}{info}");
    if throttle_hint(&msg) || matches!(status, Status::Bye) {
        ImapError::Throttled(msg)
    } else {
        ImapError::Protocol(msg)
    }
}

/// Run a command and pass every untagged response to `f` until the tagged completion.
pub async fn run_raw<F>(sess: &mut Session, cmd: &str, mut f: F) -> Result<(), ImapError>
where
    F: FnMut(&Response<'_>) + Send,
{
    let fut = async {
        let id = sess.run_command(cmd).await?;
        loop {
            let Some(r) = sess.read_response().await? else {
                return Err(ImapError::Protocol("connection lost".into()));
            };
            match r.parsed() {
                Response::Done {
                    tag,
                    status,
                    outcome,
                } if *tag == id => {
                    return match status {
                        Status::Ok => Ok(()),
                        s => Err(status_error(s, outcome)),
                    };
                }
                Response::Data {
                    status: Status::Bye,
                    outcome,
                } => return Err(status_error(&Status::Bye, outcome)),
                other => f(other),
            }
        }
    };
    match tokio::time::timeout(COMMAND_TIMEOUT, fut).await {
        Ok(r) => r,
        Err(_) => Err(ImapError::Timeout(
            cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" "),
        )),
    }
}

/// `UID FETCH <set> <items>`; also reports untagged EXPUNGE sequence numbers via `expunged`.
pub async fn uid_fetch(
    sess: &mut Session,
    set: &str,
    items: &str,
) -> Result<Vec<FetchedMsg>, ImapError> {
    let mut out = Vec::new();
    run_raw(sess, &format!("UID FETCH {set} {items}"), |r| {
        if let Some(m) = fetched_from_response(r) {
            if m.uid.is_some() {
                out.push(m);
            }
        }
    })
    .await?;
    Ok(out)
}

/// `UID SEARCH <criteria>` → sorted UIDs.
pub async fn uid_search(sess: &mut Session, criteria: &str) -> Result<Vec<u32>, ImapError> {
    let mut out = Vec::new();
    run_raw(sess, &format!("UID SEARCH {criteria}"), |r| {
        if let Response::MailboxData(MailboxDatum::Search(ids)) = r {
            out.extend_from_slice(ids);
        }
    })
    .await?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// EXAMINE result (read-only select).
#[derive(Debug, Clone, Default)]
pub struct FolderState {
    pub uidvalidity: u32,
    pub uidnext: u32,
    pub exists: u32,
    pub highestmodseq: Option<u64>,
}

pub async fn examine(sess: &mut Session, folder: &str) -> Result<FolderState, ImapError> {
    let mb = timed("EXAMINE", COMMAND_TIMEOUT, sess.examine(folder)).await?;
    Ok(FolderState {
        uidvalidity: mb.uid_validity.unwrap_or(0),
        uidnext: mb.uid_next.unwrap_or(0),
        exists: mb.exists,
        highestmodseq: mb.highest_modseq,
    })
}

/// Result of a login check (`orbit mail account add`).
#[derive(Debug, Clone)]
pub struct LoginReport {
    pub capabilities: Vec<String>,
    pub folders: Vec<String>,
    pub all_mail: Option<String>,
    pub sent: Option<String>,
}

/// Connect, log in, list folders, log out. Used to validate credentials before saving.
pub async fn check_login(spec: &AccountSpec, creds: &Creds) -> Result<LoginReport, ImapError> {
    let client = connect(&spec.host(), spec.port(), spec.tls()).await?;
    let mut sess = login(client, spec, creds).await?;
    let info = server_info(&mut sess).await?;
    let folders = list_folders(&mut sess).await?;
    let report = LoginReport {
        capabilities: {
            let mut c: Vec<String> = info.caps.into_iter().collect();
            c.sort();
            c
        },
        all_mail: all_mail_folder(&folders),
        sent: sent_folder(&folders),
        folders: folders.into_iter().map(|f| f.name).collect(),
    };
    let _ = timed("LOGOUT", Duration::from_secs(10), sess.logout()).await;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> FetchedMsg {
        let (rest, r) = Response::parse(bytes).expect("parses");
        assert!(
            rest.is_empty(),
            "unparsed: {:?}",
            String::from_utf8_lossy(rest)
        );
        fetched_from_response(&r).expect("a FETCH")
    }

    /// Captured from Gmail's documentation (X-GM-EXT-1) and a real-world session layout.
    #[test]
    fn gmail_fetch_response() {
        let raw = b"* 1 FETCH (X-GM-THRID 1278455344230334865 X-GM-MSGID 1278455344230334865 X-GM-LABELS (\\Inbox \\Sent Important \"Muy Importante\") UID 302 FLAGS (\\Seen) INTERNALDATE \"17-Jul-1996 02:44:25 -0700\" RFC822.SIZE 44 MODSEQ (12345))\r\n";
        let m = parse(raw);
        assert_eq!(m.uid, Some(302));
        assert_eq!(m.gm_msgid, Some(1278455344230334865));
        assert_eq!(m.gm_thrid, Some(1278455344230334865));
        assert_eq!(
            m.gm_labels.as_deref().unwrap(),
            ["\\Inbox", "\\Sent", "Important", "Muy Importante"]
        );
        assert_eq!(m.flags, vec!["\\Seen"]);
        assert_eq!(m.size, Some(44));
        assert_eq!(m.modseq, Some(12345));
        assert_eq!(m.internal_date_ms, Some(837_596_665_000));
        assert_eq!(format!("{:x}", m.gm_msgid.unwrap()), "11bdfc5cae0c8191");
    }

    #[test]
    fn fetch_with_body_literal() {
        let body = b"Subject: hi\r\n\r\nhello\r\n";
        let mut raw = format!("* 7 FETCH (UID 9 X-GM-MSGID 1500000000000000001 X-GM-LABELS () RFC822.SIZE {} BODY[] {{{}}}\r\n", body.len(), body.len()).into_bytes();
        raw.extend_from_slice(body);
        raw.extend_from_slice(b")\r\n");
        let m = parse(&raw);
        assert_eq!(m.uid, Some(9));
        assert_eq!(m.body.as_deref(), Some(&body[..]));
        assert_eq!(m.gm_labels, Some(vec![]));
        // Partial body + header fields section.
        let mut raw = b"* 8 FETCH (UID 10 BODY[HEADER.FIELDS (MESSAGE-ID)] {28}\r\n".to_vec();
        raw.extend_from_slice(b"Message-ID: <a@b.example>\r\n\r");
        raw.extend_from_slice(b" BODY[]<0> {5}\r\nhello)\r\n");
        let m = parse(&raw);
        assert_eq!(
            m.header.as_deref(),
            Some(&b"Message-ID: <a@b.example>\r\n\r"[..])
        );
        assert_eq!(m.body.as_deref(), Some(&b"hello"[..]));
    }

    #[test]
    fn gmail_labels_with_localized_system_labels() {
        let raw = "* 3 FETCH (UID 4 X-GM-LABELS (\\Important \"\\\\Inbox\" \"Steuer/2024\" Rechnungen) X-GM-THRID 1700000000000000000)\r\n";
        let m = parse(raw.as_bytes());
        let labels = m.gm_labels.unwrap();
        assert!(labels.contains(&"Steuer/2024".to_string()));
        assert!(labels.contains(&"Rechnungen".to_string()));
        assert_eq!(m.gm_thrid, Some(1700000000000000000));
    }

    #[test]
    fn folders_special_use() {
        let f = |n: &str, a: &[&str]| Folder {
            name: n.into(),
            attrs: a.iter().map(|s| s.to_string()).collect(),
        };
        let list = vec![
            f("INBOX", &[]),
            f("[Gmail]", &["\\noselect", "\\haschildren"]),
            f("[Gmail]/Alle Nachrichten", &["\\all", "\\hasnochildren"]),
            f("[Gmail]/Gesendet", &["\\sent"]),
        ];
        assert_eq!(
            all_mail_folder(&list).as_deref(),
            Some("[Gmail]/Alle Nachrichten")
        );
        assert_eq!(sent_folder(&list).as_deref(), Some("[Gmail]/Gesendet"));
        let plain = vec![f("INBOX", &[]), f("Sent Items", &[])];
        assert_eq!(sent_folder(&plain).as_deref(), Some("Sent Items"));
        assert_eq!(all_mail_folder(&plain), None);
    }

    #[test]
    fn login_errors_are_explained() {
        let e = classify_login_error(Provider::Gmail, AuthKind::AppPassword, "no response: code: None, info: Some(\"[ALERT] Application-specific password required: https://support.google.com/accounts/answer/185833 (Failure)\")");
        assert!(e.to_string().contains("2-Step Verification"), "{e}");
        let e = classify_login_error(
            Provider::Gmail,
            AuthKind::AppPassword,
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
        );
        assert!(e.to_string().contains("app password is wrong"), "{e}");
        let e = classify_login_error(Provider::Gmail, AuthKind::AppPassword, "[ALERT] Your account is not enabled for IMAP use. Please visit your Gmail settings page and enable your account for IMAP access. (Failure)");
        assert!(e.to_string().contains("Workspace"), "{e}");
        let e = classify_login_error(Provider::Gmail, AuthKind::AppPassword, "[ALERT] Please log in via your web browser: https://support.google.com/mail/accounts/answer/78754 (Failure)");
        assert!(e.to_string().contains("browser"), "{e}");
        assert!(classify_login_error(
            Provider::Gmail,
            AuthKind::AppPassword,
            "[THROTTLED] Account exceeded command or bandwidth limits."
        )
        .is_throttled());
        let e = classify_login_error(
            Provider::Imap,
            AuthKind::Password,
            "NO [AUTHENTICATIONFAILED] Authentication failed.",
        );
        assert!(e.to_string().contains("wrong user name or password"), "{e}");
    }

    #[test]
    fn search_strings() {
        assert_eq!(search_string("hello \"x\"", true), "\"hello \\\"x\\\"\"");
        assert_eq!(search_string("Kündigung", true), "{10+}\r\nKündigung");
        assert_eq!(search_string("Kündigung", false), "\"Kündigung\"");
    }
}
