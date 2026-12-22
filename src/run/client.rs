use anyhow::{Context, Result};
use std::time::Duration;
use tracing::warn;

use super::{local_identity, peer_name, spawner};
use crate::cli::Cli;
use crate::coding;
use crate::core::is_listening;
use crate::transport::SocketClient;
use crate::tui;

// Covers the host's shutdown after the lease closes, so a prompt `--resume` finds it gone.
const EXIT_WAIT: Duration = Duration::from_secs(10);

// Plain `nudge`: the spawner starts the session's host in this cwd with this env, and
// this process is its owner. Holding the lease is what keeps the session up.
pub async fn run(cli: Cli) -> Result<()> {
    let cwd = std::env::current_dir().context("could not determine cwd")?;
    // The host reads this same environment. Everything that can fail runs before a new
    // session's row exists, so a failed start leaves none behind.
    crate::config::Config::from_env()?;
    let resumed = cli
        .resume
        .as_deref()
        .map(coding::resume_target)
        .transpose()?;
    let spawner = spawner::connect().await?;
    let row = match resumed {
        Some(row) => row,
        None => coding::create_session()?,
    };
    let socket = coding::session_socket_path(&row.id)?;
    let mut args = vec!["--owned".to_string(), "--resume".into(), row.id.clone()];
    if let Some(thinking) = &cli.thinking {
        args.extend(["--thinking".into(), thinking.as_display()]);
    }
    if let Some(target) = &cli.connect {
        args.extend(["--connect".into(), target.clone()]);
    }
    let label = super::local_peer::label(&row);
    let ensured = spawner::ensure_session(spawner, args, &cwd, &socket)
        .await
        .with_context(|| format!("starting session {label}"))?;
    anyhow::ensure!(ensured.started, "session {} is already running", row.id);

    // The slot is held until the lease is ours, so no other caller gets in first.
    let client = SocketClient::new(socket.clone());
    let lease = client
        .own()
        .await?
        .with_context(|| format!("session {label} already has an owner"))?;
    drop(ensured);
    let who = local_identity();
    let controller = client
        .connect(None, who.clone())
        .await?
        .with_context(|| format!("session {label} ended while starting"))?;
    let codes = lease.codes;
    // Placeholders: the host's SessionInfo and Capabilities, replayed first on attach,
    // fill in the model, modes and model list.
    let ui_cfg = tui::UiConfig {
        session_id: row.id.clone(),
        session_name: row.name.clone(),
        auto: false,
        yolo: false,
        model: crate::config::default_model(),
        thinking_display: crate::config::resolve_thinking(cli.thinking.as_ref())?,
        pairing_qr: codes.as_ref().map(|c| c.qr.clone()),
        pairing_code: codes.as_ref().map(|c| c.code.clone()),
        pairing_qr_watch: codes.as_ref().map(|c| c.qr_watch.clone()),
        pairing_code_watch: codes.as_ref().map(|c| c.code_watch.clone()),
        pairing_qr_agent: codes.as_ref().map(|c| c.qr_agent.clone()),
        pairing_code_agent: codes.as_ref().map(|c| c.code_agent.clone()),
        is_owner: true,
        user_name: who.name.clone(),
        models: Vec::new(),
        input_mode: coding::input_mode()?,
        save_input_mode: coding::set_input_mode,
        splash: cli.resume.is_none(),
        theme: tui::Theme::load(crate::config::theme_mode()?)?,
    };
    let result = tui::run(&lease.handle, ui_cfg, who, controller, Some(lease.status)).await;
    drop(lease.handle);
    let deadline = tokio::time::Instant::now() + EXIT_WAIT;
    while is_listening(&socket) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    print_resume_hint(&row.id);
    result
}

// Read back from the store, not the startup copy, so a mid-session /rename is honoured.
// Several sessions may share a name; --resume picks the most recently active, which is
// the one just closed.
fn print_resume_hint(session_id: &str) {
    match coding::find_session(session_id) {
        Ok(row) => println!(
            "Resume this session with: nudge --resume {}",
            shell_quote(&peer_name(row.name.as_deref(), &row.id))
        ),
        Err(e) => warn!("no resume hint: {e:#}"),
    }
}

// /rename accepts any text, so the printed command must survive a paste into a shell.
fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_label_is_the_name_or_short_id_quoted_for_the_shell() {
        let id = "0e1b8a08-1111-2222-3333-444444444444";
        assert_eq!(shell_quote(&peer_name(None, id)), "0e1b8a08");
        assert_eq!(shell_quote(&peer_name(Some("auth-fix"), id)), "auth-fix");
        assert_eq!(shell_quote(&peer_name(Some("my fix"), id)), "'my fix'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}
