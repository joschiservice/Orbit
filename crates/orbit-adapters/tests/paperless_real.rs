//! Real paperless-ngx check. Start the stack from `tests/fixtures/paperless-compose.yml`
//! (see the header of that file), then:
//!
//! ```text
//! cargo test -p orbit-adapters --test paperless_real -- --ignored --nocapture
//! ```
//!
//! Env: `ORBIT_PAPERLESS_URL` (default http://127.0.0.1:8000), `ORBIT_PAPERLESS_USER` /
//! `ORBIT_PAPERLESS_PASSWORD` (default admin / orbit-test-pass).

use base64::Engine;
use orbit_adapters::paperless::{PaperlessAdapter, EVENT_DOCUMENT_ADDED};
use orbit_adapters::testutil::TestContext;
use orbit_core::{Adapter, IntentCtx};
use serde_json::{json, Value};
use std::time::Duration;

/// Minimal one-page PDF with a text layer (pdftotext extracts `text`).
fn tiny_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 18 Tf 72 720 Td ({text}) Tj ET");
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![];
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    out
}

async fn token(base: &str) -> String {
    let user = std::env::var("ORBIT_PAPERLESS_USER").unwrap_or_else(|_| "admin".into());
    let pass =
        std::env::var("ORBIT_PAPERLESS_PASSWORD").unwrap_or_else(|_| "orbit-test-pass".into());
    let v: Value = reqwest::Client::new()
        .post(format!("{base}/api/token/"))
        .form(&[("username", user), ("password", pass)])
        .send()
        .await
        .expect("paperless reachable")
        .json()
        .await
        .unwrap();
    v["token"].as_str().expect("token").to_string()
}

#[tokio::test]
#[ignore = "needs a running paperless-ngx (tests/fixtures/paperless-compose.yml)"]
async fn paperless_end_to_end() {
    let base =
        std::env::var("ORBIT_PAPERLESS_URL").unwrap_or_else(|_| "http://127.0.0.1:8000".into());
    let tok = token(&base).await;
    let tc = TestContext::new(
        "paperless",
        json!({"base_url": base, "token_secret": "paperless_token", "poll_secs": 2}),
    )
    .secret("paperless_token", &tok);
    let a = PaperlessAdapter::new(tc.build()).unwrap();
    let ctx = IntentCtx::system();
    let mut rx = tc.events.subscribe();

    // Baseline: no events for pre-existing documents.
    assert_eq!(a.poll_once().await.unwrap(), 0);
    assert!(rx.try_recv().is_err());

    let word = format!("orbitzebra{}", std::process::id());
    let pdf = tiny_pdf(&format!("Orbit integration invoice {word} total 42 EUR"));
    let up = a
        .invoke(
            &ctx,
            "paperless.upload",
            json!({
                "filename": format!("{word}.pdf"),
                "content_base64": base64::engine::general_purpose::STANDARD.encode(&pdf),
                "title": format!("Orbit test {word}"),
                "tags": ["orbit-test", format!("t-{word}")],
                "correspondent": "Orbit Test Corp",
            }),
        )
        .await
        .unwrap();
    let task_id = up["task_id"].as_str().unwrap().to_string();
    println!("upload task {task_id}");

    let mut doc_id = None;
    for _ in 0..90 {
        let st = a
            .invoke(&ctx, "paperless.task_status", json!({"task_id": task_id}))
            .await
            .unwrap();
        if st["done"] == true {
            println!("task done: {st}");
            assert_eq!(st["status"], "success", "{st}");
            doc_id = st["document_id"].as_i64();
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let id = doc_id.expect("document consumed");

    let d = a
        .invoke(&ctx, "paperless.get_document", json!({"id": id}))
        .await
        .unwrap();
    println!("document: {d}");
    assert!(d["content"].as_str().unwrap().contains(&word));
    assert_eq!(d["correspondent"], "Orbit Test Corp");
    let mut tags: Vec<String> = serde_json::from_value(d["tags"].clone()).unwrap();
    tags.sort();
    assert_eq!(tags, vec!["orbit-test".to_string(), format!("t-{word}")]);

    // Full-text index can lag behind consumption slightly.
    let mut found = None;
    for _ in 0..15 {
        let s = a
            .invoke(&ctx, "paperless.search", json!({"query": word, "limit": 5}))
            .await
            .unwrap();
        if s["count"].as_u64().unwrap_or(0) > 0 {
            found = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let s = found.expect("search finds the document");
    println!("search: {s}");
    assert_eq!(s["documents"][0]["id"], id);
    assert!(s["documents"][0]["snippet"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains(&word));
    let hits = a.search(&word, 5).await.unwrap();
    assert_eq!(hits[0].open_input, json!({"id": id}));

    // Poller sees exactly one new document.
    assert_eq!(a.poll_once().await.unwrap(), 1);
    let ev = rx.try_recv().unwrap();
    assert_eq!(ev.name, EVENT_DOCUMENT_ADDED);
    assert_eq!(ev.payload["id"], id);
    assert!(ev.payload["content_excerpt"]
        .as_str()
        .unwrap()
        .contains(&word));
    println!("event: {}", ev.payload);
    assert_eq!(a.poll_once().await.unwrap(), 0);

    let t = a
        .invoke(
            &ctx,
            "paperless.tag_document",
            json!({"id": id, "tags": ["orbit-extra"]}),
        )
        .await
        .unwrap();
    assert!(t["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x == "orbit-extra"));
    let all = a
        .invoke(&ctx, "paperless.list_tags", json!({}))
        .await
        .unwrap();
    assert!(all
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["name"] == "orbit-extra"));

    let g = a.glance().await.unwrap();
    println!("glance: {g:?}");
    assert_eq!(g.level, "ok");

    let del = a
        .invoke(&ctx, "paperless.delete_document", json!({"id": id}))
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
    let e = a
        .invoke(&ctx, "paperless.get_document", json!({"id": id}))
        .await
        .unwrap_err();
    assert_eq!(e.code, orbit_core::ErrorCode::NotFound);
}
