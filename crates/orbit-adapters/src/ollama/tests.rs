use super::*;
use crate::testutil::TestContext;
use orbit_core::{ChatMessage, ModelsConfig, OrbitConfig, TierConfig};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn config(quick: &str, quick_resident: bool, work: &str, idle: u64) -> OrbitConfig {
    OrbitConfig {
        models: ModelsConfig {
            quick: TierConfig {
                model: quick.into(),
                resident: quick_resident,
                context: 8192,
            },
            work: TierConfig {
                model: work.into(),
                resident: false,
                context: 32768,
            },
            work_idle_unload_secs: idle,
            embed: String::new(),
        },
        ..Default::default()
    }
}

fn build_with(uri: &str, cfg: OrbitConfig) -> OllamaAdapter {
    let tc = TestContext::new("ollama", json!({"base_url": uri})).config(cfg);
    OllamaAdapter::new(tc.build()).unwrap()
}

fn build(uri: &str) -> OllamaAdapter {
    // Configured names differ in case / implicit tag from what Ollama reports.
    build_with(uri, config("Gemma3", true, "qwen3:8b", 600))
}

fn tags() -> Value {
    json!({"models": [
        {"name": "gemma3:latest", "model": "gemma3:latest", "size": 3338801804u64, "digest": "a2af",
         "details": {"format": "gguf", "family": "gemma3", "families": ["gemma3"], "parameter_size": "4.3B", "quantization_level": "Q4_K_M"}},
        {"name": "qwen3:8b", "model": "qwen3:8b", "size": 5225388164u64, "digest": "500a",
         "details": {"format": "gguf", "family": "qwen3", "families": ["qwen3"], "parameter_size": "8.2B", "quantization_level": "Q4_K_M"}},
        {"name": "nomic-embed-text:latest", "model": "nomic-embed-text:latest", "size": 274302450u64,
         "details": {"family": "nomic-bert", "families": ["nomic-bert"], "parameter_size": "137M", "quantization_level": "F16"}},
        {"name": "llava:7b", "model": "llava:7b", "size": 4733363377u64,
         "details": {"family": "llama", "families": ["llama", "clip"], "parameter_size": "7B", "quantization_level": "Q4_0"}},
    ]})
}

fn ps(loaded: &[&str]) -> Value {
    json!({"models": loaded.iter().map(|n| json!({
        "name": n, "model": n, "size": 6591830464u64, "size_vram": 6591830464u64,
        "expires_at": "2026-10-30T12:00:00Z", "context_length": 8192,
    })).collect::<Vec<_>>()})
}

fn chat_reply(content: &str) -> Value {
    json!({
        "model": "qwen3:8b", "created_at": "2026-10-30T10:00:00Z",
        "message": {"role": "assistant", "content": content, "thinking": "secret reasoning"},
        "done": true, "done_reason": "stop", "total_duration": 1_500_000_000u64,
        "prompt_eval_count": 21, "eval_count": 7,
    })
}

async fn mount_models(server: &MockServer, loaded: &[&str]) {
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tags()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ps(loaded)))
        .mount(server)
        .await;
}

fn chat_bodies(reqs: &[Request]) -> Vec<Value> {
    reqs.iter()
        .filter(|r| r.url.path() == "/api/chat")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[test]
fn parse_tags_and_ps() {
    let m = parse_models(&tags(), &ps(&["qwen3:8b"]));
    assert_eq!(m.len(), 4);
    assert_eq!(m[0].id, "gemma3:latest");
    assert_eq!(m[0].kind, "llm");
    assert_eq!(m[0].family, "gemma3");
    assert_eq!(m[0].parameter_size, "4.3B");
    assert_eq!(m[0].quantization, "Q4_K_M");
    assert_eq!(m[0].size_bytes, 3338801804);
    assert!(!m[0].loaded);
    assert_eq!(m[0].state, "not-loaded");
    assert_eq!(m[0].context_length, None);
    assert!(m[1].loaded);
    assert_eq!(m[1].state, "loaded");
    assert_eq!(m[1].context_length, Some(8192));
    assert_eq!(m[2].kind, "embeddings");
    assert_eq!(m[3].kind, "vlm");
    // `/api/ps` missing or empty: nothing loaded. Garbage: empty list.
    assert!(parse_models(&tags(), &Value::Null)
        .iter()
        .all(|m| !m.loaded));
    assert!(parse_models(&json!({}), &Value::Null).is_empty());
    // ps entry without explicit tag still matches.
    let m = parse_models(&tags(), &json!({"models": [{"name": "gemma3"}]}));
    assert!(m[0].loaded);
}

#[test]
fn find_model_normalization() {
    let m = parse_models(&tags(), &Value::Null);
    assert_eq!(find_model(&m, "qwen3:8b").unwrap().id, "qwen3:8b");
    assert_eq!(find_model(&m, "gemma3").unwrap().id, "gemma3:latest");
    assert_eq!(
        find_model(&m, " GEMMA3:Latest ").unwrap().id,
        "gemma3:latest"
    );
    assert_eq!(find_model(&m, "QWEN3:8B").unwrap().id, "qwen3:8b");
    assert!(
        find_model(&m, "qwen3").is_none(),
        "qwen3 means qwen3:latest, which is not downloaded"
    );
    assert!(find_model(&m, "").is_none());
    assert_eq!(
        normalize_name("registry.local:5000/ns/model"),
        "registry.local:5000/ns/model:latest"
    );
    assert_eq!(normalize_name("hf.co/Org/Model:Q4"), "hf.co/org/model:q4");
}

#[test]
fn chat_body_shape() {
    let req = ChatRequest {
        tier: Some(Tier::Work),
        messages: vec![
            ChatMessage::system("sys"),
            ChatMessage::user("first"),
            ChatMessage::assistant("ok"),
            ChatMessage::user("look"),
        ],
        temperature: Some(0.2),
        max_tokens: Some(256),
        json_schema: Some(json!({"type": "object", "properties": {"price": {"type": "number"}}})),
        images: vec!["data:image/png;base64,AAAA".into()],
        stream_id: None,
        model: None,
    };
    let b = build_chat_body(
        &req,
        "qwen3:8b",
        KeepAlive::Secs(600),
        32768,
        &["AAAA".into()],
    )
    .unwrap();
    assert_eq!(b["model"], "qwen3:8b");
    assert_eq!(b["stream"], false);
    assert_eq!(b["keep_alive"], "600s");
    assert_eq!(b["options"]["num_ctx"], 32768);
    assert_eq!(b["options"]["num_predict"], 256);
    assert!((b["options"]["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
    assert_eq!(
        b["messages"][1],
        json!({"role": "user", "content": "first"})
    );
    assert_eq!(
        b["messages"][3],
        json!({"role": "user", "content": "look", "images": ["AAAA"]})
    );
    assert_eq!(b["format"]["properties"]["price"]["type"], "number");

    let plain = ChatRequest {
        messages: vec![ChatMessage::user("hi")],
        ..Default::default()
    };
    let b = build_chat_body(&plain, "m", KeepAlive::Forever, 8192, &[]).unwrap();
    assert_eq!(b["keep_alive"], -1);
    assert_eq!(b["options"], json!({"num_ctx": 8192}));
    assert!(b.get("format").is_none());
    assert!(b["messages"][0].get("images").is_none());
    let b = build_chat_body(&plain, "m", KeepAlive::Default, 0, &[]).unwrap();
    assert!(b.get("keep_alive").is_none());
    assert!(b.get("options").is_none());

    let bad = ChatRequest {
        messages: vec![ChatMessage {
            role: "tool".into(),
            content: "x".into(),
        }],
        ..Default::default()
    };
    assert_eq!(
        build_chat_body(&bad, "m", KeepAlive::Default, 0, &[])
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
    let bad = ChatRequest {
        messages: vec![ChatMessage::user("x")],
        images: vec!["data:image/png,raw".into()],
        ..Default::default()
    };
    assert_eq!(
        validate_chat(&bad).unwrap_err().code,
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn work_tier_chat_sets_keep_alive_ctx_format_and_strips_think() {
    let server = MockServer::start().await;
    mount_models(&server, &[]).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(chat_reply("<think>hmm</think>\n{\"price\": 12.5}")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let a = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"tier": "work", "messages": [{"role": "user", "content": "price?"}],
                   "json_schema": {"type": "object"}, "images": ["data:image/jpeg;base64,/9j/AA=="]}),
        )
        .await
        .unwrap();
    let resp: ChatResponse = serde_json::from_value(out).unwrap();
    assert_eq!(resp.content, "{\"price\": 12.5}");
    assert_eq!(resp.tier, Some(Tier::Work));
    assert_eq!(resp.model, "qwen3:8b");
    assert_eq!((resp.prompt_tokens, resp.completion_tokens), (21, 7));

    let bodies = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], "qwen3:8b");
    assert_eq!(bodies[0]["keep_alive"], "600s");
    assert_eq!(bodies[0]["options"]["num_ctx"], 32768);
    assert_eq!(bodies[0]["format"], json!({"type": "object"}));
    assert_eq!(bodies[0]["messages"][0]["images"], json!(["/9j/AA=="]));
}

#[tokio::test]
async fn quick_tier_resident_keeps_model_loaded() {
    let server = MockServer::start().await;
    mount_models(&server, &[]).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply("hello")))
        .mount(&server)
        .await;
    let a = build(&server.uri());
    // No tier = quick. Configured "Gemma3" resolves to "gemma3:latest".
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"messages": [{"role": "user", "content": "hi"}]}),
        )
        .await
        .unwrap();
    assert_eq!(out["content"], "hello");
    assert_eq!(out["tier"], "quick");
    let bodies = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(bodies[0]["model"], "gemma3:latest");
    assert_eq!(bodies[0]["keep_alive"], -1);
    assert_eq!(bodies[0]["options"]["num_ctx"], 8192);

    // Non-resident quick tier uses the idle timeout; idle 0 falls back to Ollama's default.
    let a = build_with(&server.uri(), config("gemma3", false, "qwen3:8b", 300));
    a.invoke(
        &IntentCtx::system(),
        "llm.chat",
        json!({"messages": [{"role": "user", "content": "hi"}]}),
    )
    .await
    .unwrap();
    let a = build_with(&server.uri(), config("gemma3", false, "qwen3:8b", 0));
    a.invoke(
        &IntentCtx::system(),
        "llm.chat",
        json!({"tier": "work", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await
    .unwrap();
    let bodies = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(bodies[1]["keep_alive"], "300s");
    assert!(bodies[2].get("keep_alive").is_none());
}

#[tokio::test]
async fn unavailable_cases() {
    // Server down.
    let a = build("http://127.0.0.1:1");
    let e = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"messages": [{"role": "user", "content": "hi"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable, "{e}");
    let st = a
        .invoke(&IntentCtx::system(), "llm.status", json!({}))
        .await
        .unwrap();
    assert_eq!(
        st["quick"],
        json!({"available": false, "model": "Gemma3", "loaded": false})
    );
    let st = a
        .invoke(&IntentCtx::system(), "ollama.status", json!({}))
        .await
        .unwrap();
    assert_eq!(st["reachable"], false);
    assert!(st["error"].is_string());
    assert_eq!(st["loaded"], json!([]));
    assert_eq!(a.glance().await.unwrap().level, "error");
    assert!(a.search("gemma", 5).await.unwrap().is_empty());

    // Model not downloaded.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    let a = build(&server.uri());
    let e = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"tier": "work", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
    assert!(
        e.message.contains("not downloaded in Ollama"),
        "{}",
        e.message
    );
    // Invalid input stays invalid.
    let e = a
        .invoke(&IntentCtx::system(), "llm.chat", json!({"messages": []}))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
    let e = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"tier": "huge", "messages": []}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn status_list_and_search() {
    let server = MockServer::start().await;
    mount_models(&server, &["gemma3:latest"]).await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.40.13"})))
        .mount(&server)
        .await;
    let a = build(&server.uri());
    // llm.status: bare tier map, as the router reads it.
    let st = a
        .invoke(&IntentCtx::system(), "llm.status", json!({}))
        .await
        .unwrap();
    assert_eq!(
        st,
        json!({
            "quick": {"available": true, "model": "Gemma3", "loaded": true},
            "work": {"available": true, "model": "qwen3:8b", "loaded": false},
        })
    );
    let st = a
        .invoke(&IntentCtx::system(), "ollama.status", json!({}))
        .await
        .unwrap();
    assert_eq!(st["reachable"], true);
    assert_eq!(st["version"], "0.40.13");
    assert_eq!(st["loaded"], json!(["gemma3:latest"]));
    assert_eq!(
        st["tiers"]["quick"],
        json!({"available": true, "model": "Gemma3", "loaded": true})
    );
    let ls = a
        .invoke(&IntentCtx::system(), "ollama.list_models", json!({}))
        .await
        .unwrap();
    assert_eq!(ls["models"].as_array().unwrap().len(), 4);
    assert_eq!(ls["models"][0]["type"], "llm");
    assert_eq!(ls["models"][0]["loaded"], true);
    assert_eq!(ls["models"][1]["size_bytes"], 5225388164u64);
    let hits = a.search("QWEN", 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "model");
    assert_eq!(hits[0].open_intent, "ollama.load_model");
    assert_eq!(hits[0].open_input, json!({"model": "qwen3:8b"}));
    let g = a.glance().await.unwrap();
    assert_eq!(g.title, "Ollama");
    assert_eq!(g.level, "ok");
    assert_eq!(g.summary, "1 loaded: gemma3:latest");
}

#[tokio::test]
async fn load_and_unload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .and(body_json(json!({"model": "qwen3:8b", "keep_alive": -1})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"model": "qwen3:8b", "response": "", "done": true, "done_reason": "load"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .and(body_json(json!({"model": "qwen3:8b", "keep_alive": 0})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"model": "qwen3:8b", "response": "", "done": true, "done_reason": "unload"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .and(body_json(json!({"model": "missing:1b", "keep_alive": -1})))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"error": "model 'missing:1b' not found"})),
        )
        .mount(&server)
        .await;
    let a = build(&server.uri());
    let out = a
        .invoke(
            &IntentCtx::system(),
            "ollama.load_model",
            json!({"model": "qwen3:8b"}),
        )
        .await
        .unwrap();
    assert_eq!(out["loaded"], true);
    assert_eq!(out["via"], "http");
    let out = a
        .invoke(
            &IntentCtx::system(),
            "ollama.unload_model",
            json!({"model": "qwen3:8b"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({"model": "qwen3:8b", "unloaded": true, "via": "http"})
    );
    let e = a
        .invoke(
            &IntentCtx::system(),
            "ollama.load_model",
            json!({"model": "missing:1b"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    let e = a
        .invoke(
            &IntentCtx::system(),
            "ollama.unload_model",
            json!({"model": ""}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[test]
fn defs() {
    let a = build("http://127.0.0.1:9");
    let defs = a.intents();
    let get = |n: &str| defs.iter().find(|d| d.name == n).unwrap();
    assert!(get("llm.chat").internal);
    assert!(get("llm.status").internal);
    assert!(!get("ollama.status").internal);
    assert_eq!(get("llm.chat").permission, Permission::Read);
    assert_eq!(get("ollama.load_model").permission, Permission::Write);
    assert_eq!(get("ollama.unload_model").permission, Permission::Write);
    assert_eq!(get("ollama.list_models").permission, Permission::Read);
}
