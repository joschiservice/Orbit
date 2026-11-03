//! Docker Compose apps (see [`crate::apps`]): Paperless-ngx and Zettelrobbe.
//!
//! Each app gets `ORBIT_HOME/apps/<app>/compose.yml` and a `.env` (mode 0600) with its
//! secrets, runs as compose project `orbit-<app>` and is registered as a `compose`
//! service. Ports are published on 127.0.0.1 and on this node's advertised address (the
//! tailnet), never on all interfaces.
//!
//! * `paperless`: Paperless-ngx (`webserver` + Redis `broker`, SQLite) on port 8000. The
//!   admin account from the install sheet is created on first start; Orbit then fetches
//!   an API token (`POST /api/token/`) into the `paperless_token` secret and registers
//!   the `paperless` adapter.
//! * `zettelrobbe`: AI tagging and OCR for Paperless-ngx on port 3000. Runs on the
//!   Paperless node; joins Orbit's Paperless network (`http://webserver:8000`) or uses
//!   the configured adapter's URL, gets the Paperless token, and uses Orbit's Local AI
//!   through the [`crate::llm_gateway`] (provider `custom`, model `quick`).

use crate::agent::Core;
use crate::apps::{edit, path, sh, start, wait_until, Job, Run};
use crate::llm_gateway;
use orbit_core::paths::Secrets;
use orbit_core::{AdapterConfig, Desired, EditOp, OrbitError, Result, Runtime, ServiceSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const PAPERLESS: &str = "paperless";
pub const ZETTELROBBE: &str = "zettelrobbe";
const PAPERLESS_PORT: u16 = 8000;
const ZETTELROBBE_PORT: u16 = 3000;
const PAPERLESS_IMAGES: &[&str] = &[
    "ghcr.io/paperless-ngx/paperless-ngx:latest",
    "docker.io/library/redis:8",
];
const ZETTELROBBE_IMAGES: &[&str] = &["docker.io/admonstrator/zettelrobbe:latest"];

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct PaperlessInput {
    /// Admin account created on first start (password stays in the node's `.env`).
    pub username: String,
    pub password: String,
    /// Tesseract languages, e.g. "deu+eng".
    pub ocr_language: String,
    /// IANA time zone, e.g. "Europe/Berlin".
    pub time_zone: String,
}

pub(crate) fn project(app: &str) -> String {
    format!("orbit-{app}")
}

fn app_dir(core: &Core, app: &str) -> PathBuf {
    core.paths.home.join("apps").join(app)
}

/// `.env` lines; values are single-quoted, so they must not contain `'` or newlines.
pub(crate) fn env_file(vars: &[(&str, String)]) -> Result<String> {
    let mut out = String::new();
    for (k, v) in vars {
        if v.contains('\'') || v.contains('\n') {
            return Err(OrbitError::invalid(format!(
                "{k} can't contain quotes or line breaks"
            )));
        }
        out.push_str(&format!("{k}='{v}'\n"));
    }
    Ok(out)
}

/// Port bindings: loopback plus the node's advertised IP (the tailnet), if it has one.
pub(crate) fn port_bindings(advertised_host: &str, port: u16) -> Vec<String> {
    let mut out = vec![format!("127.0.0.1:{port}:{port}")];
    if let Ok(ip) = advertised_host.parse::<std::net::IpAddr>() {
        if !ip.is_loopback() && !ip.is_unspecified() {
            out.push(match ip {
                std::net::IpAddr::V6(v6) => format!("[{v6}]:{port}:{port}"),
                v4 => format!("{v4}:{port}:{port}"),
            });
        }
    }
    out
}

fn yaml_list(items: &[String], indent: &str) -> String {
    items
        .iter()
        .map(|i| format!("{indent}- \"{i}\"\n"))
        .collect()
}

pub(crate) fn paperless_compose(ports: &[String]) -> String {
    format!(
        r#"# Written by Orbit (Apps → Paperless-ngx). Secrets are in .env next to this file.
name: orbit-paperless
services:
  broker:
    image: docker.io/library/redis:8
    restart: unless-stopped
    volumes:
      - redisdata:/data
  webserver:
    image: ghcr.io/paperless-ngx/paperless-ngx:latest
    restart: unless-stopped
    depends_on:
      - broker
    ports:
{ports}    volumes:
      - data:/usr/src/paperless/data
      - media:/usr/src/paperless/media
      - ./export:/usr/src/paperless/export
      - ./consume:/usr/src/paperless/consume
    env_file: .env
    environment:
      PAPERLESS_REDIS: redis://broker:6379
volumes:
  data:
  media:
  redisdata:
"#,
        ports = yaml_list(ports, "      ")
    )
}

pub(crate) fn zettelrobbe_compose(ports: &[String], join_paperless: bool) -> String {
    let (nets, decl) = if join_paperless {
        (
            "    networks:\n      - default\n      - paperless\n",
            "networks:\n  paperless:\n    external: true\n    name: orbit-paperless_default\n",
        )
    } else {
        ("", "")
    };
    format!(
        r#"# Written by Orbit (Apps → Zettelrobbe). Secrets are in .env next to this file.
name: orbit-zettelrobbe
services:
  zettelrobbe:
    image: docker.io/admonstrator/zettelrobbe:latest
    restart: unless-stopped
    ports:
{ports}    env_file: .env
    volumes:
      - data:/app/data
    extra_hosts:
      - "host.docker.internal:host-gateway"
{nets}{decl}volumes:
  data:
"#,
        ports = yaml_list(ports, "      ")
    )
}

/// Docker reachable and `docker compose` available.
async fn check_docker(run: &Run) -> Result<()> {
    run.begin("docker", "");
    let v = run.core.services.docker_version().await.map_err(|e| {
        OrbitError::unavailable(format!(
            "Docker isn't available on {}: {e:#}. Install Docker (Docker Desktop or OrbStack on a Mac) and try again.",
            run.core.node_name
        ))
    })?;
    sh("docker", &["compose", "version"], Duration::from_secs(15))
        .await
        .map_err(|_| {
            OrbitError::unavailable(
                "`docker compose` isn't available; install the Docker Compose plugin",
            )
        })?;
    run.done("docker", format!("Docker {v}"));
    Ok(())
}

fn write_files(run: &Run, app: &str, compose: &str, env: &str) -> Result<PathBuf> {
    run.begin("files", "");
    let dir = app_dir(&run.core, app);
    std::fs::create_dir_all(&dir)?;
    for sub in ["export", "consume"].iter().filter(|_| app == PAPERLESS) {
        std::fs::create_dir_all(dir.join(sub))?;
    }
    let file = dir.join("compose.yml");
    std::fs::write(&file, compose)?;
    crate::local_join::write_private(&dir.join(".env"), env.as_bytes())?;
    run.done("files", dir.display().to_string());
    Ok(file)
}

async fn pull(run: &Run, images: &[&str]) -> Result<()> {
    run.begin("pull", "");
    let n = images.len();
    for (i, image) in images.iter().enumerate() {
        let short = image.rsplit('/').next().unwrap_or(image).to_string();
        run.core
            .services
            .pull_image(image, |done, total| {
                let f = if total > 0 {
                    done as f64 / total as f64
                } else {
                    0.0
                };
                run.progress(
                    "pull",
                    (i as f64 + f) / n as f64,
                    format!("{short}: {}", crate::apps::of_bytes(done, total)),
                );
            })
            .await
            .map_err(|e| OrbitError::unavailable(format!("pulling {image}: {e:#}")))?;
    }
    run.done(
        "pull",
        format!("{n} image{}", if n == 1 { "" } else { "s" }),
    );
    Ok(())
}

async fn up(run: &Run, file: &Path, project: &str) -> Result<()> {
    run.begin("start", "");
    let f = file.display().to_string();
    sh(
        "docker",
        &[
            "compose",
            "-p",
            project,
            "-f",
            &f,
            "up",
            "-d",
            "--remove-orphans",
        ],
        Duration::from_secs(900),
    )
    .await?;
    run.done("start", format!("Compose project {project}"));
    Ok(())
}

/// Wait until `url` answers with anything below 500 (apps answer 401/302 before login).
async fn wait_http(run: &Run, step: &str, url: &str, timeout: Duration, what: &str) -> Result<()> {
    run.begin(step, "Waiting for the first start…");
    let client = crate::apps::http(Duration::from_secs(5));
    let ok = wait_until(timeout, || {
        let c = client.clone();
        async move { matches!(c.get(url).send().await, Ok(r) if r.status().as_u16() < 500) }
    })
    .await;
    if !ok {
        return Err(OrbitError::unavailable(format!(
            "{what} didn't answer on {url} within {} min; see its logs",
            timeout.as_secs() / 60
        )));
    }
    run.done(step, format!("Answering on {url}"));
    Ok(())
}

/// Service for compose app `app` (`main` = its main compose service), with `(description, icon)`.
fn compose_spec(
    core: &Core,
    app: &str,
    file: &Path,
    main: &str,
    port: u16,
    adapter: &str,
    (description, icon): (&str, &str),
) -> ServiceSpec {
    ServiceSpec {
        name: app.into(),
        node: core.node_name.clone(),
        runtime: Runtime::Compose {
            file: file.display().to_string(),
            project: project(app),
            main: main.into(),
        },
        desired: Desired::Running,
        web_ui: format!("http://{{host}}:{port}"),
        adapter: adapter.into(),
        health_url: String::new(),
        description: description.into(),
        icon: icon.into(),
    }
}

/// Tesseract languages in the Paperless-ngx image; others go to `PAPERLESS_OCR_LANGUAGES`.
const PAPERLESS_BUILTIN_OCR: &[&str] = &["eng", "deu", "fra", "ita", "spa"];

/// `deu+eng` (also `deu, eng` or `deu eng`) → `["deu", "eng"]`; empty → `["eng"]`.
fn ocr_languages(s: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for code in s
        .split(['+', ',', ' '])
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        if !code.chars().all(|c| c.is_ascii_lowercase() || c == '_') || code.len() > 12 {
            return Err(OrbitError::invalid(format!(
                "{code:?} is not a Tesseract language code (like deu or chi_sim)"
            )));
        }
        if !out.iter().any(|c| c == code) {
            out.push(code.to_string());
        }
    }
    if out.is_empty() {
        out.push("eng".into());
    }
    Ok(out)
}

fn host_time_zone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        if !tz.is_empty() {
            return tz;
        }
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            p.to_string_lossy()
                .split("zoneinfo/")
                .nth(1)
                .map(String::from)
        })
        .unwrap_or_else(|| "UTC".into())
}

fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

// ---------------------------------------------------------------- Paperless-ngx

pub(crate) fn install_paperless(core: &Arc<Core>, p: PaperlessInput) -> Result<Job> {
    if core
        .config
        .snapshot()
        .adapters
        .values()
        .any(|a| a.kind == "paperless")
    {
        return Err(OrbitError::invalid(
            "Paperless-ngx is already set up in this Orbit",
        ));
    }
    let username = if p.username.trim().is_empty() {
        "admin".to_string()
    } else {
        p.username.trim().to_string()
    };
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-@+".contains(c))
    {
        return Err(OrbitError::invalid(
            "the user name may only use letters, digits and . _ - @ +",
        ));
    }
    if p.password.chars().count() < 8 {
        return Err(OrbitError::invalid(
            "choose a password with at least 8 characters",
        ));
    }
    let tz = if p.time_zone.trim().is_empty() {
        host_time_zone()
    } else {
        p.time_zone.trim().to_string()
    };
    let ocr = ocr_languages(&p.ocr_language)?;
    let host = core.host();
    let mut vars = vec![
        ("PAPERLESS_SECRET_KEY", random_hex(32)),
        ("PAPERLESS_ADMIN_USER", username.clone()),
        ("PAPERLESS_ADMIN_PASSWORD", p.password.clone()),
        ("PAPERLESS_TIME_ZONE", tz),
        ("PAPERLESS_OCR_LANGUAGE", ocr.join("+")),
    ];
    // The image ships only a few languages; the rest are installed when the container starts.
    let extra: Vec<String> = ocr
        .iter()
        .filter(|l| !PAPERLESS_BUILTIN_OCR.contains(&l.as_str()))
        .map(|l| l.replace('_', "-"))
        .collect();
    if !extra.is_empty() {
        vars.push(("PAPERLESS_OCR_LANGUAGES", extra.join(" ")));
    }
    if !host.is_empty() {
        vars.push(("PAPERLESS_URL", format!("http://{host}:{PAPERLESS_PORT}")));
        vars.push(("PAPERLESS_CSRF_TRUSTED_ORIGINS", format!("http://{host}:{PAPERLESS_PORT},http://127.0.0.1:{PAPERLESS_PORT},http://localhost:{PAPERLESS_PORT}")));
    }
    if cfg!(target_os = "linux") {
        vars.push(("USERMAP_UID", crate::apps::uid_string()));
    }
    let env = env_file(&vars)?;
    let compose = paperless_compose(&port_bindings(&host, PAPERLESS_PORT));
    let steps = vec![
        ("docker", "Check Docker".to_string()),
        ("files", "Write compose file".to_string()),
        ("pull", "Pull images".to_string()),
        ("start", "Start containers".to_string()),
        ("health", "Wait for Paperless-ngx".to_string()),
        ("token", "Create an API token".to_string()),
        ("register", "Register Paperless-ngx".to_string()),
    ];
    start(
        core,
        PAPERLESS,
        "Installing Paperless-ngx".into(),
        steps,
        move |run| async move {
            check_docker(&run).await?;
            let file = write_files(&run, PAPERLESS, &compose, &env)?;
            pull(&run, PAPERLESS_IMAGES).await?;
            up(&run, &file, &project(PAPERLESS)).await?;
            let base = format!("http://127.0.0.1:{PAPERLESS_PORT}");
            wait_http(
                &run,
                "health",
                &format!("{base}/api/"),
                Duration::from_secs(600),
                "Paperless-ngx",
            )
            .await?;

            run.begin("token", "");
            let token = fetch_paperless_token(&base, &username, &p.password).await?;
            let core = run.core.clone();
            let path_s = core.paths.secrets_toml();
            let mut secrets = Secrets::load(&path_s)?;
            secrets.insert("paperless_token", token);
            secrets.save(&path_s)?;
            run.done("token", "Stored as secret `paperless_token`");

            run.begin("register", "");
            let spec = compose_spec(
                &core,
                PAPERLESS,
                &file,
                "webserver",
                PAPERLESS_PORT,
                PAPERLESS,
                ("Paperless-ngx document archive", "doc.text.magnifyingglass"),
            );
            let mut settings = json!({ "base_url": base, "token_secret": "paperless_token" });
            if !host.is_empty() {
                settings["public_url"] = json!(format!("http://{host}:{PAPERLESS_PORT}"));
            }
            let ac = AdapterConfig {
                kind: "paperless".into(),
                service: PAPERLESS.into(),
                node: core.node_name.clone(),
                settings,
            };
            edit(
                &core,
                vec![
                    EditOp::Set {
                        path: path(&["services", PAPERLESS]),
                        value: serde_json::to_value(&spec)?,
                    },
                    EditOp::Set {
                        path: path(&["adapters", PAPERLESS]),
                        value: serde_json::to_value(&ac)?,
                    },
                ],
                format!("install Paperless-ngx on {}", core.node_name),
            )?;
            run.done("register", "Service and adapter `paperless`");
            Ok(format!(
                "Sign in at http://{}:{PAPERLESS_PORT} as {username}",
                if host.is_empty() { "127.0.0.1" } else { &host }
            ))
        },
    )
}

/// `POST /api/token/` (retried: the admin account is created while the server starts).
async fn fetch_paperless_token(base: &str, user: &str, password: &str) -> Result<String> {
    let c = crate::apps::http(Duration::from_secs(20));
    let mut last = String::new();
    for _ in 0..30 {
        match c
            .post(format!("{base}/api/token/"))
            .json(&json!({ "username": user, "password": password }))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().await.unwrap_or_default();
                if let Some(t) = v["token"].as_str().filter(|t| !t.is_empty()) {
                    return Ok(t.to_string());
                }
                last = "no token in the response".into();
            }
            Ok(r) => {
                last = format!(
                    "{} {}",
                    r.status(),
                    r.text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            }
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    Err(OrbitError::unavailable(format!(
        "Paperless-ngx didn't issue an API token: {last}"
    )))
}

// ---------------------------------------------------------------- Zettelrobbe

pub(crate) fn install_zettelrobbe(core: &Arc<Core>) -> Result<Job> {
    let cfg = core.config.snapshot();
    let pac = cfg
        .adapters
        .values()
        .find(|a| a.kind == "paperless")
        .cloned()
        .ok_or_else(|| {
            OrbitError::not_found("Zettelrobbe needs Paperless-ngx: install it first")
        })?;
    let paperless_node = if pac.node.is_empty() {
        cfg.services
            .get(&pac.service)
            .map(|s| s.node.clone())
            .unwrap_or_default()
    } else {
        pac.node.clone()
    };
    if paperless_node != core.node_name {
        return Err(OrbitError::invalid(format!(
            "Zettelrobbe runs next to Paperless-ngx, on {paperless_node}"
        )));
    }
    let token_secret = pac.settings["token_secret"]
        .as_str()
        .unwrap_or("paperless_token")
        .to_string();
    let secrets = Secrets::load(&core.paths.secrets_toml())?;
    let paperless_token = secrets.get_or_env(&token_secret).ok_or_else(|| {
        OrbitError::not_found(format!(
            "no Paperless API token on {} (secret `{token_secret}`)",
            core.node_name
        ))
    })?;
    // Orbit's Paperless: share its compose network. Otherwise reach the adapter's URL
    // from inside the container.
    let orbit_paperless = matches!(
        cfg.services.get(&pac.service).map(|s| &s.runtime),
        Some(Runtime::Compose { project, .. }) if project == &project_name(PAPERLESS)
    );
    let paperless_url = if orbit_paperless {
        format!("http://webserver:{PAPERLESS_PORT}")
    } else {
        container_url(
            pac.settings["base_url"]
                .as_str()
                .unwrap_or("http://127.0.0.1:8000"),
        )
    };
    let mut vars = vec![
        ("PAPERLESS_API_URL", paperless_url),
        ("PAPERLESS_API_TOKEN", paperless_token),
        // Plain HTTP on the tailnet; the setup page is only reachable there.
        ("COOKIE_SECURE_MODE", "never".into()),
        ("ALLOW_REMOTE_SETUP", "yes".into()),
    ];
    let local_ai = cfg
        .adapters
        .values()
        .any(|a| a.kind == "lmstudio" || a.kind == "ollama");
    if local_ai {
        let token = llm_gateway::ensure_token(&core.paths)
            .map_err(|e| OrbitError::internal(format!("{e:#}")))?;
        vars.extend([
            ("AI_PROVIDER", "custom".to_string()),
            (
                "CUSTOM_BASE_URL",
                format!("http://host.docker.internal:{}/v1", llm_gateway::PORT),
            ),
            ("CUSTOM_API_KEY", token),
            ("CUSTOM_MODEL", "quick".into()),
        ]);
    }
    let env = env_file(&vars)?;
    let host = core.host();
    let compose = zettelrobbe_compose(&port_bindings(&host, ZETTELROBBE_PORT), orbit_paperless);
    let steps = vec![
        ("docker", "Check Docker".to_string()),
        ("files", "Write compose file".to_string()),
        ("pull", "Pull image".to_string()),
        ("start", "Start container".to_string()),
        ("health", "Wait for Zettelrobbe".to_string()),
        ("register", "Register Zettelrobbe".to_string()),
    ];
    start(
        core,
        ZETTELROBBE,
        "Installing Zettelrobbe".into(),
        steps,
        move |run| async move {
            check_docker(&run).await?;
            let file = write_files(&run, ZETTELROBBE, &compose, &env)?;
            pull(&run, ZETTELROBBE_IMAGES).await?;
            up(&run, &file, &project(ZETTELROBBE)).await?;
            wait_http(
                &run,
                "health",
                &format!("http://127.0.0.1:{ZETTELROBBE_PORT}/"),
                Duration::from_secs(240),
                "Zettelrobbe",
            )
            .await?;
            run.begin("register", "");
            let core = run.core.clone();
            let spec = compose_spec(
                &core,
                ZETTELROBBE,
                &file,
                "zettelrobbe",
                ZETTELROBBE_PORT,
                "",
                (
                    "Zettelrobbe: AI tagging and OCR for Paperless-ngx",
                    "wand.and.stars",
                ),
            );
            edit(
                &core,
                vec![EditOp::Set {
                    path: path(&["services", ZETTELROBBE]),
                    value: serde_json::to_value(&spec)?,
                }],
                format!("install Zettelrobbe on {}", core.node_name),
            )?;
            run.done("register", "Service `zettelrobbe`");
            let at = format!(
                "http://{}:{ZETTELROBBE_PORT}",
                if host.is_empty() { "127.0.0.1" } else { &host }
            );
            Ok(if local_ai {
                format!(
                    "Finish the setup at {at}. Paperless-ngx and Local AI are already connected."
                )
            } else {
                format!("Finish the setup at {at} and choose an AI provider there (Local AI isn't installed).")
            })
        },
    )
}

fn project_name(app: &str) -> String {
    project(app)
}

/// A URL the agent uses (127.0.0.1) as seen from a container.
pub(crate) fn container_url(url: &str) -> String {
    url.replace("://127.0.0.1", "://host.docker.internal")
        .replace("://localhost", "://host.docker.internal")
}

/// `docker compose down` for an Orbit compose app (volumes stay).
pub(crate) async fn down(runtime: &Runtime) -> Result<()> {
    if let Runtime::Compose { file, project, .. } = runtime {
        if project.starts_with("orbit-") {
            sh(
                "docker",
                &["compose", "-p", project, "-f", file, "down"],
                Duration::from_secs(180),
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_language_lists() {
        assert_eq!(ocr_languages("deu+eng").unwrap(), ["deu", "eng"]);
        assert_eq!(
            ocr_languages(" chi_sim, deu eng+deu").unwrap(),
            ["chi_sim", "deu", "eng"]
        );
        assert_eq!(ocr_languages("").unwrap(), ["eng"]);
        assert!(ocr_languages("deu;rm -rf").is_err());
        assert!(ocr_languages("DEU").is_err());
    }

    #[test]
    fn compose_files() {
        let ports = port_bindings("100.64.0.2", 8000);
        assert_eq!(ports, vec!["127.0.0.1:8000:8000", "100.64.0.2:8000:8000"]);
        assert_eq!(
            port_bindings("127.0.0.1", 3000),
            vec!["127.0.0.1:3000:3000"]
        );
        assert_eq!(
            port_bindings("mac.tailnet.ts.net", 3000),
            vec!["127.0.0.1:3000:3000"]
        );
        let p = paperless_compose(&ports);
        assert!(p.contains("name: orbit-paperless"));
        assert!(p.contains("      - \"100.64.0.2:8000:8000\"\n"));
        assert!(p.contains("PAPERLESS_REDIS: redis://broker:6379"));
        assert!(!p.contains("0.0.0.0"));
        let z = zettelrobbe_compose(&port_bindings("", 3000), true);
        assert!(z.contains("name: orbit-paperless_default"));
        assert!(z.contains("host.docker.internal:host-gateway"));
        assert!(!zettelrobbe_compose(&[], false).contains("networks:"));
    }

    #[test]
    fn env_files_quote_and_reject() {
        assert_eq!(env_file(&[("A", "x y$z".into())]).unwrap(), "A='x y$z'\n");
        assert!(env_file(&[("A", "it's".into())]).is_err());
        assert_eq!(
            container_url("http://127.0.0.1:8000"),
            "http://host.docker.internal:8000"
        );
    }
}
