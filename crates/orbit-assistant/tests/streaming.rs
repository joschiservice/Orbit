//! Live progress (`assistant.progress`), stopping a turn and deleting conversations.

mod common;

use common::*;
use orbit_core::Event;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Collect `assistant.progress` payloads for `conv` until `until` matches one.
async fn progress_until(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    conv: &str,
    until: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    let mut seen = vec![];
    for _ in 0..200 {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await else {
            continue;
        };
        if ev.name == "assistant.progress" && ev.payload["conversation_id"] == json!(conv) {
            let done = until(&ev.payload);
            seen.push(ev.payload);
            if done {
                return seen;
            }
        }
    }
    panic!("progress never matched; saw {seen:#?}");
}

#[tokio::test]
async fn direct_answer_streams_with_stage_labels() {
    let h = harness();
    let mut rx = h.events.subscribe();
    h.inv.llm_json(json!({"kind": "answer_directly", "intents": [], "answer": "Optical character recognition, used by Paperless.", "reason": "general"}));
    let conv =
        h.rt.assistant()
            .ask(&user(), "What does OCR stand for?", None, None)
            .await
            .unwrap();
    let seen = progress_until(&mut rx, &conv.id, |p| p["stage"] == "writing").await;
    let labels: Vec<&str> = seen.iter().map(|p| p["label"].as_str().unwrap()).collect();
    assert_eq!(
        labels,
        [
            "Understanding your request",
            "Loading fake-model",
            "Reading the prompt",
            "Writing"
        ]
    );
    let text = seen.last().unwrap()["text"].as_str().unwrap();
    assert!(
        !text.is_empty() && "Optical character recognition, used by Paperless.".starts_with(text),
        "{text}"
    );
    assert!(h.inv.llm_requests.lock().unwrap()[0]
        .stream_id
        .as_deref()
        .unwrap()
        .starts_with(&conv.id));
    let conv = h.wait_status(&conv.id, &["done"]).await;
    assert_eq!(
        conv.messages.last().unwrap().text,
        "Optical character recognition, used by Paperless."
    );
}

#[tokio::test]
async fn routing_and_intent_calls_show_labels_not_json() {
    let h = harness();
    let mut rx = h.events.subscribe();
    h.inv.handle("web.fetch", |_| {
        Ok(json!({"text": "All systems operational"}))
    });
    h.inv
        .llm_json(json!({"kind": "one_off", "intents": ["web.fetch"], "reason": "status page"}));
    h.inv.llm_json(json!({"action": "call", "intent": "web.fetch", "input": {"url": "https://status.example.com"}, "why": "Opening the status page"}));
    h.inv
        .llm_json(json!({"action": "final", "answer": "Everything is operational."}));
    let conv =
        h.rt.assistant()
            .ask(&user(), "Is the status page green?", None, None)
            .await
            .unwrap();
    let seen = progress_until(&mut rx, &conv.id, |p| p["stage"] == "calling").await;
    let call = seen.last().unwrap();
    assert_eq!(
        (call["label"].as_str(), call["intent"].as_str()),
        (Some("Opening the status page"), Some("web.fetch"))
    );
    // While routing and choosing a call, no JSON leaks into the text.
    assert!(
        seen.iter()
            .all(|p| p["text"].as_str().unwrap_or("").is_empty()),
        "{seen:#?}"
    );
    assert!(seen
        .iter()
        .any(|p| p["label"] == "Understanding your request"));
    let seen = progress_until(&mut rx, &conv.id, |p| {
        p["stage"] == "writing" && p["label"] == "Writing"
    })
    .await;
    assert!(seen.iter().any(|p| p["label"] == "Choosing the next step"));
    h.wait_status(&conv.id, &["done"]).await;
}

#[tokio::test]
async fn stop_keeps_the_partial_answer() {
    let h = harness();
    let mut rx = h.events.subscribe();
    h.inv.llm_hang.store(true, Ordering::SeqCst);
    h.inv.llm_json(json!({"kind": "answer_directly", "intents": [], "answer": "A long answer that is still being written", "reason": "x"}));
    let conv =
        h.rt.assistant()
            .ask(&user(), "Tell me a lot", None, None)
            .await
            .unwrap();
    let seen = progress_until(&mut rx, &conv.id, |p| p["stage"] == "writing").await;
    let partial = seen.last().unwrap()["text"].as_str().unwrap().to_string();

    let out = h
        .rpc("assistant.cancel", json!({"id": conv.id}))
        .await
        .unwrap();
    assert_eq!(out["status"], "done");
    let conv = h.rt.assistant().get(&conv.id).await.unwrap();
    let roles: Vec<&str> = conv.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "note"]);
    assert_eq!(conv.messages[1].text, partial);
    // The aborted run does not write over the stopped conversation, and a new
    // question in it works.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        h.rt.assistant().get(&conv.id).await.unwrap().messages.len(),
        3
    );
    h.inv.llm_hang.store(false, Ordering::SeqCst);
    h.inv.llm_json(
        json!({"kind": "answer_directly", "intents": [], "answer": "Short one.", "reason": "x"}),
    );
    h.rt.assistant()
        .ask(&user(), "Shorter please", Some(&conv.id), None)
        .await
        .unwrap();
    let conv = h.wait_status(&conv.id, &["done"]).await;
    assert_eq!(conv.messages.last().unwrap().text, "Short one.");
    // Stopping a finished conversation changes nothing.
    let again: orbit_core::Conversation = serde_json::from_value(
        h.rpc("assistant.cancel", json!({"id": conv.id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(again.messages.len(), conv.messages.len());
}

#[tokio::test]
async fn delete_removes_even_a_running_conversation() {
    let h = harness();
    let mut rx = h.events.subscribe();
    h.inv.llm_json(
        json!({"kind": "answer_directly", "intents": [], "answer": "Done.", "reason": "x"}),
    );
    let done =
        h.rt.assistant()
            .ask(&user(), "first", None, None)
            .await
            .unwrap();
    h.wait_status(&done.id, &["done"]).await;

    h.inv.llm_hang.store(true, Ordering::SeqCst);
    h.inv.llm_json(json!({"kind": "answer_directly", "intents": [], "answer": "Never finishes", "reason": "x"}));
    let running =
        h.rt.assistant()
            .ask(&user(), "second", None, None)
            .await
            .unwrap();
    progress_until(&mut rx, &running.id, |p| p["stage"] == "writing").await;

    for id in [&done.id, &running.id] {
        assert_eq!(
            h.rpc("assistant.delete", json!({"id": id})).await.unwrap(),
            json!({"deleted": true})
        );
    }
    assert_eq!(
        h.rpc("assistant.delete", json!({"id": done.id}))
            .await
            .unwrap(),
        json!({"deleted": false})
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(h.rt.assistant().list(10).await.unwrap().is_empty());
    assert!(h
        .rpc("assistant.get", json!({"id": running.id}))
        .await
        .is_err());
    let mut deleted = 0;
    while let Ok(ev) = rx.try_recv() {
        if ev.name == "assistant.deleted" {
            deleted += 1;
        }
    }
    assert_eq!(deleted, 2);
}

#[tokio::test]
async fn forced_model_applies_to_the_conversation_until_reset() {
    let h = harness();
    let answer =
        |a: &str| json!({"kind": "answer_directly", "intents": [], "answer": a, "reason": "x"});
    h.inv.llm_json(answer("One."));
    let conv = h
        .rpc(
            "assistant.ask",
            json!({"text": "first", "model": "qwen/qwen3.6-35b-a3b"}),
        )
        .await
        .unwrap();
    let id = conv["id"].as_str().unwrap().to_string();
    let conv = h.wait_status(&id, &["done"]).await;
    assert_eq!(conv.model, "qwen/qwen3.6-35b-a3b");
    // The answer records the model the adapter reported.
    assert_eq!(conv.messages.last().unwrap().model, "fake");

    // Without `model` the choice sticks; "" goes back to Auto.
    h.inv.llm_json(answer("Two."));
    h.rpc(
        "assistant.ask",
        json!({"text": "second", "conversation_id": id}),
    )
    .await
    .unwrap();
    h.wait_status(&id, &["done"]).await;
    h.inv.llm_json(answer("Three."));
    h.rpc(
        "assistant.ask",
        json!({"text": "third", "conversation_id": id, "model": ""}),
    )
    .await
    .unwrap();
    let conv = h.wait_status(&id, &["done"]).await;
    assert_eq!(conv.model, "");
    let forced: Vec<Option<String>> = h
        .inv
        .llm_requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.model.clone())
        .collect();
    assert_eq!(
        forced,
        [
            Some("qwen/qwen3.6-35b-a3b".into()),
            Some("qwen/qwen3.6-35b-a3b".into()),
            None
        ]
    );
}

#[tokio::test]
async fn models_rpc_lists_auto_and_downloaded() {
    let h = harness_with(orbit_core::OrbitConfig {
        models: orbit_core::ModelsConfig {
            quick: orbit_core::TierConfig {
                model: "google/gemma-4-26b-a4b".into(),
                resident: true,
                context: 8192,
            },
            work: orbit_core::TierConfig {
                model: "qwen/qwen3.8-27b".into(),
                resident: false,
                context: 32768,
            },
            work_idle_unload_secs: 600,
            embed: String::new(),
        },
        ..Default::default()
    });
    h.inv.handle("llm.models", |_| Ok(json!({"models": [{"id": "google/gemma-4-26b-a4b", "title": "google/gemma-4-26b-a4b", "loaded": true, "size_bytes": 0, "vision": true}]})));
    let out = h.rpc("assistant.models", json!({})).await.unwrap();
    assert_eq!(
        out["auto"],
        json!({"quick": "google/gemma-4-26b-a4b", "work": "qwen/qwen3.8-27b"})
    );
    assert_eq!(out["models"][0]["id"], "google/gemma-4-26b-a4b");
    assert!(out["error"].is_null());

    let h = harness();
    h.inv.handle("llm.models", |_| {
        Err(orbit_core::OrbitError::unavailable(
            "LM Studio is not running",
        ))
    });
    let out = h.rpc("assistant.models", json!({})).await.unwrap();
    assert_eq!(
        (
            out["models"].as_array().unwrap().len(),
            out["error"].as_str()
        ),
        (0, Some("LM Studio is not running"))
    );
}
