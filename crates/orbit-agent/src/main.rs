//! `orbit-agent`: the Orbit node daemon. Uses `ORBIT_HOME` (default `~/.orbit`) or
//! `--home <dir>`; run `orbit init` / `orbit join` first.

use orbit_agent::Agent;
use orbit_core::paths::Paths;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ORBIT_LOG")
                .unwrap_or_else(|_| "info,quinn=warn,rustls=warn,bollard=warn".into()),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let mut paths = Paths::default_home();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--home" => {
                paths = Paths::new(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("--home needs a value"))?,
                )
            }
            "--version" | "-V" => {
                println!("orbit-agent {}", orbit_core::VERSION);
                return Ok(());
            }
            "--help" | "-h" => {
                println!("orbit-agent [--home DIR]\n\nRuns the Orbit node agent. Environment: ORBIT_HOME, ORBIT_LOG (tracing filter).");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let agent = Agent::standard(paths).start().await?;
    agent.run_until_signal().await;
    Ok(())
}
