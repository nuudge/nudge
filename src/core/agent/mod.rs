use anyhow::Result;

use super::events::{AgentEvent, UiEvent};
use crate::core::host::BrokerHandle;
use crate::core::identity::Author;
use crate::core::peer::{
    PeerDialer, PeerFactory, PeerRegistration, PeerSet, Registered, SessionLister,
};
use crate::core::session::{LoggedMessage, Session, SessionMode};
use crate::llm::{
    CODE_EXECUTION_NOTICE, ContentBlock, Message, Provider, Request, WEB_FETCH_TOOL,
    WEB_SEARCH_TOOL, merge_text_runs, ran_code_execution, web_fetch_result, web_fetch_url,
    web_search_query, web_search_results,
};

mod command;
mod dispatch;
mod naming;
mod peer_tools;
mod session_info;
mod steering;
mod supervision;
#[cfg(test)]
mod tests;
mod types;

pub use command::{McpCommand, command_catalog};
pub(crate) use command::{pre_approves_permissions, requests_session_picker};
pub use types::{AgentConfig, AgentIo, Backend, LoopInput};

use command::Command;
use dispatch::dispatch_tools;
use naming::{fallback_name, short_id, title_from_response, title_prompt};
use session_info::{emit_session_info_if_changed, finalize_rename};
use supervision::{attribute_message, recv_registration, supervise_peer_event};

pub async fn run_agent<P: Provider, B: Backend>(
    cfg: AgentConfig,
    provider: P,
    backend: B,
    mut session: Session,
    initial_messages: Vec<Message>,
    io: AgentIo,
) -> Result<()> {
    let result = run_loop(cfg, provider, backend, &mut session, initial_messages, io).await;
    // Every graceful wind-down funnels through here; only a crash skips it, leaving the
    // row 'running' with last_activity as the staleness signal.
    let ended = session.end();
    result.and(ended)
}

async fn run_loop<P: Provider, B: Backend>(
    mut cfg: AgentConfig,
    provider: P,
    mut backend: B,
    session: &mut Session,
    initial_messages: Vec<Message>,
    io: AgentIo,
) -> Result<()> {
    let AgentIo {
        mut ui_rx,
        agent_tx,
        mut peers,
        mut peer_register_rx,
        peer_factory,
        peer_dialer,
        session_lister,
        self_handle,
        multi_driver,
    } = io;
    let mut messages: Vec<Message> = initial_messages;
    // Rollback point on a mid-turn API error: the API rejects consecutive user turns and
    // tool_use turns missing their tool_results.
    let mut last_good_snapshot = Snapshot::of(&messages);

    let mut last_session_ctx = (
        cfg.model.clone(),
        backend.git_branch(),
        session.name.clone(),
        session.mode,
    );

    // A coalesce over-read stashes one input here; the next turn consumes it first.
    let mut pending_input: Option<LoopInput> = None;
    let mut last_context_cleared: Option<String> = None;
    let mut mode = session.mode;
    let restored = match mode {
        SessionMode::Normal => None,
        SessionMode::Auto => {
            Some("auto mode is on (restored from the last run) — /auto turns it off")
        }
        SessionMode::Yolo => {
            Some("yolo mode is on (restored from the last run) — /yolo turns it off")
        }
    };
    if let Some(text) = restored {
        let _ = agent_tx
            .send(AgentEvent::Notice {
                log: true,
                text: text.into(),
            })
            .await;
    }
    // Usage isn't persisted, so a resumed transcript is counted before its first turn.
    // Newer models reject a trailing assistant turn as prefill (400), so a one-char user
    // probe closes it, overcounting by a few tokens.
    if !messages.is_empty() {
        let mut counted = messages.clone();
        if counted.last().is_some_and(|m| m.role != "user") {
            counted.push(Message {
                role: "user".into(),
                content: vec![ContentBlock::Text { text: ".".into() }],
            });
        }
        let req = turn_request(&cfg, &backend, &peers, &peer_factory, mode, &counted, None);
        match provider.count_tokens(&req).await {
            Ok(tokens) => {
                let _ = agent_tx.send(AgentEvent::ContextTokens { tokens }).await;
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "couldn't count the resumed context")
            }
        }
    }
    loop {
        let (who, mut user_text) = loop {
            let input = match pending_input.take() {
                Some(p) => p,
                None => tokio::select! {
                    ui = ui_rx.recv() => match ui {
                        Some(input) => input,
                        None => return Ok(()),
                    },
                    reg = recv_registration(&mut peer_register_rx) => {
                        match reg {
                            Some(reg) => take_registration(reg, &mut peers, &agent_tx, &cfg, &backend).await,
                            None => peer_register_rx = None,
                        }
                        continue;
                    }
                    (pid, ev) = peers.recv() => {
                        let roster_before = peers.roster();
                        if let supervision::Observed::CheckIn(checkin) =
                            supervise_peer_event(&mut peers, &agent_tx, pid, ev).await
                        {
                            steering::run_steering_turn(
                                &cfg,
                                &provider,
                                &backend,
                                session,
                                &mut messages,
                                &mut last_good_snapshot,
                                &mut peers,
                                &agent_tx,
                                &peer_factory,
                                mode,
                                checkin,
                            )
                            .await?;
                        }
                        if peers.roster() != roster_before {
                            let _ = agent_tx
                                .send(capabilities_event(&cfg, &backend, &peers))
                                .await;
                        }
                        continue;
                    }
                },
            };
            match input {
                (who, UiEvent::UserMessage { text }) => break (who, text),
                (_, UiEvent::Command { line }) => {
                    dispatch_command(
                        &line,
                        &mut cfg,
                        &provider,
                        &mut backend,
                        session,
                        &messages,
                        &peers,
                        &agent_tx,
                        &mut last_session_ctx,
                        &self_handle,
                        &peer_dialer,
                        &session_lister,
                        &peer_factory,
                        &mut mode,
                    )
                    .await;
                }
                (_, UiEvent::Quit) => return Ok(()),
                // Terminated at the broker; never forwarded to the loop.
                (_, UiEvent::PermissionResponse { .. }) => {}
            }
        };

        // Coalesce already-queued messages from the same sender into one turn (fewer
        // tokens); the first non-mergeable input is stashed for the next turn.
        loop {
            match ui_rx.try_recv() {
                Ok((w, UiEvent::UserMessage { text })) if same_sender(&w, &who) => {
                    user_text.push_str("\n\n");
                    user_text.push_str(&text);
                }
                Ok(other) => {
                    pending_input = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }

        // The log stores clean text + sender; only the model-facing copy is attributed.
        tracing::info!(
            sender = who.as_ref().map_or("-", |a| a.who.name.as_str()),
            sender_session = who
                .as_ref()
                .and_then(|a| a.who.session_id.as_deref())
                .map(tracing::field::display),
            "turn started"
        );
        let mut prompt = Message {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: user_text }],
        };
        session.stage(&prompt, who.as_ref());
        attribute_message(
            who.as_ref().map(|a| &a.who),
            &mut prompt,
            multi_driver.load(std::sync::atomic::Ordering::Relaxed),
        );
        push_user(&mut messages, prompt);
        let turn_start = messages.len();

        // A pause_turn during server-side code execution must resume in the same
        // container; a paused response may not repeat its id, so keep the latest.
        let mut container: Option<String> = None;
        let mut resuming_pause = false;
        for iteration in 0..cfg.max_iterations {
            // A child's return edge is queued alongside its task, and select! may take
            // the task first; an edge must be usable from the next request, not next turn.
            while let Some(reg) = peer_register_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
                take_registration(reg, &mut peers, &agent_tx, &cfg, &backend).await;
            }
            let gone = peers.reap_closed();
            for name in &gone {
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: format!("[peer {name}] disconnected"),
                    })
                    .await;
            }
            if !gone.is_empty() {
                let _ = agent_tx
                    .send(capabilities_event(&cfg, &backend, &peers))
                    .await;
            }
            let req = turn_request(
                &cfg,
                &backend,
                &peers,
                &peer_factory,
                mode,
                &messages,
                if resuming_pause {
                    container.as_deref()
                } else {
                    None
                },
            );

            let resp = match provider.complete(&req).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "turn rolled back: the API call failed");
                    let _ = agent_tx
                        .send(AgentEvent::Error {
                            message: format!("{e:#}"),
                        })
                        .await;
                    peer_tools::wake_spawner(
                        &peers,
                        who.as_ref(),
                        &messages[turn_start..],
                        &format!("the API call failed ({e:#}) and the turn was rolled back"),
                    )
                    .await;
                    last_good_snapshot.restore(&mut messages);
                    session.rollback();
                    break;
                }
            };

            let _ = agent_tx
                .send(AgentEvent::Usage {
                    in_tokens: resp.usage.input_tokens,
                    out_tokens: resp.usage.output_tokens,
                    cache_write: resp.usage.cache_creation_input_tokens,
                    cache_read: resp.usage.cache_read_input_tokens,
                })
                .await;
            if let Some(text) = resp.warning {
                let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
            }
            if let Some(text) = resp.context_cleared
                && last_context_cleared.as_ref() != Some(&text)
            {
                last_context_cleared = Some(text.clone());
                let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
            }
            if resp.container_id.is_some() {
                container = resp.container_id;
            }

            let assistant_msg = Message {
                role: "assistant".into(),
                content: resp.content,
            };
            session.stage(&assistant_msg, None);

            for block in merge_text_runs(&assistant_msg.content) {
                match block.as_ref() {
                    ContentBlock::Text { text } => {
                        let _ = agent_tx
                            .send(AgentEvent::AssistantText { text: text.clone() })
                            .await;
                    }
                    ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                        let _ = agent_tx
                            .send(AgentEvent::AssistantThinking {
                                text: thinking.clone(),
                            })
                            .await;
                    }
                    ContentBlock::ServerToolUse {
                        id, name, input, ..
                    } if name == WEB_SEARCH_TOOL => {
                        let _ = agent_tx
                            .send(AgentEvent::ToolUseStart {
                                id: id.clone(),
                                name: "WebSearch".into(),
                                summary: web_search_query(input),
                            })
                            .await;
                    }
                    ContentBlock::WebSearchToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        let (content, is_error) = web_search_results(content);
                        let _ = agent_tx
                            .send(AgentEvent::ToolResult {
                                id: tool_use_id.clone(),
                                content,
                                is_error,
                            })
                            .await;
                    }
                    ContentBlock::ServerToolUse {
                        id, name, input, ..
                    } if name == WEB_FETCH_TOOL => {
                        let _ = agent_tx
                            .send(AgentEvent::ToolUseStart {
                                id: id.clone(),
                                name: "WebFetch".into(),
                                summary: web_fetch_url(input),
                            })
                            .await;
                    }
                    ContentBlock::WebFetchToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        let (content, is_error) = web_fetch_result(content);
                        let _ = agent_tx
                            .send(AgentEvent::ToolResult {
                                id: tool_use_id.clone(),
                                content,
                                is_error,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
            if ran_code_execution(&assistant_msg.content) {
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: CODE_EXECUTION_NOTICE.into(),
                    })
                    .await;
            }

            // The API's own server-tool loop hit its limit mid-turn; sending the
            // partial assistant turn back as the last message resumes it.
            resuming_pause = resp.stop_reason == "pause_turn";
            if resuming_pause && iteration + 1 < cfg.max_iterations {
                messages.push(assistant_msg);
                continue;
            }

            // A tool call truncated by max_tokens still needs a tool_result, or every
            // later request is rejected; answer it with an error so the model can retry.
            let cut_off = match assistant_msg.content.last() {
                Some(ContentBlock::ToolUse { id, name, .. })
                    if resp.stop_reason == "max_tokens" =>
                {
                    Some((id.clone(), name.clone()))
                }
                _ => None,
            };
            if resp.stop_reason != "tool_use" && cut_off.is_none() {
                messages.push(assistant_msg);
                last_good_snapshot = Snapshot::of(&messages);
                session.commit()?;
                let _ = agent_tx.send(AgentEvent::TurnComplete).await;
                peer_tools::wake_spawner(
                    &peers,
                    who.as_ref(),
                    &messages[turn_start..],
                    "I ended the turn",
                )
                .await;
                emit_session_info_if_changed(
                    &agent_tx,
                    &cfg.model,
                    backend.git_branch(),
                    session.id.clone(),
                    session.cwd_display(),
                    session.name.clone(),
                    session.mode,
                    &mut last_session_ctx,
                )
                .await;
                break;
            }

            if let Some((_, name)) = &cut_off {
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: format!(
                            "the response hit the output token limit ({}) inside a {name} call; it was not run and the model was told to split it into smaller calls",
                            cfg.max_tokens
                        ),
                    })
                    .await;
            }

            let roster_before = peers.roster();
            let (mut tool_results, denied) = dispatch_tools(
                &assistant_msg,
                cut_off.as_ref().map(|(id, _)| id.as_str()),
                &agent_tx,
                &mut backend,
                &mut peers,
                &peer_factory,
                &self_handle,
                mode,
            )
            .await;
            if peers.roster() != roster_before {
                let _ = agent_tx
                    .send(capabilities_event(&cfg, &backend, &peers))
                    .await;
            }
            messages.push(assistant_msg);

            // After a denial, wait for guidance and send it in the same tool_results turn.
            let mut guidance_sender: Option<Author> = None;
            if denied {
                let _ = agent_tx.send(AgentEvent::TurnComplete).await;
                emit_session_info_if_changed(
                    &agent_tx,
                    &cfg.model,
                    backend.git_branch(),
                    session.id.clone(),
                    session.cwd_display(),
                    session.name.clone(),
                    session.mode,
                    &mut last_session_ctx,
                )
                .await;
                loop {
                    let input = match pending_input.take() {
                        Some(p) => p,
                        None => match ui_rx.recv().await {
                            Some(input) => input,
                            None => return Ok(()),
                        },
                    };
                    match input {
                        (who, UiEvent::UserMessage { text }) => {
                            guidance_sender = who;
                            tool_results.push(ContentBlock::Text { text });
                            break;
                        }
                        (_, UiEvent::Command { line }) => {
                            dispatch_command(
                                &line,
                                &mut cfg,
                                &provider,
                                &mut backend,
                                session,
                                &messages,
                                &peers,
                                &agent_tx,
                                &mut last_session_ctx,
                                &self_handle,
                                &peer_dialer,
                                &session_lister,
                                &peer_factory,
                                &mut mode,
                            )
                            .await;
                        }
                        // Dropping this turn's uncommitted staged entries is fine: the
                        // store still ends at the last committed turn.
                        (_, UiEvent::Quit) => return Ok(()),
                        (_, UiEvent::PermissionResponse { .. }) => {}
                    }
                }
            }

            let mut user_msg = Message {
                role: "user".into(),
                content: tool_results,
            };
            session.stage(&user_msg, guidance_sender.as_ref());
            attribute_message(
                guidance_sender.as_ref().map(|a| &a.who),
                &mut user_msg,
                multi_driver.load(std::sync::atomic::Ordering::Relaxed),
            );
            messages.push(user_msg);

            if iteration == cfg.max_iterations - 1 {
                last_good_snapshot = Snapshot::of(&messages);
                session.commit()?;
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: format!(
                            "reached the iteration limit ({}) for this turn; the work is partial. Reply 'continue' to resume.",
                            cfg.max_iterations
                        ),
                    })
                    .await;
                let _ = agent_tx.send(AgentEvent::MaxIterations).await;
                peer_tools::wake_spawner(
                    &peers,
                    who.as_ref(),
                    &messages[turn_start..],
                    &format!(
                        "I hit the iteration limit ({}) and my work is partial; reply 'continue' via MessagePeer to let me resume, or ask for a status report",
                        cfg.max_iterations
                    ),
                )
                .await;
                emit_session_info_if_changed(
                    &agent_tx,
                    &cfg.model,
                    backend.git_branch(),
                    session.id.clone(),
                    session.cwd_display(),
                    session.name.clone(),
                    session.mode,
                    &mut last_session_ctx,
                )
                .await;
            }
        }
    }
}

// Two unstamped (None) senders count as the same.
fn same_sender(a: &Option<Author>, b: &Option<Author>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.who.name == y.who.name,
        (None, None) => true,
        _ => false,
    }
}

// A turn may end on its tool_results, and the API rejects two user turns in a row, so a
// prompt that follows one joins it. The log keeps them as separate entries.
fn push_user(messages: &mut Vec<Message>, msg: Message) {
    match messages.last_mut() {
        Some(last) if last.role == "user" => last.content.extend(msg.content),
        _ => messages.push(msg),
    }
}

// The block count lets a rollback cut a prompt merged into the last committed message.
#[derive(Clone, Copy)]
struct Snapshot {
    len: usize,
    last_blocks: usize,
}

impl Snapshot {
    fn of(messages: &[Message]) -> Self {
        Self {
            len: messages.len(),
            last_blocks: messages.last().map_or(0, |m| m.content.len()),
        }
    }

    fn restore(self, messages: &mut Vec<Message>) {
        messages.truncate(self.len);
        if let Some(last) = messages.last_mut() {
            last.content.truncate(self.last_blocks);
        }
    }
}

// Resolves the "connecting…" line on both sides.
async fn take_registration<B: Backend>(
    reg: PeerRegistration,
    peers: &mut PeerSet,
    agent_tx: &tokio::sync::mpsc::Sender<AgentEvent>,
    cfg: &AgentConfig,
    backend: &B,
) {
    let name = reg.who.name.clone();
    let session = reg.who.session_id.clone();
    let supervised = reg.supervised;
    let registered = peers.register(reg);
    tracing::info!(
        peer = %name,
        session = session.as_deref().map(tracing::field::display),
        supervised,
        outcome = match registered {
            Registered::Added(_) => "added",
            Registered::Replaced(_) => "replaced",
            Registered::Rejected(_) => "rejected",
        },
        "peer edge registered"
    );
    let text = match registered {
        Registered::Added(_) => format!("connected to peer {name}"),
        Registered::Replaced(id) => format!(
            "replaced the unsupervised edge to {} with a {} one",
            peers.display_name(id),
            peers.role(id)
        ),
        Registered::Rejected(id) => format!(
            "already connected to {} ({})",
            peers.display_name(id),
            peers.role(id)
        ),
    };
    let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
    let _ = agent_tx.send(capabilities_event(cfg, backend, peers)).await;
}

fn capabilities_event<B: Backend>(cfg: &AgentConfig, backend: &B, peers: &PeerSet) -> AgentEvent {
    AgentEvent::Capabilities {
        commands: command_catalog(),
        models: cfg.models.clone(),
        mcp: backend.mcp_catalog(),
        peers: peers.infos(),
    }
}

fn turn_request<'a, B: Backend>(
    cfg: &'a AgentConfig,
    backend: &B,
    peers: &PeerSet,
    peer_factory: &Option<PeerFactory>,
    mode: SessionMode,
    messages: &'a [Message],
    container: Option<&'a str>,
) -> Request<'a> {
    let (mut tools, tool_cache_boundary) = backend.tool_schemas();
    tools.extend(peer_tools::schemas(
        peers,
        peer_factory,
        mode == SessionMode::Auto,
    ));
    let mut system = backend.system_blocks();
    if let Some(text) = peer_tools::roster_system_text(peers) {
        system.push(crate::llm::SystemBlock { text, cache: false });
    }
    system.extend(peer_tools::mode_system_block(mode));
    Request {
        model: &cfg.model,
        max_tokens: cfg.max_tokens,
        thinking_display: &cfg.thinking_display,
        system,
        tools,
        tool_cache_boundary,
        web_search: backend.web_search(),
        container,
        messages,
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_command<P: Provider, B: Backend>(
    line: &str,
    cfg: &mut AgentConfig,
    provider: &P,
    backend: &mut B,
    session: &mut Session,
    messages: &[Message],
    peers: &PeerSet,
    agent_tx: &tokio::sync::mpsc::Sender<AgentEvent>,
    last_session_ctx: &mut (String, Option<String>, Option<String>, SessionMode),
    self_handle: &BrokerHandle,
    peer_dialer: &Option<PeerDialer>,
    session_lister: &Option<SessionLister>,
    peer_factory: &Option<PeerFactory>,
    mode: &mut SessionMode,
) {
    match command::parse(line) {
        // Both modes rely on delegating through Spawn, so a session that cannot spawn
        // can't use either.
        cmd @ (Command::Auto | Command::Yolo) => {
            let (target, name) = match cmd {
                Command::Auto => (SessionMode::Auto, "auto"),
                _ => (SessionMode::Yolo, "yolo"),
            };
            let text = if peer_factory.is_none() {
                format!("{name} mode is not available in this session (it cannot spawn subagents)")
            } else {
                *mode = if *mode == target {
                    SessionMode::Normal
                } else {
                    target
                };
                if let Err(e) = session.set_mode(*mode) {
                    let _ = agent_tx
                        .send(AgentEvent::Error {
                            message: format!("couldn't save {name} mode for resume: {e:#}"),
                        })
                        .await;
                }
                match *mode {
                    SessionMode::Auto => "auto mode on — work is delegated to a supervised subagent and nothing waits on you; skipped steps are listed in the report".into(),
                    SessionMode::Yolo => "yolo mode on — your agent's tool calls run without asking; it's encouraged to delegate execution to a supervised subagent".into(),
                    SessionMode::Normal => format!("{name} mode off"),
                }
            };
            let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
            emit_session_info_if_changed(
                agent_tx,
                &cfg.model,
                backend.git_branch(),
                session.id.clone(),
                session.cwd_display(),
                session.name.clone(),
                *mode,
                last_session_ctx,
            )
            .await;
        }
        Command::SetModel(model) => {
            cfg.model = model;
            emit_session_info_if_changed(
                agent_tx,
                &cfg.model,
                backend.git_branch(),
                session.id.clone(),
                session.cwd_display(),
                session.name.clone(),
                session.mode,
                last_session_ctx,
            )
            .await;
        }
        Command::Rename(requested) => {
            let branch = backend.git_branch();
            let name = match requested {
                Some(n) if !n.trim().is_empty() => n.trim().to_string(),
                // The short id keeps two sessions on the same branch distinct.
                _ => match &branch {
                    Some(b) => format!("{}-{}", b, short_id(&session.id)),
                    // Awaited inline to keep the loop future `Send`.
                    None => match title_prompt(messages) {
                        Some(prompt) => {
                            let probe = [Message {
                                role: "user".into(),
                                content: vec![ContentBlock::Text { text: prompt }],
                            }];
                            let req = Request {
                                model: &cfg.model,
                                max_tokens: 1024,
                                thinking_display: "omitted",
                                system: Vec::new(),
                                tools: Vec::new(),
                                tool_cache_boundary: None,
                                web_search: false,
                                container: None,
                                messages: &probe,
                            };
                            provider
                                .complete(&req)
                                .await
                                .ok()
                                .and_then(|r| title_from_response(&r))
                                .unwrap_or_else(|| fallback_name(session))
                        }
                        None => fallback_name(session),
                    },
                },
            };
            finalize_rename(name, branch, cfg, session, agent_tx, last_session_ctx).await;
        }
        Command::Mcp(mcp) => {
            let text = backend.handle_mcp(&mcp, agent_tx).await;
            let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
            if matches!(mcp, McpCommand::Load(_) | McpCommand::Unload(_)) {
                let _ = agent_tx.send(capabilities_event(cfg, backend, peers)).await;
            }
        }
        Command::Peers => {
            let infos = peers.infos();
            let text = if infos.is_empty() {
                "no peers held".to_string()
            } else {
                let mut lines = vec!["peers:".to_string()];
                for p in infos {
                    let kind = match p.kind {
                        crate::core::identity::ClientKind::Agent => "agent",
                        crate::core::identity::ClientKind::Human => "human",
                    };
                    let role = if p.supervised {
                        "supervised"
                    } else {
                        "unsupervised"
                    };
                    let mut line = format!("- {} ({kind}, {role})", p.name);
                    if let Some(id) = &p.session_id {
                        line.push_str(&format!(" — session {id}"));
                    }
                    if let Some(task) = &p.task {
                        let t: String = task.chars().take(80).collect();
                        let ellipsis = if t.len() < task.len() { "…" } else { "" };
                        line.push_str(&format!(" — task: {t}{ellipsis}"));
                    }
                    lines.push(line);
                }
                lines.join("\n")
            };
            // Lists each peer's task, a message body.
            let _ = agent_tx.send(AgentEvent::Notice { log: false, text }).await;
        }
        Command::ModelUsage => {
            let _ = agent_tx
                .send(AgentEvent::Notice {
                    log: true,
                    text: "usage: /model <id>".into(),
                })
                .await;
        }
        // Every path replies exactly once: the broker pairs replies with requesters in order.
        Command::ConnectPeer(target) if target.is_empty() => {
            let sessions = match session_lister {
                Some(list) => list().await,
                None => Err(anyhow::anyhow!(
                    "peer connections are not available in this session"
                )),
            };
            let (sessions, notice) = match sessions {
                Ok(mut sessions) => {
                    let held: std::collections::HashSet<String> = peers
                        .infos()
                        .into_iter()
                        .filter_map(|p| p.session_id)
                        .collect();
                    sessions.retain(|c| c.id != session.id);
                    for c in &mut sessions {
                        c.connected = held.contains(&c.id);
                    }
                    let notice = sessions
                        .is_empty()
                        .then(|| "no other sessions in this directory".to_string());
                    (sessions, notice)
                }
                Err(e) => (Vec::new(), Some(format!("{e:#}"))),
            };
            if let Some(text) = notice {
                let _ = agent_tx.send(AgentEvent::Notice { log: true, text }).await;
            }
            let _ = agent_tx.send(AgentEvent::SessionPicker { sessions }).await;
        }
        // Spawned so the dial never blocks the loop; the edge arrives via `peer_register_rx`.
        Command::ConnectPeer(target) => {
            if let Some(dialer) = peer_dialer {
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: "connecting to peer…".into(),
                    })
                    .await;
                let fut = dialer(target, self_handle.clone());
                let agent_tx = agent_tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = fut.await {
                        let _ = agent_tx
                            .send(AgentEvent::Notice {
                                log: true,
                                text: format!("could not connect to peer: {e:#}"),
                            })
                            .await;
                    }
                });
            } else {
                let _ = agent_tx
                    .send(AgentEvent::Notice {
                        log: true,
                        text: "peer connections are not available in this session".into(),
                    })
                    .await;
            }
        }
        Command::Unknown(cmd) => {
            let _ = agent_tx
                .send(AgentEvent::Notice {
                    log: true,
                    text: format!("unknown command: {cmd}"),
                })
                .await;
        }
    }
}

// Multi-driver is inferred from the persisted senders. Old logs have `sender: None` with
// any prefix already baked into the text, which `attribute` leaves untouched.
pub fn resume_messages(entries: &[LoggedMessage]) -> Vec<Message> {
    let distinct: std::collections::HashSet<&str> = entries
        .iter()
        .filter_map(|e| e.sender.as_ref().map(|w| w.name.as_str()))
        .filter(|n| !n.is_empty())
        .collect();
    let multi = distinct.len() >= 2;
    let mut out = Vec::new();
    for e in entries {
        let mut msg = e.message.clone();
        attribute_message(e.sender.as_ref(), &mut msg, multi);
        if msg.role == "user" {
            push_user(&mut out, msg);
        } else {
            out.push(msg);
        }
    }
    out
}
