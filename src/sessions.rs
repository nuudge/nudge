use anyhow::{Context, Result};
use std::time::{Duration, SystemTime};

use crate::coding::{self, catalog};
use crate::logging;

pub fn prune_logs(older_than: Duration) -> Result<()> {
    let pruned = logging::prune(
        &coding::run_dir()?,
        older_than,
        SystemTime::now(),
        crate::core::is_listening,
    )?;
    println!(
        "Removed {} log file(s), freeing {:.1} MB.",
        pruned.files,
        pruned.bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn print_log(reference: &str) -> Result<()> {
    let row = coding::find_session(reference)?;
    let path = coding::session_log_path(&row.id)?;
    let run = logging::read_current_run(&path)
        .with_context(|| format!("reading the log of session {}", row.id))?;
    for line in run {
        println!("{line}");
    }
    Ok(())
}

pub fn print_sessions() -> Result<()> {
    let cwd = std::env::current_dir().context("could not determine cwd")?;
    let store = coding::open_store()?;
    let page = catalog::recent(&store, Some(&cwd.display().to_string()), usize::MAX, |id| {
        coding::session_socket_path(id).is_ok_and(|s| crate::core::is_listening(&s))
    })?;
    if page.items.is_empty() {
        println!("No saved sessions for this directory.");
        return Ok(());
    }
    println!(
        "{:<28}  {:<36}  {:<16}  {:<7}  {:>8}  LAST USED",
        "NAME", "ID", "BRANCH", "STATE", "TURNS"
    );
    for card in &page.items {
        let when = chrono::DateTime::parse_from_rfc3339(&card.last_activity)
            .with_context(|| format!("invalid last_activity on session {}", card.id))?
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M");
        let children = match card.children {
            0 => String::new(),
            n => format!("  +{n}"),
        };
        println!(
            "{:<28}  {:<36}  {:<16}  {:<7}  {:>8}  {when}{children}",
            card.name.as_deref().unwrap_or("(unnamed)"),
            card.id,
            card.branch.as_deref().unwrap_or("-"),
            if card.live { "live" } else { "ended" },
            card.turns,
        );
        if let Some(blurb) = card.summary.as_ref().or(card.first_prompt.as_ref()) {
            println!("  {}", catalog::truncate(&catalog::one_line(blurb), 120));
        }
    }
    println!("\nResume with: nudge --resume <name-or-id>");
    Ok(())
}
