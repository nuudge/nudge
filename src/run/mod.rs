pub mod attach;
mod daemon;
mod local;
mod local_peer;
pub mod spawner;

use anyhow::Result;
use tracing::{info, warn};

use crate::cli::Cli;
use crate::coding;
use crate::config::Config;
use crate::core::session::SessionMode;
use crate::core::store::SessionRow;
use crate::core::{self, AgentConfig, Backend, ClientIdentity};
use crate::llm;
use crate::logging;
use crate::models::{MODELS, owned_models, resolve_models};
use crate::transport;
use crate::tui;

pub const MAX_TOKENS: u32 = 16384;
pub const MAX_ITERATIONS: usize = 50;

pub fn local_identity() -> ClientIdentity {
    let name = std::env::var("NUDGE_NAME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "human".into());
    ClientIdentity::human(name)
}

pub async fn host(cli: Cli) -> Result<()> {
    let config = Config::from_env()?;
    let theme = tui::Theme::load(crate::config::theme_mode()?)?;
    if cli.daemon && !cli.local && config.relay.is_none() {
        anyhow::bail!("--daemon serves the relay too: set NUDGE_RELAY, or pass --local");
    }
    let (session, entries, dropped, added, name, session_mode, summary) = match &cli.resume {
        None => (
            coding::open_new()?,
            Vec::new(),
            0,
            0,
            None,
            SessionMode::Normal,
            None,
        ),
        Some(id) => {
            let r = coding::open_resume(id)?;
            (
                r.session, r.entries, r.dropped, r.added, r.name, r.mode, r.summary,
            )
        }
    };

    let thinking_display = crate::config::resolve_thinking(cli.thinking.as_ref())?;
    let socket_path = coding::session_socket_path(&session.id)?;
    // Refuses before the log is opened, so a second host can't trim or mark a live
    // session's log. Two hosts racing through MCP setup both pass; bind_listener decides.
    if core::is_listening(&socket_path) {
        anyhow::bail!("session {} is already running", session.id);
    }
    let mode = if cli.daemon || cli.print_prompt {
        logging::Mode::Headless
    } else {
        logging::Mode::Tui
    };
    let mode = logging::init(&socket_path.with_extension("log"), mode)?;
    let parent = coding::parent_of(&session.id)?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        mode,
        session = %session.id,
        cwd = %session.cwd.display(),
        model = %config.model,
        thinking = %thinking_display,
        resume = cli.resume.as_deref().map(tracing::field::display),
        local = cli.local,
        needs_answerer = cli.needs_answerer,
        watch = cli.watch,
        peer = cli.peer,
        connect = cli.connect.is_some(),
        spawned_by = parent.as_ref().map(|p| tracing::field::display(&p.id)),
        "session host starting"
    );
    if added > 0 {
        info!(added, "closed an interrupted turn on resume");
    }
    let size_warning = logging::size_warning(&coding::run_dir()?)?;
    if let Some(text) = &size_warning {
        warn!("{text}");
    }

    let who = local_identity();
    let mut ui_cfg = tui::UiConfig {
        session_id: session.id.clone(),
        session_name: name.clone(),
        auto: session_mode == SessionMode::Auto,
        yolo: session_mode == SessionMode::Yolo,
        model: config.model.clone(),
        thinking_display: thinking_display.clone(),
        pairing_qr: None,
        pairing_code: None,
        pairing_qr_watch: None,
        pairing_code_watch: None,
        pairing_qr_agent: None,
        pairing_code_agent: None,
        is_owner: true,
        user_name: who.name.clone(),
        models: owned_models(MODELS),
        input_mode: coding::input_mode()?,
        save_input_mode: coding::set_input_mode,
        splash: cli.resume.is_none(),
        theme,
    };
    let cfg = AgentConfig {
        max_tokens: MAX_TOKENS,
        max_iterations: config.max_iterations,
        thinking_display,
    };
    let provider = llm::AnthropicProvider::new(config.anthropic_api_key);

    ui_cfg.models = resolve_models(&provider, MODELS).await;

    // Failures are skipped; a TUI user also sees them as Notices, since the log is out of view.
    let mut startup_errors = Vec::new();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let (mcp_specs, mcp_errors) = coding::mcp::load_config(&session.cwd, home.as_deref());
    startup_errors.extend(
        mcp_errors
            .iter()
            .map(|e| format!("[mcp] config error: {e:#}")),
    );
    let mcp = coding::mcp::McpRegistry::new(mcp_specs);

    let skills = coding::skills::SkillRegistry::discover(&session.cwd, home.as_deref());
    for line in &skills.discovery_log {
        info!("{line}");
    }
    startup_errors.extend(skills.discovery_errors.iter().cloned());
    for line in &startup_errors {
        warn!("{line}");
    }

    if cli.print_prompt {
        return coding::print_preamble(
            &cfg,
            &config.model,
            &provider,
            &session,
            &mcp,
            &skills,
            config.web_search,
        )
        .await;
    }

    let listener = transport::bind_listener(&socket_path)?;

    let role = subagent_role(parent.is_some());
    let mut backend =
        coding::CodingBackend::new(session.cwd.clone(), mcp.clone(), skills, config.web_search);
    let state = core::SessionMeta {
        model: config.model.clone(),
        mode: session_mode,
        name,
        branch: backend.git_branch(),
        summary,
    };

    // Front-ends rebuild history purely from the replayed event stream; the
    // model's conversation is rebuilt separately from the same entries.
    let initial_messages = core::agent::resume_messages(&entries);
    let mut seed = coding::replay_events(&entries, dropped);
    // SessionInfo and Capabilities go first so every attach renders its header
    // and menus on the very first frame.
    seed.insert(
        0,
        core::ControllerEvent::SessionInfo {
            model: state.model.clone(),
            cwd: session.cwd_display(),
            git_branch: state.branch.clone(),
            session_id: session.id.clone(),
            session_name: state.name.clone(),
            auto: state.mode == SessionMode::Auto,
            yolo: state.mode == SessionMode::Yolo,
            summary: state.summary.clone(),
        },
    );
    seed.insert(
        1,
        core::ControllerEvent::Capabilities {
            commands: core::control::command_catalog(),
            models: ui_cfg.models.clone(),
            mcp: core::McpControl::catalog(&mcp),
            peers: Vec::new(),
        },
    );
    // Agents never receive Notices, so a subagent's model isn't told.
    if !cli.daemon {
        let notices = startup_errors.into_iter().chain(size_warning);
        seed.extend(notices.map(|text| core::ControllerEvent::Notice { text, peer: None }));
    }
    let peer_identity = core::ClientIdentity {
        kind: core::ClientKind::Agent,
        name: peer_name(state.name.as_deref(), &session.id),
        session_id: Some(session.id.clone()),
        task: None,
    };
    // A child gets no factory, so subagents can't spawn their own.
    let factory = match role {
        Some(role) => {
            backend = backend.into_subagent(role);
            None
        }
        None => {
            let self_id = session.id.clone();
            let who = peer_identity.clone();
            let factory: core::PeerFactory = Box::new(move |request, self_broker| {
                Box::pin(local_peer::spawn_child(
                    request,
                    self_id.clone(),
                    self_broker,
                    who.clone(),
                ))
            });
            Some(factory)
        }
    };
    let (peer_reg_tx, peer_reg_rx) =
        tokio::sync::mpsc::unbounded_channel::<core::PeerRegistration>();
    // Built here because `core` names no transport.
    let dialer_registrar = peer_reg_tx.clone();
    let dialer_identity = peer_identity.clone();
    let dialer_self_id = session.id.clone();
    let dialer: core::PeerDialer =
        Box::new(move |target: String, self_broker: core::BrokerHandle| {
            Box::pin(dial_peer(
                target,
                dialer_self_id.clone(),
                self_broker,
                dialer_registrar.clone(),
                dialer_identity.clone(),
            ))
        });

    let session_id = session.id.clone();
    let host = core::SessionHost::spawn(
        cfg,
        provider,
        backend,
        session,
        initial_messages,
        core::ControlInit {
            seed,
            state,
            store: coding::open_store()?,
            mcp: std::sync::Arc::new(mcp),
            models: ui_cfg.models.clone(),
        },
        core::PeerWiring {
            factory,
            initial_peers: Default::default(),
            register_rx: Some(peer_reg_rx),
            dialer: Some(dialer),
            lister: Some(Box::new(|| {
                Box::pin(async {
                    Ok(coding::list_sessions()?
                        .into_iter()
                        .map(|l| core::SessionChoice {
                            id: l.id,
                            name: l.name,
                            live: l.live,
                            turns: l.turns.max(0) as u64,
                            last_activity: l.last_activity.timestamp(),
                            connected: false,
                        })
                        .collect())
                })
            })),
        },
    );

    let relay = config.relay;
    let serving = tokio::spawn(transport::serve_socket(
        listener,
        host.broker_handle(),
        transport::PeerAccept {
            identity: peer_identity.clone(),
            registrar: peer_reg_tx.clone(),
        },
    ));

    if let Some(target) = &cli.connect {
        request_connect(&host.broker_handle(), who.clone(), target).await;
    }

    let result = if cli.daemon {
        let peer_accept = cli.peer.then(|| transport::PeerAccept {
            identity: peer_identity,
            registrar: peer_reg_tx,
        });
        let relay = relay.filter(|_| !cli.local);
        daemon::run(
            host,
            &socket_path,
            relay,
            cli.watch,
            peer_accept,
            cli.needs_answerer,
        )
        .await
    } else {
        let result = local::run(host, ui_cfg, who, relay, peer_identity, peer_reg_tx).await;
        print_resume_hint(&session_id);
        result
    };
    serving.abort();
    // The listener doesn't unlink the socket file on drop.
    let _ = std::fs::remove_file(&socket_path);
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

// The user's own `/connect-peer`, so it dials and fails exactly like one; commands aren't
// echoed. Non-driving and non-answering, so the brief attach skews no attribution or grant.
async fn request_connect(broker: &core::BrokerHandle, who: ClientIdentity, target: &str) {
    let profile = core::ClientProfile {
        may_drive: false,
        may_answer_permissions: false,
        ..core::ClientProfile::human()
    };
    // The broker drains a dropped controller's buffered command before reaping it.
    if let Some(controller) = broker.attach_as(who, profile).await {
        let _ = controller
            .ui_tx
            .send(core::UiEvent::Command {
                line: format!("/connect-peer {target}"),
            })
            .await;
    }
}

// How a session names itself on its peer edges.
fn peer_name(name: Option<&str>, id: &str) -> String {
    name.map(String::from)
        .unwrap_or_else(|| id.chars().take(8).collect())
}

// A session whose row records a parent is a child, however it was started.
fn subagent_role(has_parent: bool) -> Option<String> {
    has_parent.then(|| coding::prompt::SUBAGENT_ROLE.to_string())
}

// What /connect-peer, --connect and --attach accept. A pairing code is self-contained,
// so the relay path works with no local relay configured; anything else is a local
// session id (any project) or name (this cwd).
enum Target {
    Relay(transport::Pairing),
    Local(SessionRow),
}

fn parse_target(reference: &str) -> Result<Target> {
    if transport::Pairing::is_code(reference) {
        return Ok(Target::Relay(transport::Pairing::decode(reference)?));
    }
    coding::find_session(reference).map(Target::Local)
}

async fn dial_peer(
    target: String,
    self_id: String,
    self_broker: core::BrokerHandle,
    registrar: tokio::sync::mpsc::UnboundedSender<core::PeerRegistration>,
    who: ClientIdentity,
) -> Result<()> {
    let reg = match parse_target(&target)? {
        Target::Local(row) => {
            local_peer::connect_local(&target, row, &self_id, self_broker, who).await?
        }
        Target::Relay(pairing) => {
            transport::RelayClient::new(pairing.client_dial_url(), pairing.cipher)
                .dial_peer(self_broker, who)
                .await?
        }
    };
    registrar
        .send(reg)
        .map_err(|_| anyhow::anyhow!("the dialer's loop is gone"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_label_is_the_name_or_short_id_quoted_for_the_shell() {
        let id = "0e1b8a08-1234-4abc-8def-001122334455";
        assert_eq!(shell_quote(&peer_name(None, id)), "0e1b8a08");
        assert_eq!(shell_quote(&peer_name(Some("auth-fix"), id)), "auth-fix");
        assert_eq!(shell_quote(&peer_name(Some("my fix"), id)), "'my fix'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn only_a_session_with_a_parent_gets_the_subagent_role() {
        assert!(
            subagent_role(false).is_none(),
            "a normal session is unchanged"
        );
        let role = subagent_role(true).unwrap();
        assert!(
            role.contains("marked 'your parent' in your peer roster"),
            "{role}"
        );
        assert!(
            !role.contains("{{"),
            "no parent name or id is baked in: {role}"
        );
    }

    #[tokio::test]
    async fn dial_peer_routes_a_pairing_code_to_the_relay() {
        let bb = core::host::spawn_bare_broker(Vec::new());
        let (registrar, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = dial_peer(
            "nudge:not*base64".into(),
            "self".into(),
            bb.handle.clone(),
            registrar,
            ClientIdentity::human("h"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("base64"), "{err}");
        bb.task.abort();
    }

    // A bare broker can't dial, so its answer proves the command arrived; the command
    // itself is never echoed to other controllers.
    #[tokio::test]
    async fn startup_connect_arrives_as_a_command_and_is_not_echoed() {
        use std::time::Duration;
        let bb = core::host::spawn_bare_broker(Vec::new());
        let mut watcher = bb
            .handle
            .attach_as(
                ClientIdentity::human("w"),
                core::ClientProfile::watch_only(),
            )
            .await
            .unwrap();

        request_connect(&bb.handle, ClientIdentity::human("me"), "nudge:secret").await;

        match tokio::time::timeout(Duration::from_secs(5), watcher.events.recv()).await {
            Ok(Some(core::ControllerEvent::Notice { text, .. })) => {
                assert_eq!(text, "peer connections are not available in this session")
            }
            other => panic!("expected the /connect-peer answer, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), watcher.events.recv())
                .await
                .is_err(),
            "nothing else reaches other controllers"
        );
        bb.task.abort();
    }
}
