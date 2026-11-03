//! Deterministic runner for armed standing tasks (anchor only).
//!
//! Each run: build context → call the check intent (Caller::Task) → evaluate the
//! condition with `last` = previous result → optional fuzzy check (quick tier) →
//! action → end condition. Runs are recorded as `TaskRun` rows and `tasks.run` events.

use crate::clock::Clock;
use crate::condition::{evaluate, lookup, render, render_value};
use crate::db::{Db, PendingFuzzy, TaskState as RunState};
use crate::diff::line_diff;
use crate::gate::AssistantGate;
use crate::llm::{is_unavailable, InvokerCell, Llm};
use crate::prompts;
use chrono::TimeZone;
use orbit_core::{
    glob_match, Action, Approval, ApprovalState, Caller, ConfigEdit, ConfigStore, EditOp, End,
    ErrorCode, Event, EventBus, IntentCtx, Notification, Permission, Result, TaskRun, TaskSpec,
    TaskState, Trigger,
};
use serde::Deserialize;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct SchedulerOptions {
    /// How often the loop checks for due tasks.
    pub tick: Duration,
    /// Fuzzy-check retry backoff while the model is offline (doubles up to max).
    pub fuzzy_backoff_ms: i64,
    pub fuzzy_backoff_max_ms: i64,
    /// Pending fuzzy checks kept per task (oldest dropped).
    pub max_pending: usize,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        SchedulerOptions {
            tick: Duration::from_secs(1),
            fuzzy_backoff_ms: 30_000,
            fuzzy_backoff_max_ms: 15 * 60_000,
            max_pending: 20,
        }
    }
}

/// Events the assistant itself emits; never trigger tasks unless named exactly.
const OWN_EVENTS: &[&str] = &["tasks.run", "assistant.updated", "approvals.created"];

#[derive(Debug, Deserialize)]
struct FuzzyAnswer {
    #[serde(rename = "match")]
    is_match: bool,
    #[serde(default)]
    reason: String,
}

/// Parse a cron expression. Five-field expressions (`min hour dom mon dow`, standard
/// cron with Sunday = 0) get a seconds field; 6/7-field expressions pass through.
pub fn parse_cron(expr: &str) -> std::result::Result<cron::Schedule, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let normalized = match fields.len() {
        5 => format!(
            "0 {} {} {} {} {}",
            fields[0],
            fields[1],
            fields[2],
            fields[3],
            standard_dow(fields[4])
        ),
        6 | 7 => fields.join(" "),
        n => return Err(format!("expected 5 fields, got {n}")),
    };
    cron::Schedule::from_str(&normalized).map_err(|e| e.to_string())
}

/// Standard cron weekday numbers (0/7 = Sunday) → names (the cron crate uses 1 = Sunday).
fn standard_dow(field: &str) -> String {
    const NAMES: [&str; 8] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut out = String::new();
    let mut digits = String::new();
    let mut after_slash = false;
    let flush = |digits: &mut String, out: &mut String, after_slash: bool| {
        if digits.is_empty() {
            return;
        }
        match digits.parse::<usize>() {
            Ok(n) if n < 8 && !after_slash => out.push_str(NAMES[n]),
            _ => out.push_str(digits),
        }
        digits.clear();
    };
    for c in field.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out, after_slash);
            after_slash = c == '/';
            out.push(c);
        }
    }
    flush(&mut digits, &mut out, after_slash);
    out
}

/// Next cron fire time strictly after `after_ms` in `tz` ("" = anchor local time).
pub fn cron_next_after(
    expr: &str,
    tz: &str,
    after_ms: i64,
) -> std::result::Result<Option<i64>, String> {
    let sched = parse_cron(expr)?;
    fn next<Z: TimeZone>(s: &cron::Schedule, z: Z, after_ms: i64) -> Option<i64> {
        let dt = z.timestamp_millis_opt(after_ms).single()?;
        s.after(&dt).next().map(|d| d.timestamp_millis())
    }
    if tz.trim().is_empty() {
        Ok(next(&sched, chrono::Local, after_ms))
    } else {
        let z: chrono_tz::Tz = tz
            .parse()
            .map_err(|_| format!("unknown time zone '{tz}'"))?;
        Ok(next(&sched, z, after_ms))
    }
}

/// When a time-triggered task is next due (`None` for event triggers / invalid cron).
pub fn next_due(task: &TaskSpec, st: &RunState) -> Option<i64> {
    match &task.trigger {
        Trigger::Interval { every_secs } => {
            if st.last_run_ms == 0 {
                Some(st.seen_ms)
            } else {
                Some(st.last_run_ms + (*every_secs).max(1) as i64 * 1000)
            }
        }
        Trigger::Cron { expr, tz } => {
            let base = st.last_run_ms.max(st.seen_ms);
            cron_next_after(expr, tz, base).ok().flatten()
        }
        Trigger::Event { .. } => None,
    }
}

/// [`next_due`] as seen at `now_ms`: a task the scheduler has not seen yet counts from
/// now, and an overdue run happens now.
pub fn next_run_after(task: &TaskSpec, st: &RunState, now_ms: i64) -> Option<i64> {
    let mut st = st.clone();
    if st.seen_ms == 0 {
        st.seen_ms = now_ms;
    }
    next_due(task, &st).map(|d| d.max(now_ms))
}

fn page_text(v: &serde_json::Value) -> Option<&str> {
    for k in ["region_text", "text"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            return Some(s);
        }
    }
    None
}

pub struct Scheduler {
    node_name: String,
    invoker: InvokerCell,
    config: Arc<dyn ConfigStore>,
    db: Db,
    events: EventBus,
    gate: Arc<AssistantGate>,
    llm: Llm,
    clock: Arc<dyn Clock>,
    opts: SchedulerOptions,
    /// Serializes task runs (state read-modify-write).
    run_lock: tokio::sync::Mutex<()>,
    /// Tasks that reached their end in this process (guards against double fire before
    /// the config edit is visible).
    finished: Mutex<HashSet<String>>,
}

impl Scheduler {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        node_name: String,
        invoker: InvokerCell,
        config: Arc<dyn ConfigStore>,
        db: Db,
        events: EventBus,
        gate: Arc<AssistantGate>,
        clock: Arc<dyn Clock>,
        opts: SchedulerOptions,
    ) -> Self {
        Scheduler {
            node_name,
            llm: Llm::new(invoker.clone()),
            invoker,
            config,
            db,
            events,
            gate,
            clock,
            opts,
            run_lock: tokio::sync::Mutex::new(()),
            finished: Mutex::new(HashSet::new()),
        }
    }

    /// Main loop: ticks, config changes and events. Returns when the event bus closes.
    pub async fn run(self: Arc<Self>) {
        let mut events = self.events.subscribe();
        let mut cfg = self.config.watch();
        let mut cfg_alive = true;
        let mut tick = tokio::time::interval(self.opts.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => { self.tick().await; }
                r = cfg.changed(), if cfg_alive => {
                    if r.is_err() { cfg_alive = false; } else { self.tick().await; }
                }
                r = events.recv() => match r {
                    Ok(ev) => { self.handle_event(&ev).await; }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => tracing::warn!(n, "scheduler lagged behind events"),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }

    fn armed(&self) -> Vec<TaskSpec> {
        let finished = self.finished.lock().unwrap().clone();
        self.config
            .snapshot()
            .tasks
            .values()
            .filter(|t| t.state == TaskState::Armed && !finished.contains(&t.id))
            .cloned()
            .collect()
    }

    /// Run everything that is due now (time triggers, end dates, fuzzy retries).
    pub async fn tick(&self) -> Vec<TaskRun> {
        let mut runs = Vec::new();
        let now = self.clock.now_ms();
        for task in self.armed() {
            if let End::OnDate { at_ms } = task.end {
                if now >= at_ms {
                    self.finish(&task, "end date reached").await;
                    continue;
                }
            }
            let _g = self.run_lock.lock().await;
            let mut st = match self.db.task_state(&task.id).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("task state: {e}");
                    continue;
                }
            };
            if st.seen_ms == 0 {
                st.seen_ms = now;
                let _ = self.db.save_task_state(&task.id, &st).await;
            }
            if !st.pending.is_empty() {
                runs.extend(self.retry_pending(&task, &mut st, now).await);
                if self.is_finished(&task.id) {
                    continue;
                }
            }
            if let Some(due) = next_due(&task, &st) {
                if now >= due {
                    runs.push(self.run_locked(&task, None, st).await);
                }
            }
        }
        runs
    }

    /// React to an event (local or re-emitted from a remote node).
    pub async fn handle_event(&self, ev: &Event) -> Vec<TaskRun> {
        let mut runs = Vec::new();
        for task in self.armed() {
            let Trigger::Event { name, filter } = &task.trigger else {
                continue;
            };
            if OWN_EVENTS.contains(&ev.name.as_str()) && name != &ev.name {
                continue;
            }
            if !glob_match(name, &ev.name) {
                continue;
            }
            let ev_json = serde_json::to_value(ev).unwrap_or_default();
            if let Some(f) = filter {
                let ctx = serde_json::json!({ "event": ev_json, "result": ev.payload });
                if !evaluate(f, &ctx) {
                    continue;
                }
            }
            let _g = self.run_lock.lock().await;
            let st = self.db.task_state(&task.id).await.unwrap_or_default();
            runs.push(self.run_locked(&task, Some(ev), st).await);
        }
        runs
    }

    /// Run one task now regardless of its trigger timing (also used by tests).
    pub async fn run_task(&self, task: &TaskSpec, event: Option<&Event>) -> TaskRun {
        let _g = self.run_lock.lock().await;
        let st = self.db.task_state(&task.id).await.unwrap_or_default();
        self.run_locked(task, event, st).await
    }

    async fn run_locked(
        &self,
        task: &TaskSpec,
        event: Option<&Event>,
        mut st: RunState,
    ) -> TaskRun {
        let now = self.clock.now_ms();
        let event_json = event
            .map(|e| serde_json::to_value(e).unwrap_or_default())
            .unwrap_or(serde_json::Value::Null);
        let previous = st.last_result.clone();
        let mut ctx = serde_json::json!({
            "event": event_json,
            "last": previous,
            "result": null,
            "task": {"id": task.id, "title": task.title},
            "now_ms": now,
        });
        st.last_run_ms = now;
        if st.seen_ms == 0 {
            st.seen_ms = now;
        }

        // 1. check intent
        if !task.check.intent.is_empty() {
            let input = render_value(&task.check.input, &ctx);
            match self
                .invoke_as_task(task, &task.check.intent, input, None)
                .await
            {
                Ok(out) => ctx["result"] = out,
                Err(e) => {
                    let _ = self.db.save_task_state(&task.id, &st).await;
                    return match e.code {
                        ErrorCode::RateLimited => {
                            self.record(task, "rate_limited", &e.message).await
                        }
                        ErrorCode::ApprovalRequired => {
                            self.record(
                                task,
                                "error",
                                &format!(
                                    "check intent {} needs approval: {}",
                                    task.check.intent, e.message
                                ),
                            )
                            .await
                        }
                        _ => {
                            self.record(
                                task,
                                "error",
                                &format!(
                                    "{}: {}: {}",
                                    task.check.intent,
                                    e.code.as_str(),
                                    e.message
                                ),
                            )
                            .await
                        }
                    };
                }
            }
        } else if let Some(ev) = event {
            ctx["result"] = ev.payload.clone();
        }

        // 2. diff for web watches
        if let (Some(old), Some(new)) = (page_text(&ctx["last"]), page_text(&ctx["result"])) {
            ctx["diff"] = serde_json::Value::String(line_diff(old, new));
        }

        // 3. condition
        let matched = task
            .check
            .condition
            .as_ref()
            .map(|c| evaluate(c, &ctx))
            .unwrap_or(true);
        if !task.check.intent.is_empty() {
            st.last_result = ctx["result"].clone();
        }
        let _ = self.db.save_task_state(&task.id, &st).await;
        if !matched {
            let detail = if previous.is_null() && !task.check.intent.is_empty() {
                "first run: baseline recorded"
            } else {
                "condition not met"
            };
            return self.record(task, "no_match", detail).await;
        }

        // 4. fuzzy check
        if let Some(fz) = &task.fuzzy {
            match self.fuzzy_check(task, fz, &ctx).await {
                Ok(ans) => {
                    ctx["fuzzy"] =
                        serde_json::json!({ "match": ans.is_match, "reason": ans.reason });
                    if !ans.is_match {
                        return self
                            .record(task, "no_match", &format!("fuzzy: {}", ans.reason))
                            .await;
                    }
                }
                Err(e) if is_unavailable(&e) => {
                    st.pending.push(PendingFuzzy {
                        ctx,
                        attempts: 1,
                        next_retry_ms: now + self.opts.fuzzy_backoff_ms,
                        created_ms: now,
                    });
                    while st.pending.len() > self.opts.max_pending {
                        st.pending.remove(0);
                    }
                    let _ = self.db.save_task_state(&task.id, &st).await;
                    return self
                        .record(
                            task,
                            "waiting_model",
                            "model offline; the fuzzy check will retry",
                        )
                        .await;
                }
                Err(e) => {
                    return self
                        .record(task, "error", &format!("fuzzy check failed: {}", e.message))
                        .await
                }
            }
        }

        // 5. action + end
        match self.on_match(task, &ctx).await {
            Ok(detail) => self.record(task, "matched", &detail).await,
            Err(e) => {
                // Let the next run detect the same change again.
                if !task.check.intent.is_empty() {
                    st.last_result = previous;
                    let _ = self.db.save_task_state(&task.id, &st).await;
                }
                self.record(
                    task,
                    "error",
                    &format!("action failed: {}: {}", e.code.as_str(), e.message),
                )
                .await
            }
        }
    }

    async fn retry_pending(&self, task: &TaskSpec, st: &mut RunState, now: i64) -> Vec<TaskRun> {
        let mut runs = Vec::new();
        let Some(fz) = task.fuzzy.clone() else {
            st.pending.clear();
            let _ = self.db.save_task_state(&task.id, st).await;
            return runs;
        };
        let mut keep = Vec::new();
        let pending = std::mem::take(&mut st.pending);
        let mut iter = pending.into_iter();
        for mut p in iter.by_ref() {
            if p.next_retry_ms > now {
                keep.push(p);
                continue;
            }
            match self.fuzzy_check(task, &fz, &p.ctx).await {
                Ok(ans) => {
                    let mut ctx = p.ctx.clone();
                    ctx["fuzzy"] =
                        serde_json::json!({ "match": ans.is_match, "reason": ans.reason });
                    if !ans.is_match {
                        runs.push(
                            self.record(
                                task,
                                "no_match",
                                &format!("fuzzy (after waiting for model): {}", ans.reason),
                            )
                            .await,
                        );
                        continue;
                    }
                    match self.on_match(task, &ctx).await {
                        Ok(detail) => runs.push(self.record(task, "matched", &detail).await),
                        Err(e) => runs.push(
                            self.record(task, "error", &format!("action failed: {}", e.message))
                                .await,
                        ),
                    }
                    if self.is_finished(&task.id) {
                        break;
                    }
                }
                Err(e) if is_unavailable(&e) => {
                    p.attempts += 1;
                    let backoff = (self
                        .opts
                        .fuzzy_backoff_ms
                        .saturating_mul(1i64 << (p.attempts - 1).min(20)))
                    .min(self.opts.fuzzy_backoff_max_ms);
                    p.next_retry_ms = now + backoff;
                    keep.push(p);
                }
                Err(e) => runs.push(
                    self.record(task, "error", &format!("fuzzy check failed: {}", e.message))
                        .await,
                ),
            }
        }
        if self.is_finished(&task.id) {
            keep.clear();
        } else {
            keep.extend(iter);
        }
        st.pending = keep;
        let _ = self.db.save_task_state(&task.id, st).await;
        runs
    }

    async fn fuzzy_check(
        &self,
        task: &TaskSpec,
        fz: &orbit_core::FuzzyCheck,
        ctx: &serde_json::Value,
    ) -> Result<FuzzyAnswer> {
        let mut user = format!("Task: {}\nQuestion: {}\n", task.title, fz.question);
        let result = &ctx["result"];
        let last = &ctx["last"];
        if let Some(new) = page_text(result) {
            if let Some(old) = page_text(last) {
                user.push_str(&format!(
                    "\nPrevious page text:\n{}\n",
                    crate::truncate_chars(old, 3000)
                ));
            }
            user.push_str(&format!(
                "\nCurrent page text:\n{}\n",
                crate::truncate_chars(new, 3000)
            ));
            if let Some(d) = ctx.get("diff").and_then(|d| d.as_str()) {
                user.push_str(&format!(
                    "\nChanged lines (- old, + new):\n{}\n",
                    crate::truncate_chars(d, 3000)
                ));
            }
            if let Some(t) = result.get("title").and_then(|t| t.as_str()) {
                user.push_str(&format!("\nPage title: {t}\n"));
            }
        } else if !ctx["event"].is_null() {
            let ev = &ctx["event"];
            user.push_str(&format!(
                "\nNew event: {}\n",
                lookup(ev, "name").and_then(|n| n.as_str()).unwrap_or("")
            ));
            if let Some(p) = ev.get("payload").and_then(|p| p.as_object()) {
                for (k, v) in p {
                    let text = crate::condition::value_to_text(v);
                    user.push_str(&format!(
                        "{k}: {}\n",
                        crate::truncate_chars(
                            &text,
                            if k == "content_excerpt" { 2500 } else { 300 }
                        )
                    ));
                }
            }
            if !task.check.intent.is_empty() {
                user.push_str(&format!(
                    "\nCheck result:\n{}\n",
                    crate::truncate_chars(&result.to_string(), 3000)
                ));
            }
        } else {
            user.push_str(&format!(
                "\nCheck result:\n{}\n",
                crate::truncate_chars(&result.to_string(), 4000)
            ));
            if !last.is_null() {
                user.push_str(&format!(
                    "\nPrevious result:\n{}\n",
                    crate::truncate_chars(&last.to_string(), 2000)
                ));
            }
        }
        self.llm
            .chat_json::<FuzzyAnswer>(
                fz.tier,
                prompts::FUZZY_SYSTEM,
                &user,
                &prompts::fuzzy_schema(),
            )
            .await
    }

    /// Perform the action and apply the end condition. Returns a run detail.
    async fn on_match(&self, task: &TaskSpec, ctx: &serde_json::Value) -> Result<String> {
        let detail = match &task.action {
            Action::Notify { title, body, url } => {
                let n = Notification {
                    title: render(title, ctx),
                    body: render(body, ctx),
                    url: render(url, ctx),
                    task_id: task.id.clone(),
                    thread: format!("task-{}", task.id),
                };
                let summary = format!("notified: {}", n.title);
                self.invoke_as_task(task, "orbit.notify", serde_json::to_value(&n)?, None)
                    .await?;
                summary
            }
            Action::Intent { intent, input } => {
                let input = render_value(input, ctx);
                match self.invoke_as_task(task, intent, input, None).await {
                    Ok(_) => format!("ran {intent}"),
                    Err(e) if e.code == ErrorCode::ApprovalRequired => {
                        let id = e
                            .data
                            .get("approval_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        format!("{intent} is waiting for approval {id}")
                    }
                    Err(e) => return Err(e),
                }
            }
            Action::AskFirst {
                intent,
                input,
                prompt,
            } => {
                let input = render_value(input, ctx);
                let def = self
                    .invoker
                    .get()?
                    .list()
                    .await
                    .into_iter()
                    .find(|d| &d.name == intent);
                let (title, permission) = def
                    .map(|d| (d.title, d.permission))
                    .unwrap_or_else(|| (intent.clone(), Permission::Write));
                let caller = Caller::Task {
                    task_id: task.id.clone(),
                };
                let a = self
                    .gate
                    .create_approval(
                        &caller,
                        intent,
                        &title,
                        permission,
                        &input,
                        Some(render(prompt, ctx)),
                    )
                    .await?;
                format!("asked for approval {} before {intent}", a.id)
            }
        };
        if matches!(task.end, End::AfterFirstMatch) {
            self.finish(task, "first match").await;
        }
        Ok(detail)
    }

    /// Execute a decided approval that belongs to a task (AskFirst / Intent actions).
    pub async fn resume_approval(&self, a: &Approval) -> Result<TaskRun> {
        let task = self
            .config
            .snapshot()
            .tasks
            .get(&a.task_id)
            .cloned()
            .unwrap_or_else(|| TaskSpec {
                id: a.task_id.clone(),
                title: a.task_id.clone(),
                request: String::new(),
                explanation: String::new(),
                trigger: Trigger::Interval { every_secs: 3600 },
                check: orbit_core::Check {
                    intent: String::new(),
                    input: serde_json::Value::Null,
                    condition: None,
                },
                fuzzy: None,
                action: Action::Notify {
                    title: String::new(),
                    body: String::new(),
                    url: String::new(),
                },
                end: End::Never,
                state: TaskState::Done,
                created_ms: 0,
                created_by: String::new(),
            });
        if a.state != ApprovalState::Approved {
            return Ok(self
                .record(&task, "no_match", &format!("you declined: {}", a.summary))
                .await);
        }
        Ok(
            match self
                .invoke_as_task(&task, &a.intent, a.input.clone(), Some(a.id.clone()))
                .await
            {
                Ok(_) => {
                    self.record(
                        &task,
                        "matched",
                        &format!("approved action ran: {}", a.intent),
                    )
                    .await
                }
                Err(e) => {
                    self.record(
                        &task,
                        "error",
                        &format!("approved action {} failed: {}", a.intent, e.message),
                    )
                    .await
                }
            },
        )
    }

    async fn invoke_as_task(
        &self,
        task: &TaskSpec,
        intent: &str,
        input: serde_json::Value,
        approval_id: Option<String>,
    ) -> Result<serde_json::Value> {
        let ctx = IntentCtx {
            caller: Caller::Task {
                task_id: task.id.clone(),
            },
            approval_id,
        };
        self.invoker.get()?.invoke(ctx, intent, input).await
    }

    fn is_finished(&self, id: &str) -> bool {
        self.finished.lock().unwrap().contains(id)
    }

    async fn finish(&self, task: &TaskSpec, why: &str) {
        self.finished.lock().unwrap().insert(task.id.clone());
        let edit = ConfigEdit {
            ops: vec![EditOp::Set {
                path: vec!["tasks".into(), task.id.clone(), "state".into()],
                value: serde_json::json!("done"),
            }],
            message: format!("task {} done ({why})", task.title),
        };
        if let Err(e) = self.config.edit(edit) {
            tracing::warn!(task = %task.id, "could not mark task done: {e}");
        }
        if let Ok(mut st) = self.db.task_state(&task.id).await {
            st.pending.clear();
            let _ = self.db.save_task_state(&task.id, &st).await;
        }
    }

    /// Forget in-memory end markers (e.g. when a done task is re-armed).
    pub(crate) fn rearmed(&self, id: &str) {
        self.finished.lock().unwrap().remove(id);
    }

    async fn record(&self, task: &TaskSpec, outcome: &str, detail: &str) -> TaskRun {
        let run = TaskRun {
            task_id: task.id.clone(),
            ts_ms: self.clock.now_ms(),
            outcome: outcome.into(),
            detail: detail.into(),
        };
        if let Err(e) = self.db.insert_run(&run).await {
            tracing::warn!("task run insert: {e}");
        }
        self.events.emit(Event::new(
            "tasks.run",
            &self.node_name,
            serde_json::to_value(&run).unwrap_or_default(),
        ));
        run
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_parsing() {
        assert!(parse_cron("0 8 * * Mon-Fri").is_ok());
        assert!(parse_cron("*/15 * * * *").is_ok());
        assert!(parse_cron("0 0 8 * * *").is_ok());
        assert!(parse_cron("bogus").is_err());
        assert!(parse_cron("61 * * * *").is_err());
        assert_eq!(standard_dow("1-5"), "Mon-Fri");
        assert_eq!(standard_dow("0,6"), "Sun,Sat");
        assert_eq!(standard_dow("*/2"), "*/2");
        assert_eq!(standard_dow("7"), "Sun");
    }

    #[test]
    fn cron_next_in_timezone() {
        // 2026-10-29 (Thursday) 06:00 UTC = 07:00 Europe/Berlin (CET after DST end on Oct 25).
        let base = chrono::Utc
            .with_ymd_and_hms(2026, 10, 29, 6, 0, 0)
            .unwrap()
            .timestamp_millis();
        let next = cron_next_after("0 8 * * 1-5", "Europe/Berlin", base)
            .unwrap()
            .unwrap();
        assert_eq!(
            next,
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 29, 7, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        // Friday 08:00 Berlin → next is Monday.
        let fri = chrono::Utc
            .with_ymd_and_hms(2026, 10, 30, 7, 0, 0)
            .unwrap()
            .timestamp_millis();
        let next = cron_next_after("0 8 * * Mon-Fri", "Europe/Berlin", fri)
            .unwrap()
            .unwrap();
        assert_eq!(
            next,
            chrono::Utc
                .with_ymd_and_hms(2026, 11, 2, 7, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        // UTC
        let next = cron_next_after("30 * * * *", "UTC", base).unwrap().unwrap();
        assert_eq!(next, base + 30 * 60_000);
        assert!(cron_next_after("0 8 * * *", "Mars/Olympus", base).is_err());
    }

    #[test]
    fn interval_due() {
        let task: TaskSpec = serde_json::from_value(serde_json::json!({
            "id": "t", "title": "t", "request": "", "explanation": "",
            "trigger": {"type": "interval", "every_secs": 3600},
            "check": {"intent": "web.fetch", "input": {}},
            "action": {"type": "notify", "title": "x", "body": ""},
            "end": {"type": "never"}, "state": "armed"
        }))
        .unwrap();
        let st = RunState {
            seen_ms: 1000,
            ..Default::default()
        };
        assert_eq!(next_due(&task, &st), Some(1000));
        let st = RunState {
            seen_ms: 1000,
            last_run_ms: 5000,
            ..Default::default()
        };
        assert_eq!(next_due(&task, &st), Some(5000 + 3_600_000));
    }
}
