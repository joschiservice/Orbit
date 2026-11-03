//! Integration tests against a real IMAP server: GreenMail (`greenmail/standalone`) in
//! Docker. Each test starts its own container and removes it afterwards.
//!
//! ```sh
//! cargo test -p orbit-mail --test greenmail -- --ignored --nocapture
//! ```
//!
//! GreenMail has IDLE and LITERAL+, but no CONDSTORE and no SPECIAL-USE, so these tests
//! also cover the fallbacks (Sent folder found by name, no flag sync via MODSEQ).

use futures::StreamExt;
use orbit_mail::account::{AccountSpec, AuthKind, Mode, Provider, TlsMode};
use orbit_mail::imap::{self, Session};
use orbit_mail::service::Service;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const USER: &str = "alice@example.com";
const PASS: &str = "secret";
const TOKEN: &str = "test-token";

struct GreenMail {
    id: String,
    smtp: u16,
    imap: u16,
}

impl Drop for GreenMail {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", &self.id])
            .output();
    }
}

fn port_of(id: &str, p: &str) -> u16 {
    let out = std::process::Command::new("docker")
        .args(["port", id, p])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .next()
        .and_then(|l| l.rsplit(':').next())
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("no port for {p}: {s}"))
}

async fn greenmail() -> GreenMail {
    let out = std::process::Command::new("docker")
        .args([
            "run",
            "-d",
            "--rm",
            "-p",
            "127.0.0.1::3025",
            "-p",
            "127.0.0.1::3143",
            "-e",
            &format!(
                "GREENMAIL_OPTS=-Dgreenmail.setup.test.smtp -Dgreenmail.setup.test.imap -Dgreenmail.hostname=0.0.0.0 -Dgreenmail.users=alice:{PASS}@example.com,bob:{PASS}@example.com -Dgreenmail.users.login=email"
            ),
            "greenmail/standalone:latest",
        ])
        .output()
        .expect("docker");
    assert!(
        out.status.success(),
        "docker run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let gm = GreenMail {
        smtp: port_of(&id, "3025/tcp"),
        imap: port_of(&id, "3143/tcp"),
        id,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(c) = imap::connect("127.0.0.1", gm.imap, TlsMode::None).await {
            if imap::login(
                c,
                &spec(gm.imap, Mode::Full),
                &imap::Creds::Password(PASS.into()),
            )
            .await
            .is_ok()
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "GreenMail did not start");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    gm
}

fn spec(port: u16, mode: Mode) -> AccountSpec {
    AccountSpec {
        id: "alice".into(),
        email: USER.into(),
        provider: Provider::Imap,
        host: Some("127.0.0.1".into()),
        port: Some(port),
        tls: Some(TlsMode::None),
        auth: AuthKind::Password,
        mode,
        password: Some(PASS.into()),
        ..Default::default()
    }
}

async fn client(port: u16) -> Session {
    let c = imap::connect("127.0.0.1", port, TlsMode::None)
        .await
        .unwrap();
    imap::login(
        c,
        &spec(port, Mode::Full),
        &imap::Creds::Password(PASS.into()),
    )
    .await
    .unwrap()
}

async fn cmd(s: &mut Session, c: &str) {
    imap::run_raw(s, c, |_| {})
        .await
        .unwrap_or_else(|e| panic!("{c}: {e}"));
}

/// Raw SMTP delivery (GreenMail accepts anything).
async fn smtp_send(port: u16, from: &str, to: &str, msg: &str) {
    let s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let mut line = String::new();
    async fn expect(
        r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        line: &mut String,
        code: &str,
    ) {
        loop {
            line.clear();
            r.read_line(line).await.unwrap();
            assert!(
                line.starts_with(code),
                "SMTP: expected {code}, got {line:?}"
            );
            if line.as_bytes().get(3) != Some(&b'-') {
                return;
            }
        }
    }
    expect(&mut r, &mut line, "220").await;
    for (c, code) in [
        ("EHLO test\r\n".to_string(), "250"),
        (format!("MAIL FROM:<{from}>\r\n"), "250"),
        (format!("RCPT TO:<{to}>\r\n"), "250"),
        ("DATA\r\n".into(), "354"),
    ] {
        w.write_all(c.as_bytes()).await.unwrap();
        expect(&mut r, &mut line, code).await;
    }
    let mut body = String::new();
    for l in msg.replace("\r\n", "\n").lines() {
        if l.starts_with('.') {
            body.push('.');
        }
        body.push_str(l);
        body.push_str("\r\n");
    }
    body.push_str(".\r\n");
    w.write_all(body.as_bytes()).await.unwrap();
    expect(&mut r, &mut line, "250").await;
    w.write_all(b"QUIT\r\n").await.unwrap();
}

fn rfc2822_now() -> String {
    chrono::Utc::now().to_rfc2822()
}

fn mail(id: &str, from: &str, subject: &str, body: &str, extra: &str) -> String {
    mail_dated(id, from, subject, body, extra, &rfc2822_now())
}

fn mail_dated(id: &str, from: &str, subject: &str, body: &str, extra: &str, date: &str) -> String {
    format!("From: {from}\r\nTo: Alice <{USER}>\r\nSubject: {subject}\r\nDate: {date}\r\nMessage-ID: <{id}@test.example>\r\n{extra}MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{body}\r\n")
}

fn mail_with_pdf(id: &str, subject: &str, pdf_text: &str) -> String {
    use base64::Engine;
    let pdf =
        base64::engine::general_purpose::STANDARD.encode(orbit_mail::mime::make_test_pdf(pdf_text));
    let pdf: Vec<String> = pdf
        .as_bytes()
        .chunks(76)
        .map(|c| String::from_utf8_lossy(c).to_string())
        .collect();
    format!(
        "From: Billing <billing@acme.example>\r\nTo: {USER}\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{id}@test.example>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nPlease see the attached document.\r\n--b1\r\nContent-Type: application/pdf; name=\"invoice.pdf\"\r\nContent-Disposition: attachment; filename=\"invoice.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--b1--\r\n",
        rfc2822_now(),
        pdf.join("\r\n")
    )
}

async fn wait_for<F, Fut>(what: &str, timeout: Duration, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn inbox_count(port: u16) -> u32 {
    let mut s = client(port).await;
    let st = imap::examine(&mut s, "INBOX").await.unwrap();
    let _ = s.logout().await;
    st.exists
}

/// All messages in a folder are still unseen (the sync never modifies the mailbox).
async fn assert_all_unseen(port: u16, folder: &str) {
    let mut s = client(port).await;
    imap::examine(&mut s, folder).await.unwrap();
    let msgs = imap::uid_fetch(&mut s, "1:*", "(UID FLAGS)").await.unwrap();
    assert!(!msgs.is_empty());
    for m in &msgs {
        assert!(
            !m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen")),
            "uid {:?} was marked: {:?}",
            m.uid,
            m.flags
        );
    }
    let _ = s.logout().await;
}

struct Api {
    base: String,
    http: reqwest::Client,
    task: tokio::task::JoinHandle<()>,
    events: Arc<Mutex<Vec<(String, Value, Instant)>>>,
}

impl Api {
    async fn start(svc: Arc<Service>) -> Api {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = orbit_mail::api::router(svc, TOKEN.into());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::new();
        // SSE subscriber.
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let resp = http
            .get(format!("{base}/v1/events"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            while let Some(Ok(chunk)) = stream.next().await {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(i) = buf.find("\n\n") {
                    let block: String = buf.drain(..i + 2).collect();
                    let mut name = String::new();
                    let mut data = String::new();
                    for l in block.lines() {
                        if let Some(v) = l.strip_prefix("event:") {
                            name = v.trim().into();
                        } else if let Some(v) = l.strip_prefix("data:") {
                            data.push_str(v.trim());
                        }
                    }
                    if !name.is_empty() {
                        ev.lock().unwrap().push((
                            name,
                            serde_json::from_str(&data).unwrap_or(Value::Null),
                            Instant::now(),
                        ));
                    }
                }
            }
        });
        Api {
            base,
            http,
            task,
            events,
        }
    }
    async fn get(&self, path: &str) -> Value {
        let r = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let st = r.status();
        let v: Value = r.json().await.unwrap();
        assert!(st.is_success(), "GET {path}: {st} {v}");
        v
    }
    async fn post(&self, path: &str, body: Value) -> Value {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let st = r.status();
        let v: Value = r.json().await.unwrap();
        assert!(st.is_success(), "POST {path}: {st} {v}");
        v
    }
    async fn put_accounts(&self, specs: &[AccountSpec]) {
        let r = self
            .http
            .put(format!("{}/v1/accounts", self.base))
            .bearer_auth(TOKEN)
            .json(&json!({"accounts": specs}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    }
    async fn search(&self, q: &str) -> Value {
        self.post("/v1/search", json!({"q": q, "limit": 50})).await
    }
    async fn account(&self) -> Value {
        self.get("/v1/accounts").await["accounts"][0].clone()
    }
    fn received(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.0 == "mail.received")
            .map(|e| e.1.clone())
            .collect()
    }
}

fn subjects(v: &Value) -> Vec<String> {
    let mut s: Vec<String> = v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["subject"].as_str().unwrap().to_string())
        .collect();
    s.sort();
    s
}

async fn wait_idle(api: &Api, expect_messages: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let a = api.account().await;
        if a["state"] == "idle" && a["progress"]["done"].as_u64() == Some(expect_messages) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for idle with {expect_messages} messages: {a}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker (GreenMail)"]
async fn greenmail_full_sync_search_idle_restart() {
    let gm = greenmail().await;
    // A Sent folder (found by name: GreenMail has no SPECIAL-USE) with one message.
    let mut c = client(gm.imap).await;
    cmd(&mut c, "CREATE Sent").await;
    let sent = mail(
        "sent-1",
        &format!("Alice <{USER}>"),
        "Notes to myself",
        "remember the milk",
        "",
    );
    c.append("Sent", None, None, sent.as_bytes()).await.unwrap();
    let _ = c.logout().await;

    // History: 20 newsletters, a German letter, a PDF invoice, an HTML-only mail, a reply,
    // and a copy of the sent message (same Message-ID → deduplicated).
    for i in 1..=20 {
        smtp_send(
            gm.smtp,
            "news@example.org",
            USER,
            &mail(
                &format!("news-{i}"),
                "News <news@example.org>",
                &format!("Newsletter {i}"),
                &format!("Issue {i}: weather, sports and gardening tips."),
                "",
            ),
        )
        .await;
    }
    smtp_send(
        gm.smtp,
        "info@hv-mueller.de",
        USER,
        &mail("de-1", "=?UTF-8?Q?Hausverwaltung_M=C3=BCller?= <info@hv-mueller.de>", "=?UTF-8?Q?K=C3=BCndigungsfristen_f=C3=BCr_Ihre_Wohnung?=", "Sehr geehrte Frau Alice, die Kündigungsfristen für Ihre Wohnung haben sich geändert. Bitte beachten Sie die neuen Regeln und Fristen.", ""),
    )
    .await;
    smtp_send(
        gm.smtp,
        "billing@acme.example",
        USER,
        &mail_with_pdf("inv-1", "Your invoice", "Invoice 4711 total 99 EUR"),
    )
    .await;
    let html = format!("From: Shop <shop@example.net>\r\nTo: {USER}\r\nSubject: Order shipped\r\nDate: {}\r\nMessage-ID: <html-1@test.example>\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><p>Your parcel <b>ZX81</b> is on its way.</p></body></html>\r\n", rfc2822_now());
    smtp_send(gm.smtp, "shop@example.net", USER, &html).await;
    smtp_send(
        gm.smtp,
        "news@example.org",
        USER,
        &mail(
            "reply-3",
            "News <news@example.org>",
            "Re: Newsletter 3",
            "Thanks for the feedback on issue 3.",
            "In-Reply-To: <news-3@test.example>\r\nReferences: <news-3@test.example>\r\n",
        ),
    )
    .await;
    smtp_send(gm.smtp, USER, USER, &sent).await;
    wait_for("delivery", Duration::from_secs(30), || async {
        inbox_count(gm.imap).await == 25
    })
    .await;
    // 25 in INBOX + 1 in Sent, one shared Message-ID → 25 messages.
    let expected = 25;

    let dir = tempfile::tempdir().unwrap();
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    // Auth is enforced.
    let r = api
        .http
        .post(format!("{}/v1/search", api.base))
        .json(&json!({"q": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(
        api.http
            .get(format!("{}/v1/health", api.base))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let t0 = Instant::now();
    api.put_accounts(&[spec(gm.imap, Mode::Full)]).await;
    wait_idle(&api, expected).await;
    println!(
        "initial backfill of {expected} messages: {:?}",
        t0.elapsed()
    );
    let acc = api.account().await;
    assert_eq!(acc["progress"]["total"], expected);
    assert_eq!(acc["folders"], json!(["INBOX", "Sent"]));
    assert_eq!(acc["realtime"], "idle");
    assert!(
        api.received().is_empty(),
        "backfilled history must not emit mail.received: {:?}",
        api.received()
    );
    assert!(api
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.0 == "sync.progress"));

    // Search.
    assert_eq!(
        subjects(&api.search("Kündigungsfrist").await),
        vec!["Kündigungsfristen für Ihre Wohnung"]
    );
    assert_eq!(
        subjects(&api.search("invoice 4711").await),
        vec!["Your invoice"],
        "PDF attachment text is indexed"
    );
    assert_eq!(
        subjects(&api.search("filename:invoice.pdf").await),
        vec!["Your invoice"]
    );
    assert_eq!(
        subjects(&api.search("has:attachment").await),
        vec!["Your invoice"]
    );
    assert_eq!(
        subjects(&api.search("parcel ZX81").await),
        vec!["Order shipped"],
        "HTML-only body"
    );
    assert_eq!(
        subjects(&api.search("label:sent").await),
        vec!["Notes to myself"]
    );
    assert_eq!(api.search("from:news@example.org").await["total"], 21);
    assert_eq!(
        api.search("newsletter -sports").await["total"],
        1,
        "only the reply lacks 'sports'"
    );
    let hit = &api.search("milk").await["hits"][0];
    assert_eq!(hit["source"], "local");
    let mut labels: Vec<String> = hit["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().into())
        .collect();
    labels.sort();
    assert_eq!(labels, vec!["Inbox", "Sent"], "deduplicated across folders");
    let r = api.search("sportz").await;
    assert_eq!(r["fuzzy"], true);
    assert_eq!(r["total"], 20);

    // Message, attachment, raw, thread.
    let inv = api.search("subject:invoice").await["hits"][0].clone();
    let id = inv["id"].as_str().unwrap();
    let m = api.get(&format!("/v1/messages/{id}")).await;
    assert_eq!(m["attachments"][0]["filename"], "invoice.pdf");
    assert_eq!(m["text_source"], "archive");
    assert!(m["text"].as_str().unwrap().contains("attached document"));
    let pdf = api
        .http
        .get(format!("{}/v1/messages/{id}/attachments/0", api.base))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf.headers()["content-type"], "application/pdf");
    assert!(pdf.bytes().await.unwrap().starts_with(b"%PDF"));
    let raw = api
        .http
        .get(format!("{}/v1/messages/{id}/raw", api.base))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(raw.contains("Subject: Your invoice"));
    let reply = api.search("subject:\"Re: Newsletter 3\"").await["hits"][0].clone();
    let thread = api
        .get(&format!(
            "/v1/threads/{}",
            reply["thread_id"].as_str().unwrap()
        ))
        .await;
    assert_eq!(thread["count"], 2, "{thread}");

    // A new mail while IDLE → mail.received within a few seconds.
    let sent_at = Instant::now();
    smtp_send(
        gm.smtp,
        "landlord@example.de",
        USER,
        &mail(
            "new-1",
            "Landlord <landlord@example.de>",
            "Heating maintenance on Monday",
            "The technician comes at 9.",
            "",
        ),
    )
    .await;
    wait_for("mail.received", Duration::from_secs(15), || async {
        !api.received().is_empty()
    })
    .await;
    let latency = api
        .events
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.0 == "mail.received")
        .map(|e| e.2.duration_since(sent_at))
        .unwrap();
    println!("mail.received latency after SMTP delivery: {latency:?}");
    assert!(latency < Duration::from_secs(10));
    let ev = api.received()[0].clone();
    assert_eq!(ev["subject"], "Heating maintenance on Monday");
    assert_eq!(ev["from"], "landlord@example.de");
    assert_eq!(ev["from_name"], "Landlord");
    assert_eq!(ev["account"], "alice");
    assert_eq!(
        subjects(&api.search("technician").await),
        vec!["Heating maintenance on Monday"],
        "searchable when announced"
    );

    // Read-only: nothing was marked as seen.
    assert_all_unseen(gm.imap, "INBOX").await;
    assert_all_unseen(gm.imap, "Sent").await;

    // A deletion on the server: full mode keeps the archived copy, marked deleted_on_server.
    let n1 = api.search("subject:\"Newsletter 1\" -subject:Re").await["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["subject"] == "Newsletter 1")
        .cloned()
        .unwrap();
    let mut c = client(gm.imap).await;
    imap::run_raw(&mut c, "SELECT INBOX", |_| {}).await.unwrap();
    let uids = imap::uid_search(&mut c, "HEADER Message-ID \"news-1@test.example\"")
        .await
        .unwrap();
    assert_eq!(uids.len(), 1);
    cmd(&mut c, &format!("UID STORE {} +FLAGS (\\Deleted)", uids[0])).await;
    cmd(&mut c, "EXPUNGE").await;
    let _ = c.logout().await;
    api.post("/v1/accounts/alice/sync", json!({})).await;
    let n1id = n1["id"].as_str().unwrap().to_string();
    wait_for("deleted_on_server", Duration::from_secs(20), || {
        let api = &api;
        let n1id = n1id.clone();
        async move { api.get(&format!("/v1/messages/{n1id}")).await["deleted_on_server"] == true }
    })
    .await;
    wait_for("is:deleted searchable", Duration::from_secs(10), || async {
        api.search("is:deleted").await["total"] == 1
    })
    .await;
    assert_eq!(
        subjects(&api.search("is:deleted").await),
        vec!["Newsletter 1"]
    );

    // Restart: resumes from state.db without duplicates or events.
    let count_before = svc.db.count_messages("alice").unwrap();
    assert_eq!(count_before, expected + 1);
    svc.shutdown().await;
    api.task.abort();
    drop(api);
    drop(svc);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    api.put_accounts(&[spec(gm.imap, Mode::Full)]).await;
    wait_idle(&api, expected + 1).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(svc.db.count_messages("alice").unwrap(), count_before);
    assert_eq!(
        svc.index.num_docs(),
        count_before,
        "no duplicate index documents"
    );
    assert!(
        api.received().is_empty(),
        "restart must not re-announce mail"
    );
    let s = svc.stats().unwrap();
    println!("stats after restart: {s}");
    assert_eq!(s["blobs"], count_before);
    svc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker (GreenMail)"]
async fn greenmail_resume_after_restart_and_daily_cap() {
    let gm = greenmail().await;
    // 60 messages of ~40 KB: the first batch (50) exceeds a 1 MB daily cap.
    let pad = "lorem ipsum dolor sit amet ".repeat(1500);
    for i in 1..=60 {
        smtp_send(
            gm.smtp,
            "bulk@example.org",
            USER,
            &mail(
                &format!("bulk-{i}"),
                "Bulk <bulk@example.org>",
                &format!("Bulk {i}"),
                &format!("Message number {i}. {pad}"),
                "",
            ),
        )
        .await;
    }
    wait_for("delivery", Duration::from_secs(60), || async {
        inbox_count(gm.imap).await == 60
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    let capped = AccountSpec {
        max_download_mb_per_day: Some(1),
        ..spec(gm.imap, Mode::Full)
    };
    api.put_accounts(&[capped]).await;
    wait_for("cap reached", Duration::from_secs(60), || async {
        let a = api.account().await;
        a["paused_until_ms"].is_number() && a["progress"]["done"].as_u64().unwrap_or(0) > 0
    })
    .await;
    let a = api.account().await;
    let done = a["progress"]["done"].as_u64().unwrap();
    println!(
        "paused by the daily cap after {done} of {} messages: {}",
        a["progress"]["total"], a["last_error"]
    );
    assert_eq!(done, 50, "one batch, newest first");
    assert_eq!(a["progress"]["total"], 60);
    assert_eq!(a["state"], "backfilling");
    // Newest first: Bulk 60..11 are here, Bulk 1..10 are not.
    assert_eq!(api.search("subject:\"Bulk 60\"").await["total"], 1);
    assert_eq!(api.search("subject:\"Bulk 10\"").await["total"], 0);
    let bytes_first = svc
        .db
        .bandwidth("alice", &chrono::Utc::now().format("%Y-%m-%d").to_string())
        .unwrap();

    // Restart with a normal cap: resumes where it stopped, no duplicates.
    svc.shutdown().await;
    api.task.abort();
    drop(api);
    drop(svc);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    api.put_accounts(&[spec(gm.imap, Mode::Full)]).await;
    wait_idle(&api, 60).await;
    assert_eq!(svc.db.count_messages("alice").unwrap(), 60);
    assert_eq!(svc.index.num_docs(), 60);
    let bytes_total = svc
        .db
        .bandwidth("alice", &chrono::Utc::now().format("%Y-%m-%d").to_string())
        .unwrap();
    let second = bytes_total - bytes_first;
    println!("downloaded {bytes_first} B before the restart, {second} B after");
    assert!(
        second < bytes_first / 3,
        "only the remaining 10 messages were downloaded again"
    );
    assert!(api.received().is_empty());
    svc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker (GreenMail)"]
async fn greenmail_uidvalidity_change() {
    let gm = greenmail().await;
    let mut c = client(gm.imap).await;
    cmd(&mut c, "CREATE Archive").await;
    for (id, subj) in [
        ("a1", "Archived one"),
        ("a2", "Archived two"),
        ("a3", "Archived three"),
    ] {
        c.append(
            "Archive",
            None,
            None,
            mail(id, "Old <old@example.org>", subj, "archived body", "").as_bytes(),
        )
        .await
        .unwrap();
    }
    let v1 = imap::examine(&mut c, "Archive").await.unwrap().uidvalidity;
    let _ = c.logout().await;
    smtp_send(
        gm.smtp,
        "x@example.org",
        USER,
        &mail("i1", "X <x@example.org>", "Inbox one", "hello", ""),
    )
    .await;
    wait_for("delivery", Duration::from_secs(30), || async {
        inbox_count(gm.imap).await == 1
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    let s = AccountSpec {
        folders: Some(vec!["INBOX".into(), "Archive".into()]),
        ..spec(gm.imap, Mode::Full)
    };
    api.put_accounts(std::slice::from_ref(&s)).await;
    wait_idle(&api, 4).await;
    let id_of = |subj: &'static str| {
        let api = &api;
        async move {
            api.search(&format!("subject:\"{subj}\"")).await["hits"][0]["id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let (id1, id2, id3) = (
        id_of("Archived one").await,
        id_of("Archived two").await,
        id_of("Archived three").await,
    );
    assert_eq!(
        svc.db
            .folder("alice", "Archive")
            .unwrap()
            .unwrap()
            .uidvalidity,
        v1
    );

    // Recreate the folder: new UIDVALIDITY; two old messages come back, one is gone, one is new.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut c = client(gm.imap).await;
    cmd(&mut c, "DELETE Archive").await;
    cmd(&mut c, "CREATE Archive").await;
    for (id, subj) in [
        ("a1", "Archived one"),
        ("a2", "Archived two"),
        ("a4", "Archived four"),
    ] {
        c.append(
            "Archive",
            None,
            None,
            mail(id, "Old <old@example.org>", subj, "archived body", "").as_bytes(),
        )
        .await
        .unwrap();
    }
    let v2 = imap::examine(&mut c, "Archive").await.unwrap().uidvalidity;
    let _ = c.logout().await;
    assert_ne!(v1, v2, "GreenMail must assign a new UIDVALIDITY");
    api.post("/v1/accounts/alice/sync", json!({})).await;
    wait_for("resync", Duration::from_secs(30), || async {
        svc.db
            .folder("alice", "Archive")
            .unwrap()
            .map(|f| f.uidvalidity == v2 && f.backfill_done)
            .unwrap_or(false)
            && api.search("subject:\"Archived four\"").await["total"] == 1
    })
    .await;
    // Re-found messages keep their ids and are not deleted; the missing one is marked.
    assert_eq!(id_of("Archived one").await, id1);
    assert_eq!(id_of("Archived two").await, id2);
    let m1 = api.get(&format!("/v1/messages/{id1}")).await;
    assert_eq!(m1["deleted_on_server"], false);
    let m3 = api.get(&format!("/v1/messages/{id3}")).await;
    assert_eq!(m3["deleted_on_server"], true);
    assert_eq!(svc.db.count_messages("alice").unwrap(), 5);
    assert!(svc
        .db
        .locations_of(&id1)
        .unwrap()
        .iter()
        .all(|(_, v, _)| *v == v2));
    assert!(api.received().is_empty(), "a resync is not new mail");
    svc.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker (GreenMail)"]
async fn greenmail_light_mode_and_server_search() {
    let gm = greenmail().await;
    // Old mail (INTERNALDATE in 2020/2021) and recent mail.
    let mut c = client(gm.imap).await;
    let old1 = mail_dated(
        "old-1",
        "Archive <archive@example.org>",
        "Peace treaty draft",
        "The ancient zebra treaty was signed in the old town hall.",
        "",
        "Wed, 01 Jan 2020 10:00:00 +0000",
    );
    let old2 = mail_dated(
        "old-2",
        "Archive <archive@example.org>",
        "Tax return 2020",
        "Your tax documents for the year.",
        "",
        "Fri, 01 Jan 2021 10:00:00 +0000",
    );
    c.append(
        "INBOX",
        None,
        Some("\"01-Jan-2020 10:00:00 +0000\""),
        old1.as_bytes(),
    )
    .await
    .unwrap();
    c.append(
        "INBOX",
        None,
        Some("\"01-Jan-2021 10:00:00 +0000\""),
        old2.as_bytes(),
    )
    .await
    .unwrap();
    let _ = c.logout().await;
    let long_body = format!(
        "A fresh zebra appeared in the garden. {}",
        "More details follow in this rather long message. ".repeat(200)
    );
    smtp_send(
        gm.smtp,
        "zoo@example.org",
        USER,
        &mail(
            "new-1",
            "Zoo <zoo@example.org>",
            "Zebra sighting",
            &long_body,
            "",
        ),
    )
    .await;
    smtp_send(
        gm.smtp,
        "zoo@example.org",
        USER,
        &mail(
            "new-2",
            "Zoo <zoo@example.org>",
            "Feeding times",
            "Lions at noon.",
            "",
        ),
    )
    .await;
    wait_for("delivery", Duration::from_secs(30), || async {
        inbox_count(gm.imap).await == 4
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let svc = Service::open(dir.path()).unwrap();
    svc.spawn_commit_loop();
    let api = Api::start(svc.clone()).await;
    let s = AccountSpec {
        light_days: Some(30),
        ..spec(gm.imap, Mode::Light)
    };
    api.put_accounts(std::slice::from_ref(&s)).await;
    // Only the last 30 days are kept locally.
    wait_idle(&api, 2).await;
    assert_eq!(svc.blobs.usage().0, 0, "light mode stores no raw messages");
    let local = svc
        .db
        .message(
            api.search("subject:zebra").await["hits"][0]["id"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
        .unwrap();
    assert!(
        local.snippet.chars().count() <= 2048 && local.snippet.chars().count() > 1500,
        "~2 KB snippet: {}",
        local.snippet.len()
    );

    // "zebra": the recent one locally, the old one via server-side IMAP SEARCH.
    let r = api.search("zebra").await;
    let mut got: Vec<(String, String)> = r["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["subject"].as_str().unwrap().into(),
                h["source"].as_str().unwrap().into(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("Peace treaty draft".to_string(), "server".to_string()),
            ("Zebra sighting".to_string(), "local".to_string())
        ],
        "{r}"
    );
    // Operators translate to IMAP SEARCH too.
    // (GreenMail's FROM only matches whole addresses; RFC 3501 servers match substrings.)
    let r = api.search("from:archive@example.org subject:tax").await;
    assert_eq!(subjects(&r), vec!["Tax return 2020"]);
    assert_eq!(r["hits"][0]["source"], "server");
    // A query limited to the local window does not ask the server.
    assert_eq!(api.search("zebra newer_than:7d").await["total"], 1);

    // Server hits open on demand.
    let sid = api.search("treaty").await["hits"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let m = api.get(&format!("/v1/messages/{sid}")).await;
    assert_eq!(m["source"], "server");
    assert!(m["text"].as_str().unwrap().contains("ancient zebra treaty"));
    // Local light messages fetch their full text from the server.
    let m = api.get(&format!("/v1/messages/{}", local.id)).await;
    assert_eq!(m["text_source"], "server");
    assert!(m["text"].as_str().unwrap().chars().count() > 5000);

    // Never modified (fetching on demand uses BODY.PEEK too).
    assert_all_unseen(gm.imap, "INBOX").await;

    // Deletions are mirrored in light mode.
    let feed = api.search("subject:feeding").await["hits"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut c = client(gm.imap).await;
    imap::run_raw(&mut c, "SELECT INBOX", |_| {}).await.unwrap();
    let uids = imap::uid_search(&mut c, "HEADER Message-ID \"new-2@test.example\"")
        .await
        .unwrap();
    cmd(&mut c, &format!("UID STORE {} +FLAGS (\\Deleted)", uids[0])).await;
    cmd(&mut c, "EXPUNGE").await;
    let _ = c.logout().await;
    api.post("/v1/accounts/alice/sync", json!({})).await;
    wait_for("light deletion", Duration::from_secs(20), || async {
        svc.db.message(&feed).unwrap().is_none()
    })
    .await;
    assert_eq!(api.search("subject:feeding").await["total"], 0);
    svc.shutdown().await;
}
