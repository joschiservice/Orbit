use super::*;
use crate::testutil::{FakeInvoker, TestContext};
use orbit_core::ErrorCode;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A JPEG with a gradient so it is not trivially compressible.
fn jpeg(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
    });
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&img)
        .unwrap();
    out
}

fn dims(b64: &str) -> (u32, u32) {
    use image::GenericImageView;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    image::load_from_memory(&raw).unwrap().dimensions()
}

fn today_s() -> String {
    today().to_string()
}

fn settings(server: &MockServer, extra: Value) -> Value {
    let mut s = json!({
        "apod_url": format!("{}/planetary/apod", server.uri()),
        "library_url": server.uri(),
        "queries": ["saturn cassini"],
        "max_dim": 1000,
        "startup_delay_secs": 0,
    });
    if let (Value::Object(m), Value::Object(e)) = (&mut s, extra) {
        m.extend(e);
    }
    s
}

async fn mount_apod(server: &MockServer, body: Value) {
    Mock::given(method("GET"))
        .and(path("/planetary/apod"))
        .and(query_param("thumbs", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_file(server: &MockServer, p: &str, body: Vec<u8>) {
    Mock::given(method("GET"))
        .and(path(p.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "image/jpeg"))
        .mount(server)
        .await;
}

/// Library search results (`(nasa_id, data extras)`) plus an asset list per item
/// pointing at `~orig.jpg` / `~large.jpg` on the mock server.
async fn mount_library(server: &MockServer, items: &[(&str, Value)]) {
    let list: Vec<Value> = items
        .iter()
        .map(|(id, extra)| {
            let mut d = json!({"nasa_id": id, "title": format!("Title {id}"), "media_type": "image",
                               "description": format!("<p>About {id}.</p> More text here.")});
            if let (Value::Object(m), Value::Object(e)) = (&mut d, extra.clone()) {
                m.extend(e);
            }
            json!({"data": [d], "href": format!("{}/asset/{id}", server.uri())})
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("media_type", "image"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"collection": {"items": list}})),
        )
        .mount(server)
        .await;
    for (id, _) in items {
        let u = server.uri();
        Mock::given(method("GET"))
            .and(path(format!("/asset/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"collection": {"items": [
                    {"href": format!("{u}/img/{id}~orig.jpg")},
                    {"href": format!("{u}/img/{id}~large.jpg")},
                    {"href": format!("{u}/img/{id}~thumb.jpg")},
                    {"href": format!("{u}/img/metadata.json")},
                ]}}),
            ))
            .mount(server)
            .await;
    }
}

fn video_apod() -> Value {
    json!({"date": today_s(), "media_type": "video", "title": "A video", "url": "https://youtube.com/x",
           "thumbnail_url": "https://img.youtube.com/x.jpg", "explanation": "Moving pictures."})
}

fn image_apod(server: &MockServer, copyright: Option<&str>) -> Value {
    let mut v = json!({"date": today_s(), "media_type": "image", "title": "The Pillars",
           "url": format!("{}/apod/small.jpg", server.uri()), "hdurl": format!("{}/apod/hd.jpg", server.uri()),
           "explanation": "These pillars are made of gas and dust. They are light-years tall."});
    if let Some(c) = copyright {
        v["copyright"] = json!(c);
    }
    v
}

fn hits(reqs: &[wiremock::Request], p: &str) -> usize {
    reqs.iter().filter(|r| r.url.path() == p).count()
}

#[tokio::test]
async fn apod_video_is_skipped_and_library_pick_is_used() {
    let server = MockServer::start().await;
    mount_apod(&server, video_apod()).await;
    mount_library(
        &server,
        &[(
            "PIA001",
            json!({"photographer": "Jane Doe", "center": "JPL"}),
        )],
    )
    .await;
    // ~orig is over the (test) cap of 1 MB → ~large is used.
    mount_file(&server, "/img/PIA001~orig.jpg", vec![0u8; 1024 * 1024 + 10]).await;
    mount_file(&server, "/img/PIA001~large.jpg", jpeg(2400, 1200)).await;
    let tc = TestContext::new("nasa", settings(&server, json!({"max_download_mb": 1})));
    let a = NasaAdapter::new(tc.build()).unwrap();

    let r = a.refresh(false).await;
    assert_eq!(
        r,
        RefreshReport {
            added: 1,
            errors: vec![]
        }
    );
    let today = a
        .invoke(&IntentCtx::system(), "nasa.today", json!({}))
        .await
        .unwrap();
    assert_eq!(today["id"], "lib-PIA001");
    assert_eq!(today["source"], "library");
    assert_eq!(today["date"], today_s());
    assert_eq!(today["title"], "Title PIA001");
    assert_eq!(today["credit"], "Jane Doe");
    assert_eq!(today["explanation"], "About PIA001. More text here.");
    assert_eq!(today["fact"], "About PIA001.");
    assert_eq!(
        (today["width"].as_u64(), today["height"].as_u64()),
        (Some(1000), Some(500))
    );
    assert_eq!(today["sha256"].as_str().unwrap().len(), 64);
    let file = tc.cache_dir.join("nasa").join("lib-PIA001.jpg");
    assert_eq!(
        std::fs::metadata(&file).unwrap().len(),
        today["bytes"].as_u64().unwrap()
    );
    assert!(tc.cache_dir.join("nasa/index.json").exists());

    // Same day again: both parts are done, no requests.
    let before = server.received_requests().await.unwrap().len();
    assert_eq!(a.refresh(false).await.added, 0);
    assert_eq!(server.received_requests().await.unwrap().len(), before);
    assert!(!a.due_today());

    let rot = a
        .invoke(&IntentCtx::system(), "nasa.rotation", json!({}))
        .await
        .unwrap();
    assert_eq!(rot["images"].as_array().unwrap().len(), 1);
    let g = a.glance().await.unwrap();
    assert_eq!(g.summary, "Title PIA001 · Jane Doe");
    assert_eq!(g.level, "ok");
}

#[tokio::test]
async fn apod_image_is_preferred_with_credit_fallback() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, None)).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(1600, 900)).await;
    mount_library(&server, &[("PIA002", json!({"center": "JSC"}))]).await;
    mount_file(&server, "/img/PIA002~orig.jpg", jpeg(2000, 1000)).await;
    let tc = TestContext::new("nasa", settings(&server, json!({})));
    let a = NasaAdapter::new(tc.build()).unwrap();
    assert_eq!(a.refresh(false).await.added, 2);
    let today = a
        .invoke(&IntentCtx::system(), "nasa.today", json!({}))
        .await
        .unwrap();
    assert_eq!(today["id"], format!("apod-{}", today_s()));
    assert_eq!(today["source"], "apod");
    assert_eq!(today["credit"], "NASA / APOD");
    assert_eq!(today["fact"], "These pillars are made of gas and dust.");
    assert_eq!(
        (today["width"].as_u64(), today["height"].as_u64()),
        (Some(1000), Some(563))
    );
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(hits(&reqs, "/apod/hd.jpg"), 1);
    assert_eq!(hits(&reqs, "/apod/small.jpg"), 0, "hdurl preferred");
    assert_eq!(hits(&reqs, "/img/PIA002~large.jpg"), 0, "~orig preferred");
    let apod_req = reqs
        .iter()
        .find(|r| r.url.path() == "/planetary/apod")
        .unwrap();
    assert!(apod_req.url.query().unwrap().contains("api_key=DEMO_KEY"));
    let lib = a.find("lib-PIA002").unwrap();
    assert_eq!(lib.credit, "NASA/JSC");
}

#[tokio::test]
async fn api_key_from_secret() {
    let server = MockServer::start().await;
    mount_apod(&server, video_apod()).await;
    mount_library(&server, &[]).await;
    let tc = TestContext::new(
        "nasa",
        settings(&server, json!({"api_key_secret": "nasa_api_key"})),
    )
    .secret("nasa_api_key", "K123");
    let a = NasaAdapter::new(tc.build()).unwrap();
    let r = a.refresh(false).await;
    assert!(r.errors.is_empty(), "{r:?}");
    let reqs = server.received_requests().await.unwrap();
    assert!(reqs
        .iter()
        .any(|r| r.url.query().unwrap_or("").contains("api_key=K123")));
}

#[test]
fn credit_fallbacks() {
    assert_eq!(
        apod_credit(&json!({"copyright": "\n  Jane   Doe \n"})),
        "Jane Doe"
    );
    assert_eq!(apod_credit(&json!({"copyright": ""})), "NASA / APOD");
    assert_eq!(apod_credit(&json!({})), "NASA / APOD");
    assert_eq!(
        library_credit(&json!({"photographer": "P", "secondary_creator": "S", "center": "JPL"})),
        "P"
    );
    assert_eq!(
        library_credit(&json!({"photographer": " ", "secondary_creator": "S", "center": "JPL"})),
        "S"
    );
    assert_eq!(library_credit(&json!({"center": "JPL"})), "NASA/JPL");
    assert_eq!(library_credit(&json!({"center": "NASA Ames"})), "NASA Ames");
    assert_eq!(library_credit(&json!({})), "NASA");
}

#[test]
fn sentences_and_ids() {
    assert_eq!(
        first_sentence("This is a nebula. It is far away.", 200),
        "This is a nebula."
    );
    assert_eq!(
        first_sentence("The U.S. Navy launched it. Then more.", 200),
        "The U.S. Navy launched it."
    );
    assert_eq!(
        first_sentence("It is 3.2 billion years old! Wow.", 200),
        "It is 3.2 billion years old!"
    );
    assert_eq!(first_sentence("No period at all", 200), "No period at all");
    let long = "word ".repeat(100);
    let f = first_sentence(&long, 50);
    assert!(f.chars().count() <= 51 && f.ends_with('…'), "{f}");
    assert_eq!(first_sentence("", 200), "");
    assert_eq!(fallback_fact("", "Saturn"), "Saturn.");
    assert_eq!(library_id("iss071e 123/../x"), "lib-iss071e_123____x");
    assert_eq!(
        clean_fact("\n\"Saturn's rings are mostly ice.\" Extra.\nsecond line").as_deref(),
        Some("Saturn's rings are mostly ice.")
    );
    assert_eq!(clean_fact("  \n "), None);
    assert_eq!(
        first_sentence("He said \"look up.\" Then left.", 200),
        "He said \"look up.\""
    );
    assert_eq!(
        upgrade_https("http://images-assets.nasa.gov/image/x~orig.jpg"),
        "https://images-assets.nasa.gov/image/x~orig.jpg"
    );
    assert_eq!(
        upgrade_https("http://127.0.0.1:9/x.jpg"),
        "http://127.0.0.1:9/x.jpg"
    );
}

#[tokio::test]
async fn prefers_landscape_at_least_1920() {
    let server = MockServer::start().await;
    mount_apod(&server, video_apod()).await;
    mount_library(
        &server,
        &[("P1", json!({})), ("P2", json!({})), ("P3", json!({}))],
    )
    .await;
    mount_file(&server, "/img/P1~orig.jpg", jpeg(800, 1200)).await; // portrait
    mount_file(&server, "/img/P2~orig.jpg", jpeg(1200, 800)).await; // landscape, small
    mount_file(&server, "/img/P3~orig.jpg", jpeg(1920, 1000)).await; // good
    let tc = TestContext::new("nasa", settings(&server, json!({})));
    let a = NasaAdapter::new(tc.build()).unwrap();
    assert_eq!(a.refresh(false).await.added, 1);
    assert_eq!(a.rotation()[0].id, "lib-P3");

    // Nothing good: the best fallback (landscape over portrait) is used.
    let server2 = MockServer::start().await;
    mount_apod(&server2, video_apod()).await;
    mount_library(&server2, &[("Q1", json!({})), ("Q2", json!({}))]).await;
    mount_file(&server2, "/img/Q1~orig.jpg", jpeg(800, 1200)).await;
    mount_file(&server2, "/img/Q2~orig.jpg", jpeg(1200, 800)).await;
    let tc2 = TestContext::new("nasa", settings(&server2, json!({})));
    let b = NasaAdapter::new(tc2.build()).unwrap();
    assert_eq!(b.refresh(false).await.added, 1);
    assert_eq!(b.rotation()[0].id, "lib-Q2");
}

#[tokio::test]
async fn rotation_is_pruned() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, Some("Ann"))).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(2000, 1000)).await;
    mount_library(
        &server,
        &[("A1", json!({})), ("A2", json!({})), ("A3", json!({}))],
    )
    .await;
    for id in ["A1", "A2", "A3"] {
        mount_file(&server, &format!("/img/{id}~orig.jpg"), jpeg(2000, 1000)).await;
    }
    let tc = TestContext::new("nasa", settings(&server, json!({"rotation_size": 2})));
    let a = NasaAdapter::new(tc.build()).unwrap();
    assert_eq!(a.refresh(false).await.added, 2);
    let apod_id = format!("apod-{}", today_s());
    let ids: Vec<String> = a.rotation().into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec!["lib-A1".to_string(), apod_id.clone()]);
    assert_eq!(a.find(&apod_id).unwrap().credit, "Ann");

    // Forced refresh: APOD is cached (no download), one more library pick, oldest pruned.
    assert_eq!(a.refresh(true).await.added, 1);
    let ids: Vec<String> = a.rotation().into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec!["lib-A2".to_string(), "lib-A1".to_string()]);
    let dir = tc.cache_dir.join("nasa");
    assert!(
        !dir.join(format!("{apod_id}.jpg")).exists(),
        "pruned file removed"
    );
    assert!(dir.join("lib-A2.jpg").exists());
    assert_eq!(
        hits(&server.received_requests().await.unwrap(), "/apod/hd.jpg"),
        1
    );
    // Today falls back to the newest library pick once the APOD is pruned.
    assert_eq!(a.today().unwrap().id, "lib-A2");

    // A1 was picked before: after A3, nothing new is left and nothing is re-picked.
    assert_eq!(a.refresh(true).await.added, 1);
    assert_eq!(a.refresh(true).await.added, 0);
    let ids: Vec<String> = a.rotation().into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec!["lib-A3".to_string(), "lib-A2".to_string()]);
}

#[tokio::test]
async fn offline_serves_cache() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, None)).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(2000, 1000)).await;
    mount_library(&server, &[]).await;
    let tc = TestContext::new("nasa", settings(&server, json!({})));
    let a = NasaAdapter::new(tc.build()).unwrap();
    assert_eq!(a.refresh(false).await.added, 1);
    let before = a.today().unwrap();

    // Restart with unreachable APIs and the same cache directory.
    let mut off = TestContext::new(
        "nasa",
        json!({"apod_url": "http://127.0.0.1:1/apod", "library_url": "http://127.0.0.1:1", "max_dim": 1000}),
    );
    off.cache_dir = tc.cache_dir.clone();
    let b = NasaAdapter::new(off.build()).unwrap();
    let ctx = IntentCtx::system();
    assert_eq!(
        serde_json::from_value::<NasaImage>(b.invoke(&ctx, "nasa.today", json!({})).await.unwrap())
            .unwrap(),
        before
    );
    let img = b
        .invoke(&ctx, "nasa.image", json!({"id": before.id}))
        .await
        .unwrap();
    assert_eq!(dims(img["content_base64"].as_str().unwrap()), (1000, 500));
    let r = b.refresh(true).await;
    assert_eq!(r.added, 0);
    assert_eq!(r.errors.len(), 2, "{r:?}");
    let e = b.invoke(&ctx, "nasa.refresh", json!({})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert_eq!(b.rotation().len(), 1, "cache intact after failed refresh");

    // Empty cache + offline: nasa.today is unavailable, the glance warns.
    let empty = NasaAdapter::new(
        TestContext::new("nasa", json!({"apod_url": "http://127.0.0.1:1/apod"})).build(),
    )
    .unwrap();
    let e = empty
        .invoke(&ctx, "nasa.today", json!({}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert_eq!(empty.glance().await.unwrap().level, "warn");
}

#[tokio::test]
async fn image_is_downscaled_on_request() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, None)).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(2400, 1200)).await;
    mount_library(&server, &[]).await;
    let tc = TestContext::new("nasa", settings(&server, json!({})));
    let a = NasaAdapter::new(tc.build()).unwrap();
    a.refresh(false).await;
    let id = format!("apod-{}", today_s());
    let ctx = IntentCtx::system();

    let full = a
        .invoke(&ctx, "nasa.image", json!({"id": id}))
        .await
        .unwrap();
    assert_eq!(full["mime"], "image/jpeg");
    assert_eq!(
        (full["width"].as_u64(), full["height"].as_u64()),
        (Some(1000), Some(500))
    );
    assert_eq!(dims(full["content_base64"].as_str().unwrap()), (1000, 500));
    let raw = base64::engine::general_purpose::STANDARD
        .decode(full["content_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        a.find(&id).unwrap().sha256
    );

    let small = a
        .invoke(&ctx, "nasa.image", json!({"id": id, "max_dim": 400}))
        .await
        .unwrap();
    assert_eq!(
        (small["width"].as_u64(), small["height"].as_u64()),
        (Some(400), Some(200))
    );
    assert_eq!(dims(small["content_base64"].as_str().unwrap()), (400, 200));
    assert_eq!(a.variants.lock().unwrap().len(), 1);
    let again = a
        .invoke(&ctx, "nasa.image", json!({"id": id, "max_dim": 400}))
        .await
        .unwrap();
    assert_eq!(again, small);
    assert_eq!(
        a.variants.lock().unwrap().len(),
        1,
        "served from the variant cache"
    );

    // Larger than stored → stored size.
    let big = a
        .invoke(&ctx, "nasa.image", json!({"id": id, "max_dim": 5000}))
        .await
        .unwrap();
    assert_eq!(big["width"], 1000);

    for bad in [
        json!({}),
        json!({"id": "nope"}),
        json!({"id": id, "extra": 1}),
    ] {
        let e = a.invoke(&ctx, "nasa.image", bad.clone()).await.unwrap_err();
        assert!(
            matches!(e.code, ErrorCode::InvalidInput | ErrorCode::NotFound),
            "{bad}: {e}"
        );
    }
    let e = a
        .invoke(&ctx, "nasa.image", json!({"id": "../../etc/passwd"}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn fact_falls_back_without_llm() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, None)).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(1200, 600)).await;
    mount_library(&server, &[]).await;
    let invoker = FakeInvoker::new(); // llm.chat → not_found
    let tc = TestContext::new("nasa", settings(&server, json!({}))).invoker(invoker.clone());
    let a = NasaAdapter::new(tc.build()).unwrap();
    a.refresh(false).await;
    assert_eq!(a.fill_facts().await, 0);
    assert_eq!(
        a.today().unwrap().fact,
        "These pillars are made of gas and dust."
    );
    // Tried once only, even across calls.
    a.fill_facts().await;
    let n = invoker
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(i, _)| i == "llm.chat")
        .count();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn fact_from_quick_model_once_per_image() {
    let server = MockServer::start().await;
    mount_apod(&server, image_apod(&server, None)).await;
    mount_file(&server, "/apod/hd.jpg", jpeg(1200, 600)).await;
    mount_library(&server, &[("S1", json!({}))]).await;
    mount_file(&server, "/img/S1~orig.jpg", jpeg(2000, 1000)).await;
    let invoker = FakeInvoker::with_handler(|intent, input| {
        (intent == "llm.chat").then(|| {
            assert_eq!(input["tier"], "quick");
            Ok(json!({"content": "\"Saturn's rings are mostly water ice.\"\n", "model": "fake"}))
        })
    });
    let tc = TestContext::new("nasa", settings(&server, json!({}))).invoker(invoker.clone());
    let a = NasaAdapter::new(tc.build()).unwrap();
    assert_eq!(a.refresh(false).await.added, 2);
    a.fill_facts().await; // waits for the background job, then finds nothing left
    a.fill_facts().await;
    for img in a.rotation() {
        assert_eq!(
            img.fact, "Saturn's rings are mostly water ice.",
            "{}",
            img.id
        );
    }
    let n = invoker
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(i, _)| i == "llm.chat")
        .count();
    assert_eq!(n, 2, "one model call per image");
    // Cached in index.json: a restarted adapter keeps the fact and does not ask again.
    let mut tc2 = TestContext::new("nasa", settings(&server, json!({}))).invoker(invoker.clone());
    tc2.cache_dir = tc.cache_dir.clone();
    let b = NasaAdapter::new(tc2.build()).unwrap();
    assert_eq!(b.fill_facts().await, 0);
    assert_eq!(
        b.today().unwrap().fact,
        "Saturn's rings are mostly water ice."
    );
    assert_eq!(
        invoker
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(i, _)| i == "llm.chat")
            .count(),
        2
    );
}

#[tokio::test]
async fn schemas_and_settings() {
    let a = NasaAdapter::new(
        TestContext::new("nasa", json!({"queries": "a, b", "rotation_size": "3"})).build(),
    )
    .unwrap();
    assert_eq!(a.queries, vec!["a", "b"]);
    assert_eq!(a.rotation_size, 3);
    assert_eq!(a.max_dim, DEFAULT_MAX_DIM);
    assert_eq!(a.api_key, "DEMO_KEY");
    let defs = a.intents();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        ["nasa.today", "nasa.rotation", "nasa.image", "nasa.refresh"]
    );
    assert_eq!(defs[3].permission, Permission::Write);
    assert!(defs
        .iter()
        .all(|d| d.input_schema["$schema"] == common::SCHEMA_DRAFT && !d.internal));
    let e = a
        .invoke(&IntentCtx::system(), "nasa.today", json!({"x": 1}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let d = NasaAdapter::new(TestContext::new("nasa", json!({})).build()).unwrap();
    assert_eq!(d.queries.len(), DEFAULT_QUERIES.len());
    assert_eq!(d.dir(), d.ctx.cache_dir.join("nasa"));
}

/// Against the real APIs with DEMO_KEY (may hit DEMO_KEY rate limits):
/// `cargo test -p orbit-adapters nasa::tests::live -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_nasa_apis() {
    let tc = TestContext::new("nasa", json!({"max_dim": 1920}));
    let a = NasaAdapter::new(tc.build()).unwrap();
    let r = a.refresh(false).await;
    println!("refresh: {r:?}");
    for img in a.rotation() {
        println!(
            "{} [{}] {}x{} {} bytes — {} — {}\n  fact: {}",
            img.id, img.source, img.width, img.height, img.bytes, img.title, img.credit, img.fact
        );
    }
    println!("cache: {}", a.dir().display());
    assert!(r.added > 0 || !r.errors.is_empty());
    if let Some(t) = a.today() {
        let small = a.image(&t.id, Some(640)).await.unwrap();
        assert!(small["width"].as_u64().unwrap() <= 640);
    }
}
