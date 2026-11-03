//! `orbit mail …`: set up orbit-mail on a node, add/remove accounts, status, search, sync.

use crate::conn::Cli;
use crate::fmt::{pretty, s, table};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use orbit_core::{AdapterConfig, Caller, Desired, EditOp, Runtime, ServiceSpec};
use orbit_mail::account::{
    id_from_email, valid_id, AccountSpec, AuthKind, Mode, OAuthCreds, Provider, TlsMode,
};
use orbit_mail::imap::{self, Creds};
use serde_json::{json, Value};
use std::io::BufRead;
use std::time::Duration;

pub const SERVICE: &str = "mail";
pub const ADAPTER: &str = "mail";

#[derive(Subcommand)]
pub enum MailCmd {
    /// Install orbit-mail on a node (default: this one; use the global --node to pick
    /// another) and register the `mail` service and adapter.
    Setup {
        /// Path to the orbit-mail binary on that node (default: next to orbit-agent).
        #[arg(long)]
        bin: Option<String>,
        /// API listen address on that node.
        #[arg(long, default_value = orbit_mail::DEFAULT_LISTEN)]
        listen: String,
        /// Only print the unit file the node would install.
        #[arg(long)]
        print: bool,
    },
    /// Add or remove mail accounts.
    Account {
        #[command(subcommand)]
        cmd: AccountCmd,
    },
    /// Account status: state, backfill progress, counts, errors.
    Accounts,
    /// Search mail: orbit mail search 'from:landlord heating'
    Search {
        query: Vec<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u64,
    },
    /// Check for new mail now (one account or all).
    Sync { account: Option<String> },
}

#[derive(Subcommand)]
pub enum AccountCmd {
    /// Add (or replace) an account. The login is checked before anything is saved.
    Add(Box<AccountAdd>),
    /// Remove an account (its archived mail stays on disk until you delete ORBIT_HOME/mail).
    Rm { id: String },
}

#[derive(Args)]
pub struct AccountAdd {
    email: String,
    /// Account id (default: derived from the address, e.g. jane-doe-gmail).
    #[arg(long)]
    id: Option<String>,
    /// Gmail (the default for @gmail.com / @googlemail.com addresses).
    #[arg(long)]
    gmail: bool,
    /// Generic IMAP server: HOST[:PORT] (port defaults to 993, or 143 with --starttls).
    #[arg(long, value_name = "HOST:PORT")]
    imap: Option<String>,
    /// Use STARTTLS instead of implicit TLS.
    #[arg(long)]
    starttls: bool,
    /// No TLS at all (local test servers on 127.0.0.1 only).
    #[arg(long, hide = true)]
    no_tls: bool,
    /// Gmail app password (default for Gmail; needs 2-Step Verification).
    #[arg(long)]
    app_password: bool,
    /// Gmail OAuth 2.0 with your own Google Cloud "Desktop app" client.
    #[arg(long)]
    oauth: bool,
    /// OAuth client id (optional when --client-secret-file is the downloaded client JSON).
    #[arg(long)]
    client_id: Option<String>,
    /// OAuth client secret: the client JSON from the Google Cloud console, or a file
    /// containing only the secret.
    #[arg(long)]
    client_secret_file: Option<String>,
    /// Plain IMAP password (generic providers).
    #[arg(long)]
    password: bool,
    /// Read the password from stdin instead of a hidden prompt.
    #[arg(long)]
    password_stdin: bool,
    /// full (download and index everything) or light (headers + snippet for recent mail).
    #[arg(long, default_value = "full")]
    mode: String,
    /// Light mode: days kept locally (default 90).
    #[arg(long)]
    light_days: Option<u32>,
    /// Generic IMAP: folders to sync (default INBOX + the Sent folder).
    #[arg(long, value_delimiter = ',')]
    folders: Vec<String>,
    /// IMAP login name if it differs from the address.
    #[arg(long)]
    username: Option<String>,
    /// Daily download cap for the initial backfill in MB (default 1024).
    #[arg(long)]
    max_download_mb_per_day: Option<u64>,
    /// Save without testing the login.
    #[arg(long)]
    skip_check: bool,
    /// OAuth token endpoint override (testing).
    #[arg(long, hide = true)]
    oauth_token_url: Option<String>,
}

async fn invoke(cli: &Cli, intent: &str, input: Value) -> Result<Value> {
    Ok(cli
        .target()
        .await?
        .invoke_intent(
            intent,
            &input,
            &Caller::User {
                device: cli.device_id(),
            },
            None,
        )
        .await?)
}

/// The node that runs the mail adapter (and orbit-mail).
fn mail_node(cfg: &orbit_core::OrbitConfig) -> Result<String> {
    let ac = cfg.adapters.get(ADAPTER).ok_or_else(|| {
        anyhow!("no mail adapter configured: run `orbit mail setup [--node <node>]` first")
    })?;
    if !ac.node.is_empty() {
        return Ok(ac.node.clone());
    }
    cfg.services
        .get(&ac.service)
        .map(|s| s.node.clone())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow!("the mail adapter has no node"))
}

pub async fn run(cli: &Cli, cmd: MailCmd, json_out: bool) -> Result<()> {
    match cmd {
        MailCmd::Setup { bin, listen, print } => setup(cli, bin, listen, print, json_out).await,
        MailCmd::Account {
            cmd: AccountCmd::Add(a),
        } => account_add(cli, *a).await,
        MailCmd::Account {
            cmd: AccountCmd::Rm { id },
        } => account_rm(cli, &id).await,
        MailCmd::Accounts => accounts(cli, json_out).await,
        MailCmd::Search {
            query,
            account,
            limit,
        } => search(cli, &query.join(" "), account, limit, json_out).await,
        MailCmd::Sync { account } => {
            let input = match account {
                Some(a) => json!({ "account": a }),
                None => json!({}),
            };
            let r = invoke(cli, "mail.sync", input).await?;
            println!("sync requested for {} account(s)", r["requested"]);
            Ok(())
        }
    }
}

async fn setup(
    cli: &Cli,
    bin: Option<String>,
    listen: String,
    print: bool,
    json_out: bool,
) -> Result<()> {
    let node = cli
        .node
        .clone()
        .unwrap_or_else(|| cli.settings.node_name.clone());
    let conn = cli.node_conn(&node).await?;
    let r = conn
        .rpc(
            "mail.setup",
            json!({ "bin": bin, "listen": listen, "print": print }),
        )
        .await?;
    if print {
        print!("{}", s(&r["unit"]));
        return Ok(());
    }
    if json_out {
        pretty(&r);
    }
    let runtime: Runtime =
        serde_json::from_value(r["runtime"].clone()).context("mail.setup returned no runtime")?;
    let cfg = cli.config().await?;
    let accounts = cfg
        .adapters
        .get(ADAPTER)
        .and_then(|a| a.settings.get("accounts").cloned())
        .unwrap_or_else(|| json!([]));
    let spec = ServiceSpec {
        name: SERVICE.into(),
        node: node.clone(),
        runtime,
        desired: Desired::Running,
        web_ui: String::new(),
        adapter: ADAPTER.into(),
        health_url: format!("http://{listen}/v1/health"),
        description: "Orbit mail: IMAP sync, search and archive".into(),
        icon: "envelope".into(),
    };
    let ac = AdapterConfig {
        kind: "mail".into(),
        service: SERVICE.into(),
        node: node.clone(),
        settings: json!({ "base_url": format!("http://{listen}"), "token_secret": orbit_mail::TOKEN_SECRET, "accounts": accounts }),
    };
    crate::edit(
        cli,
        vec![
            EditOp::Set {
                path: vec!["services".into(), SERVICE.into()],
                value: serde_json::to_value(&spec)?,
            },
            EditOp::Set {
                path: vec!["adapters".into(), ADAPTER.into()],
                value: serde_json::to_value(&ac)?,
            },
        ],
        format!("mail service on {node}"),
    )
    .await?;
    println!(
        "orbit-mail installed on {node} ({}) and started: {}",
        spec.runtime.kind(),
        s(&r["unit_path"])
    );
    println!(
        "  binary {} · API http://{listen} · token in secret `{}` on {node}{}",
        s(&r["bin"]),
        s(&r["token_secret"]),
        if r["token_created"] == true {
            " (new)"
        } else {
            ""
        }
    );
    println!("  logs: {}  (or `orbit logs mail`)", s(&r["logs"]));
    println!("registered service `mail` and adapter `mail` on {node}. Next: orbit mail account add you@gmail.com");
    Ok(())
}

fn read_password(stdin: bool, prompt: &str) -> Result<String> {
    let pw = if stdin {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("reading the password from stdin")?;
        line.trim_end_matches(['\r', '\n']).to_string()
    } else {
        rpassword::prompt_password(prompt)
            .context("reading the password (no TTY? use --password-stdin)")?
    };
    if pw.is_empty() {
        bail!("empty password");
    }
    Ok(pw)
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn is_gmail_address(email: &str) -> bool {
    let d = email.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
    d == "gmail.com" || d == "googlemail.com"
}

async fn account_add(cli: &Cli, a: AccountAdd) -> Result<()> {
    let email = a.email.trim().to_string();
    if !email.contains('@') {
        bail!("{email:?} is not an email address");
    }
    let cfg = cli.config().await?;
    let node = mail_node(&cfg)?;
    let gmail =
        a.gmail || (a.imap.is_none() && (is_gmail_address(&email) || a.app_password || a.oauth));
    if !gmail && a.imap.is_none() {
        bail!(
            "{email} is not a Gmail address: pass --gmail (Google Workspace) or --imap HOST[:PORT]"
        );
    }
    if a.oauth && !gmail {
        bail!("--oauth is only supported for Gmail; use --password for generic IMAP");
    }
    let id = a.id.clone().unwrap_or_else(|| id_from_email(&email));
    if !valid_id(&id) {
        bail!("invalid account id {id:?}: use 1-40 of a-z 0-9 _ -");
    }
    let mode = match a.mode.as_str() {
        "full" => Mode::Full,
        "light" => Mode::Light,
        m => bail!("--mode must be full or light, not {m}"),
    };
    let tls = if a.no_tls {
        TlsMode::None
    } else if a.starttls {
        TlsMode::Starttls
    } else {
        TlsMode::Tls
    };
    let (host, port) = match &a.imap {
        Some(hp) => match hp.rsplit_once(':') {
            Some((h, p)) => (
                Some(h.to_string()),
                Some(
                    p.parse::<u16>()
                        .with_context(|| format!("bad port in {hp}"))?,
                ),
            ),
            None => (Some(hp.clone()), None),
        },
        None => (None, None),
    };
    let auth = if a.oauth {
        AuthKind::Oauth
    } else if gmail && !a.password {
        AuthKind::AppPassword
    } else {
        AuthKind::Password
    };
    let mut spec = AccountSpec {
        id: id.clone(),
        email: email.clone(),
        provider: if gmail {
            Provider::Gmail
        } else {
            Provider::Imap
        },
        host,
        port,
        tls: Some(tls),
        auth,
        mode,
        light_days: a.light_days,
        folders: (!a.folders.is_empty()).then(|| a.folders.clone()),
        username: a.username.clone(),
        max_download_mb_per_day: a.max_download_mb_per_day,
        ..Default::default()
    };

    // Credentials (never from argv).
    let mut secrets = serde_json::Map::new();
    let creds = match auth {
        AuthKind::Oauth => {
            let (file_id, client_secret) = match &a.client_secret_file {
                Some(f) => orbit_mail::oauth::parse_client_file(
                    &std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?,
                ),
                None => (None, String::new()),
            };
            let client_id = a.client_id.clone().or(file_id).ok_or_else(|| {
                anyhow!("--oauth needs --client-id (or the client JSON as --client-secret-file)")
            })?;
            let token_url = a.oauth_token_url.clone().unwrap_or_default();
            eprintln!("Opening Google's consent page. If no browser opens, visit this URL:");
            let t = orbit_mail::oauth::installed_app_flow(&client_id, &client_secret, &email, &token_url, Duration::from_secs(300), |u| {
                eprintln!("\n  {u}\n");
                eprintln!("(An \"unverified app\" warning is expected for your own client: Advanced → Go to … (unsafe).)");
                open_browser(u);
            })
            .await?;
            secrets.insert(
                format!("mail_{id}_oauth_refresh"),
                json!(t.refresh_token.clone().unwrap_or_default()),
            );
            secrets.insert(
                format!("mail_{id}_oauth_client_secret"),
                json!(client_secret),
            );
            spec.oauth = Some(OAuthCreds {
                client_id: client_id.clone(),
                client_secret,
                refresh_token: t.refresh_token.unwrap_or_default(),
                token_url,
            });
            Creds::AccessToken(t.access_token)
        }
        AuthKind::AppPassword | AuthKind::Password => {
            let what = if auth == AuthKind::AppPassword {
                "Gmail app password"
            } else {
                "IMAP password"
            };
            let mut pw = read_password(a.password_stdin, &format!("{what} for {email}: "))?;
            if auth == AuthKind::AppPassword {
                // Google shows app passwords as "abcd efgh ijkl mnop"; the spaces are not part of it.
                pw.retain(|c| !c.is_whitespace());
                if pw.len() != 16 {
                    eprintln!(
                        "note: Gmail app passwords have 16 letters; this one has {}",
                        pw.len()
                    );
                }
            }
            secrets.insert(format!("mail_{id}_password"), json!(pw.clone()));
            spec.password = Some(pw.clone());
            Creds::Password(pw)
        }
    };
    spec.validate().map_err(|e| anyhow!(e))?;

    if a.skip_check {
        eprintln!("skipping the login check (--skip-check)");
    } else {
        eprint!("checking the login at {}:{} … ", spec.host(), spec.port());
        let rep = imap::check_login(&spec, &creds).await.map_err(|e| {
            eprintln!("failed");
            anyhow!("{e}")
        })?;
        eprintln!("ok ({} folders)", rep.folders.len());
        if gmail {
            match &rep.all_mail {
                Some(f) => eprintln!("  All Mail folder: {f}"),
                None => bail!("logged in, but Gmail's All Mail folder is not visible over IMAP: Gmail settings → Labels → \"All Mail\" → Show in IMAP"),
            }
        } else if let Some(sent) = &rep.sent {
            eprintln!("  Sent folder: {sent}");
        }
    }

    // Secrets go to the node that runs orbit-mail; the definition into the config.
    let conn = cli
        .node_conn(&node)
        .await
        .with_context(|| format!("storing the credentials needs the mail node {node} online"))?;
    conn.rpc("mail.set_secrets", json!({ "secrets": secrets }))
        .await?;
    let mut def = json!({
        "id": id, "email": email, "provider": if gmail { "gmail" } else { "imap" },
        "auth": match auth { AuthKind::Oauth => "oauth", AuthKind::AppPassword => "app_password", AuthKind::Password => "password" },
        "mode": mode.as_str(),
    });
    let o = def.as_object_mut().expect("object");
    if let Some(h) = &spec.host {
        o.insert("host".into(), json!(h));
    }
    if let Some(p) = spec.port {
        o.insert("port".into(), json!(p));
    }
    if tls != TlsMode::Tls {
        o.insert(
            "tls".into(),
            json!(if tls == TlsMode::Starttls {
                "starttls"
            } else {
                "none"
            }),
        );
    }
    if let Some(d) = spec.light_days {
        o.insert("light_days".into(), json!(d));
    }
    if let Some(f) = &spec.folders {
        o.insert("folders".into(), json!(f));
    }
    if let Some(u) = &spec.username {
        o.insert("username".into(), json!(u));
    }
    if let Some(m) = spec.max_download_mb_per_day {
        o.insert("max_download_mb_per_day".into(), json!(m));
    }
    if let Some(oa) = &spec.oauth {
        o.insert("oauth_client_id".into(), json!(oa.client_id));
        if !oa.token_url.is_empty() {
            o.insert("oauth_token_url".into(), json!(oa.token_url));
        }
    }
    let mut list: Vec<Value> = cfg
        .adapters
        .get(ADAPTER)
        .and_then(|a| a.settings.get("accounts"))
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let replaced = list.iter().any(|x| x["id"] == json!(id));
    list.retain(|x| x["id"] != json!(id));
    list.push(def);
    crate::edit(
        cli,
        vec![EditOp::Set {
            path: vec![
                "adapters".into(),
                ADAPTER.into(),
                "settings".into(),
                "accounts".into(),
            ],
            value: Value::Array(list),
        }],
        format!(
            "{} mail account {id}",
            if replaced { "update" } else { "add" }
        ),
    )
    .await?;
    println!(
        "{} mail account {id} ({email}, {}, {} mode); credentials stored on {node}. The initial sync starts within a few seconds: orbit mail accounts",
        if replaced { "updated" } else { "added" },
        if gmail { "Gmail" } else { "IMAP" },
        mode.as_str()
    );
    Ok(())
}

async fn account_rm(cli: &Cli, id: &str) -> Result<()> {
    let cfg = cli.config().await?;
    let node = mail_node(&cfg)?;
    let mut list: Vec<Value> = cfg
        .adapters
        .get(ADAPTER)
        .and_then(|a| a.settings.get("accounts"))
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let before = list.len();
    list.retain(|x| x["id"] != json!(id));
    if list.len() == before {
        bail!("no mail account {id}");
    }
    crate::edit(
        cli,
        vec![EditOp::Set {
            path: vec![
                "adapters".into(),
                ADAPTER.into(),
                "settings".into(),
                "accounts".into(),
            ],
            value: Value::Array(list),
        }],
        format!("remove mail account {id}"),
    )
    .await?;
    let names = vec![
        format!("mail_{id}_password"),
        format!("mail_{id}_oauth_refresh"),
        format!("mail_{id}_oauth_client_secret"),
    ];
    match cli.node_conn(&node).await {
        Ok(conn) => {
            conn.rpc("mail.set_secrets", json!({ "remove": names })).await?;
            println!("removed mail account {id} and its credentials on {node}");
        }
        Err(_) => println!("removed mail account {id}; {node} is offline, so its credentials stay in secrets.toml there"),
    }
    Ok(())
}

fn age(ms: Option<i64>) -> String {
    let Some(ms) = ms else { return "never".into() };
    let secs = ((orbit_core::now_ms() - ms) / 1000).max(0);
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

async fn accounts(cli: &Cli, json_out: bool) -> Result<()> {
    let r = invoke(cli, "mail.accounts", json!({})).await?;
    if json_out {
        pretty(&r);
        return Ok(());
    }
    let rows: Vec<Vec<String>> = r["accounts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|a| {
            let (done, total) = (
                a["progress"]["done"].as_u64().unwrap_or(0),
                a["progress"]["total"].as_u64().unwrap_or(0),
            );
            let progress = match (done * 100).checked_div(total) {
                Some(pct) => format!("{done}/{total} ({pct}%)"),
                None => format!("{done}"),
            };
            vec![
                s(&a["id"]),
                s(&a["email"]),
                s(&a["mode"]),
                s(&a["state"]),
                progress,
                a["counts"]["messages"].to_string(),
                age(a["last_sync_ms"].as_i64()),
                s(&a["last_error"]).chars().take(80).collect(),
            ]
        })
        .collect();
    if rows.is_empty() {
        println!("no mail accounts: orbit mail account add you@gmail.com");
        return Ok(());
    }
    table(
        &[
            "ID",
            "EMAIL",
            "MODE",
            "STATE",
            "PROGRESS",
            "MESSAGES",
            "LAST SYNC",
            "ERROR",
        ],
        rows,
    );
    Ok(())
}

async fn search(
    cli: &Cli,
    q: &str,
    account: Option<String>,
    limit: u64,
    json_out: bool,
) -> Result<()> {
    if q.trim().is_empty() {
        bail!("empty query");
    }
    let mut input = json!({ "query": q, "limit": limit.clamp(1, 100) });
    if let Some(a) = account {
        input["account"] = json!(a);
    }
    let r = invoke(cli, "mail.search", input).await?;
    if json_out {
        pretty(&r);
        return Ok(());
    }
    let hits = r["hits"].as_array().cloned().unwrap_or_default();
    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|h| {
            let date = h["date_ms"]
                .as_i64()
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let from = if s(&h["from_name"]).is_empty() {
                s(&h["from"])
            } else {
                s(&h["from_name"])
            };
            vec![
                date,
                from.chars().take(28).collect(),
                s(&h["subject"]).chars().take(60).collect(),
                s(&h["source"]),
                s(&h["id"]),
            ]
        })
        .collect();
    table(&["DATE", "FROM", "SUBJECT", "SOURCE", "ID"], rows);
    let note = if r["fuzzy"] == true {
        " (typo-tolerant match)"
    } else {
        ""
    };
    println!(
        "{} of {} shown{note}. Read one: orbit call mail.get '{{\"id\":\"<ID>\"}}'",
        hits.len(),
        r["total"]
    );
    Ok(())
}
