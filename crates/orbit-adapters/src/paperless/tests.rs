use super::*;
use crate::testutil::TestContext;
use orbit_core::{ErrorCode, KvStore};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn build(uri: &str) -> (PaperlessAdapter, TestContext) {
    let tc = TestContext::new(
        "paperless",
        json!({"base_url": uri, "public_url": "https://docs.example.org/", "token_secret": "pl_token", "poll_secs": 1}),
    )
    .secret("pl_token", "t0ken");
    (PaperlessAdapter::new(tc.build()).unwrap(), tc)
}

async fn mount_lookups(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/tags/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "count": 2, "next": null, "results": [
                {"id": 1, "name": "Inbox", "document_count": 3, "is_inbox_tag": true},
                {"id": 2, "name": "Bills", "document_count": 10, "is_inbox_tag": false},
            ]
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/correspondents/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "count": 1, "next": null, "results": [{"id": 5, "name": "ACME Corp"}]
        })))
        .mount(server)
        .await;
}

fn doc(id: i64, title: &str, tags: &[i64]) -> Value {
    json!({
        "id": id, "title": title, "content": format!("Content of {title} with   many words"),
        "tags": tags, "correspondent": 5, "created": "2026-10-01", "added": "2026-10-29T10:00:00Z",
        "original_file_name": format!("{title}.pdf"),
    })
}

#[tokio::test]
async fn search_maps_documents() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    let mut d1 = doc(11, "Invoice", &[1, 2]);
    d1["__search_hit__"] = json!({"score": 0.9, "highlights": "total <span class=\"match\">zebra</span> due", "rank": 1});
    let d2 = doc(12, "Letter", &[]);
    Mock::given(method("GET"))
        .and(path("/api/documents/"))
        .and(query_param("query", "zebra"))
        .and(query_param("page_size", "5"))
        .and(header("Authorization", "Token t0ken"))
        .and(header("Accept", "application/json; version=9"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"count": 42, "next": null, "results": [d1, d2]})),
        )
        .mount(&server)
        .await;
    let (a, _tc) = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "paperless.search",
            json!({"query": "zebra", "limit": 5}),
        )
        .await
        .unwrap();
    assert_eq!(out["count"], 42);
    let docs = out["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(
        docs[0],
        json!({
            "id": 11, "title": "Invoice", "created": "2026-10-01", "correspondent": "ACME Corp",
            "tags": ["Inbox", "Bills"], "url": "https://docs.example.org/documents/11/details",
            "snippet": "total zebra due",
        })
    );
    assert_eq!(docs[1]["snippet"], "Content of Letter with many words");
    assert_eq!(docs[1]["tags"], json!([]));

    // Palette search uses the same mapping.
    let hits = a.search("zebra", 5).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].kind, "document");
    assert_eq!(hits[0].open_intent, "paperless.get_document");
    assert_eq!(hits[0].open_input, json!({"id": 11}));
    assert!((hits[0].score - 0.9).abs() < 1e-9);
    assert_eq!(hits[0].url, "https://docs.example.org/documents/11/details");
}

#[tokio::test]
async fn input_validation() {
    let (a, _) = build("http://127.0.0.1:9");
    for (intent, input) in [
        ("paperless.search", json!({})),
        ("paperless.search", json!({"query": "  "})),
        ("paperless.search", json!({"query": "x", "limit": 0})),
        ("paperless.search", json!({"query": "x", "bogus": 1})),
        ("paperless.get_document", json!({"id": 0})),
        ("paperless.get_document", json!({"id": "x"})),
        (
            "paperless.upload",
            json!({"filename": "a/b.pdf", "content_base64": "aGk="}),
        ),
        (
            "paperless.upload",
            json!({"filename": "a.pdf", "content_base64": "!!!"}),
        ),
        ("paperless.tag_document", json!({"id": 1, "tags": []})),
        ("paperless.task_status", json!({"task_id": ""})),
    ] {
        let e = a
            .invoke(&IntentCtx::system(), intent, input.clone())
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidInput, "{intent} {input}: {e}");
    }
}

#[tokio::test]
async fn http_error_mapping() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/documents/999/"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"detail": "No Document matches the given query."})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/documents/1/"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"detail": "Invalid token."})))
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let e = a
        .invoke(
            &IntentCtx::system(),
            "paperless.get_document",
            json!({"id": 999}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    let e = a
        .invoke(
            &IntentCtx::system(),
            "paperless.get_document",
            json!({"id": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);

    // Nothing listening → unavailable.
    let (down, _) = build("http://127.0.0.1:1");
    let e = down
        .invoke(&IntentCtx::system(), "paperless.list_tags", json!({}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable, "{e}");
    let g = down.glance().await.unwrap();
    assert_eq!(g.level, "error");

    // Missing token secret.
    let tc = TestContext::new(
        "paperless",
        json!({"base_url": server.uri(), "token_secret": "nope"}),
    );
    let a = PaperlessAdapter::new(tc.build()).unwrap();
    let e = a
        .invoke(&IntentCtx::system(), "paperless.list_tags", json!({}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unauthenticated);
}

#[tokio::test]
async fn get_document_truncates_content() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/documents/11/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(doc(11, "Invoice", &[2])))
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "paperless.get_document",
            json!({"id": 11, "max_chars": 10}),
        )
        .await
        .unwrap();
    assert_eq!(out["content"], "Content of");
    assert_eq!(out["truncated"], true);
    assert_eq!(out["tags"], json!(["Bills"]));
    assert_eq!(out["original_file_name"], "Invoice.pdf");
    assert_eq!(out["correspondent"], "ACME Corp");
}

#[tokio::test]
async fn upload_multipart_creates_missing_tags() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("POST"))
        .and(path("/api/tags/"))
        .and(body_partial_json(
            json!({"name": "receipts", "matching_algorithm": 0}),
        ))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(json!({"id": 7, "name": "receipts"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/documents/post_document/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!("2f0c7c9e-task")))
        .expect(1)
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let content = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 hello");
    let out = a
        .invoke(
            &IntentCtx::system(),
            "paperless.upload",
            json!({"filename": "scan.pdf", "content_base64": content, "title": "My scan", "tags": ["inbox", "receipts"], "correspondent": "acme corp"}),
        )
        .await
        .unwrap();
    assert_eq!(out, json!({"task_id": "2f0c7c9e-task"}));

    let reqs = server.received_requests().await.unwrap();
    let up = reqs
        .iter()
        .find(|r| r.url.path() == "/api/documents/post_document/")
        .unwrap();
    let ct = up
        .headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.starts_with("multipart/form-data; boundary="), "{ct}");
    let body = String::from_utf8_lossy(&up.body).to_string();
    assert!(
        body.contains("name=\"document\"; filename=\"scan.pdf\""),
        "{body}"
    );
    assert!(body.contains("Content-Type: application/pdf"));
    assert!(body.contains("%PDF-1.4 hello"));
    assert!(body.contains("name=\"title\"\r\n\r\nMy scan\r\n"));
    // Existing tag matched case-insensitively (1), new tag created (7), correspondent resolved (5).
    assert!(body.contains("name=\"tags\"\r\n\r\n1\r\n"));
    assert!(body.contains("name=\"tags\"\r\n\r\n7\r\n"));
    assert!(body.contains("name=\"correspondent\"\r\n\r\n5\r\n"));
}

#[tokio::test]
async fn tag_document_uses_bulk_edit() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/documents/11/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(doc(11, "Invoice", &[1, 2])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/documents/bulk_edit/"))
        .and(body_partial_json(json!({"documents": [11], "method": "modify_tags", "parameters": {"add_tags": [2], "remove_tags": []}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result": "OK"})))
        .expect(1)
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "paperless.tag_document",
            json!({"id": 11, "tags": ["bills"]}),
        )
        .await
        .unwrap();
    assert_eq!(out, json!({"id": 11, "tags": ["Inbox", "Bills"]}));
}

#[tokio::test]
async fn list_tags_delete_and_task_status() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("DELETE"))
        .and(path("/api/documents/11/"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tasks/"))
        .and(query_param("task_id", "abc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 1, "task_id": "abc", "task_file_name": "scan.pdf", "status": "SUCCESS",
            "result": "Success. New document id 12 created", "related_document": "12"
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tasks/"))
        .and(query_param("task_id", "missing"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let tags = a
        .invoke(&IntentCtx::system(), "paperless.list_tags", Value::Null)
        .await
        .unwrap();
    assert_eq!(
        tags[0],
        json!({"id": 1, "name": "Inbox", "document_count": 3, "is_inbox_tag": true})
    );
    let del = a
        .invoke(
            &IntentCtx::system(),
            "paperless.delete_document",
            json!({"id": 11}),
        )
        .await
        .unwrap();
    assert_eq!(del, json!({"id": 11, "deleted": true}));
    let st = a
        .invoke(
            &IntentCtx::system(),
            "paperless.task_status",
            json!({"task_id": "abc"}),
        )
        .await
        .unwrap();
    assert_eq!(st["status"], "success");
    assert_eq!(st["done"], true);
    assert_eq!(st["document_id"], 12);
    assert_eq!(st["url"], "https://docs.example.org/documents/12/details");
    let e = a
        .invoke(
            &IntentCtx::system(),
            "paperless.task_status",
            json!({"task_id": "missing"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
}

async fn mount_listing(server: &MockServer, docs: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path("/api/documents/"))
        .and(query_param("ordering", "-added"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"count": docs.len(), "next": null, "results": docs})),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn document_added_baseline_then_exactly_one_event() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    mount_listing(&server, vec![doc(3, "Three", &[]), doc(2, "Two", &[])]).await;
    let (a, tc) = build(&server.uri());
    let mut rx = tc.events.subscribe();

    // First run: baseline only.
    assert_eq!(a.poll_once().await.unwrap(), 0);
    assert_eq!(
        tc.kv.get("paperless:paperless", "last_seen_id").await,
        Some(json!(3))
    );
    assert!(rx.try_recv().is_err());

    // A new document appears.
    server.reset().await;
    mount_lookups(&server).await;
    mount_listing(
        &server,
        vec![
            doc(4, "Four", &[1]),
            doc(3, "Three", &[]),
            doc(2, "Two", &[]),
        ],
    )
    .await;
    let mut full = doc(4, "Four", &[1]);
    full["content"] = json!("x".repeat(5000));
    Mock::given(method("GET"))
        .and(path("/api/documents/4/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(a.poll_once().await.unwrap(), 1);
    // Polling again does not re-emit.
    assert_eq!(a.poll_once().await.unwrap(), 0);

    let ev = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err(), "exactly one event");
    assert_eq!(ev.name, "paperless.document_added");
    assert_eq!(ev.node, "test-node");
    assert_eq!(ev.payload["id"], 4);
    assert_eq!(ev.payload["title"], "Four");
    assert_eq!(ev.payload["tags"], json!(["Inbox"]));
    assert_eq!(ev.payload["correspondent"], "ACME Corp");
    assert_eq!(
        ev.payload["url"],
        "https://docs.example.org/documents/4/details"
    );
    assert_eq!(ev.payload["content_excerpt"].as_str().unwrap().len(), 2000);
    assert_eq!(
        tc.kv.get("paperless:paperless", "last_seen_id").await,
        Some(json!(4))
    );

    // A restart (new adapter, same kv) keeps the state: no flood.
    let b = PaperlessAdapter::new(tc.build()).unwrap();
    assert_eq!(b.poll_once().await.unwrap(), 0);
}

#[tokio::test]
async fn empty_instance_baseline_is_zero() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    mount_listing(&server, vec![]).await;
    let (a, tc) = build(&server.uri());
    assert_eq!(a.poll_once().await.unwrap(), 0);
    assert_eq!(
        tc.kv.get("paperless:paperless", "last_seen_id").await,
        Some(json!(0))
    );
}

#[tokio::test]
async fn falls_back_when_api_version_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags/"))
        .and(header("Accept", "application/json; version=9"))
        .respond_with(
            ResponseTemplate::new(406)
                .set_body_json(json!({"detail": "Invalid version in \"Accept\" header."})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tags/"))
        .and(header("Accept", "application/json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"count": 0, "next": null, "results": []})),
        )
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let out = a
        .invoke(&IntentCtx::system(), "paperless.list_tags", json!({}))
        .await
        .unwrap();
    assert_eq!(out, json!([]));
}

#[tokio::test]
async fn glance_counts() {
    let server = MockServer::start().await;
    mount_lookups(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/documents/"))
        .and(query_param("tags__id__in", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 3, "results": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/documents/"))
        .and(query_param("ordering", "-added"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"count": 1284, "results": [doc(9, "Newest", &[])]})),
        )
        .mount(&server)
        .await;
    let (a, _) = build(&server.uri());
    let g = a.glance().await.unwrap();
    assert_eq!(g.level, "ok");
    assert_eq!(g.summary, "1,284 documents · 3 in inbox");
    assert!(g
        .metrics
        .iter()
        .any(|m| m.label == "Last added" && m.value == "Newest"));
}

#[test]
fn defs_are_complete() {
    let (a, _) = build("http://127.0.0.1:9");
    let defs = a.intents();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "paperless.search",
            "paperless.get_document",
            "paperless.upload",
            "paperless.tag_document",
            "paperless.list_tags",
            "paperless.delete_document",
            "paperless.task_status"
        ]
    );
    for d in &defs {
        assert_eq!(d.input_schema["$schema"], crate::common::SCHEMA_DRAFT);
        assert_eq!(d.output_schema["$schema"], crate::common::SCHEMA_DRAFT);
    }
    let perm = |n: &str| defs.iter().find(|d| d.name == n).unwrap().permission;
    assert_eq!(perm("paperless.upload"), Permission::Write);
    assert_eq!(perm("paperless.delete_document"), Permission::Destructive);
    assert_eq!(perm("paperless.search"), Permission::Read);
    assert_eq!(a.events()[0].name, EVENT_DOCUMENT_ADDED);
}
