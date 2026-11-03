//! The three v1 requests end to end, plus the waiting-for-model paths.

mod common;

use common::*;
use orbit_core::*;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SHOP: &str = "https://shop.example/p/42";

fn web_watch_task_json() -> Value {
    json!({
        "title": "Back in stock: shop.example/p/42",
        "explanation": "Every hour Orbit fetches the page. When it changes, a quick model checks whether the item is back in stock. If so you get a notification and the task stops.",
        "trigger": {"type": "interval", "every_secs": 3600},
        "check": {"intent": "web.fetch", "input": {"url": SHOP}, "condition": {"op": "changed", "path": "result.hash"}},
        "fuzzy": {"question": "Does this change mean the item is back in stock? Ignore timestamps/ads", "tier": "quick"},
        "action": {"type": "notify", "title": "Back in stock?", "body": "{{fuzzy.reason}}\n{{diff}}", "url": SHOP},
        "end": {"type": "after_first_match"}
    })
}

fn page(text: &str) -> Value {
    json!({"url": SHOP, "status": 200, "title": "Widget", "text": format!("Header\n{text}\nFooter"), "region_text": format!("Widget\n{text}"),
           "hash": format!("h-{text}"), "fetched_ms": 0, "cached": false})
}

#[tokio::test]
async fn web_watch_compile_arm_run_notify() {
    let h = harness();
    // Pages served by web.fetch in order.
    let pages = Arc::new(Mutex::new(VecDeque::from(vec![
        page("Sold out"),
        page("Sold out"),
        page("Sold out · updated 10:02"),
        page("In stock"),
    ])));
    let p2 = pages.clone();
    h.inv.handle("web.fetch", move |_| {
        Ok(p2.lock().unwrap().pop_front().expect("no more pages"))
    });

    h.inv
        .llm_json(route("standing_task", &["web.fetch"], &[], 0, false));
    h.inv.llm_json(web_watch_task_json());
    let conv = h.rt.assistant().ask(&user(), &format!("Check this page every hour and tell me when it says the item is back in stock {SHOP}"), None, None).await.unwrap();
    assert_eq!(conv.status, "thinking");
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    assert_eq!(conv.status, "done");
    let draft = conv.draft_task.clone().expect("draft task");
    assert_eq!(draft.state, TaskState::Draft);
    assert!(draft.request.contains("back in stock"));
    assert_eq!(draft.created_by, user().0);
    assert_eq!(draft.trigger, Trigger::Interval { every_secs: 3600 });
    let last = conv.messages.last().unwrap();
    assert_eq!(last.role, "assistant");
    assert!(last.text.contains("Every hour"));
    assert_eq!(last.tier, Some(Tier::Work));
    assert_eq!(
        h.inv.llm_tiers(),
        vec![Tier::Quick, Tier::Work],
        "route on quick, compile on work"
    );
    // The compiler prompt carries the event catalog and the JSON forms.
    let compile_sys = h.inv.llm_requests.lock().unwrap()[1].messages[0]
        .content
        .clone();
    assert!(compile_sys.contains("paperless.document_added"));
    assert!(compile_sys.contains("\"op\":\"changed\""));
    assert!(
        h.cfg.snapshot().tasks.is_empty(),
        "drafts are not in config until armed"
    );

    // Arm via RPC (id of the conversation's draft).
    let armed: TaskSpec =
        serde_json::from_value(h.rpc("tasks.arm", json!({"id": draft.id})).await.unwrap()).unwrap();
    assert_eq!(armed.state, TaskState::Armed);
    assert_eq!(h.task(&draft.id).state, TaskState::Armed);
    let listed: Vec<TaskSpec> =
        serde_json::from_value(h.rpc("tasks.list", json!({})).await.unwrap()).unwrap();
    assert_eq!(listed.len(), 1);

    let sched = h.rt.scheduler();
    // Run 1: baseline.
    let r = sched.tick().await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].outcome, "no_match");
    assert!(sched.tick().await.is_empty(), "not due again yet");
    h.clock.advance_secs(1800);
    assert!(sched.tick().await.is_empty());
    // Run 2: same hash.
    h.clock.advance_secs(1800);
    assert_eq!(sched.tick().await[0].outcome, "no_match");
    // Run 3: changed, but fuzzy says it's only a timestamp.
    h.clock.advance_secs(3600);
    h.inv
        .llm_json(json!({"match": false, "reason": "Only the update timestamp changed."}));
    let r = sched.tick().await;
    assert_eq!(r[0].outcome, "no_match");
    assert!(r[0].detail.contains("timestamp"));
    // Run 4: in stock.
    h.clock.advance_secs(3600);
    h.inv
        .llm_json(json!({"match": true, "reason": "The page now says In stock."}));
    let r = sched.tick().await;
    assert_eq!(r[0].outcome, "matched", "{r:?}");

    let notes = h.inv.notifier.recent();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "Back in stock?");
    assert_eq!(
        notes[0].body,
        "The page now says In stock.\n- Sold out · updated 10:02\n+ In stock"
    );
    assert_eq!(notes[0].url, SHOP);
    assert_eq!(notes[0].task_id, draft.id);

    // Fuzzy prompt had old/new text and the diff, on the quick tier.
    let reqs = h.inv.llm_requests.lock().unwrap().clone();
    let fuzzy = reqs.last().unwrap();
    assert_eq!(fuzzy.tier, Some(Tier::Quick));
    assert!(fuzzy.json_schema.is_some());
    let u = &fuzzy.messages[1].content;
    assert!(u.contains("Previous page text:\nWidget\nSold out"), "{u}");
    assert!(u.contains("Current page text:\nWidget\nIn stock"));
    assert!(u.contains("+ In stock"));

    // Check intent ran as the task; End AfterFirstMatch → Done; no more runs.
    let fetches = h.inv.calls_to("web.fetch");
    assert_eq!(fetches.len(), 4);
    assert!(fetches.iter().all(|c| c.caller
        == Caller::Task {
            task_id: draft.id.clone()
        }));
    assert_eq!(fetches[0].input, json!({"url": SHOP}));
    assert_eq!(h.task(&draft.id).state, TaskState::Done);
    h.clock.advance_secs(7200);
    assert!(sched.tick().await.is_empty());

    let runs = h.runs(&draft.id).await;
    let outcomes: Vec<&str> = runs.iter().map(|r| r.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        vec!["no_match", "no_match", "no_match", "matched"]
    );
    assert_eq!(runs[0].detail, "first run: baseline recorded");
    // Draft conversation records that it was armed.
    let conv = h.rt.assistant().get(&conv.id).await.unwrap();
    assert_eq!(conv.draft_task.unwrap().state, TaskState::Armed);
}

#[tokio::test]
async fn document_lookup_answers_with_source_link() {
    let h = harness();
    h.inv.handle("paperless.search", |input| {
        let q = input["query"].as_str().unwrap().to_string();
        Ok(match q.as_str() {
            "Mietvertrag" => json!({"count": 2, "documents": [
                {"id": 11, "title": "Mietvertrag Hauptstr. 5", "url": "http://paperless/documents/11/", "snippet": "Mietvertrag ..."},
                {"id": 12, "title": "Nebenkosten 2025", "url": "http://paperless/documents/12/", "snippet": "..."}]}),
            "rental contract" => json!({"count": 1, "documents": [
                {"id": 11, "title": "Mietvertrag Hauptstr. 5", "url": "http://paperless/documents/11/", "snippet": "..."}]}),
            _ => json!({"count": 0, "documents": []}),
        })
    });
    h.inv.handle("paperless.get_document", |input| {
        let id = input["id"].as_i64().unwrap();
        Ok(json!({"id": id, "title": format!("Doc {id}"), "url": format!("http://paperless/documents/{id}/"),
                  "content": if id == 11 { "§ 4 Kündigung: Die Kündigungsfrist beträgt drei Monate zum Monatsende." } else { "Nebenkostenabrechnung" }}))
    });
    h.inv.llm_json(route(
        "one_off",
        &["paperless.search", "paperless.get_document"],
        &["Mietvertrag", "rental contract"],
        3,
        false,
    ));
    h.inv.llm_json(json!({
        "answer": "The notice period is three months to the end of a month (§ 4 of your rental contract).",
        "links": [{"title": "Mietvertrag Hauptstr. 5", "url": "http://paperless/documents/11/"}, {"title": "made up", "url": "http://evil.example/"}],
        "found": true
    }));
    let conv =
        h.rt.assistant()
            .ask(
                &user(),
                "Find my rental contract and tell me the notice period",
                None,
                None,
            )
            .await
            .unwrap();
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    assert_eq!(conv.status, "done", "{:#?}", conv.messages);

    let steps: Vec<&ChatItem> = conv.messages.iter().filter(|m| m.role == "step").collect();
    let names: Vec<(&str, Option<Tier>)> =
        steps.iter().map(|s| (s.intent.as_str(), s.tier)).collect();
    assert_eq!(
        names,
        vec![
            ("paperless.search", Some(Tier::Quick)),
            ("paperless.search", Some(Tier::Quick)),
            ("paperless.get_document", Some(Tier::Work)),
            ("paperless.get_document", Some(Tier::Work)),
        ]
    );
    let answer = conv.messages.last().unwrap();
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.tier, Some(Tier::Work));
    assert!(answer.text.contains("three months"));
    assert_eq!(
        answer.links,
        vec![Link {
            title: "Mietvertrag Hauptstr. 5".into(),
            url: "http://paperless/documents/11/".into()
        }],
        "hallucinated link dropped"
    );
    assert_eq!(h.inv.llm_tiers(), vec![Tier::Quick, Tier::Work]);
    let reqs = h.inv.llm_requests.lock().unwrap().clone();
    assert!(
        reqs[1].messages[1]
            .content
            .contains("Kündigungsfrist beträgt drei Monate"),
        "work tier read the OCR text"
    );
    // Searches/reads ran as the assistant on behalf of the user and are audited.
    let calls = h.inv.calls_to("paperless.get_document");
    assert!(
        matches!(&calls[0].caller, Caller::Assistant { conversation_id, .. } if conversation_id == &conv.id)
    );
    assert_eq!(h.audit().await.len(), 4);
}

fn tax_task_json(event_name: &str) -> Value {
    json!({
        "title": "Tax office letter",
        "explanation": "Whenever a document is added, a quick model checks whether it's the tax office letter. Then you get a link and the task stops.",
        "trigger": {"type": "event", "name": event_name, "filter": null},
        "check": {"intent": "", "input": {}, "condition": null},
        "fuzzy": {"question": "Is this new document the letter from the tax office?", "tier": "quick"},
        "action": {"type": "notify", "title": "Tax office letter arrived", "body": "{{event.payload.title}} from {{event.payload.correspondent}}", "url": "{{event.payload.url}}"},
        "end": {"type": "after_first_match"}
    })
}

fn doc_event(id: i64, title: &str, correspondent: &str) -> Event {
    Event::new(
        "paperless.document_added",
        "vps",
        json!({"id": id, "title": title, "url": format!("http://paperless/documents/{id}/"), "created": "2026-10-29",
               "correspondent": correspondent, "tags": [], "content_excerpt": format!("{title} ... Sehr geehrte Damen und Herren")}),
    )
}

async fn wait_for<F: Fn() -> bool>(f: F) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached");
}

#[tokio::test]
async fn event_watch_via_running_scheduler() {
    let h = harness();
    h.inv.llm_json(route("standing_task", &[], &[], 0, false));
    // First compile uses an unknown event name → repaired on the second attempt.
    h.inv.llm_json(tax_task_json("paperless.doc_added"));
    h.inv.llm_json(tax_task_json("paperless.document_added"));
    let conv =
        h.rt.assistant()
            .ask(
                &user(),
                "Tell me when the tax office letter arrives in paperless",
                None,
                None,
            )
            .await
            .unwrap();
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    let draft = conv.draft_task.expect("draft");
    assert_eq!(
        draft.trigger,
        Trigger::Event {
            name: "paperless.document_added".into(),
            filter: None
        }
    );
    let repair = h.inv.llm_requests.lock().unwrap()[2].clone();
    assert!(repair
        .messages
        .last()
        .unwrap()
        .content
        .contains("unknown event 'paperless.doc_added'"));

    h.rpc("tasks.arm", json!({"id": draft.id})).await.unwrap();
    let handle = h.rt.start_scheduler().expect("started");
    assert!(h.rt.start_scheduler().is_none(), "idempotent");
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Unrelated document → fuzzy no.
    h.inv
        .llm_json(json!({"match": false, "reason": "This is an electricity bill."}));
    h.events
        .emit(doc_event(100, "Stromrechnung Oktober", "Stadtwerke"));
    let hh = &h;
    wait_for(|| hh.inv.llm_pending() == 0).await;
    // The letter.
    h.inv.llm_json(json!({"match": true, "reason": "Correspondent is the Finanzamt and it is a tax assessment."}));
    h.events.emit(doc_event(
        101,
        "Einkommensteuerbescheid 2025",
        "Finanzamt München",
    ));
    wait_for(|| hh.inv.notifier.recent().len() == 1).await;
    let n = &h.inv.notifier.recent()[0];
    assert_eq!(n.title, "Tax office letter arrived");
    assert_eq!(
        n.body,
        "Einkommensteuerbescheid 2025 from Finanzamt München"
    );
    assert_eq!(n.url, "http://paperless/documents/101/");
    wait_for(|| hh.cfg.snapshot().tasks[&draft.id].state == TaskState::Done).await;

    // Fuzzy prompt saw title/correspondent/excerpt.
    let reqs = h.inv.llm_requests.lock().unwrap().clone();
    let u = &reqs.last().unwrap().messages[1].content;
    assert!(
        u.contains("correspondent: Finanzamt München")
            && u.contains("content_excerpt: Einkommensteuerbescheid"),
        "{u}"
    );

    // Further documents no longer run the task.
    h.events.emit(doc_event(102, "Another", "Finanzamt"));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let runs = h.runs(&draft.id).await;
    let outcomes: Vec<&str> = runs.iter().map(|r| r.outcome.as_str()).collect();
    assert_eq!(outcomes, vec!["no_match", "matched"]);
    handle.abort();
}

#[tokio::test]
async fn fuzzy_waits_for_model_and_retries_with_backoff() {
    let h = harness();
    let task = h.put_task(json!({
        "id": "t_tax", "title": "Tax", "request": "", "explanation": "",
        "trigger": {"type": "event", "name": "paperless.*"},
        "check": {}, "fuzzy": {"question": "Is it from the tax office?"},
        "action": {"type": "notify", "title": "Arrived", "body": "{{result.title}} ({{fuzzy.reason}})", "url": "{{event.payload.url}}"},
        "end": {"type": "after_first_match"}, "state": "armed"
    }));
    let sched = h.rt.scheduler();
    h.inv.set_offline(true);
    let r = sched
        .handle_event(&doc_event(7, "Steuerbescheid", "Finanzamt"))
        .await;
    assert_eq!(r[0].outcome, "waiting_model");
    assert!(h.inv.notifier.recent().is_empty());
    // Before the backoff: nothing happens (no extra model call).
    let calls_before = h.inv.llm_requests.lock().unwrap().len();
    assert!(sched.tick().await.is_empty());
    assert_eq!(h.inv.llm_requests.lock().unwrap().len(), calls_before);
    // After 30s: retried, still offline → stays pending, no new run row.
    h.clock.advance_secs(31);
    assert!(sched.tick().await.is_empty());
    assert_eq!(h.inv.llm_requests.lock().unwrap().len(), calls_before + 1);
    // Backoff doubled (60s): 31s later is too early.
    h.clock.advance_secs(31);
    sched.tick().await;
    assert_eq!(h.inv.llm_requests.lock().unwrap().len(), calls_before + 1);
    // Model back.
    h.inv.set_offline(false);
    h.inv
        .llm_json(json!({"match": true, "reason": "From the Finanzamt"}));
    h.clock.advance_secs(60);
    let r = sched.tick().await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].outcome, "matched");
    let n = &h.inv.notifier.recent()[0];
    assert_eq!(n.body, "Steuerbescheid (From the Finanzamt)");
    assert_eq!(n.url, "http://paperless/documents/7/");
    assert_eq!(h.task(&task.id).state, TaskState::Done);
    let outcomes: Vec<String> = h
        .runs(&task.id)
        .await
        .into_iter()
        .map(|r| r.outcome)
        .collect();
    assert_eq!(outcomes, vec!["waiting_model", "matched"]);
}

#[tokio::test]
async fn conversation_shows_waiting_model_then_completes() {
    let h = harness();
    h.inv.set_offline(true);
    let mut rx = h.events.subscribe();
    let conv =
        h.rt.assistant()
            .ask(&user(), "What does OCR stand for?", None, None)
            .await
            .unwrap();
    // Observe waiting_model.
    let mut saw_waiting = false;
    for _ in 0..100 {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            if ev.name == "assistant.updated" && ev.payload["status"] == "waiting_model" {
                assert_eq!(ev.payload["conversation_id"], json!(conv.id));
                saw_waiting = true;
                break;
            }
        }
    }
    assert!(saw_waiting);
    assert_eq!(
        h.rt.assistant().get(&conv.id).await.unwrap().status,
        "waiting_model"
    );
    // Model comes back.
    h.inv.llm_json(json!({"kind": "answer_directly", "intents": [], "answer": "Optical character recognition.", "reason": "general"}));
    h.inv.set_offline(false);
    let conv = h.wait_status(&conv.id, &["done"]).await;
    assert_eq!(
        conv.messages.last().unwrap().text,
        "Optical character recognition."
    );
    assert_eq!(conv.messages.last().unwrap().tier, Some(Tier::Quick));

    // Follow-up in the same conversation carries the history.
    h.inv.llm_json(json!({"kind": "answer_directly", "intents": [], "answer": "It is used by Paperless.", "reason": "general"}));
    h.rt.assistant()
        .ask(&user(), "Where is it used?", Some(&conv.id), None)
        .await
        .unwrap();
    let conv = h.wait_status(&conv.id, &["done"]).await;
    assert_eq!(conv.messages.len(), 4);
    let reqs = h.inv.llm_requests.lock().unwrap().clone();
    let msgs = &reqs.last().unwrap().messages;
    assert!(msgs
        .iter()
        .any(|m| m.role == "assistant" && m.content == "Optical character recognition."));
}

#[tokio::test]
async fn invalid_json_gets_one_repair_retry() {
    let h = harness();
    h.inv
        .llm_text("Sure! Here's the answer: kind=answer_directly");
    h.inv.llm_text("```json\n{\"kind\":\"answer_directly\",\"intents\":[],\"answer\":\"Hi!\",\"reason\":\"greeting\"}\n```");
    let conv =
        h.rt.assistant()
            .ask(&user(), "hello", None, None)
            .await
            .unwrap();
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    assert_eq!(conv.messages.last().unwrap().text, "Hi!");
    let reqs = h.inv.llm_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1]
        .messages
        .last()
        .unwrap()
        .content
        .contains("not valid"));

    // Two invalid replies → error status with a message, not a hang.
    h.inv.llm_text("nope");
    h.inv.llm_text("still nope");
    let conv =
        h.rt.assistant()
            .ask(&user(), "hello again", None, None)
            .await
            .unwrap();
    let conv = h.wait_status(&conv.id, &["done", "error"]).await;
    assert_eq!(conv.status, "error");
}
