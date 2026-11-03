use super::*;
use crate::testutil::TestContext;
use orbit_core::ErrorCode;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PAGE: &str = r#"<html><head><title>Shop</title><script>track()</script></head><body>
<nav>Home | Cart</nav><h1>Widget</h1><p>Great   widget.</p>
<div class="price">EUR <b>12,99</b></div><div class="stock">In stock</div></body></html>"#;

fn build(tc: &TestContext) -> WebAdapter {
    WebAdapter::new(tc.build()).unwrap()
}

async fn mount_page(server: &MockServer, robots: Option<&str>, page: &str) {
    match robots {
        Some(r) => {
            Mock::given(method("GET"))
                .and(path("/robots.txt"))
                .respond_with(ResponseTemplate::new(200).set_body_string(r))
                .mount(server)
                .await
        }
        None => {
            Mock::given(method("GET"))
                .and(path("/robots.txt"))
                .respond_with(ResponseTemplate::new(404))
                .mount(server)
                .await
        }
    }
    Mock::given(method("GET"))
        .and(path("/item"))
        .and(header("User-Agent", DEFAULT_USER_AGENT))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(page.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(server)
        .await;
}

fn page_hits(reqs: &[wiremock::Request]) -> usize {
    reqs.iter().filter(|r| r.url.path() == "/item").count()
}

#[tokio::test]
async fn fetch_extracts_text_region_and_hash() {
    let server = MockServer::start().await;
    mount_page(&server, None, PAGE).await;
    let tc = TestContext::new("web", json!({}));
    let a = build(&tc);
    let url = format!("{}/item", server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "web.fetch",
            json!({"url": url, "selector": ".price"}),
        )
        .await
        .unwrap();
    assert_eq!(out["status"], 200);
    assert_eq!(out["title"], "Shop");
    assert_eq!(out["text"], "Widget\nGreat widget.\nEUR 12,99\nIn stock");
    assert_eq!(out["region_text"], "EUR 12,99");
    assert_eq!(out["hash"], content_hash("eur   12,99"));
    assert_eq!(out["cached"], false);
    assert_eq!(out["url"], url);
    assert!(out["fetched_ms"].as_i64().unwrap() > 0);

    // Without selector region == text.
    let out2 = a
        .invoke(&IntentCtx::system(), "web.fetch", json!({"url": url}))
        .await
        .unwrap();
    assert_eq!(out2["region_text"], out2["text"]);
    assert_eq!(out2["cached"], true);
}

#[test]
fn hash_is_stable_and_normalized() {
    let h = content_hash("Price: 12 EUR\n  In Stock ");
    assert_eq!(h, content_hash("price: 12 eur in stock"));
    assert_eq!(h.len(), 64);
    assert_ne!(h, content_hash("price: 13 eur in stock"));
    // Known value (sha256 of "abc").
    assert_eq!(
        content_hash(" ABC "),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[tokio::test]
async fn rate_limit_serves_cache_and_survives_restart() {
    let server = MockServer::start().await;
    mount_page(&server, None, PAGE).await;
    let tc = TestContext::new("web", json!({"min_interval_secs": 900}));
    let a = build(&tc);
    let url = format!("{}/item", server.uri());
    let first = a.fetch(&url, None).await.unwrap();
    let second = a.fetch(&url, Some(".stock")).await.unwrap();
    assert_eq!(second["cached"], true);
    assert_eq!(second["fetched_ms"], first["fetched_ms"]);
    assert_eq!(second["region_text"], "In stock");
    assert_eq!(page_hits(&server.received_requests().await.unwrap()), 1);

    // New adapter instance with the same kv (agent restart): still cached.
    let b = build(&tc);
    let third = b.fetch(&url, None).await.unwrap();
    assert_eq!(third["cached"], true);
    assert_eq!(third["hash"], first["hash"]);
    assert_eq!(page_hits(&server.received_requests().await.unwrap()), 1);

    // Interval 0 → every call fetches.
    let tc0 = TestContext::new("web", json!({"min_interval_secs": 0}));
    let c = build(&tc0);
    c.fetch(&url, None).await.unwrap();
    let again = c.fetch(&url, None).await.unwrap();
    assert_eq!(again["cached"], false);
    assert_eq!(page_hits(&server.received_requests().await.unwrap()), 3);
}

#[tokio::test]
async fn robots_disallow_is_denied_and_cached() {
    let server = MockServer::start().await;
    mount_page(
        &server,
        Some("User-agent: OrbitBot\nDisallow: /item\n\nUser-agent: *\nDisallow:\n"),
        PAGE,
    )
    .await;
    let tc = TestContext::new("web", json!({"min_interval_secs": 0}));
    let a = build(&tc);
    let url = format!("{}/item", server.uri());
    let e = a.fetch(&url, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied, "{e}");
    let e = a.fetch(&url, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(page_hits(&reqs), 0);
    assert_eq!(
        reqs.iter()
            .filter(|r| r.url.path() == "/robots.txt")
            .count(),
        1,
        "robots cached per host"
    );

    // A different UA token is allowed by the * group.
    let tc2 = TestContext::new("web", json!({"user_agent": "OtherBot/1.0"}));
    let b = build(&tc2);
    // The page mock requires the default UA, so the fetch hits no mock → 404 → not_found,
    // proving robots allowed the request.
    let e = b.fetch(&url, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn robots_server_error_disallows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let tc = TestContext::new("web", json!({}));
    let a = build(&tc);
    let e = a
        .fetch(&format!("{}/item", server.uri()), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn errors_and_validation() {
    let server = MockServer::start().await;
    mount_page(&server, None, PAGE).await;
    Mock::given(method("GET"))
        .and(path("/img"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0u8; 10], "image/png"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/plain"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"a  b\n\n c".to_vec(), "text/plain"))
        .mount(&server)
        .await;
    let tc = TestContext::new("web", json!({}));
    let a = build(&tc);
    let ctx = IntentCtx::system();
    for input in [
        json!({}),
        json!({"url": "ftp://example.org/x"}),
        json!({"url": "not a url"}),
        json!({"url": format!("{}/item", server.uri()), "selector": "##["}),
        json!({"url": format!("{}/item", server.uri()), "extra": true}),
        json!({"url": format!("{}/img", server.uri())}),
    ] {
        let e = a
            .invoke(&ctx, "web.fetch", input.clone())
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidInput, "{input}: {e}");
    }
    let e = a
        .fetch(&format!("{}/missing", server.uri()), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    let plain = a
        .fetch(&format!("{}/plain", server.uri()), Some("p"))
        .await
        .unwrap();
    assert_eq!(plain["text"], "a b\nc");
    assert_eq!(plain["region_text"], "a b\nc");
    let e = a.fetch("http://127.0.0.1:1/x", None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
}

#[tokio::test]
async fn follows_redirects() {
    let server = MockServer::start().await;
    mount_page(&server, None, PAGE).await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", "/item"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/loop"))
        .mount(&server)
        .await;
    let tc = TestContext::new("web", json!({}));
    let a = build(&tc);
    let out = a
        .fetch(&format!("{}/old", server.uri()), Some("h1"))
        .await
        .unwrap();
    assert_eq!(out["region_text"], "Widget");
    let e = a
        .fetch(&format!("{}/loop", server.uri()), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
}
