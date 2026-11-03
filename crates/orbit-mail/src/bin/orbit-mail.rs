//! `orbit-mail`: Orbit's mail ingestion service.
//!
//! ```text
//! orbit-mail [serve] [--listen 127.0.0.1:7480] [--token-file F]   run the service (default)
//! orbit-mail reindex                                             rebuild the index from state.db + blobs
//! orbit-mail stats                                               counts and disk usage
//! ```
//!
//! Data lives in `--data-dir` (default `ORBIT_HOME/mail`). The API bearer token comes
//! from `ORBIT_MAIL_TOKEN`, `--token-file`, or the `mail_api_token` secret in
//! `ORBIT_HOME/secrets.toml` (written by `orbit mail setup`).

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use orbit_core::paths::{Paths, Secrets};
use orbit_mail::service::Service;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "orbit-mail",
    version,
    about = "Orbit mail service: IMAP sync, search and archive"
)]
struct Opt {
    /// ORBIT_HOME (default ~/.orbit).
    #[arg(long, global = true, env = "ORBIT_HOME")]
    home: Option<PathBuf>,
    /// Data directory (default ORBIT_HOME/mail).
    #[arg(long, global = true, env = "ORBIT_MAIL_DATA")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the service (default).
    Serve {
        #[arg(long, default_value = orbit_mail::DEFAULT_LISTEN, env = "ORBIT_MAIL_LISTEN")]
        listen: String,
        /// File holding the API bearer token.
        #[arg(long, env = "ORBIT_MAIL_TOKEN_FILE")]
        token_file: Option<PathBuf>,
        /// Allow listening on a non-loopback address.
        #[arg(long)]
        allow_remote: bool,
    },
    /// Rebuild the search index from state.db and the blob archive (stop the service first).
    Reindex,
    /// Message counts and disk usage.
    Stats,
}

fn token(paths: &Paths, file: Option<PathBuf>) -> Result<String> {
    if let Ok(t) = std::env::var("ORBIT_MAIL_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    if let Some(f) = file {
        let t = std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
        return Ok(t.trim().to_string());
    }
    let secrets = Secrets::load(&paths.secrets_toml())?;
    match secrets.get_or_env(orbit_mail::TOKEN_SECRET) {
        Some(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
        _ => bail!(
            "no API token: set ORBIT_MAIL_TOKEN, pass --token-file, or run `orbit mail setup` (secret `{}` in {})",
            orbit_mail::TOKEN_SECRET,
            paths.secrets_toml().display()
        ),
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ORBIT_LOG")
                .unwrap_or_else(|_| "info,tantivy=warn".into()),
        )
        .init();
    if let Err(e) = run(Opt::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(opt: Opt) -> Result<()> {
    let paths = match &opt.home {
        Some(h) => Paths::new(h),
        None => Paths::default_home(),
    };
    let data = opt
        .data_dir
        .clone()
        .unwrap_or_else(|| paths.home.join("mail"));
    match opt.cmd.unwrap_or(Cmd::Serve {
        listen: orbit_mail::DEFAULT_LISTEN.into(),
        token_file: None,
        allow_remote: false,
    }) {
        Cmd::Serve {
            listen,
            token_file,
            allow_remote,
        } => {
            let addr: std::net::SocketAddr = listen
                .parse()
                .with_context(|| format!("invalid --listen {listen}"))?;
            if !addr.ip().is_loopback() && !allow_remote {
                bail!("refusing to listen on {addr}: the API is meant for the local agent (pass --allow-remote to override)");
            }
            let token = token(&paths, token_file)?;
            let svc = Service::open(&data)?;
            svc.spawn_commit_loop();
            // Semantic search through the local agent's Local AI endpoint (ORBIT_MAIL_SEMANTIC=0 turns it off).
            if std::env::var("ORBIT_MAIL_SEMANTIC")
                .map(|v| v != "0")
                .unwrap_or(true)
            {
                let base = std::env::var("ORBIT_LLM_GATEWAY")
                    .unwrap_or_else(|_| orbit_mail::semantic::DEFAULT_GATEWAY.into());
                svc.enable_semantic(orbit_mail::semantic::Embedder::new(
                    &base,
                    orbit_mail::semantic::TokenSource::Secrets(paths.secrets_toml()),
                ));
            }
            let app = orbit_mail::api::router(svc.clone(), token);
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            tracing::info!(%addr, data = %data.display(), "orbit-mail listening; waiting for the mail adapter to push accounts");
            let shutdown = async {
                #[cfg(unix)]
                {
                    let mut term =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .expect("signal handler");
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                }
                #[cfg(not(unix))]
                let _ = tokio::signal::ctrl_c().await;
            };
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await?;
            tracing::info!("shutting down: committing the index");
            svc.shutdown().await;
        }
        Cmd::Reindex => {
            let svc = Service::open(&data)?;
            let t = std::time::Instant::now();
            let s = svc.clone();
            let n = tokio::task::spawn_blocking(move || s.reindex()).await??;
            println!(
                "reindexed {n} messages in {:.1}s",
                t.elapsed().as_secs_f64()
            );
        }
        Cmd::Stats => {
            let svc = Service::open_readonly(&data)?;
            println!("{}", serde_json::to_string_pretty(&svc.stats()?)?);
        }
    }
    Ok(())
}
