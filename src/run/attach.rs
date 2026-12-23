use anyhow::{Result, bail};

use crate::cli::Cli;
use crate::coding;
use crate::run::local_identity;
use crate::transport;
use crate::tui;

// A guest TUI on a remote session, by the pairing code from its host's QR. A session on
// this machine opens with `--resume`, which also starts an ended one.
pub async fn run(target: &str, cli: &Cli) -> Result<()> {
    anyhow::ensure!(
        transport::Pairing::is_code(target),
        "--attach takes a pairing code; open a session on this machine with nudge --resume {target}"
    );
    let pairing = transport::Pairing::decode(target)?;
    // Placeholders: the host's SessionInfo event, replayed first on attach, fills in
    // the real session id / model / cwd / branch.
    let who = local_identity();
    let ui_cfg = tui::UiConfig {
        session_id: "(connecting…)".into(),
        session_name: None,
        auto: false,
        yolo: false,
        model: crate::config::default_model(),
        thinking_display: crate::config::resolve_thinking(cli.thinking.as_ref())?,
        pairing_qr: None,
        pairing_code: None,
        pairing_qr_watch: None,
        pairing_code_watch: None,
        pairing_qr_agent: None,
        pairing_code_agent: None,
        is_owner: false,
        user_name: who.name.clone(),
        // Filled from the host's Capabilities event so a guest shows the host's models.
        models: Vec::new(),
        input_mode: coding::input_mode()?,
        save_input_mode: coding::set_input_mode,
        splash: false,
        theme: tui::Theme::load(crate::config::theme_mode()?)?,
    };
    let client = transport::RelayClient::new(pairing.client_dial_url(), pairing.cipher);
    // `connect` rather than the silent `SessionHandle::attach`: this runs before the TUI
    // owns the screen, so a connection failure can surface its cause here.
    let controller = match client.connect(None, who.clone()).await? {
        Some(c) => c,
        None => bail!("could not attach: the relay session has ended"),
    };
    tui::run(&client, ui_cfg, who, controller, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pairing_code_routes_to_the_relay_and_a_local_reference_is_refused() {
        use clap::Parser;
        let cli = Cli::parse_from(["nudge"]);
        let err = run("nudge:not*base64", &cli).await.unwrap_err();
        assert!(err.to_string().contains("base64"), "{err}");
        let err = run("0e1b8a08", &cli).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "--attach takes a pairing code; open a session on this machine with nudge --resume 0e1b8a08"
        );
    }
}
