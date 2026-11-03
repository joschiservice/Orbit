//! Real-service checks for LM Studio and the open web (ignored by default).
//!
//! ```text
//! # LM Studio running (`lms server start`); ORBIT_LMSTUDIO_MODEL = a small downloaded model key
//! ORBIT_LMSTUDIO_MODEL=qwen/qwen3-0.6b cargo test -p orbit-adapters --test real_services -- --ignored --nocapture
//! ```

use orbit_adapters::testutil::TestContext;
use orbit_adapters::{LmStudioAdapter, WebAdapter};
use orbit_core::{Adapter, IntentCtx, ModelsConfig, OrbitConfig, TierConfig};
use serde_json::json;

#[tokio::test]
#[ignore = "needs a running LM Studio server"]
async fn lmstudio_status_and_chat() {
    let base =
        std::env::var("ORBIT_LMSTUDIO_URL").unwrap_or_else(|_| "http://127.0.0.1:1234".into());
    let model = std::env::var("ORBIT_LMSTUDIO_MODEL").unwrap_or_default();
    let cfg = OrbitConfig {
        models: ModelsConfig {
            quick: TierConfig {
                model: model.clone(),
                resident: true,
                context: 4096,
            },
            work: TierConfig {
                model: model.clone(),
                resident: false,
                context: 4096,
            },
            work_idle_unload_secs: 60,
            embed: String::new(),
        },
        ..Default::default()
    };
    let tc = TestContext::new("lmstudio", json!({"base_url": base})).config(cfg);
    let a = LmStudioAdapter::new(tc.build()).unwrap();
    let ctx = IntentCtx::system();
    let st = a.invoke(&ctx, "lmstudio.status", json!({})).await.unwrap();
    println!("status: {st}");
    assert_eq!(st["reachable"], true);
    let ls = a
        .invoke(&ctx, "lmstudio.list_models", json!({}))
        .await
        .unwrap();
    println!("models: {ls}");
    if model.is_empty() {
        println!("ORBIT_LMSTUDIO_MODEL not set; skipping llm.chat");
        return;
    }
    let out = a
        .invoke(
            &ctx,
            "llm.chat",
            json!({
                "tier": "work",
                "messages": [{"role": "user", "content": "Reply with a JSON object {\"answer\": 4} for 2+2."}],
                "max_tokens": 200,
                "json_schema": {"type": "object", "properties": {"answer": {"type": "integer"}}, "required": ["answer"]},
            }),
        )
        .await
        .unwrap();
    println!("chat: {out}");
    let v: serde_json::Value = serde_json::from_str(out["content"].as_str().unwrap()).unwrap();
    assert_eq!(v["answer"], 4);
    println!(
        "llm.status: {}",
        a.invoke(&ctx, "llm.status", json!({})).await.unwrap()
    );
}

#[tokio::test]
#[ignore = "needs internet access"]
async fn web_fetch_example_com() {
    let tc = TestContext::new("web", json!({}));
    let a = WebAdapter::new(tc.build()).unwrap();
    let out = a.fetch("https://example.com/", Some("p")).await.unwrap();
    println!("{out}");
    assert_eq!(out["status"], 200);
    assert_eq!(out["title"], "Example Domain");
    assert!(out["region_text"]
        .as_str()
        .unwrap()
        .contains("documentation examples"));
    let again = a.fetch("https://example.com/", Some("p")).await.unwrap();
    assert_eq!(again["cached"], true);
    assert_eq!(again["hash"], out["hash"]);
}

/// Prints the stages of a streamed chat:
/// `ORBIT_LMSTUDIO_MODEL=… [ORBIT_LMSTUDIO_TIER=work] cargo test -p orbit-adapters --test real_services lmstudio_streamed -- --ignored --nocapture`
/// (the work tier with a model that isn't loaded shows "loading").
#[tokio::test]
#[ignore = "needs a running LM Studio server"]
async fn lmstudio_streamed_chat() {
    let base =
        std::env::var("ORBIT_LMSTUDIO_URL").unwrap_or_else(|_| "http://127.0.0.1:1234".into());
    let model = std::env::var("ORBIT_LMSTUDIO_MODEL").expect("ORBIT_LMSTUDIO_MODEL");
    let tier = std::env::var("ORBIT_LMSTUDIO_TIER").unwrap_or_else(|_| "quick".into());
    let cfg = OrbitConfig {
        models: ModelsConfig {
            quick: TierConfig {
                model: model.clone(),
                resident: true,
                context: 4096,
            },
            work: TierConfig {
                model: model.clone(),
                resident: false,
                context: 4096,
            },
            work_idle_unload_secs: 120,
            embed: String::new(),
        },
        ..Default::default()
    };
    let tc = TestContext::new("lmstudio", json!({"base_url": base})).config(cfg);
    let mut rx = tc.events.subscribe();
    let a = LmStudioAdapter::new(tc.build()).unwrap();
    let start = std::time::Instant::now();
    let printer = tokio::spawn(async move {
        let mut last = String::new();
        while let Ok(ev) = rx.recv().await {
            let p: orbit_core::LlmProgress = serde_json::from_value(ev.payload).unwrap();
            let line = format!(
                "{:>6.2}s {:<8} text={:?} reasoning_tail={:?}",
                start.elapsed().as_secs_f32(),
                p.stage,
                p.text
                    .chars()
                    .rev()
                    .take(40)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>(),
                p.reasoning
                    .chars()
                    .rev()
                    .take(30)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            );
            if p.stage != last || p.text.len().is_multiple_of(5) {
                println!("{line}");
            }
            last = p.stage;
        }
    });
    let out = a
        .invoke(
            &IntentCtx::system(),
            "llm.chat",
            json!({
                "tier": tier, "stream_id": "real", "max_tokens": 600,
                "messages": [{"role": "user", "content": "In two sentences: what is a home server?"}],
                "json_schema": {"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"]},
            }),
        )
        .await
        .unwrap();
    printer.abort();
    println!("result after {:.2}s: {out}", start.elapsed().as_secs_f32());
    assert!(out["content"].as_str().unwrap().contains("answer"));
}
