use super::*;
use crate::testutil::TestContext;
use orbit_core::{ChatMessage, ModelsConfig, OrbitConfig, TierConfig};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn config(quick: &str, work: &str) -> OrbitConfig {
    OrbitConfig {
        models: ModelsConfig {
            quick: TierConfig {
                model: quick.into(),
                resident: true,
                context: 8192,
            },
            work: TierConfig {
                model: work.into(),
                resident: false,
                context: 32768,
            },
            work_idle_unload_secs: 600,
            embed: String::new(),
        },
        ..Default::default()
    }
}

fn build(uri: &str, settings_extra: Value) -> LmStudioAdapter {
    let mut settings = json!({"base_url": uri});
    if let (Value::Object(s), Value::Object(e)) = (&mut settings, settings_extra) {
        s.extend(e);
    }
    let tc = TestContext::new("lmstudio", settings)
        .config(config("google/gemma-quick", "qwen/qwen-work"));
    LmStudioAdapter::new(tc.build()).unwrap()
}

fn models_v0(quick_loaded: bool) -> Value {
    json!({"object": "list", "data": [
        {"id": "gemma-quick", "object": "model", "type": "vlm", "publisher": "google", "arch": "gemma3",
         "quantization": "Q4_0", "state": if quick_loaded { "loaded" } else { "not-loaded" }, "max_context_length": 131072},
        {"id": "qwen/qwen-work", "object": "model", "type": "llm", "publisher": "qwen", "arch": "qwen3",
         "quantization": "4bit", "state": "not-loaded", "max_context_length": 65536},
        {"id": "text-embedding-nomic", "object": "model", "type": "embeddings", "state": "not-loaded"},
    ]})
}

fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion", "model": "qwen/qwen-work",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 21, "completion_tokens": 7, "total_tokens": 28},
    })
}

async fn mount_models(server: &MockServer, quick_loaded: bool) {
    Mock::given(method("GET"))
        .and(path("/api/v0/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(models_v0(quick_loaded)))
        .mount(server)
        .await;
}

fn chat_bodies(reqs: &[Request]) -> Vec<Value> {
    reqs.iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[test]
fn strip_think_variants() {
    assert_eq!(strip_think("<think>\nhmm\n</think>\n\nAnswer"), "Answer");
    assert_eq!(strip_think("reasoning only</think>Answer"), "Answer");
    assert_eq!(
        strip_think("A <think>x</think>B<think>y</think> C"),
        "A B C"
    );
    assert_eq!(strip_think("Answer <think>never closed"), "Answer");
    assert_eq!(strip_think("  plain  "), "plain");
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
        json_schema: Some(
            json!({"title": "Price check", "type": "object", "properties": {"price": {"type": "number"}}}),
        ),
        images: vec!["data:image/png;base64,AAAA".into()],
        stream_id: None,
        model: None,
    };
    let b = build_chat_body(&req, "qwen/qwen-work", Some(600)).unwrap();
    assert_eq!(b["model"], "qwen/qwen-work");
    assert_eq!(b["stream"], false);
    assert_eq!(b["ttl"], 600);
    assert_eq!(b["max_tokens"], 256);
    assert!((b["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
    assert_eq!(
        b["messages"][1],
        json!({"role": "user", "content": "first"})
    );
    assert_eq!(
        b["messages"][3],
        json!({"role": "user", "content": [
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ]})
    );
    assert!(b.get("response_format").is_none());
    let system = b["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.starts_with("sys\n\n")
            && system.contains(SCHEMA_RULE)
            && system.contains(r#""price":{"type":"number"}"#),
        "{system}"
    );

    let plain = build_chat_body(
        &ChatRequest {
            messages: vec![ChatMessage::user("hi")],
            ..Default::default()
        },
        "m",
        None,
    )
    .unwrap();
    assert!(plain.get("ttl").is_none());
    assert!(plain.get("response_format").is_none());
    assert!(plain.get("temperature").is_none());

    let bad = ChatRequest {
        messages: vec![ChatMessage {
            role: "tool".into(),
            content: "x".into(),
        }],
        ..Default::default()
    };
    assert_eq!(
        build_chat_body(&bad, "m", None).unwrap_err().code,
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn work_tier_chat_sets_ttl_and_strips_think() {
    let server = MockServer::start().await;
    mount_models(&server, true).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion("<think>let me think</think>\n{\"price\": 12.5}")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"tier": "work", "messages": [{"role": "user", "content": "price?"}], "json_schema": {"type": "object"}}),
        )
        .await
        .unwrap();
    let resp: ChatResponse = serde_json::from_value(out).unwrap();
    assert_eq!(resp.content, "{\"price\": 12.5}");
    assert_eq!(resp.tier, Some(Tier::Work));
    assert_eq!(resp.model, "qwen/qwen-work");
    assert_eq!((resp.prompt_tokens, resp.completion_tokens), (21, 7));

    let bodies = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], "qwen/qwen-work");
    assert_eq!(bodies[0]["ttl"], 600);
    assert!(bodies[0].get("response_format").is_none());
    assert_eq!(bodies[0]["messages"][0]["role"], "system");
    assert!(bodies[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .starts_with(SCHEMA_RULE));
}

#[tokio::test]
async fn quick_tier_maps_model_and_loads_without_ttl() {
    let server = MockServer::start().await;
    mount_models(&server, false).await;
    Mock::given(method("POST"))
        .and(path("/api/v1/models/load"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "llm", "instance_id": "gemma-quick", "status": "loaded", "load_time_seconds": 3.2})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("hello")))
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    // No tier = quick. Configured "google/gemma-quick" matches LM Studio id "gemma-quick".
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
    let reqs = server.received_requests().await.unwrap();
    let load = reqs
        .iter()
        .find(|r| r.url.path() == "/api/v1/models/load")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&load.body).unwrap(),
        json!({"model": "gemma-quick"})
    );
    let bodies = chat_bodies(&reqs);
    assert_eq!(bodies[0]["model"], "gemma-quick");
    assert!(
        bodies[0].get("ttl").is_none(),
        "quick tier must not set ttl"
    );
}

#[tokio::test]
async fn unavailable_cases() {
    // Server down.
    let a = build("http://127.0.0.1:1", json!({}));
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
        json!({"available": false, "model": "google/gemma-quick", "loaded": false})
    );
    let st = a
        .invoke(&IntentCtx::system(), "lmstudio.status", json!({}))
        .await
        .unwrap();
    assert_eq!(st["reachable"], false);
    assert_eq!(a.glance().await.unwrap().level, "error");
    assert!(a.search("gemma", 5).await.unwrap().is_empty());

    // Model not downloaded.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v0/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    let e = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"tier": "work", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable);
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
    mount_models(&server, true).await;
    let a = build(&server.uri(), json!({}));
    let st = a
        .invoke(&IntentCtx::system(), "lmstudio.status", json!({}))
        .await
        .unwrap();
    assert_eq!(st["reachable"], true);
    assert_eq!(st["loaded"], json!(["gemma-quick"]));
    assert_eq!(
        st["tiers"]["quick"],
        json!({"available": true, "model": "google/gemma-quick", "loaded": true})
    );
    assert_eq!(
        st["tiers"]["work"],
        json!({"available": true, "model": "qwen/qwen-work", "loaded": false})
    );
    let ls = a
        .invoke(&IntentCtx::system(), "lmstudio.list_models", json!({}))
        .await
        .unwrap();
    assert_eq!(ls["models"].as_array().unwrap().len(), 3);
    assert_eq!(ls["models"][0]["type"], "vlm");
    assert_eq!(ls["models"][0]["loaded"], true);
    let hits = a.search("QWEN", 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "model");
    assert_eq!(hits[0].open_intent, "lmstudio.load_model");
    let g = a.glance().await.unwrap();
    assert_eq!(g.level, "ok");
    assert_eq!(g.summary, "1 loaded: gemma-quick");
}

#[tokio::test]
async fn v1_models_fallback_and_unload() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v0/models"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"type": "llm", "publisher": "qwen", "key": "qwen/qwen-work", "architecture": "qwen3",
             "quantization": {"name": "4bit"}, "loaded_instances": [{"id": "qwen/qwen-work"}], "max_context_length": 65536}
        ]})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/models/unload"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"instance_id": "qwen/qwen-work"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    let m = a.models().await.unwrap();
    assert_eq!(m[0].id, "qwen/qwen-work");
    assert!(m[0].loaded);
    assert_eq!(m[0].quantization, "4bit");
    let out = a
        .invoke(
            &IntentCtx::system(),
            "lmstudio.unload_model",
            json!({"model": "qwen/qwen-work"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({"model": "qwen/qwen-work", "unloaded": true, "via": "http"})
    );
    let e = a
        .invoke(
            &IntentCtx::system(),
            "lmstudio.unload_model",
            json!({"model": ""}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);
}

#[cfg(unix)]
#[tokio::test]
async fn load_falls_back_to_lms_cli() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("orbit-lms-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("args.txt");
    let script = dir.join("lms");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho \"$@\" > '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/models/load"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({"lms_path": script.to_string_lossy()}));
    let out = a
        .invoke(
            &IntentCtx::system(),
            "lmstudio.load_model",
            json!({"model": "qwen/qwen-work"}),
        )
        .await
        .unwrap();
    assert_eq!(out["via"], "cli");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "load qwen/qwen-work --yes --identifier qwen/qwen-work"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn defs() {
    let a = build("http://127.0.0.1:9", json!({}));
    let defs = a.intents();
    let get = |n: &str| defs.iter().find(|d| d.name == n).unwrap();
    assert!(get("llm.chat").internal);
    assert!(get("llm.status").internal);
    assert!(!get("lmstudio.status").internal);
    assert_eq!(get("llm.chat").permission, Permission::Read);
    assert_eq!(get("lmstudio.load_model").permission, Permission::Write);
    assert_eq!(get("lmstudio.unload_model").permission, Permission::Write);
    assert_eq!(get("lmstudio.list_models").permission, Permission::Read);
}

fn sse(chunks: &[Value]) -> String {
    let mut out: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    out.push_str("data: [DONE]\n\n");
    out
}

fn delta(key: &str, text: &str) -> Value {
    json!({"model": "gemma-quick", "choices": [{"index": 0, "delta": {key: text}, "finish_reason": null}]})
}

#[test]
fn stream_accumulator() {
    let mut acc = StreamAcc::default();
    assert!(acc
        .line(&format!("data: {}", delta("reasoning_content", "hmm")))
        .unwrap());
    assert_eq!(
        (acc.visible(), acc.reasoning()),
        (String::new(), "hmm".into())
    );
    assert!(acc
        .line(&format!("data: {}", delta("content", "{\"answer\":\"Hi")))
        .unwrap());
    assert!(!acc.line(": keep-alive").unwrap());
    assert!(!acc
        .line("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}")
        .unwrap());
    assert_eq!(
        (acc.prompt_tokens, acc.completion_tokens, acc.deltas),
        (9, 4, 2)
    );
    assert!(!acc.line("data: [DONE]").unwrap());
    assert!(acc.done);
    // Inline <think> while still open counts as reasoning, not text.
    let mut inline = StreamAcc::default();
    inline
        .line(&format!("data: {}", delta("content", "<think>plan")))
        .unwrap();
    assert_eq!(
        (inline.visible(), inline.reasoning()),
        (String::new(), "plan".into())
    );
    assert!(StreamAcc::default()
        .line("data: {\"error\":{\"message\":\"Model unloaded\"}}")
        .unwrap_err()
        .message
        .contains("Model unloaded"));
}

#[tokio::test]
async fn streamed_chat_emits_progress() {
    let server = MockServer::start().await;
    mount_models(&server, true).await;
    let body = sse(&[
        delta("reasoning_content", "Think"),
        delta("content", "{\"answer\":"),
        delta("content", "\"Hello\"}"),
        json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 3}}),
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    let mut rx = a.ctx.events.subscribe();
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({"messages": [{"role": "user", "content": "hi"}], "stream_id": "s1"}),
        )
        .await
        .unwrap();
    let resp: ChatResponse = serde_json::from_value(out).unwrap();
    assert_eq!(resp.content, "{\"answer\":\"Hello\"}");
    assert_eq!((resp.prompt_tokens, resp.completion_tokens), (30, 3));
    let sent = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(
        (sent[0]["stream"].as_bool(), sent[0].get("stream_id")),
        (Some(true), None)
    );

    let mut stages = vec![];
    while let Ok(ev) = rx.try_recv() {
        assert_eq!(ev.name, orbit_core::LLM_PROGRESS);
        let p: orbit_core::LlmProgress = serde_json::from_value(ev.payload).unwrap();
        assert_eq!(
            (p.stream_id.as_str(), p.model.as_str()),
            ("s1", "gemma-quick")
        );
        if stages.last() != Some(&p.stage) {
            stages.push(p.stage);
        }
    }
    assert_eq!(stages, ["reading", "thinking", "writing"]);
}

#[tokio::test]
async fn forced_model_overrides_the_tier() {
    let server = MockServer::start().await;
    mount_models(&server, true).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("ok")))
        .mount(&server)
        .await;
    let a = build(&server.uri(), json!({}));
    let ask = |model: &str| json!({"tier": "quick", "model": model, "messages": [{"role": "user", "content": "hi"}]});
    // Another downloaded model: used instead of the quick tier's, unloaded after idle.
    a.invoke(&IntentCtx::system(), "llm.chat", ask("qwen/qwen-work"))
        .await
        .unwrap();
    // The quick tier's own model stays resident (no TTL).
    a.invoke(&IntentCtx::system(), "llm.chat", ask("google/gemma-quick"))
        .await
        .unwrap();
    let bodies = chat_bodies(&server.received_requests().await.unwrap());
    assert_eq!(
        (bodies[0]["model"].as_str(), bodies[0]["ttl"].as_u64()),
        (Some("qwen/qwen-work"), Some(600))
    );
    assert_eq!(
        (bodies[1]["model"].as_str(), bodies[1].get("ttl")),
        (Some("gemma-quick"), None)
    );
    // A forced model that isn't downloaded fails right away (no waiting for it).
    let e = a
        .invoke(&IntentCtx::system(), "llm.chat", ask("nope/missing"))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidInput);

    let listed = a
        .invoke(&IntentCtx::system(), "llm.models", json!({}))
        .await
        .unwrap();
    let ids: Vec<&str> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["gemma-quick", "qwen/qwen-work"]);
    assert_eq!(listed["models"][0]["vision"], true);
}

#[tokio::test]
async fn embeddings_load_the_model_explicitly() {
    let server = MockServer::start().await;
    mount_models(&server, true).await;
    Mock::given(method("POST"))
        .and(path("/api/v1/models/load"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"instance_id": "text-embedding-nomic"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"index": 1, "embedding": [0.0, 1.0]}, {"index": 0, "embedding": [1.0, 0.0]}]})))
        .mount(&server)
        .await;
    let mut cfg = config("google/gemma-quick", "qwen/qwen-work");
    cfg.models.embed = "nomic".into();
    let a = LmStudioAdapter::new(
        TestContext::new("lmstudio", json!({"base_url": server.uri()}))
            .config(cfg)
            .build(),
    )
    .unwrap();
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.embed",
            json!({"texts": ["a", "b"], "kind": "query"}),
        )
        .await
        .unwrap();
    let r: orbit_core::EmbedResponse = serde_json::from_value(out).unwrap();
    assert_eq!((r.model.as_str(), r.dims), ("text-embedding-nomic", 2));
    assert_eq!(r.vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
    let reqs = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(
        &reqs
            .iter()
            .find(|r| r.url.path() == "/v1/embeddings")
            .unwrap()
            .body,
    )
    .unwrap();
    // No idle TTL: it stays loaded next to the chat models.
    assert!(body.get("ttl").is_none());
    assert_eq!(body["input"], json!(["a", "b"]));
    assert!(a
        .invoke(&IntentCtx::system(), "llm.embed", json!({"texts": []}))
        .await
        .is_err());
}
