//! Semantic search end to end: background embedding through a fake Local AI endpoint,
//! fusion with keyword search, filters, and fallback when Local AI is away.

use orbit_mail::db::MessageRow;
use orbit_mail::mime::Addr;
use orbit_mail::semantic::{Embedder, TokenSource};
use orbit_mail::service::Service;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// A toy embedding: one dimension per topic, recognised in German and English.
fn embed(text: &str) -> Vec<f32> {
    let t = text.to_lowercase();
    let topic = |words: &[&str]| {
        if words.iter().any(|w| t.contains(w)) {
            1.0
        } else {
            0.0
        }
    };
    vec![
        topic(&["kaution", "mietsicherheit", "deposit"]),
        topic(&["rechnung", "invoice", "bill"]),
        topic(&["flug", "flight", "tokio", "tokyo"]),
        0.1,
    ]
}

async fn fake_gateway() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(header("authorization", "Bearer t"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let data: Vec<Value> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, t)| json!({"index": i, "embedding": embed(t.as_str().unwrap())}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data": data, "model": "test-embed"}))
        })
        .mount(&server)
        .await;
    server
}

fn message(id: &str, subject: &str, from: &str, body: &str, days_ago: i64) -> MessageRow {
    MessageRow {
        id: id.into(),
        account: "acc".into(),
        thread_id: format!("t-{id}"),
        date_ms: orbit_core::now_ms() - days_ago * 86_400_000,
        from: Addr {
            name: String::new(),
            address: from.into(),
        },
        subject: subject.into(),
        snippet: body.into(),
        ..Default::default()
    }
}

fn seed(svc: &Arc<Service>) {
    svc.db
        .upsert_account("acc", "me@example.com", "generic", "full")
        .unwrap();
    for m in [
        message(
            "m1",
            "Wohnungsübergabe",
            "vermieter@example.com",
            "Die Mietsicherheit wird nächste Woche überwiesen.",
            3,
        ),
        message(
            "m2",
            "Rechnung Oktober",
            "shop@example.com",
            "Ihre Rechnung über 42 Euro.",
            2,
        ),
        message(
            "m3",
            "Buchungsbestätigung",
            "airline@example.com",
            "Ihr Flug nach Tokio am 3. Mai.",
            1,
        ),
    ] {
        svc.db.put_message(&m).unwrap();
        svc.index
            .upsert(&svc.index_doc(&m, &m.snippet, ""))
            .unwrap();
    }
    svc.index.commit().unwrap();
}

async fn wait_ready(svc: &Arc<Service>) -> orbit_mail::semantic::SemanticStatus {
    for _ in 0..200 {
        let st = svc.semantic_status().unwrap();
        if st.state == "ready" {
            return st;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "semantic index never got ready: {:?}",
        svc.semantic_status()
    );
}

fn ids(r: &orbit_mail::service::SearchResponse) -> Vec<&str> {
    r.hits.iter().map(|h| h.id.as_str()).collect()
}

#[tokio::test]
async fn finds_mail_by_meaning_and_keeps_filters() {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::open(dir.path()).unwrap();
    seed(&svc);
    // Before semantic search exists, "deposit" finds nothing (no such word in the mail).
    assert!(svc
        .search("deposit", None, 10, 0)
        .await
        .unwrap()
        .hits
        .is_empty());

    let gw = fake_gateway().await;
    svc.enable_semantic(Embedder::new(&gw.uri(), TokenSource::Fixed("t".into())));
    let st = wait_ready(&svc).await;
    assert_eq!((st.model.as_str(), st.done, st.total), ("test-embed", 3, 3));

    let r = svc.search("deposit", None, 10, 0).await.unwrap();
    assert!(r.semantic);
    assert_eq!(ids(&r), ["m1"]);
    // English question, German mail.
    assert_eq!(
        ids(&svc.search("my flight to tokyo", None, 10, 0).await.unwrap()),
        ["m3"]
    );
    // Keyword and meaning agree: one hit, not duplicated.
    assert_eq!(
        ids(&svc.search("rechnung", None, 10, 0).await.unwrap()),
        ["m2"]
    );
    // Filters apply to matches by meaning too.
    assert!(svc
        .search("deposit from:shop@example.com", None, 10, 0)
        .await
        .unwrap()
        .hits
        .is_empty());
    assert!(svc
        .search("deposit older_than:30d", None, 10, 0)
        .await
        .unwrap()
        .hits
        .is_empty());
    assert_eq!(
        ids(&svc
            .search("deposit newer_than:7d", None, 10, 0)
            .await
            .unwrap()),
        ["m1"]
    );
    // Queries without free text stay newest-first and keyword-only.
    let all = svc.search("*", None, 10, 0).await.unwrap();
    assert!(!all.semantic);
    assert_eq!(ids(&all), ["m3", "m2", "m1"]);

    // New mail is embedded after a wake-up.
    let m4 = message(
        "m4",
        "Kaution zurück",
        "vermieter@example.com",
        "Die Kaution ist zurück.",
        0,
    );
    svc.db.put_message(&m4).unwrap();
    svc.index
        .upsert(&svc.index_doc(&m4, &m4.snippet, ""))
        .unwrap();
    svc.index.commit().unwrap();
    svc.semantic_wake();
    for _ in 0..200 {
        if svc.semantic_status().unwrap().done == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = svc.search("deposit", None, 10, 0).await.unwrap();
    let mut found = ids(&r);
    found.sort();
    assert_eq!(found, ["m1", "m4"]);

    // Local AI goes away: search still answers with keywords.
    gw.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(json!({"error": {"message": "no online node serves llm.embed"}})),
        )
        .mount(&gw)
        .await;
    let r = svc.search("rechnung", None, 10, 0).await.unwrap();
    assert!(!r.semantic);
    assert_eq!(ids(&r), ["m2"]);
}

#[tokio::test]
async fn vectors_survive_a_restart_and_deleted_mail_drops_out() {
    let dir = tempfile::tempdir().unwrap();
    {
        let svc = Service::open(dir.path()).unwrap();
        seed(&svc);
        let gw = fake_gateway().await;
        svc.enable_semantic(Embedder::new(&gw.uri(), TokenSource::Fixed("t".into())));
        wait_ready(&svc).await;
        svc.db.delete_message("m3").unwrap();
        svc.shutdown().await;
    }
    let svc = Service::open(dir.path()).unwrap();
    let gw = fake_gateway().await;
    svc.enable_semantic(Embedder::new(&gw.uri(), TokenSource::Fixed("t".into())));
    let st = wait_ready(&svc).await;
    assert_eq!((st.done, st.total), (2, 2));
    // Only the probe and the query hit the gateway: nothing was embedded again.
    assert_eq!(
        ids(&svc.search("deposit", None, 10, 0).await.unwrap()),
        ["m1"]
    );
    let calls = gw.received_requests().await.unwrap();
    let embedded: usize = calls
        .iter()
        .map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["input"]
                .as_array()
                .unwrap()
                .len()
        })
        .sum();
    assert_eq!(embedded, 2, "probe + query only");
    assert!(svc
        .search("tokyo flight", None, 10, 0)
        .await
        .unwrap()
        .hits
        .is_empty());
}
