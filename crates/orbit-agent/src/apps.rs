//! Apps: Orbit-managed services the app can browse, install and remove (Rpc `apps.*`,
//! see ARCHITECTURE.md "Apps"). Every node serves these about itself; the client routes
//! them by `node`.
//!
//! * `mail`: orbit-mail (via [`crate::mail_setup`]) plus the `mail` adapter, optionally
//!   with a first account.
//! * `llm` ("Local AI"): a runtime serving Orbit's model tiers. `lmstudio` adopts an
//!   installed LM Studio; `ollama` downloads Ollama into `ORBIT_HOME/runtimes/ollama` and
//!   runs it as a launchd job / systemd unit (or adopts an Ollama that is already
//!   running). Tier models that are missing are downloaded.
//!
//! Installs run as background jobs. Every change is emitted as an `apps.job` event (the
//! app shows progress in its UI and as notifications); the final state also goes through
//! the notifier (push), with `thread` = `apps-<job id>` so it replaces the progress
//! notification on the device that started it.

use crate::agent::Core;
use crate::mail_setup;
use futures::StreamExt;
use orbit_core::{
    AdapterConfig, ConfigEdit, Desired, EditOp, IntentCtx, Notification, OrbitError, Result,
    Runtime, ServiceSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAIL: &str = "mail";
pub const LLM: &str = "llm";
pub const EVENT: &str = "apps.job";
const MAIL_LISTEN: &str = "127.0.0.1:7480";
const LMSTUDIO_URL: &str = "http://127.0.0.1:1234";
const OLLAMA_ADDR: &str = "127.0.0.1:11434";
const OLLAMA_LABEL: &str = "dev.orbit.ollama";
const OLLAMA_UNIT: &str = "orbit-ollama.service";
/// Adapter kinds that serve `llm.chat`.
const LLM_KINDS: &[&str] = &["lmstudio", "ollama"];
/// Finished jobs stay listed this long.
const KEEP_FINISHED: Duration = Duration::from_secs(3600);
/// Progress-only updates are emitted at most this often.
const EMIT_EVERY: Duration = Duration::from_millis(800);

// ---------------------------------------------------------------- jobs

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
    Cancelled,
}

impl State {
    fn finished(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub title: String,
    pub state: State,
    pub detail: String,
    /// 0…1 while running, when measurable.
    pub progress: Option<f64>,
}

/// An install (or model update) running on a node. Emitted as `apps.job`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub app: String,
    pub node: String,
    /// "Installing Mail", "Updating models"
    pub title: String,
    pub state: State,
    pub steps: Vec<Step>,
    /// Overall 0…1.
    pub progress: f64,
    /// Result or error, for the notification body.
    pub message: String,
    pub started_ms: i64,
    pub updated_ms: i64,
    pub finished_ms: Option<i64>,
}

impl Job {
    fn recompute(&mut self) {
        let n = self.steps.len().max(1) as f64;
        let sum: f64 = self
            .steps
            .iter()
            .map(|s| match s.state {
                State::Done | State::Skipped => 1.0,
                State::Running => s.progress.unwrap_or(0.0).clamp(0.0, 1.0),
                _ => 0.0,
            })
            .sum();
        self.progress = (sum / n).clamp(0.0, 1.0);
    }
}

struct Entry {
    job: Job,
    abort: Option<tokio::task::AbortHandle>,
    finished_at: Option<Instant>,
}

/// Jobs of this node (in memory; a restart forgets them).
#[derive(Default)]
pub struct Jobs {
    inner: Mutex<HashMap<String, Entry>>,
}

impl Jobs {
    pub fn list(&self) -> Vec<Job> {
        let mut g = self.inner.lock().unwrap();
        g.retain(|_, e| {
            e.finished_at
                .map(|t| t.elapsed() < KEEP_FINISHED)
                .unwrap_or(true)
        });
        let mut v: Vec<Job> = g.values().map(|e| e.job.clone()).collect();
        v.sort_by_key(|j| -j.started_ms);
        v
    }

    fn running_for(&self, app: &str) -> Option<Job> {
        self.inner
            .lock()
            .unwrap()
            .values()
            .find(|e| e.job.app == app && !e.job.state.finished())
            .map(|e| e.job.clone())
    }
}

/// Handle a job body uses to report progress.
pub(crate) struct Run {
    pub(crate) core: Arc<Core>,
    id: String,
    last_emit: Mutex<Option<Instant>>,
}

impl Run {
    fn update(&self, force: bool, f: impl FnOnce(&mut Job)) {
        let job = {
            let mut g = self.core.apps.inner.lock().unwrap();
            let Some(e) = g.get_mut(&self.id) else { return };
            if e.job.state.finished() {
                return;
            }
            f(&mut e.job);
            e.job.recompute();
            e.job.updated_ms = orbit_core::now_ms();
            if e.job.state.finished() {
                e.job.finished_ms = Some(e.job.updated_ms);
                e.finished_at = Some(Instant::now());
            }
            e.job.clone()
        };
        let mut last = self.last_emit.lock().unwrap();
        if force || last.map(|t| t.elapsed() >= EMIT_EVERY).unwrap_or(true) {
            *last = Some(Instant::now());
            self.core
                .emit(EVENT, serde_json::to_value(&job).unwrap_or_default());
        }
    }

    fn step(&self, id: &str, force: bool, f: impl FnOnce(&mut Step)) {
        self.update(force, |j| {
            if let Some(s) = j.steps.iter_mut().find(|s| s.id == id) {
                f(s);
            }
        });
    }

    pub(crate) fn begin(&self, id: &str, detail: impl Into<String>) {
        let detail = detail.into();
        self.step(id, true, |s| {
            s.state = State::Running;
            s.detail = detail;
            s.progress = None;
        });
    }

    pub(crate) fn progress(&self, id: &str, frac: f64, detail: impl Into<String>) {
        let detail = detail.into();
        self.step(id, false, |s| {
            s.progress = Some(frac.clamp(0.0, 1.0));
            s.detail = detail;
        });
    }

    pub(crate) fn done(&self, id: &str, detail: impl Into<String>) {
        let detail = detail.into();
        self.step(id, true, |s| {
            s.state = State::Done;
            s.detail = detail;
            s.progress = None;
        });
    }

    pub(crate) fn skip(&self, id: &str, detail: impl Into<String>) {
        let detail = detail.into();
        self.step(id, true, |s| {
            s.state = State::Skipped;
            s.detail = detail;
            s.progress = None;
        });
    }

    pub(crate) fn rename(&self, id: &str, title: impl Into<String>) {
        let title = title.into();
        self.step(id, false, |s| s.title = title);
    }
}

pub(crate) fn app_title(app: &str) -> &'static str {
    match app {
        MAIL => "Mail",
        LLM => "Local AI",
        crate::apps_compose::PAPERLESS => "Paperless-ngx",
        crate::apps_compose::ZETTELROBBE => "Zettelrobbe",
        _ => "App",
    }
}

/// Start `body` as a background job with the given steps.
pub(crate) fn start<F, Fut>(
    core: &Arc<Core>,
    app: &str,
    title: String,
    steps: Vec<(&str, String)>,
    body: F,
) -> Result<Job>
where
    F: FnOnce(Arc<Run>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<String>> + Send + 'static,
{
    if let Some(j) = core.apps.running_for(app) {
        return Err(OrbitError::new(
            orbit_core::ErrorCode::Conflict,
            format!(
                "{} is already being set up on {} ({})",
                app_title(app),
                j.node,
                j.title
            ),
        ));
    }
    let now = orbit_core::now_ms();
    let id = format!("job_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let job = Job {
        id: id.clone(),
        app: app.into(),
        node: core.node_name.clone(),
        title,
        state: State::Running,
        steps: steps
            .into_iter()
            .map(|(id, title)| Step {
                id: id.into(),
                title,
                ..Default::default()
            })
            .collect(),
        started_ms: now,
        updated_ms: now,
        ..Default::default()
    };
    core.apps.inner.lock().unwrap().insert(
        id.clone(),
        Entry {
            job: job.clone(),
            abort: None,
            finished_at: None,
        },
    );
    core.emit(EVENT, serde_json::to_value(&job).unwrap_or_default());

    let run = Arc::new(Run {
        core: core.clone(),
        id: id.clone(),
        last_emit: Mutex::new(None),
    });
    let r2 = run.clone();
    let handle = tokio::spawn(async move {
        let result = body(r2.clone()).await;
        finish(&r2, result).await;
    });
    if let Some(e) = core.apps.inner.lock().unwrap().get_mut(&id) {
        e.abort = Some(handle.abort_handle());
    }
    Ok(job)
}

async fn finish(run: &Run, result: Result<String>) {
    let ok = result.is_ok();
    let message = match &result {
        Ok(m) => m.clone(),
        Err(e) => e.message.clone(),
    };
    run.update(true, |j| {
        if !ok {
            for s in j.steps.iter_mut().filter(|s| s.state == State::Running) {
                s.state = State::Failed;
                s.detail = message.clone();
            }
        }
        j.state = if ok { State::Done } else { State::Failed };
        j.message = message.clone();
    });
    let job = run
        .core
        .apps
        .list()
        .into_iter()
        .find(|j| j.id == run.id)
        .unwrap_or_default();
    tracing::info!(app = %job.app, job = %job.id, ok, "apps: {}", message);
    let title = if ok {
        format!("{} is ready on {}", app_title(&job.app), job.node)
    } else {
        format!(
            "Couldn't finish setting up {} on {}",
            app_title(&job.app),
            job.node
        )
    };
    notify(&run.core, &job, title, message).await;
}

async fn notify(core: &Core, job: &Job, title: String, body: String) {
    let Some(n) = core.notifier() else { return };
    let note = Notification {
        title,
        body,
        url: format!("orbit://apps/{}", job.app),
        task_id: String::new(),
        thread: format!("apps-{}", job.id),
    };
    if let Err(e) = n.notify(note).await {
        tracing::debug!("apps notification: {}", e.message);
    }
}

fn cancel(core: &Core, id: &str) -> Result<Job> {
    let job = {
        let mut g = core.apps.inner.lock().unwrap();
        let e = g
            .get_mut(id)
            .ok_or_else(|| OrbitError::not_found(format!("no job {id}")))?;
        if !e.job.state.finished() {
            if let Some(a) = e.abort.take() {
                a.abort();
            }
            e.job.state = State::Cancelled;
            e.job.message = "Cancelled".into();
            for s in e.job.steps.iter_mut().filter(|s| s.state == State::Running) {
                s.state = State::Cancelled;
            }
            e.job.updated_ms = orbit_core::now_ms();
            e.job.finished_ms = Some(e.job.updated_ms);
            e.finished_at = Some(Instant::now());
        }
        e.job.clone()
    };
    core.emit(EVENT, serde_json::to_value(&job).unwrap_or_default());
    Ok(job)
}

// ---------------------------------------------------------------- Rpc

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InstallParams {
    pub app: String,
    /// `llm`: "lmstudio" | "ollama" (default: lmstudio on macOS when found, else ollama).
    pub runtime: String,
    /// `mail`: first account (optional).
    pub account: Option<AccountInput>,
    /// `llm`: tier models (default: keep the configured ones when they fit the runtime).
    pub models: Option<ModelsInput>,
    /// `mail`: orbit-mail binary path on this node (default: next to orbit-agent).
    pub bin: Option<String>,
    /// `paperless`: admin account, OCR languages, time zone.
    pub paperless: Option<crate::apps_compose::PaperlessInput>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct AccountInput {
    pub email: String,
    /// "gmail" | "imap" (default: gmail for @gmail.com / @googlemail.com).
    pub provider: String,
    pub host: String,
    pub port: Option<u16>,
    pub starttls: bool,
    pub username: String,
    /// Gmail app password or IMAP password. Stored only in this node's secrets.toml.
    pub password: String,
    /// "full" | "light"
    pub mode: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ModelsInput {
    pub quick: String,
    pub work: String,
}

impl Core {
    pub(crate) async fn apps_rpc(&self, method: &str, p: Value) -> Result<Value> {
        let core = self
            .router
            .core
            .upgrade()
            .ok_or_else(|| OrbitError::unavailable("agent is shutting down"))?;
        let p = if p.is_null() { json!({}) } else { p };
        match method {
            "apps.probe" => Ok(probe(&core).await),
            "apps.jobs" => Ok(serde_json::to_value(core.apps.list())?),
            "apps.install" => {
                let p: InstallParams = serde_json::from_value(p)
                    .map_err(|e| OrbitError::invalid(format!("bad params: {e}")))?;
                let job = match p.app.as_str() {
                    MAIL => install_mail(&core, p)?,
                    crate::apps_compose::PAPERLESS => crate::apps_compose::install_paperless(
                        &core,
                        p.paperless.unwrap_or_default(),
                    )?,
                    crate::apps_compose::ZETTELROBBE => {
                        crate::apps_compose::install_zettelrobbe(&core)?
                    }
                    LLM => install_llm(&core, p).await?,
                    a => {
                        return Err(OrbitError::invalid(format!(
                            "unknown app {a:?} (mail, llm, paperless, zettelrobbe)"
                        )))
                    }
                };
                Ok(serde_json::to_value(job)?)
            }
            "apps.add_account" => {
                let a: AccountInput =
                    serde_json::from_value(p.get("account").cloned().unwrap_or_default())
                        .map_err(|e| OrbitError::invalid(format!("bad account: {e}")))?;
                Ok(serde_json::to_value(add_account(&core, a)?)?)
            }
            "apps.set_models" => {
                let m: ModelsInput = serde_json::from_value(p)
                    .map_err(|e| OrbitError::invalid(format!("bad params: {e}")))?;
                Ok(serde_json::to_value(set_models(&core, m)?)?)
            }
            "apps.models" => {
                let runtime = p.get("runtime").and_then(Value::as_str).map(String::from);
                Ok(models(&core, runtime).await)
            }
            "apps.remove" => {
                let app = p
                    .get("app")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                remove(&core, &app).await
            }
            "apps.cancel" => {
                let id = p
                    .get("job")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OrbitError::invalid("missing job"))?;
                Ok(serde_json::to_value(cancel(&core, id)?)?)
            }
            m => Err(OrbitError::not_found(format!("unknown method {m}"))),
        }
    }
}

// ---------------------------------------------------------------- probe

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub(crate) fn http(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3).min(timeout))
        .timeout(timeout)
        .build()
        .unwrap_or_default()
}

pub(crate) async fn reachable(url: &str) -> bool {
    matches!(http(Duration::from_millis(1500)).get(url).send().await, Ok(r) if r.status().is_success())
}

fn lms_path() -> Option<PathBuf> {
    let p = home_dir()?.join(".lmstudio/bin/lms");
    if p.exists() {
        return Some(p);
    }
    which("lms")
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .chain(
            ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"]
                .iter()
                .map(PathBuf::from),
        )
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

const LMSTUDIO_APP: &str = "/Applications/LM Studio.app";

fn lmstudio_app_version() -> Option<String> {
    if !cfg!(target_os = "macos") || !Path::new(LMSTUDIO_APP).exists() {
        return None;
    }
    let out = std::process::Command::new("/usr/libexec/PlistBuddy")
        .args([
            "-c",
            "Print CFBundleShortVersionString",
            &format!("{LMSTUDIO_APP}/Contents/Info.plist"),
        ])
        .output()
        .ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !v.is_empty()).then_some(v)
}

fn ollama_dir(core: &Core) -> PathBuf {
    core.paths.home.join("runtimes").join("ollama")
}

/// The Ollama binary Orbit installed (flat macOS archive, `bin/` on Linux).
fn managed_ollama(core: &Core) -> Option<PathBuf> {
    let d = ollama_dir(core);
    [d.join("ollama"), d.join("bin/ollama")]
        .into_iter()
        .find(|p| p.is_file())
}

fn system_ollama() -> Option<PathBuf> {
    let app = PathBuf::from("/Applications/Ollama.app/Contents/Resources/ollama");
    if cfg!(target_os = "macos") && app.is_file() {
        return Some(app);
    }
    which("ollama")
}

async fn ollama_version() -> Option<String> {
    let r = http(Duration::from_millis(1500))
        .get(format!("http://{OLLAMA_ADDR}/api/version"))
        .send()
        .await
        .ok()?;
    let v: Value = r.json().await.ok()?;
    v.get("version").and_then(Value::as_str).map(String::from)
}

/// What this node has and is doing (`apps.probe`).
async fn probe(core: &Arc<Core>) -> Value {
    let lms = lms_path();
    let lm_app = cfg!(target_os = "macos") && Path::new(LMSTUDIO_APP).exists();
    let lm_url = format!("{LMSTUDIO_URL}/v1/models");
    let (lm_running, ollama_v) = tokio::join!(reachable(&lm_url), ollama_version());
    let managed = managed_ollama(core);
    let system = system_ollama();
    let mail_bin = mail_setup::find_bin(None).ok();
    let docker = core.services.docker_version().await.ok();
    json!({
        "docker": { "available": docker.is_some(), "version": docker },
        "node": core.node_name,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "anchor": core.is_anchor(),
        "runtimes": {
            "lmstudio": {
                "installed": lms.is_some() || lm_app,
                "running": lm_running,
                "version": lmstudio_app_version(),
                "path": lms.map(|p| p.display().to_string()),
            },
            "ollama": {
                "installed": managed.is_some() || system.is_some(),
                "managed": managed.is_some(),
                "running": ollama_v.is_some(),
                "version": ollama_v,
                "path": managed.or(system).map(|p| p.display().to_string()),
                "downloadable": ollama_asset().is_some(),
            },
        },
        "mail": { "binary": mail_bin.map(|p| p.display().to_string()) },
        "jobs": core.apps.list(),
    })
}

// ---------------------------------------------------------------- shared helpers

pub(crate) fn edit(core: &Core, ops: Vec<EditOp>, message: impl Into<String>) -> Result<()> {
    core.config.edit(ConfigEdit {
        ops,
        message: message.into(),
    })
}

pub(crate) fn path(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

pub(crate) async fn wait_until<F, Fut>(timeout: Duration, mut f: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if f().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

pub(crate) fn uid_string() -> String {
    uid()
}

fn uid() -> String {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "501".into())
}

pub(crate) async fn sh(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let fut = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| OrbitError::unavailable(format!("{program} {} timed out", args.join(" "))))?
        .map_err(|e| OrbitError::unavailable(format!("cannot run {program}: {e}")))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(OrbitError::unavailable(format!(
            "{program} {} failed: {}",
            args.join(" "),
            strip_ansi(text.trim())
                .chars()
                .take(300)
                .collect::<String>()
        )));
    }
    Ok(strip_ansi(&text))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC [ … letter
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(crate) fn fmt_bytes(b: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = b as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format!("{:.0} MB", (b / MB).max(1.0))
    }
}

pub(crate) fn of_bytes(done: u64, total: u64) -> String {
    if total == 0 {
        return fmt_bytes(done);
    }
    let (d, t) = (fmt_bytes(done), fmt_bytes(total));
    match (d.strip_suffix(" GB"), t.ends_with(" GB")) {
        (Some(d), true) => format!("{d} of {t}"),
        _ => format!("{d} of {t}"),
    }
}

// ---------------------------------------------------------------- mail

/// `jane.doe@gmail.com` → `jane-doe-gmail` (same as orbit-mail's `id_from_email`).
pub(crate) fn account_id(email: &str) -> String {
    let (local, domain) = email.split_once('@').unwrap_or((email, ""));
    let domain = domain.split('.').next().unwrap_or("");
    let raw = if domain.is_empty() {
        local.to_string()
    } else {
        format!("{local}-{domain}")
    };
    let mut out = String::new();
    for c in raw.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(40).collect();
    if out.is_empty() {
        "mail".into()
    } else {
        out
    }
}

fn is_gmail(email: &str) -> bool {
    let d = email.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
    d == "gmail.com" || d == "googlemail.com"
}

/// Account definition (replicated config, no secrets) + the secrets for this node.
pub(crate) fn account_def(
    a: &AccountInput,
) -> Result<(String, Value, serde_json::Map<String, Value>)> {
    let email = a.email.trim().to_string();
    if !email.contains('@') || email.len() > 254 {
        return Err(OrbitError::invalid(format!(
            "{email:?} is not an email address"
        )));
    }
    let gmail = match a.provider.as_str() {
        "gmail" => true,
        "imap" => false,
        "" => is_gmail(&email),
        p => {
            return Err(OrbitError::invalid(format!(
                "unknown provider {p:?} (gmail, imap)"
            )))
        }
    };
    if !gmail && a.host.trim().is_empty() {
        return Err(OrbitError::invalid(
            "an IMAP server is required for this address",
        ));
    }
    let mut password = a.password.clone();
    if gmail {
        // Google shows app passwords as "abcd efgh ijkl mnop".
        password.retain(|c| !c.is_whitespace());
    }
    if password.is_empty() {
        return Err(OrbitError::invalid(if gmail {
            "the app password is empty"
        } else {
            "the password is empty"
        }));
    }
    let id = account_id(&email);
    let mode = match a.mode.as_str() {
        "" | "full" => "full",
        "light" => "light",
        m => {
            return Err(OrbitError::invalid(format!(
                "mode must be full or light, not {m}"
            )))
        }
    };
    let mut def = json!({
        "id": id, "email": email, "provider": if gmail { "gmail" } else { "imap" },
        "auth": if gmail { "app_password" } else { "password" }, "mode": mode,
    });
    let o = def.as_object_mut().expect("object");
    if !gmail {
        o.insert("host".into(), json!(a.host.trim()));
        if let Some(p) = a.port {
            o.insert("port".into(), json!(p));
        }
        if a.starttls {
            o.insert("tls".into(), json!("starttls"));
        }
    }
    if !a.username.trim().is_empty() {
        o.insert("username".into(), json!(a.username.trim()));
    }
    let mut secrets = serde_json::Map::new();
    secrets.insert(format!("mail_{id}_password"), json!(password));
    Ok((id, def, secrets))
}

fn install_mail(core: &Arc<Core>, p: InstallParams) -> Result<Job> {
    let account = match &p.account {
        Some(a) if !a.email.trim().is_empty() => Some(account_def(a)?),
        _ => None,
    };
    let unit = if cfg!(target_os = "macos") {
        "Install as a launchd job"
    } else {
        "Install as a systemd service"
    };
    let mut steps = vec![
        ("binary", "Find orbit-mail".to_string()),
        ("service", unit.to_string()),
        ("health", "Start and check health".to_string()),
        ("register", "Register Mail".to_string()),
    ];
    if let Some((_, def, _)) = &account {
        steps.push((
            "account",
            format!("Connect {}", def["email"].as_str().unwrap_or("")),
        ));
    }
    start(
        core,
        MAIL,
        "Installing Mail".into(),
        steps,
        move |run| async move {
            let core = run.core.clone();
            run.begin("binary", "");
            let bin = mail_setup::find_bin(p.bin.as_deref()).map_err(|e| {
            OrbitError::unavailable(format!(
                "orbit-mail isn't installed on {}. Put it next to orbit-agent (cargo build --release -p orbit-mail) and try again. ({e:#})",
                core.node_name
            ))
        })?;
            run.done("binary", bin.display().to_string());

            run.begin("service", "");
            let paths = core.paths.clone();
            let b = bin.display().to_string();
            let r = tokio::task::spawn_blocking(move || {
                mail_setup::setup(&paths, Some(&b), MAIL_LISTEN, false)
            })
            .await
            .map_err(|e| OrbitError::internal(e.to_string()))?
            .map_err(|e| OrbitError::unavailable(format!("{e:#}")))?;
            run.done("service", r["unit_path"].as_str().unwrap_or_default());

            run.begin("health", "");
            let health = format!("http://{MAIL_LISTEN}/v1/health");
            if !wait_until(Duration::from_secs(30), || reachable(&health)).await {
                return Err(OrbitError::unavailable(format!(
                    "orbit-mail didn't answer on {MAIL_LISTEN} within 30 s; see {}",
                    r["logs"].as_str().unwrap_or("its log")
                )));
            }
            run.done("health", format!("Listening on {MAIL_LISTEN}"));

            run.begin("register", "");
            let runtime: Runtime = serde_json::from_value(r["runtime"].clone()).map_err(|e| {
                OrbitError::internal(format!("mail.setup returned no runtime: {e}"))
            })?;
            let cfg = core.config.snapshot();
            let accounts: Vec<Value> = cfg
                .adapters
                .get(MAIL)
                .and_then(|a| a.settings.get("accounts"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let spec = ServiceSpec {
                name: MAIL.into(),
                node: core.node_name.clone(),
                runtime,
                desired: Desired::Running,
                web_ui: String::new(),
                adapter: MAIL.into(),
                health_url: health.clone(),
                description: "Orbit mail: IMAP sync, search and archive".into(),
                icon: "envelope".into(),
            };
            let ac = AdapterConfig {
                kind: "mail".into(),
                service: MAIL.into(),
                node: core.node_name.clone(),
                settings: json!({ "base_url": format!("http://{MAIL_LISTEN}"), "token_secret": mail_setup::TOKEN_SECRET, "accounts": accounts }),
            };
            edit(
                &core,
                vec![
                    EditOp::Set {
                        path: path(&["services", MAIL]),
                        value: serde_json::to_value(&spec)?,
                    },
                    EditOp::Set {
                        path: path(&["adapters", MAIL]),
                        value: serde_json::to_value(&ac)?,
                    },
                ],
                format!("install mail on {}", core.node_name),
            )?;
            run.done("register", "Service and adapter `mail`");

            match account {
                Some((id, def, secrets)) => connect_account(&run, id, def, secrets).await,
                None => Ok("Add an account to start syncing.".into()),
            }
        },
    )
}

/// Store the credentials, add the account to the adapter and wait for the first login.
async fn connect_account(
    run: &Run,
    id: String,
    def: Value,
    secrets: serde_json::Map<String, Value>,
) -> Result<String> {
    let core = &run.core;
    let email = def["email"].as_str().unwrap_or_default().to_string();
    run.begin("account", "Checking the login…");
    mail_setup::set_secrets(&core.paths, &secrets, &[])
        .map_err(|e| OrbitError::invalid(format!("{e:#}")))?;
    let mut accounts: Vec<Value> = core
        .config
        .snapshot()
        .adapters
        .get(MAIL)
        .and_then(|a| a.settings.get("accounts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    accounts.retain(|x| x["id"] != json!(id));
    accounts.push(def);
    edit(
        core,
        vec![EditOp::Set {
            path: path(&["adapters", MAIL, "settings", "accounts"]),
            value: Value::Array(accounts),
        }],
        format!("add mail account {id}"),
    )?;
    let detail = wait_account(run, &id).await?;
    run.done("account", detail.clone());
    Ok(format!("{email}: {detail}"))
}

/// `apps.add_account`: connect another mailbox to the Mail app on this node.
fn add_account(core: &Arc<Core>, a: AccountInput) -> Result<Job> {
    let cfg = core.config.snapshot();
    match cfg.adapters.get(MAIL) {
        Some(ac) if ac.node == core.node_name => {}
        Some(ac) => {
            return Err(OrbitError::invalid(format!(
                "Mail runs on {}, not {}",
                ac.node, core.node_name
            )))
        }
        None => return Err(OrbitError::not_found("Mail isn't installed")),
    }
    let (id, def, secrets) = account_def(&a)?;
    let email = def["email"].as_str().unwrap_or_default().to_string();
    start(
        core,
        MAIL,
        format!("Adding {email}"),
        vec![("account", format!("Connect {email}"))],
        move |run| async move { connect_account(&run, id, def, secrets).await },
    )
}

/// Wait until orbit-mail has logged in to account `id` (or reports an error).
async fn wait_account(run: &Run, id: &str) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(Ok(v)) = run
            .core
            .invoke_local(&IntentCtx::system(), "mail.accounts", json!({}))
            .await
        {
            let acct = v["accounts"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["id"] == json!(id)))
                .cloned();
            if let Some(a) = acct {
                let (done, total) = (
                    a["progress"]["done"].as_u64().unwrap_or(0),
                    a["progress"]["total"].as_u64().unwrap_or(0),
                );
                match a["state"].as_str().unwrap_or("") {
                    "error" => {
                        return Err(OrbitError::unavailable(
                            a["last_error"]
                                .as_str()
                                .unwrap_or("orbit-mail could not log in")
                                .to_string(),
                        ))
                    }
                    "backfilling" if total > 0 => {
                        return Ok(format!(
                            "Syncing {} of {} messages",
                            fmt_count(done),
                            fmt_count(total)
                        ));
                    }
                    "backfilling" => return Ok("Syncing".into()),
                    "idle" => {
                        return Ok(format!(
                            "Up to date, {} messages",
                            fmt_count(a["counts"]["messages"].as_u64().unwrap_or(0))
                        ))
                    }
                    _ => run.progress("account", 0.3, "Logging in…"),
                }
            }
        }
        if Instant::now() >= deadline {
            return Ok("Still connecting; it keeps trying in the background".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------- Local AI

/// Default tier models per runtime (LM Studio catalog keys / Ollama tags).
fn default_models(runtime: &str) -> (&'static str, &'static str) {
    match runtime {
        "ollama" => ("gemma4", "qwen3.8"),
        _ => ("google/gemma-4-26b-a4b", "qwen/qwen3.8-27b"),
    }
}

/// LM Studio keys are `publisher/model`; Ollama tags have no slash (except namespaced
/// `user/model:tag`, which also carry a tag).
fn fits_runtime(model: &str, runtime: &str) -> bool {
    match runtime {
        "ollama" => !model.contains('/') || model.contains(':'),
        _ => model.contains('/') && !model.contains(':'),
    }
}

fn pick_models(core: &Core, runtime: &str, wanted: Option<&ModelsInput>) -> (String, String) {
    let cfg = core.config.snapshot();
    let (dq, dw) = default_models(runtime);
    let choose = |given: Option<&str>, current: &str, default: &str| -> String {
        match given.map(str::trim).filter(|s| !s.is_empty()) {
            Some(g) => g.to_string(),
            None if fits_runtime(current, runtime) => current.to_string(),
            None => default.to_string(),
        }
    };
    (
        choose(
            wanted.map(|m| m.quick.as_str()),
            &cfg.models.quick.model,
            dq,
        ),
        choose(wanted.map(|m| m.work.as_str()), &cfg.models.work.model, dw),
    )
}

fn default_runtime() -> &'static str {
    if cfg!(target_os = "macos") && (lms_path().is_some() || Path::new(LMSTUDIO_APP).exists()) {
        "lmstudio"
    } else {
        "ollama"
    }
}

fn model_steps(quick: &str, work: &str) -> Vec<(&'static str, String)> {
    let mut v = vec![("model-quick", format!("Get {quick}"))];
    if work != quick {
        v.push(("model-work", format!("Get {work}")));
    }
    v
}

async fn install_llm(core: &Arc<Core>, p: InstallParams) -> Result<Job> {
    let runtime = match p.runtime.as_str() {
        "" => default_runtime().to_string(),
        r @ ("lmstudio" | "ollama") => r.to_string(),
        r => {
            return Err(OrbitError::invalid(format!(
                "unknown runtime {r:?} (lmstudio, ollama)"
            )))
        }
    };
    let (quick, work) = pick_models(core, &runtime, p.models.as_ref());
    let explicit = p
        .models
        .as_ref()
        .map(|m| !m.quick.trim().is_empty() && !m.work.trim().is_empty())
        .unwrap_or(false);
    let mut steps: Vec<(&str, String)> = if runtime == "lmstudio" {
        vec![
            ("runtime", "Find LM Studio".into()),
            ("start", "Start the LM Studio server".into()),
        ]
    } else {
        let unit = if cfg!(target_os = "macos") {
            "Install as a launchd job"
        } else {
            "Install as a systemd service"
        };
        vec![
            ("download", "Download Ollama".into()),
            ("service", unit.into()),
            ("start", "Start Ollama".into()),
        ]
    };
    steps.push(("register", "Register Local AI".into()));
    steps.extend(model_steps(&quick, &work));
    let title = format!(
        "Installing Local AI ({})",
        if runtime == "lmstudio" {
            "LM Studio"
        } else {
            "Ollama"
        }
    );
    start(core, LLM, title, steps, move |run| async move {
        let core = run.core.clone();
        let (spec, ac) = if runtime == "lmstudio" {
            setup_lmstudio(&run).await?
        } else {
            setup_ollama(&run).await?
        };
        // No models chosen: rather use what is already downloaded than fetch the defaults.
        let (quick, work) = if explicit {
            (quick, work)
        } else {
            prefer_downloaded(&run, &ac.kind, quick, work).await
        };

        run.begin("register", "");
        let cfg = core.config.snapshot();
        let mut ops = vec![];
        // One Local AI per Orbit: drop other LLM adapters (and their services).
        for (id, a) in &cfg.adapters {
            if id != LLM && LLM_KINDS.contains(&a.kind.as_str()) {
                ops.push(EditOp::Delete {
                    path: path(&["adapters", id]),
                });
                if !a.service.is_empty()
                    && a.service != LLM
                    && cfg.services.contains_key(&a.service)
                {
                    ops.push(EditOp::Delete {
                        path: path(&["services", &a.service]),
                    });
                }
            }
        }
        ops.push(EditOp::Set {
            path: path(&["services", LLM]),
            value: serde_json::to_value(&spec)?,
        });
        ops.push(EditOp::Set {
            path: path(&["adapters", LLM]),
            value: serde_json::to_value(&ac)?,
        });
        edit(
            &core,
            ops,
            format!("install Local AI ({}) on {}", ac.kind, core.node_name),
        )?;
        run.done("register", format!("Service `llm`, adapter `{}`", ac.kind));

        get_models(&run, &ac.kind, &quick, &work).await?;
        Ok(format!("Quick: {quick} · Work: {work}"))
    })
}

/// Swap tier models that aren't downloaded for downloaded ones (quick: a mixture-of-experts
/// or the smallest model; work: the largest dense one).
async fn prefer_downloaded(
    run: &Run,
    runtime: &str,
    quick: String,
    work: String,
) -> (String, String) {
    let Ok(have) = local_models(runtime).await else {
        return (quick, work);
    };
    let has = |m: &str| have.iter().any(|x| same_model(runtime, &x.id, m));
    let (q, w) = pick_downloaded(&have);
    let quick = if has(&quick) {
        quick
    } else {
        q.unwrap_or(quick)
    };
    let work = if has(&work) { work } else { w.unwrap_or(work) };
    run.rename("model-quick", format!("Get {quick}"));
    if work == quick {
        run.skip("model-work", "Same as quick");
    } else {
        run.rename("model-work", format!("Get {work}"));
    }
    (quick, work)
}

fn is_moe(id: &str) -> bool {
    // "…-a3b", "…-a4b": active-parameter suffix of mixture-of-experts models.
    id.to_ascii_lowercase()
        .split(['-', '_', '/', ':'])
        .any(|p| {
            p.len() >= 3
                && p.starts_with('a')
                && p.ends_with('b')
                && p[1..p.len() - 1].chars().all(|c| c.is_ascii_digit())
        })
}

fn pick_downloaded(have: &[LocalModel]) -> (Option<String>, Option<String>) {
    let llms: Vec<&LocalModel> = have
        .iter()
        .filter(|m| !m.id.to_ascii_lowercase().contains("embed"))
        .collect();
    let quick = llms
        .iter()
        .filter(|m| is_moe(&m.id))
        .min_by_key(|m| m.size_bytes)
        .or_else(|| llms.iter().min_by_key(|m| m.size_bytes))
        .map(|m| m.id.clone());
    let work = llms
        .iter()
        .filter(|m| Some(&m.id) != quick.as_ref() && !is_moe(&m.id))
        .max_by_key(|m| m.size_bytes)
        .or_else(|| {
            llms.iter()
                .filter(|m| Some(&m.id) != quick.as_ref())
                .max_by_key(|m| m.size_bytes)
        })
        .map(|m| m.id.clone())
        .or_else(|| quick.clone());
    (quick, work)
}

/// Download missing tier models, then point the tiers at them.
async fn get_models(run: &Run, runtime: &str, quick: &str, work: &str) -> Result<()> {
    ensure_model(run, "model-quick", runtime, quick).await?;
    if work != quick {
        ensure_model(run, "model-work", runtime, work).await?;
    }
    let cfg = run.core.config.snapshot();
    if cfg.models.quick.model != quick || cfg.models.work.model != work {
        edit(
            &run.core,
            vec![
                EditOp::Set {
                    path: path(&["models", "quick", "model"]),
                    value: json!(quick),
                },
                EditOp::Set {
                    path: path(&["models", "work", "model"]),
                    value: json!(work),
                },
            ],
            format!("models: quick {quick}, work {work}"),
        )?;
    }
    run.core.llm_cache.lock().unwrap().clear();
    Ok(())
}

fn set_models(core: &Arc<Core>, m: ModelsInput) -> Result<Job> {
    let cfg = core.config.snapshot();
    let ac = cfg
        .adapters
        .get(LLM)
        .filter(|a| LLM_KINDS.contains(&a.kind.as_str()))
        .cloned()
        .ok_or_else(|| OrbitError::not_found("Local AI isn't installed"))?;
    let runtime = ac.kind.clone();
    let (quick, work) = pick_models(core, &runtime, Some(&m));
    start(
        core,
        LLM,
        "Updating models".into(),
        model_steps(&quick, &work),
        move |run| async move {
            get_models(&run, &runtime, &quick, &work).await?;
            Ok(format!("Quick: {quick} · Work: {work}"))
        },
    )
}

async fn setup_lmstudio(run: &Run) -> Result<(ServiceSpec, AdapterConfig)> {
    let core = &run.core;
    run.begin("runtime", "");
    let lms = lms_path().ok_or_else(|| {
        OrbitError::unavailable(format!(
            "LM Studio isn't installed on {}. Install it from lmstudio.ai, open it once, then try again.",
            core.node_name
        ))
    })?;
    let lms_s = lms.display().to_string();
    run.done(
        "runtime",
        lmstudio_app_version()
            .map(|v| format!("LM Studio {v}"))
            .unwrap_or_else(|| lms_s.clone()),
    );

    run.begin("start", "");
    let models_url = format!("{LMSTUDIO_URL}/v1/models");
    if reachable(&models_url).await {
        run.done("start", "Already running on 127.0.0.1:1234");
    } else {
        // `lms` needs LM Studio's background service; on a Mac, opening the app starts it.
        if cfg!(target_os = "macos") && Path::new(LMSTUDIO_APP).exists() {
            run.progress("start", 0.2, "Opening LM Studio…");
            let _ = sh("open", &["-g", "-a", "LM Studio"], Duration::from_secs(20)).await;
            wait_until(Duration::from_secs(15), || reachable(&models_url)).await;
        }
        let mut last_err = None;
        for _ in 0..2 {
            if reachable(&models_url).await {
                break;
            }
            run.progress("start", 0.5, "Starting the server…");
            if let Err(e) = sh(&lms_s, &["server", "start"], Duration::from_secs(60)).await {
                last_err = Some(e.message);
            }
            if wait_until(Duration::from_secs(20), || reachable(&models_url)).await {
                break;
            }
        }
        if !reachable(&models_url).await {
            let why = last_err.map(|e| format!(" ({e})")).unwrap_or_default();
            return Err(OrbitError::unavailable(format!(
                "LM Studio's server didn't start{why}. Open LM Studio, start the server under Developer, then try again."
            )));
        }
        run.done("start", "Running on 127.0.0.1:1234");
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let spec = ServiceSpec {
        name: LLM.into(),
        node: core.node_name.clone(),
        runtime: Runtime::Command {
            start: format!("{} server start", q(&lms_s)),
            stop: format!("{} server stop", q(&lms_s)),
            status: format!("curl -sf -m 3 -o /dev/null {models_url}"),
            logs: String::new(),
            update: String::new(),
        },
        desired: Desired::Running,
        web_ui: String::new(),
        adapter: LLM.into(),
        health_url: models_url,
        description: "Local AI: LM Studio".into(),
        icon: "sparkles".into(),
    };
    let ac = AdapterConfig {
        kind: "lmstudio".into(),
        service: LLM.into(),
        node: core.node_name.clone(),
        settings: json!({ "base_url": LMSTUDIO_URL, "lms_path": lms_s }),
    };
    Ok((spec, ac))
}

/// Release asset for this platform.
fn ollama_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", _) => Some("ollama-darwin.tgz"),
        ("linux", "x86_64") => Some("ollama-linux-amd64.tar.zst"),
        ("linux", "aarch64") => Some("ollama-linux-arm64.tar.zst"),
        _ => None,
    }
}

async fn setup_ollama(run: &Run) -> Result<(ServiceSpec, AdapterConfig)> {
    let core = &run.core;
    let base = format!("http://{OLLAMA_ADDR}");
    let ac = AdapterConfig {
        kind: "ollama".into(),
        service: LLM.into(),
        node: core.node_name.clone(),
        settings: json!({ "base_url": base }),
    };
    let version_url = format!("{base}/api/version");

    // An Ollama Orbit didn't install is already serving: use it as is.
    if managed_ollama(core).is_none() && reachable(&version_url).await {
        let v = ollama_version().await.unwrap_or_default();
        run.skip("download", format!("Using the Ollama {v} already running"));
        run.skip("service", "Managed outside Orbit");
        run.done("start", "Running on 127.0.0.1:11434");
        let (start, stop) = if cfg!(target_os = "macos") {
            (
                "open -g -a Ollama".to_string(),
                "osascript -e 'quit app \"Ollama\"'".to_string(),
            )
        } else {
            (
                "systemctl start ollama".to_string(),
                "systemctl stop ollama".to_string(),
            )
        };
        let spec = ServiceSpec {
            name: LLM.into(),
            node: core.node_name.clone(),
            runtime: Runtime::Command {
                start,
                stop,
                status: format!("curl -sf -m 3 -o /dev/null {version_url}"),
                logs: String::new(),
                update: String::new(),
            },
            desired: Desired::Running,
            adapter: LLM.into(),
            health_url: version_url,
            description: "Local AI: Ollama".into(),
            icon: "sparkles".into(),
            ..Default::default()
        };
        return Ok((spec, ac));
    }

    run.begin("download", "");
    let bin = match managed_ollama(core) {
        Some(b) => {
            run.done("download", "Already downloaded");
            b
        }
        None => {
            let asset = ollama_asset().ok_or_else(|| {
                OrbitError::unavailable(format!(
                    "Orbit can't install Ollama on {} {}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ))
            })?;
            let b = download_ollama(run, asset).await?;
            run.done("download", b.display().to_string());
            b
        }
    };

    run.begin("service", "");
    let bin_s = bin.display().to_string();
    let home = std::fs::canonicalize(&core.paths.home)
        .unwrap_or(core.paths.home.clone())
        .display()
        .to_string();
    let runtime = tokio::task::spawn_blocking({
        let (bin_s, home) = (bin_s.clone(), home.clone());
        move || install_ollama_unit(&bin_s, &home)
    })
    .await
    .map_err(|e| OrbitError::internal(e.to_string()))??;
    run.done(
        "service",
        match &runtime {
            Runtime::Launchd { plist, .. } => plist.clone(),
            Runtime::Systemd { unit, .. } => unit.clone(),
            _ => String::new(),
        },
    );

    run.begin("start", "");
    if !wait_until(Duration::from_secs(60), || reachable(&version_url)).await {
        return Err(OrbitError::unavailable(format!(
            "Ollama didn't answer on {OLLAMA_ADDR} within a minute; see {home}/ollama.log"
        )));
    }
    run.done(
        "start",
        format!(
            "Ollama {} on {OLLAMA_ADDR}",
            ollama_version().await.unwrap_or_default()
        ),
    );
    let spec = ServiceSpec {
        name: LLM.into(),
        node: core.node_name.clone(),
        runtime,
        desired: Desired::Running,
        adapter: LLM.into(),
        health_url: version_url,
        description: "Local AI: Ollama".into(),
        icon: "sparkles".into(),
        ..Default::default()
    };
    Ok((spec, ac))
}

/// Download and unpack the Ollama release into `ORBIT_HOME/runtimes/ollama`.
async fn download_ollama(run: &Run, asset: &str) -> Result<PathBuf> {
    let dir = ollama_dir(&run.core);
    let parent = dir.parent().expect("runtimes dir").to_path_buf();
    std::fs::create_dir_all(&parent)?;
    let archive = parent.join(format!("{asset}.part"));
    let url = format!("https://github.com/ollama/ollama/releases/latest/download/{asset}");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| OrbitError::internal(e.to_string()))?;
    let resp = client
        .get(&url)
        .header("User-Agent", format!("orbit-agent/{}", orbit_core::VERSION))
        .send()
        .await
        .map_err(|e| OrbitError::unavailable(format!("downloading Ollama: {e}")))?;
    if !resp.status().is_success() {
        return Err(OrbitError::unavailable(format!(
            "downloading Ollama: {} from {url}",
            resp.status()
        )));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&archive).await?;
    let mut stream = resp.bytes_stream();
    let mut done: u64 = 0;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| OrbitError::unavailable(format!("downloading Ollama: {e}")))?;
        file.write_all(&chunk).await?;
        done += chunk.len() as u64;
        let frac = if total > 0 {
            done as f64 / total as f64
        } else {
            0.0
        };
        run.progress("download", frac * 0.9, of_bytes(done, total));
    }
    file.flush().await?;
    drop(file);

    run.progress("download", 0.92, "Unpacking…");
    let staging = parent.join("ollama.new");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let flag = if asset.ends_with(".tgz") {
        "-xzf"
    } else {
        "--zstd"
    };
    let archive_s = archive.display().to_string();
    let staging_s = staging.display().to_string();
    let args: Vec<&str> = if flag == "--zstd" {
        vec!["--zstd", "-xf", &archive_s, "-C", &staging_s]
    } else {
        vec!["-xzf", &archive_s, "-C", &staging_s]
    };
    let unpacked = sh("tar", &args, Duration::from_secs(600)).await;
    let _ = std::fs::remove_file(&archive);
    if let Err(e) = unpacked {
        let _ = std::fs::remove_dir_all(&staging);
        let hint = if flag == "--zstd" {
            " (Linux needs zstd installed: apt install zstd)"
        } else {
            ""
        };
        return Err(OrbitError::unavailable(format!(
            "unpacking Ollama failed{hint}: {}",
            e.message
        )));
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&staging, &dir)?;
    managed_ollama(&run.core)
        .ok_or_else(|| OrbitError::unavailable("the Ollama archive had no ollama binary"))
}

pub(crate) fn ollama_plist(bin: &str, home: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let (bin, home) = (esc(bin), esc(home));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{OLLAMA_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{bin}</string><string>serve</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OLLAMA_HOST</key><string>{OLLAMA_ADDR}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>{home}/ollama.log</string>
  <key>StandardErrorPath</key><string>{home}/ollama.log</string>
</dict>
</plist>
"#
    )
}

pub(crate) fn ollama_unit(bin: &str, system: bool) -> String {
    let wanted = if system {
        "multi-user.target"
    } else {
        "default.target"
    };
    format!(
        "[Unit]
Description=Ollama (installed by Orbit)
After=network-online.target

[Service]
ExecStart={bin} serve
Environment=OLLAMA_HOST={OLLAMA_ADDR}
Restart=always
RestartSec=3

[Install]
WantedBy={wanted}
"
    )
}

fn run_blocking(cmd: &mut std::process::Command) -> Result<()> {
    let out = cmd
        .output()
        .map_err(|e| OrbitError::unavailable(format!("running {cmd:?}: {e}")))?;
    if !out.status.success() {
        return Err(OrbitError::unavailable(format!(
            "{cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

fn launchd_loaded(target: &str) -> bool {
    std::process::Command::new("launchctl")
        .args(["print", target])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn install_ollama_unit(bin: &str, home: &str) -> Result<Runtime> {
    let user_home = home_dir().ok_or_else(|| OrbitError::internal("HOME is not set"))?;
    if cfg!(target_os = "macos") {
        let path = user_home
            .join("Library/LaunchAgents")
            .join(format!("{OLLAMA_LABEL}.plist"));
        std::fs::create_dir_all(path.parent().expect("parent"))?;
        std::fs::write(&path, ollama_plist(bin, home))?;
        let domain = format!("gui/{}", uid());
        let target = format!("{domain}/{OLLAMA_LABEL}");
        if launchd_loaded(&target) {
            run_blocking(std::process::Command::new("launchctl").args(["bootout", &target]))?;
            for _ in 0..50 {
                if !launchd_loaded(&target) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        run_blocking(
            std::process::Command::new("launchctl")
                .args(["bootstrap", &domain])
                .arg(&path),
        )?;
        Ok(Runtime::Launchd {
            label: OLLAMA_LABEL.into(),
            plist: path.display().to_string(),
        })
    } else {
        let system = uid() == "0";
        let path = if system {
            PathBuf::from("/etc/systemd/system").join(OLLAMA_UNIT)
        } else {
            user_home.join(".config/systemd/user").join(OLLAMA_UNIT)
        };
        std::fs::create_dir_all(path.parent().expect("parent"))?;
        std::fs::write(&path, ollama_unit(bin, system))?;
        let user: &[&str] = if system { &[] } else { &["--user"] };
        run_blocking(
            std::process::Command::new("systemctl")
                .args(user)
                .arg("daemon-reload"),
        )?;
        run_blocking(std::process::Command::new("systemctl").args(user).args([
            "enable",
            "--now",
            OLLAMA_UNIT,
        ]))?;
        run_blocking(
            std::process::Command::new("systemctl")
                .args(user)
                .args(["restart", OLLAMA_UNIT]),
        )?;
        Ok(Runtime::Systemd {
            unit: OLLAMA_UNIT.into(),
            user: !system,
        })
    }
}

/// Remove a launchd job / systemd unit Orbit installed (data stays).
pub(crate) fn uninstall_unit(runtime: &Runtime) -> Result<()> {
    match runtime {
        Runtime::Launchd { label, plist } => {
            let target = format!("gui/{}/{label}", uid());
            if launchd_loaded(&target) {
                run_blocking(std::process::Command::new("launchctl").args(["bootout", &target]))?;
            }
            if !plist.is_empty() && plist.contains("/Library/LaunchAgents/dev.orbit.") {
                let _ = std::fs::remove_file(plist);
            }
        }
        Runtime::Systemd { unit, user } => {
            let u: &[&str] = if *user { &["--user"] } else { &[] };
            let _ = run_blocking(
                std::process::Command::new("systemctl")
                    .args(u)
                    .args(["disable", "--now", unit]),
            );
            if unit.starts_with("orbit-") {
                let path = if *user {
                    home_dir()
                        .unwrap_or_default()
                        .join(".config/systemd/user")
                        .join(unit)
                } else {
                    PathBuf::from("/etc/systemd/system").join(unit)
                };
                let _ = std::fs::remove_file(path);
                let _ = run_blocking(
                    std::process::Command::new("systemctl")
                        .args(u)
                        .arg("daemon-reload"),
                );
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------- models

/// Download `model` if the runtime doesn't have it yet.
async fn ensure_model(run: &Run, step: &str, runtime: &str, model: &str) -> Result<()> {
    run.begin(step, "Checking…");
    let have = local_models(runtime).await?;
    if have.iter().any(|m| same_model(runtime, &m.id, model)) {
        run.rename(step, model.to_string());
        run.done(step, "Already downloaded");
        return Ok(());
    }
    run.rename(step, format!("Download {model}"));
    match runtime {
        "ollama" => pull_ollama(run, step, model).await?,
        _ => download_lmstudio(run, step, model).await?,
    }
    run.done(step, "Downloaded");
    Ok(())
}

fn same_model(runtime: &str, have: &str, want: &str) -> bool {
    if runtime == "ollama" {
        orbit_adapters::ollama::normalize_name(have) == orbit_adapters::ollama::normalize_name(want)
    } else {
        have.eq_ignore_ascii_case(want)
    }
}

#[derive(Debug, Clone, Serialize)]
struct LocalModel {
    id: String,
    title: String,
    size_bytes: u64,
    loaded: bool,
    format: String,
}

async fn local_models(runtime: &str) -> Result<Vec<LocalModel>> {
    let c = http(Duration::from_secs(10));
    let map =
        |e: reqwest::Error| OrbitError::unavailable(format!("{runtime} is not reachable: {e}"));
    if runtime == "ollama" {
        let tags: Value = c
            .get(format!("http://{OLLAMA_ADDR}/api/tags"))
            .send()
            .await
            .map_err(map)?
            .json()
            .await
            .map_err(map)?;
        let ps: Value = match c.get(format!("http://{OLLAMA_ADDR}/api/ps")).send().await {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => Value::Null,
        };
        Ok(orbit_adapters::ollama::parse_models(&tags, &ps)
            .into_iter()
            .map(|m| LocalModel {
                title: m.id.clone(),
                id: m.id,
                size_bytes: m.size_bytes,
                loaded: m.loaded,
                format: m.quantization,
            })
            .collect())
    } else {
        let v: Value = c
            .get(format!("{LMSTUDIO_URL}/api/v1/models"))
            .send()
            .await
            .map_err(map)?
            .json()
            .await
            .map_err(map)?;
        Ok(v["models"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|m| m["type"].as_str().unwrap_or("llm") != "embedding")
                    .map(|m| LocalModel {
                        id: m["key"].as_str().unwrap_or_default().to_string(),
                        title: m["display_name"]
                            .as_str()
                            .or(m["key"].as_str())
                            .unwrap_or_default()
                            .to_string(),
                        size_bytes: m["size_bytes"].as_u64().unwrap_or(0),
                        loaded: m["loaded_instances"]
                            .as_array()
                            .map(|l| !l.is_empty())
                            .unwrap_or(false),
                        format: m["format"].as_str().unwrap_or_default().to_uppercase(),
                    })
                    .filter(|m| !m.id.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }
}

async fn download_lmstudio(run: &Run, step: &str, model: &str) -> Result<()> {
    let c = http(Duration::from_secs(30));
    let map = |e: reqwest::Error| OrbitError::unavailable(format!("LM Studio: {e}"));
    let resp = c
        .post(format!("{LMSTUDIO_URL}/api/v1/models/download"))
        .json(&json!({ "model": model }))
        .send()
        .await
        .map_err(map)?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or_default();
    let error_of = |v: &Value| {
        v["error"]["message"]
            .as_str()
            .or(v["error"].as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    if !status.is_success() {
        // LM Studio sometimes answers "Download failed" while it keeps downloading
        // (e.g. a download of this model is already running): follow it on disk.
        return follow_lmstudio_download(run, step, model, 0, error_of(&v)).await;
    }
    match v["status"].as_str().unwrap_or("") {
        "already_downloaded" | "completed" => return Ok(()),
        "failed" => return follow_lmstudio_download(run, step, model, 0, error_of(&v)).await,
        _ => {}
    }
    let job = v["job_id"]
        .as_str()
        .ok_or_else(|| OrbitError::unavailable("LM Studio returned no download job"))?
        .to_string();
    let mut total = v["total_size_bytes"].as_u64().unwrap_or(0);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let s: Value = match c
            .get(format!(
                "{LMSTUDIO_URL}/api/v1/models/download/status/{job}"
            ))
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => continue,
        };
        total = s["total_size_bytes"].as_u64().unwrap_or(total);
        let done = s["downloaded_bytes"].as_u64().unwrap_or(0);
        match s["status"].as_str().unwrap_or("") {
            "completed" => return Ok(()),
            "failed" => {
                return follow_lmstudio_download(run, step, model, total, error_of(&s)).await
            }
            "paused" => run.progress(
                step,
                frac(done, total),
                format!("Paused at {}", of_bytes(done, total)),
            ),
            _ => {
                let rate = s["bytes_per_second"].as_f64().unwrap_or(0.0);
                let eta = if rate > 0.0 && total > done {
                    eta_text(((total - done) as f64 / rate) as u64)
                } else {
                    String::new()
                };
                run.progress(
                    step,
                    frac(done, total),
                    format!("{}{eta}", of_bytes(done, total)),
                );
            }
        }
    }
}

/// LM Studio's folder for `model` (`google/gemma-4-26b-a4b` →
/// `~/.lmstudio/models/lmstudio-community/gemma-4-26B-A4B-it-MLX-4bit`).
fn lmstudio_model_dirs(model: &str) -> Vec<PathBuf> {
    let Some(root) = home_dir().map(|h| h.join(".lmstudio/models")) else {
        return vec![];
    };
    let want = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let mut out = vec![];
    for publisher in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for dir in std::fs::read_dir(publisher.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if dir.path().is_dir()
                && dir
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&want)
            {
                out.push(dir.path());
            }
        }
    }
    out
}

/// Bytes on disk and (from a safetensors index) the expected total.
fn dir_progress(dirs: &[PathBuf]) -> (u64, u64) {
    let mut done = 0;
    let mut total = 0;
    for d in dirs {
        for f in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            done += f.metadata().map(|m| m.len()).unwrap_or(0);
            if name.ends_with(".index.json") {
                if let Ok(v) = std::fs::read(f.path())
                    .map(|b| serde_json::from_slice::<Value>(&b).unwrap_or_default())
                {
                    total += v["metadata"]["total_size"].as_u64().unwrap_or(0);
                }
            }
        }
    }
    (done, total)
}

/// Follow a download LM Studio runs on its own until the model is listed. Gives up when
/// nothing on disk grows for two minutes.
async fn follow_lmstudio_download(
    run: &Run,
    step: &str,
    model: &str,
    total_hint: u64,
    error: String,
) -> Result<()> {
    const STALL: Duration = Duration::from_secs(120);
    let reason = if error.is_empty() {
        String::new()
    } else {
        format!(": {error}")
    };
    let mut last = (0u64, Instant::now());
    loop {
        if local_models("lmstudio")
            .await
            .map(|m| m.iter().any(|x| same_model("lmstudio", &x.id, model)))
            .unwrap_or(false)
        {
            return Ok(());
        }
        let (done, total) = dir_progress(&lmstudio_model_dirs(model));
        let total = if total > 0 { total } else { total_hint };
        if done > last.0 {
            last = (done, Instant::now());
        }
        if last.1.elapsed() > STALL {
            return Err(OrbitError::unavailable(format!(
                "LM Studio stopped downloading {model}{reason}. Resume it in LM Studio's downloads, then try again."
            )));
        }
        if done > 0 {
            run.progress(
                step,
                frac(done, total).min(0.99),
                format!("{} (LM Studio is downloading)", of_bytes(done, total)),
            );
        } else {
            run.progress(step, 0.0, "Waiting for LM Studio…");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub(crate) fn frac(done: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        done as f64 / total as f64
    }
}

fn eta_text(secs: u64) -> String {
    match secs {
        0..=59 => " · under a minute left".into(),
        60..=3599 => format!(" · {} min left", secs.div_ceil(60)),
        _ => format!(" · {:.1} h left", secs as f64 / 3600.0),
    }
}

/// `POST /api/pull` (NDJSON progress per layer).
async fn pull_ollama(run: &Run, step: &str, model: &str) -> Result<()> {
    let c = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| OrbitError::internal(e.to_string()))?;
    let resp = c
        .post(format!("http://{OLLAMA_ADDR}/api/pull"))
        .json(&json!({ "model": model, "stream": true }))
        .send()
        .await
        .map_err(|e| OrbitError::unavailable(format!("Ollama: {e}")))?;
    if !resp.status().is_success() {
        let t = resp.text().await.unwrap_or_default();
        return Err(OrbitError::unavailable(format!(
            "Ollama can't pull {model}: {}",
            t.trim()
        )));
    }
    let mut layers: HashMap<String, (u64, u64)> = HashMap::new();
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    let started = Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| OrbitError::unavailable(format!("Ollama: {e}")))?;
        buf.extend_from_slice(&chunk);
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if let Some(e) = v["error"].as_str() {
                return Err(OrbitError::unavailable(format!(
                    "Ollama can't pull {model}: {e}"
                )));
            }
            let status = v["status"].as_str().unwrap_or("");
            if status == "success" {
                return Ok(());
            }
            if let (Some(d), Some(t)) = (v["digest"].as_str(), v["total"].as_u64()) {
                layers.insert(d.to_string(), (v["completed"].as_u64().unwrap_or(0), t));
            }
            let (done, total) = layers.values().fold((0, 0), |a, (d, t)| (a.0 + d, a.1 + t));
            let detail = if total > 0 {
                let secs = started.elapsed().as_secs_f64();
                let eta = if secs > 3.0 && done > 0 && total > done {
                    eta_text(((total - done) as f64 / (done as f64 / secs)) as u64)
                } else {
                    String::new()
                };
                format!("{}{eta}", of_bytes(done, total))
            } else {
                let mut s = status.to_string();
                if let Some(c) = s.get_mut(0..1) {
                    c.make_ascii_uppercase();
                }
                s
            };
            run.progress(step, frac(done, total), detail);
        }
    }
    Err(OrbitError::unavailable(format!(
        "Ollama stopped pulling {model} without finishing"
    )))
}

/// Suggested tier models per runtime.
fn suggestions(runtime: &str) -> Value {
    if runtime == "ollama" {
        json!([
            {"id": "gemma4", "title": "Gemma 4", "note": "Fast all-rounder, good quick model"},
            {"id": "qwen3.8", "title": "Qwen 3.8", "note": "Stronger reasoning for the work tier"},
            {"id": "gpt-oss:20b", "title": "gpt-oss 20B", "note": "OpenAI's open model, needs ~16 GB"},
        ])
    } else {
        json!([
            {"id": "google/gemma-4-26b-a4b", "title": "Gemma 4 26B A4B", "note": "Fast mixture-of-experts, good quick model"},
            {"id": "qwen/qwen3.8-27b", "title": "Qwen 3.8 27B", "note": "Stronger reasoning for the work tier"},
            {"id": "openai/gpt-oss-20b", "title": "gpt-oss 20B", "note": "OpenAI's open model"},
            {"id": "ibm/granite-4-micro", "title": "Granite 4 Micro", "note": "Tiny and quick, for small Macs"},
        ])
    }
}

/// `apps.models`: downloaded and suggested models of the Local AI runtime on this node.
async fn models(core: &Core, runtime: Option<String>) -> Value {
    let configured = core
        .config
        .snapshot()
        .adapters
        .get(LLM)
        .map(|a| a.kind.clone());
    let runtime = runtime
        .or(configured)
        .unwrap_or_else(|| default_runtime().to_string());
    match local_models(&runtime).await {
        Ok(m) => {
            json!({ "runtime": runtime, "reachable": true, "downloaded": m, "suggested": suggestions(&runtime) })
        }
        Err(e) => {
            json!({ "runtime": runtime, "reachable": false, "error": e.message, "downloaded": [], "suggested": suggestions(&runtime) })
        }
    }
}

// ---------------------------------------------------------------- remove

async fn remove(core: &Arc<Core>, app: &str) -> Result<Value> {
    if !matches!(
        app,
        MAIL | LLM | crate::apps_compose::PAPERLESS | crate::apps_compose::ZETTELROBBE
    ) {
        return Err(OrbitError::invalid(format!(
            "unknown app {app:?} (mail, llm, paperless, zettelrobbe)"
        )));
    }
    if let Some(j) = core.apps.running_for(app) {
        cancel(core, &j.id)?;
    }
    let cfg = core.config.snapshot();
    let spec = cfg.services.get(app).cloned();
    if let Some(s) = &spec {
        if s.node == core.node_name {
            let rt = s.runtime.clone();
            crate::apps_compose::down(&rt).await?;
            tokio::task::spawn_blocking(move || uninstall_unit(&rt))
                .await
                .map_err(|e| OrbitError::internal(e.to_string()))??;
        }
    }
    let mut ops = vec![];
    if spec.is_some() {
        ops.push(EditOp::Delete {
            path: path(&["services", app]),
        });
    }
    if cfg.adapters.contains_key(app) {
        ops.push(EditOp::Delete {
            path: path(&["adapters", app]),
        });
    }
    if !ops.is_empty() {
        edit(core, ops, format!("remove {}", app_title(app)))?;
    }
    Ok(json!({ "removed": app, "node": core.node_name }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_ids_and_defs() {
        assert_eq!(account_id("Jane.Doe@gmail.com"), "jane-doe-gmail");
        let (id, def, secrets) = account_def(&AccountInput {
            email: "jane@gmail.com".into(),
            password: "abcd efgh ijkl mnop".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(id, "jane-gmail");
        assert_eq!(def["provider"], "gmail");
        assert_eq!(def["auth"], "app_password");
        assert!(def.get("password").is_none(), "no secrets in the config");
        assert_eq!(secrets["mail_jane-gmail_password"], "abcdefghijklmnop");
        let imap = AccountInput {
            email: "me@example.org".into(),
            password: "pw".into(),
            ..Default::default()
        };
        assert!(account_def(&imap).is_err(), "needs a server");
        let (_, def, _) = account_def(&AccountInput {
            host: "imap.example.org".into(),
            port: Some(143),
            starttls: true,
            ..imap
        })
        .unwrap();
        assert_eq!(def["host"], "imap.example.org");
        assert_eq!(def["tls"], "starttls");
        assert_eq!(def["auth"], "password");
    }

    #[test]
    fn model_names_fit_runtimes() {
        assert!(fits_runtime("google/gemma-4-26b-a4b", "lmstudio"));
        assert!(!fits_runtime("gemma4", "lmstudio"));
        assert!(fits_runtime("gemma4", "ollama"));
        assert!(fits_runtime("hf.co/user/model:Q4", "ollama"));
        assert!(!fits_runtime("qwen/qwen3.8-27b", "ollama"));
        assert!(same_model("ollama", "gemma4:latest", "gemma4"));
        assert!(same_model(
            "lmstudio",
            "Google/Gemma-4-26b-a4b",
            "google/gemma-4-26b-a4b"
        ));
    }

    #[test]
    fn picks_downloaded_models() {
        let m = |id: &str, gb: u64| LocalModel {
            id: id.into(),
            title: id.into(),
            size_bytes: gb << 30,
            loaded: false,
            format: String::new(),
        };
        let have = vec![
            m("google/gemma-4-31b-qat", 18),
            m("qwen/qwen3.6-35b-a3b", 21),
            m("zai-org/glm-4.7-flash", 23),
            m("text-embedding-nomic-embed-text-v1.5", 0),
        ];
        assert!(
            is_moe("qwen/qwen3.6-35b-a3b")
                && is_moe("google/gemma-4-26b-a4b")
                && !is_moe("google/gemma-4-31b-qat")
        );
        let (q, w) = pick_downloaded(&have);
        assert_eq!(q.as_deref(), Some("qwen/qwen3.6-35b-a3b"));
        assert_eq!(w.as_deref(), Some("zai-org/glm-4.7-flash"));
        assert_eq!(pick_downloaded(&[]), (None, None));
    }

    #[test]
    fn job_progress() {
        let mut j = Job {
            steps: vec![
                Step {
                    state: State::Done,
                    ..Default::default()
                },
                Step {
                    state: State::Running,
                    progress: Some(0.5),
                    ..Default::default()
                },
                Step::default(),
                Step {
                    state: State::Skipped,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        j.recompute();
        assert!((j.progress - 0.625).abs() < 1e-9);
    }

    #[test]
    fn text_helpers() {
        assert_eq!(strip_ansi("\u{1b}[38;5;166mhi\u{1b}[0m"), "hi");
        assert_eq!(fmt_count(48210), "48,210");
        assert_eq!(of_bytes(7_400_000_000, 12_000_000_000), "7.4 of 12.0 GB");
        assert_eq!(of_bytes(500_000_000, 12_000_000_000), "500 MB of 12.0 GB");
        assert!(ollama_plist("/x/ollama", "/h")
            .contains("<string>/x/ollama</string><string>serve</string>"));
        assert!(ollama_unit("/x/ollama", false).contains("ExecStart=/x/ollama serve"));
    }
}
