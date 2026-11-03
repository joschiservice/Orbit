//! System prompts and JSON schemas for structured model output.
//!
//! Local models are small; prompts are explicit, schema-driven and carry few-shot
//! examples for the v1 request shapes (web watch, document lookup, event watch).

use orbit_core::{EventDef, IntentDef, Permission};
use serde_json::{json, Value};

// ---------------------------------------------------------------- schemas

pub fn route_schema() -> Value {
    json!({
        "type": "object",
        "required": ["kind", "intents", "reason"],
        "properties": {
            "kind": {"type": "string", "enum": ["answer_directly", "one_off", "standing_task"]},
            "intents": {"type": "array", "items": {"type": "string"}},
            "answer": {"type": "string"},
            "search_queries": {"type": "array", "items": {"type": "string"}, "maxItems": 3},
            "expected_calls": {"type": "integer", "minimum": 0},
            "writes": {"type": "boolean"},
            "reason": {"type": "string"}
        }
    })
}

pub fn action_schema() -> Value {
    json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "action": {"type": "string", "enum": ["call", "final"]},
            "intent": {"type": "string"},
            "input": {"type": "object"},
            "why": {"type": "string"},
            "answer": {"type": "string"},
            "links": {"type": "array", "items": link_schema()}
        }
    })
}

fn link_schema() -> Value {
    json!({"type": "object", "required": ["title", "url"], "properties": {"title": {"type": "string"}, "url": {"type": "string"}}})
}

pub fn doc_answer_schema() -> Value {
    json!({
        "type": "object",
        "required": ["answer", "links"],
        "properties": {
            "answer": {"type": "string"},
            "links": {"type": "array", "items": link_schema()},
            "found": {"type": "boolean"}
        }
    })
}

pub fn fuzzy_schema() -> Value {
    json!({
        "type": "object",
        "required": ["match", "reason"],
        "properties": {"match": {"type": "boolean"}, "reason": {"type": "string"}}
    })
}

/// JSON schema for a compiled standing task (the parts the model writes). Mirrors the
/// serde forms of `orbit_core::{Trigger, Check, Condition, FuzzyCheck, Action, End}`.
pub fn task_schema() -> Value {
    let str_ = json!({"type": "string"});
    json!({
        "type": "object",
        "required": ["title", "explanation", "trigger", "check", "action", "end"],
        "$defs": {
            "condition": {
                "anyOf": [
                    {"type": "object", "required": ["op", "path", "cmp", "value"], "properties": {
                        "op": {"const": "compare"}, "path": str_, "cmp": {"enum": ["eq", "ne", "gt", "gte", "lt", "lte"]}, "value": {}}},
                    {"type": "object", "required": ["op", "path", "needle"], "properties": {"op": {"const": "contains"}, "path": str_, "needle": str_}},
                    {"type": "object", "required": ["op", "path"], "properties": {"op": {"const": "changed"}, "path": str_}},
                    {"type": "object", "required": ["op", "path"], "properties": {"op": {"const": "exists"}, "path": str_}},
                    {"type": "object", "required": ["op", "all"], "properties": {"op": {"const": "and"}, "all": {"type": "array", "items": {"$ref": "#/$defs/condition"}}}},
                    {"type": "object", "required": ["op", "any"], "properties": {"op": {"const": "or"}, "any": {"type": "array", "items": {"$ref": "#/$defs/condition"}}}},
                    {"type": "object", "required": ["op", "cond"], "properties": {"op": {"const": "not"}, "cond": {"$ref": "#/$defs/condition"}}}
                ]
            }
        },
        "properties": {
            "title": {"type": "string", "minLength": 1},
            "explanation": {"type": "string", "minLength": 1},
            "trigger": {"anyOf": [
                {"type": "object", "required": ["type", "every_secs"], "properties": {"type": {"const": "interval"}, "every_secs": {"type": "integer", "minimum": 60}}},
                {"type": "object", "required": ["type", "expr"], "properties": {"type": {"const": "cron"}, "expr": str_, "tz": str_}},
                {"type": "object", "required": ["type", "name"], "properties": {"type": {"const": "event"}, "name": str_,
                    "filter": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/condition"}]}}}
            ]},
            "check": {"type": "object", "properties": {
                "intent": str_,
                "input": {"type": "object"},
                "condition": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/condition"}]}
            }},
            "fuzzy": {"anyOf": [{"type": "null"}, {"type": "object", "required": ["question"], "properties": {
                "question": str_, "tier": {"enum": ["quick", "work"]}}}]},
            "action": {"anyOf": [
                {"type": "object", "required": ["type", "title", "body"], "properties": {"type": {"const": "notify"}, "title": str_, "body": str_, "url": str_}},
                {"type": "object", "required": ["type", "intent", "input"], "properties": {"type": {"const": "intent"}, "intent": str_, "input": {"type": "object"}}},
                {"type": "object", "required": ["type", "intent", "input", "prompt"], "properties": {"type": {"const": "ask_first"}, "intent": str_, "input": {"type": "object"}, "prompt": str_}}
            ]},
            "end": {"anyOf": [
                {"type": "object", "required": ["type"], "properties": {"type": {"const": "after_first_match"}}},
                {"type": "object", "required": ["type", "at_ms"], "properties": {"type": {"const": "on_date"}, "at_ms": {"type": "integer"}}},
                {"type": "object", "required": ["type"], "properties": {"type": {"const": "never"}}}
            ]}
        }
    })
}

// ---------------------------------------------------------------- catalog

fn perm(p: Permission) -> &'static str {
    match p {
        Permission::Read => "read",
        Permission::Write => "write",
        Permission::Destructive => "destructive",
    }
}

/// Compact intent catalog: one line per intent with permission and input schema.
pub fn catalog(intents: &[IntentDef]) -> String {
    let mut out = String::new();
    for d in intents.iter().filter(|d| !d.internal) {
        let schema = compact_schema(&d.input_schema);
        out.push_str(&format!(
            "- {} [{}]: {}",
            d.name,
            perm(d.permission),
            one_line(&d.description, 200)
        ));
        if !schema.is_empty() {
            out.push_str(&format!(" input: {schema}"));
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("(no intents available)\n");
    }
    out
}

pub fn event_catalog(events: &[EventDef]) -> String {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!("- {}: {}", e.name, one_line(&e.description, 200)));
        let fields = schema_fields(&e.payload_schema);
        if !fields.is_empty() {
            out.push_str(&format!(" payload: {{{fields}}}"));
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("(no events available)\n");
    }
    out
}

fn one_line(s: &str, max: usize) -> String {
    crate::truncate_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

/// `{query: string*, limit: integer}` (`*` = required).
fn compact_schema(schema: &Value) -> String {
    let fields = schema_fields(schema);
    if fields.is_empty() {
        if schema.is_null() || schema.as_object().map(|o| o.is_empty()).unwrap_or(false) {
            return String::new();
        }
        return crate::truncate_chars(&schema.to_string(), 300);
    }
    format!("{{{fields}}}")
}

fn schema_fields(schema: &Value) -> String {
    let Some(props) = schema.get("properties").and_then(|p| p.as_object()) else {
        return String::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    props
        .iter()
        .map(|(k, v)| {
            let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("any");
            let star = if required.contains(&k.as_str()) {
                "*"
            } else {
                ""
            };
            format!("{k}: {ty}{star}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------- prompts

pub const ROUTER_SYSTEM: &str = r#"You are the router of Orbit, a personal infrastructure assistant. Orbit can only act through the intents listed below; you cannot do anything else.

Classify the user's request into exactly one kind:
- "answer_directly": small talk or a question you can answer from general knowledge without touching Orbit. Put the answer in "answer".
- "one_off": do something now, once (look something up, start a service, summarize a document). List the intents likely needed in "intents".
- "standing_task": the user wants Orbit to keep watching or repeating something over time ("every hour", "tell me when", "whenever", "each morning", "notify me if"). List the intents the task will use (may be empty when it only reacts to an event).

Also fill:
- "expected_calls": how many intent calls a one-off probably needs (0 for answer_directly).
- "writes": true if anything would be changed (start/stop/upload/tag/delete...).
- "search_queries": when documents or emails must be found (e.g. paperless.search, mail.search), 1 to 3 short keyword queries in the language the documents are likely written in. Include likely synonyms (e.g. German and English). Otherwise [].
- Emails are searched with mail.search (then read with mail.get); scanned documents and letters with paperless.search.
- "reason": one short sentence.

Reply with JSON only.

Examples:
User: "Check this page every hour and tell me when it says the item is back in stock https://shop.example/p/42"
{"kind":"standing_task","intents":["web.fetch"],"search_queries":[],"expected_calls":0,"writes":false,"reason":"Repeated watch of a web page with a notification."}

User: "Find my rental contract and tell me the notice period"
{"kind":"one_off","intents":["paperless.search","paperless.get_document"],"search_queries":["Mietvertrag","rental contract","Kündigungsfrist"],"expected_calls":3,"writes":false,"reason":"Find a document once and read it."}

User: "Tell me when the tax office letter arrives in paperless"
{"kind":"standing_task","intents":[],"search_queries":[],"expected_calls":0,"writes":false,"reason":"Wait for a future document event."}

User: "Find the email from my landlord about the heating"
{"kind":"one_off","intents":["mail.search","mail.get"],"search_queries":["from:landlord heating","Heizung Vermieter"],"expected_calls":2,"writes":false,"reason":"Find an email once and read it."}

User: "Tell me when an email from the landlord arrives"
{"kind":"standing_task","intents":[],"search_queries":[],"expected_calls":0,"writes":false,"reason":"Wait for a future mail.received event."}

User: "Restart paperless"
{"kind":"one_off","intents":["orbit.service.restart"],"search_queries":[],"expected_calls":1,"writes":true,"reason":"Single service action."}

User: "What does OCR stand for?"
{"kind":"answer_directly","intents":[],"answer":"Optical character recognition: turning images of text into machine-readable text.","search_queries":[],"expected_calls":0,"writes":false,"reason":"General knowledge."}
"#;

pub const AGENT_SYSTEM: &str = r#"You are Orbit's assistant. You complete the user's request by calling Orbit intents, one at a time, and then giving a final answer.

Each reply is ONE JSON object, either:
{"action":"call","intent":"<intent name from the list>","input":{...},"why":"<short reason shown to the user>"}
or
{"action":"final","answer":"<answer for the user>","links":[{"title":"...","url":"..."}]}

Rules:
- Only use intents from the list, with inputs matching their schema. Never invent intent names.
- Read intents run immediately. Write and destructive intents need the user's approval: call them anyway when the request requires it; Orbit will ask the user. If you are told an action was denied, do not retry it; explain and finish.
- After each call you receive the intent's output (possibly truncated). Use real values from outputs; never make up IDs, URLs or facts.
- Keep answers short and concrete. When your answer is based on a document or web page, include its url in "links".
- If something failed or is unavailable, say so plainly in the final answer.
- Finish with "final" as soon as you can answer. Do not call the same intent with the same input twice.
"#;

pub const DOC_ANSWER_SYSTEM: &str = r#"You answer the user's question using ONLY the documents provided (OCR text from their document archive).
- Quote the relevant facts precisely (dates, periods, amounts) and mention which document they come from.
- If the documents do not contain the answer, say so and set "found": false.
- "links" must contain the url of every document you used (copy the url exactly as given).
Reply with JSON only: {"answer":"...","links":[{"title":"...","url":"..."}],"found":true}
"#;

pub const FUZZY_SYSTEM: &str = r#"You are a careful yes/no checker for a standing task in Orbit. You get a question and the data a check produced. Decide whether the question is answered with yes based only on the data.
- Be conservative: answer true only when the data clearly supports it.
- Ignore irrelevant noise such as timestamps, counters, ads, cookie banners and rotating recommendations.
Reply with JSON only: {"match": true|false, "reason": "<one short sentence>"}
"#;

pub fn compiler_system(intents: &[IntentDef], events: &[EventDef]) -> String {
    format!(
        r#"You compile a user's request into an Orbit standing task. The task runs later WITHOUT you, deterministically, on a schedule or when an event happens: trigger -> check -> (optional fuzzy check by a small model) -> action -> end.

Reply with ONE JSON object:
{{
  "title": "<short title>",
  "explanation": "<2-3 plain sentences for the user: when it runs, what it checks, what happens, when it stops>",
  "trigger": <trigger>,
  "check": {{"intent": "<intent name or empty>", "input": {{...}}, "condition": <condition or null>}},
  "fuzzy": null or {{"question": "<yes/no question for the small model>", "tier": "quick"}},
  "action": <action>,
  "end": <end>
}}

Trigger forms:
  {{"type":"interval","every_secs":3600}}                       (minimum 60)
  {{"type":"cron","expr":"0 8 * * Mon-Fri","tz":"Europe/Berlin"}}  (5 fields: min hour day month weekday; tz may be "")
  {{"type":"event","name":"<event name from the list>","filter":null}}

Condition forms (paths are dotted into {{"result": <check intent output>, "event": {{"name","payload":{{...}}}}, "last": <previous result>}}; array indices allowed like result.documents.0.title):
  {{"op":"compare","path":"result.count","cmp":"gt","value":0}}   (cmp: eq ne gt gte lt lte)
  {{"op":"contains","path":"result.text","needle":"in stock"}}    (case-insensitive)
  {{"op":"changed","path":"result.hash"}}                         (differs from the previous run; false on the first run)
  {{"op":"exists","path":"event.payload.id"}}
  {{"op":"and","all":[...]}}  {{"op":"or","any":[...]}}  {{"op":"not","cond":{{...}}}}

Action forms (strings may use templates: {{{{result.x}}}}, {{{{event.payload.x}}}}, {{{{diff}}}} = line diff of a watched web page, {{{{fuzzy.reason}}}}):
  {{"type":"notify","title":"...","body":"...","url":"..."}}
  {{"type":"intent","intent":"<name>","input":{{...}}}}              (writes need the user's approval or a grant)
  {{"type":"ask_first","intent":"<name>","input":{{...}},"prompt":"<what to ask the user>"}}

End forms: {{"type":"after_first_match"}}  {{"type":"on_date","at_ms":<unix ms>}}  {{"type":"never"}}

Guidelines:
- Prefer an event trigger over polling when a matching event exists.
- Use a deterministic condition to avoid model calls; add "fuzzy" only when meaning must be judged (does the page now say in stock? is this document the tax office letter?). The fuzzy check only runs when the condition matched.
- Watching a web page: use web.fetch with condition changed on result.hash. Pass "selector" only if the user gave one. web.fetch refuses to poll a URL more often than every 15 minutes.
- Watching email: trigger on the mail.received event (payload: from, from_name, subject, snippet, labels, has_attachments, id). When the sender's address or a subject word is known, use a "contains" condition on event.payload.from or event.payload.subject; when meaning must be judged ("is this email urgent?", "from my landlord" without an address), use fuzzy. Never poll mail.search for new mail.
- "Tell me when ... once" style requests end with after_first_match; recurring reports use never.
- Notify bodies should contain the useful facts (templates), not just "something happened".
- Only use intents and events from the lists below.

Available intents:
{intents}
Available events:
{events}
Examples:

Request: "Check this page every hour and tell me when it says the item is back in stock https://shop.example/p/42"
{{"title":"Back in stock: shop.example/p/42","explanation":"Every hour Orbit fetches https://shop.example/p/42. When the page changes, a quick model checks whether the change means the item is back in stock (ignoring timestamps and ads). If so, you get a notification with what changed, and the task stops.","trigger":{{"type":"interval","every_secs":3600}},"check":{{"intent":"web.fetch","input":{{"url":"https://shop.example/p/42"}},"condition":{{"op":"changed","path":"result.hash"}}}},"fuzzy":{{"question":"Does this change mean the item is back in stock? Ignore timestamps, prices of other items and ads.","tier":"quick"}},"action":{{"type":"notify","title":"Back in stock?","body":"{{{{fuzzy.reason}}}}\n{{{{diff}}}}","url":"https://shop.example/p/42"}},"end":{{"type":"after_first_match"}}}}

Request: "Tell me when the tax office letter arrives in paperless"
{{"title":"Tax office letter","explanation":"Whenever a new document is added to Paperless, a quick model checks whether it is the letter from the tax office (title, correspondent and the start of the text). When it is, you get a notification with a link to the document, and the task stops.","trigger":{{"type":"event","name":"paperless.document_added","filter":null}},"check":{{"intent":"","input":{{}},"condition":null}},"fuzzy":{{"question":"Is this new document the letter from the tax office (Finanzamt)?","tier":"quick"}},"action":{{"type":"notify","title":"Tax office letter arrived","body":"{{{{event.payload.title}}}} from {{{{event.payload.correspondent}}}}","url":"{{{{event.payload.url}}}}"}},"end":{{"type":"after_first_match"}}}}

Request: "Tell me when an email from my landlord arrives"
{{"title":"Email from the landlord","explanation":"Whenever a new email arrives, a quick model checks whether it comes from your landlord or property management (sender and subject). When it does, you get a notification with the sender and subject, and the task stops.","trigger":{{"type":"event","name":"mail.received","filter":null}},"check":{{"intent":"","input":{{}},"condition":null}},"fuzzy":{{"question":"Is this new email from the user's landlord or property management (Vermieter, Hausverwaltung)?","tier":"quick"}},"action":{{"type":"notify","title":"Email from your landlord","body":"{{{{event.payload.from_name}}}}: {{{{event.payload.subject}}}}","url":""}},"end":{{"type":"after_first_match"}}}}

Request: "Every weekday at 8 tell me how many documents are in my paperless inbox"
{{"title":"Morning inbox count","explanation":"Every weekday at 08:00 Orbit searches Paperless for documents tagged inbox and notifies you with the count. It keeps running until you pause or delete it.","trigger":{{"type":"cron","expr":"0 8 * * Mon-Fri","tz":""}},"check":{{"intent":"paperless.search","input":{{"query":"tag:inbox","limit":1}},"condition":null}},"fuzzy":null,"action":{{"type":"notify","title":"Paperless inbox","body":"{{{{result.count}}}} documents in your inbox","url":""}},"end":{{"type":"never"}}}}
"#,
        intents = catalog(intents),
        events = event_catalog(events),
    )
}

pub fn compiler_user(request: &str, now_rfc3339: &str) -> String {
    format!("Current time: {now_rfc3339}\nRequest: \"{request}\"\nReply with the task JSON only.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::validate_schema;

    #[test]
    fn task_schema_accepts_v1_examples() {
        let sys = compiler_system(&[], &[]);
        let schema = task_schema();
        let mut found = 0;
        for line in sys.lines().filter(|l| l.starts_with("{\"title\"")) {
            let v: Value = serde_json::from_str(line).expect(line);
            validate_schema(&schema, &v).unwrap();
            // and they deserialize into the core types
            let _: crate::assistant::TaskDraft = serde_json::from_value(v).unwrap();
            found += 1;
        }
        assert_eq!(found, 4);
    }

    #[test]
    fn task_schema_rejects_bad() {
        let schema = task_schema();
        let bad = json!({"title":"x","explanation":"y","trigger":{"type":"interval","every_secs":5},"check":{},"action":{"type":"notify","title":"a","body":"b"},"end":{"type":"never"}});
        assert!(validate_schema(&schema, &bad).is_err());
        let bad2 = json!({"title":"x","explanation":"y","trigger":{"type":"weekly"},"check":{},"action":{"type":"notify","title":"a","body":"b"},"end":{"type":"never"}});
        assert!(validate_schema(&schema, &bad2).is_err());
    }

    #[test]
    fn router_examples_valid() {
        let schema = route_schema();
        for line in ROUTER_SYSTEM.lines().filter(|l| l.starts_with("{\"kind\"")) {
            let v: Value = serde_json::from_str(line).expect(line);
            validate_schema(&schema, &v).unwrap();
        }
    }

    #[test]
    fn catalog_is_compact() {
        let d = IntentDef {
            name: "paperless.search".into(),
            title: "Search".into(),
            description: "Full text   search\nover documents".into(),
            permission: Permission::Read,
            input_schema: json!({"type":"object","required":["query"],"properties":{"query":{"type":"string"},"limit":{"type":"integer"}}}),
            output_schema: json!({}),
            node: String::new(),
            adapter: String::new(),
            internal: false,
        };
        let mut hidden = d.clone();
        hidden.name = "llm.chat".into();
        hidden.internal = true;
        let c = catalog(&[d, hidden]);
        assert_eq!(c, "- paperless.search [read]: Full text search over documents input: {limit: integer, query: string*}\n");
    }
}
