use super::*;
use crate::testutil::{FakeInvoker, TestContext};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn accounts() -> Value {
    json!([
        {"id": "me", "email": "me@gmail.com", "provider": "gmail", "auth": "app_password", "mode": "full"},
        {"id": "work", "email": "me@corp.example", "provider": "imap", "host": "imap.corp.example", "tls": "starttls",
         "auth": "password", "mode": "light", "light_days": 30, "password_secret": "corp_pw"},
        {"id": "oa", "email": "o@gmail.com", "provider": "gmail", "auth": "oauth", "mode": "full", "oauth_client_id": "cid.apps.googleusercontent.com"},
    ])
}

fn ctx(uri: &str) -> TestContext {
    TestContext::new("mail", json!({"base_url": uri, "accounts": accounts()}))
        .secret("mail_api_token", "tok")
        .secret("mail_me_password", "abcdefghijklmnop")
        .secret("corp_pw", "hunter2")
        .secret("mail_oa_oauth_client_secret", "csecret")
        .secret("mail_oa_oauth_refresh", "1//refresh")
}

fn build(uri: &str) -> (MailAdapter, TestContext) {
    let tc = ctx(uri);
    (MailAdapter::new(tc.build()).unwrap(), tc)
}

fn hit(id: &str, subject: &str) -> Value {
    json!({"id": id, "account": "me", "date_ms": 1_760_000_000_000i64, "from": "landlord@example.de", "from_name": "Landlord",
           "to": ["Me <me@gmail.com>"], "subject": subject, "snippet": "the heating", "labels": ["Inbox"], "has_attachments": false,
           "thread_id": "me.t1", "source": "local", "score": 7.5})
}

#[tokio::test]
async fn search_passes_query_and_maps_palette_hits() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/search"))
        .and(header("Authorization", "Bearer tok"))
        .and(body_partial_json(
            json!({"q": "from:landlord heating", "limit": 5, "account": "me"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"total": 1, "hits": [hit("me.00ab", "Heating")], "fuzzy": false}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/search"))
        .and(body_partial_json(json!({"q": "heating"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"total": 1, "hits": [hit("me.00ab", "Heating")]})),
        )
        .mount(&server)
        .await;
    let (a, _tc) = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "mail.search",
            json!({"query": "from:landlord heating", "limit": 5, "account": "me"}),
        )
        .await
        .unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(out["hits"][0]["subject"], "Heating");
    let hits = a.search("heating", 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "email");
    assert_eq!(hits[0].open_intent, "mail.get");
    assert_eq!(hits[0].open_input, json!({"id": "me.00ab"}));
    assert_eq!(hits[0].snippet, "Landlord — the heating");
    assert!(hits[0].score > 0.0 && hits[0].score < 1.0);
    // Validation.
    let e = a
        .invoke(
            &IntentCtx::system(),
            "mail.search",
            json!({"query": "x", "limit": 0}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let e = a
        .invoke(
            &IntentCtx::system(),
            "mail.search",
            json!({"query": "x", "bogus": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn get_thread_accounts_sync() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.00ab"))
        .and(query_param("max_chars", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id": "me.00ab", "subject": "Heating", "text": "body", "attachments": []}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.missing"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(json!({"error": "no message me.missing"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/threads/me.t1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"thread_id": "me.t1", "count": 1, "messages": [hit("me.00ab", "Heating")]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/accounts/me/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"requested": 1})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"requested": 3})))
        .expect(1)
        .mount(&server)
        .await;
    let (a, _tc) = build(&server.uri());
    let ctx = IntentCtx::system();
    assert_eq!(
        a.invoke(&ctx, "mail.get", json!({"id": "me.00ab", "max_chars": 500}))
            .await
            .unwrap()["text"],
        "body"
    );
    assert_eq!(
        a.invoke(&ctx, "mail.get", json!({"id": "me.missing"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        a.invoke(&ctx, "mail.get", json!({"id": "../etc"}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        a.invoke(&ctx, "mail.thread", json!({"thread_id": "me.t1"}))
            .await
            .unwrap()["count"],
        1
    );
    assert_eq!(
        a.invoke(&ctx, "mail.sync", json!({"account": "me"}))
            .await
            .unwrap()["requested"],
        1
    );
    assert_eq!(
        a.invoke(&ctx, "mail.sync", json!({})).await.unwrap()["requested"],
        3
    );
}

#[tokio::test]
async fn pushes_accounts_with_resolved_secrets() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/health"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "accounts_rev": ""})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/accounts"))
        .and(header("Authorization", "Bearer tok"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"accounts_rev": "r1", "accounts": 3})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (a, _tc) = build(&server.uri());
    assert!(a.ensure_pushed().await.unwrap());
    let reqs: Vec<Request> = server.received_requests().await.unwrap();
    let put = reqs.iter().find(|r| r.method.as_str() == "PUT").unwrap();
    let body: Value = serde_json::from_slice(&put.body).unwrap();
    let accs = body["accounts"].as_array().unwrap();
    assert_eq!(accs[0]["password"], "abcdefghijklmnop");
    assert_eq!(accs[0]["provider"], "gmail");
    assert_eq!(accs[1]["password"], "hunter2", "custom password_secret");
    assert_eq!(accs[1]["tls"], "starttls");
    assert_eq!(accs[1]["light_days"], 30);
    assert_eq!(
        accs[2]["oauth"],
        json!({"client_id": "cid.apps.googleusercontent.com", "client_secret": "csecret", "refresh_token": "1//refresh", "token_url": ""})
    );
    assert!(accs.iter().all(|a| a.get("config_error").is_none()));
    // orbit-mail still reports r1: nothing to do. (The PUT mock expects exactly one call.)
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/v1/health"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "accounts_rev": "r1"})),
        )
        .mount(&server)
        .await;
    assert!(!a.ensure_pushed().await.unwrap());
}

#[tokio::test]
async fn missing_secret_becomes_config_error() {
    let tc = TestContext::new("mail", json!({"accounts": [{"id": "x", "email": "x@gmail.com", "provider": "gmail", "auth": "app_password", "mode": "full"}]}))
        .secret("mail_api_token", "tok");
    let a = MailAdapter::new(tc.build()).unwrap();
    let accs = a.resolved_accounts();
    assert!(accs[0].get("password").is_none());
    assert!(
        accs[0]["config_error"]
            .as_str()
            .unwrap()
            .contains("mail_x_password"),
        "{}",
        accs[0]
    );
    assert!(
        MailAdapter::new(TestContext::new("mail", json!({"accounts": "nope"})).build()).is_err()
    );
}

#[tokio::test]
async fn forwards_mail_received_from_sse() {
    let server = MockServer::start().await;
    let payload = json!({"id": "me.01", "account": "me", "date_ms": 1, "from": "landlord@example.de", "from_name": "Landlord",
                         "subject": "Heating", "snippet": "hi", "labels": ["Inbox"], "has_attachments": false});
    let body = format!(
        ": keep-alive\n\nevent: sync.progress\ndata: {{\"account\":\"me\",\"done\":1,\"total\":2}}\n\nevent: mail.received\ndata: {payload}\n\n"
    );
    Mock::given(method("GET"))
        .and(path("/v1/events"))
        .and(header("Authorization", "Bearer tok"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/health"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "accounts_rev": "r"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/accounts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"accounts_rev": "r"})))
        .mount(&server)
        .await;
    let (a, tc) = build(&server.uri());
    let mut rx = tc.events.subscribe();
    assert_eq!(a.forward_events_once().await.unwrap(), 1);
    let ev = rx.try_recv().unwrap();
    assert_eq!(ev.name, "mail.received");
    assert_eq!(ev.node, "test-node");
    assert_eq!(ev.payload, payload);
    assert!(rx.try_recv().is_err(), "sync.progress is not forwarded");

    // run(): pushes accounts and keeps (re)connecting the event stream.
    let a = Arc::new(a);
    let t = tokio::spawn(a.clone().run());
    let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("event via run()")
        .unwrap();
    assert_eq!(got.payload["subject"], "Heating");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.method.as_str() == "PUT")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "run() pushes the accounts"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    t.abort();
}

#[tokio::test]
async fn to_paperless_uploads_attachments_and_eml() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.07"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "me.07", "subject": "Rechnung März", "date_ms": 1_727_776_800_000i64, "text": "",
            "attachments": [
                {"index": 0, "filename": "rechnung.pdf", "mime": "application/pdf", "size": 4},
                {"index": 1, "filename": "agb.pdf", "mime": "application/pdf", "size": 3},
            ],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.07/attachments/0"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/pdf")
                .set_body_bytes(b"%PDF".to_vec()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.07/attachments/1"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"AGB".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.07/raw"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(b"Subject: Rechnung\r\n\r\nx".to_vec()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.08"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id": "me.08", "subject": "Kündigung", "date_ms": 0, "attachments": []}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/messages/me.08/raw"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"Subject: K\r\n\r\ny".to_vec()))
        .mount(&server)
        .await;
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    let inv = FakeInvoker::with_handler(move |intent, _| {
        (intent == "paperless.upload").then(|| Ok(json!({"task_id": format!("task-{}", n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst))})))
    });
    let tc = ctx(&server.uri()).invoker(inv.clone());
    let a = MailAdapter::new(tc.build()).unwrap();
    let c = IntentCtx::system();

    // Default: all attachments.
    let out = a
        .invoke(&c, "mail.to_paperless", json!({"id": "me.07"}))
        .await
        .unwrap();
    assert_eq!(out["task_ids"], json!(["task-0", "task-1"]));
    {
        let calls = inv.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "paperless.upload");
        assert_eq!(calls[0].1["filename"], "rechnung.pdf");
        assert_eq!(
            calls[0].1["content_base64"],
            base64::engine::general_purpose::STANDARD.encode(b"%PDF")
        );
        assert_eq!(calls[0].1["title"], "Rechnung März – rechnung.pdf");
        assert_eq!(calls[0].1["created"], "2024-10-01");
    }
    // One attachment plus the message.
    let out = a
        .invoke(
            &c,
            "mail.to_paperless",
            json!({"id": "me.07", "attachments": [1], "include_message": true}),
        )
        .await
        .unwrap();
    assert_eq!(out["uploaded"][0]["filename"], "agb.pdf");
    assert_eq!(out["uploaded"][1]["kind"], "message");
    assert_eq!(out["uploaded"][1]["filename"], "Rechnung März.eml");
    {
        let calls = inv.calls.lock().unwrap();
        assert_eq!(
            calls[2].1["title"], "Rechnung März",
            "single attachment: the subject"
        );
        assert_eq!(
            calls[3].1["content_base64"],
            base64::engine::general_purpose::STANDARD.encode(b"Subject: Rechnung\r\n\r\nx")
        );
    }
    // No attachments: the message as .eml.
    let out = a
        .invoke(&c, "mail.to_paperless", json!({"id": "me.08"}))
        .await
        .unwrap();
    assert_eq!(out["uploaded"][0]["kind"], "message");
    assert_eq!(out["uploaded"][0]["filename"], "Kündigung.eml");
    // Bad input.
    assert_eq!(
        a.invoke(
            &c,
            "mail.to_paperless",
            json!({"id": "me.07", "attachments": [5]})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        a.invoke(
            &c,
            "mail.to_paperless",
            json!({"id": "me.07", "attachments": "some"})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        a.invoke(
            &c,
            "mail.to_paperless",
            json!({"id": "me.08", "attachments": [], "include_message": false})
        )
        .await
        .unwrap_err()
        .code,
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn glance_summarizes_accounts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/accounts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"accounts": [
            {"id": "me", "email": "me@gmail.com", "state": "backfilling", "progress": {"done": 250, "total": 1000}, "counts": {"messages": 250}},
            {"id": "work", "email": "me@corp.example", "state": "idle", "progress": {"done": 1000, "total": 1000}, "counts": {"messages": 1000}},
        ]})))
        .mount(&server)
        .await;
    let (a, _tc) = build(&server.uri());
    let g = a.glance().await.unwrap();
    assert_eq!(g.title, "Mail");
    assert_eq!(g.level, "ok");
    assert_eq!(g.summary, "2 accounts · 1,250 messages · syncing 25%");
    assert_eq!(g.metrics[1].value, "backfilling 250/1,000");
    // Unreachable.
    let (b, _tc) = build("http://127.0.0.1:9");
    assert_eq!(b.glance().await.unwrap().level, "error");
}

#[test]
fn intent_and_event_defs() {
    let (a, _tc) = build("http://127.0.0.1:7480");
    let names: Vec<String> = a.intents().iter().map(|d| d.name.clone()).collect();
    assert_eq!(
        names,
        vec![
            "mail.search",
            "mail.get",
            "mail.thread",
            "mail.accounts",
            "mail.sync",
            "mail.to_paperless"
        ]
    );
    let perms: Vec<Permission> = a.intents().iter().map(|d| d.permission).collect();
    assert_eq!(
        perms,
        vec![
            Permission::Read,
            Permission::Read,
            Permission::Read,
            Permission::Read,
            Permission::Write,
            Permission::Write
        ]
    );
    assert!(a.intents()[0].description.contains("find the email from"));
    assert_eq!(a.events()[0].name, "mail.received");
}
