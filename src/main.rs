use anyhow::Result;
use clap::Parser;

mod cli;
mod coding;
mod config;
mod core;
mod llm;
mod logging;
mod models;
mod run;
mod sessions;
mod transport;
mod tui;

use crate::cli::Cli;

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Before the runtime exists: forking a multi-threaded process is unsafe.
    if cli.spawner {
        run::spawner::detach()?;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_cli(cli))
}

async fn run_cli(cli: Cli) -> Result<()> {
    // Before dotenv: the spawner starts sessions with their callers' environments, so it
    // loads none of its own, keys included.
    if cli.spawner {
        return run::spawner::serve().await;
    }

    config::load_dotenv();

    if cli.spawner_stop {
        return run::spawner::stop().await;
    }

    // These run before `run::host`: they need no API key or session.
    if cli.list {
        return sessions::print_sessions();
    }

    if cli.prune_logs {
        return sessions::prune_logs(cli.older_than.unwrap_or(logging::DEFAULT_PRUNE_AGE));
    }

    if let Some(reference) = &cli.log {
        return sessions::print_log(reference);
    }

    if let Some(target) = &cli.attach {
        return run::attach::run(target, &cli).await;
    }

    // The interactive TUI is a client: the spawner starts its host, started on first use.
    if !cli.daemon && !cli.owned && !cli.print_prompt {
        return run::client::run(cli).await;
    }

    // A no-op if the host failed before it installed the logger.
    let result = run::host(cli).await;
    match &result {
        Ok(()) => tracing::info!("session host stopped"),
        Err(e) => tracing::error!(error = %format!("{e:#}"), "session host failed"),
    }
    result
}
