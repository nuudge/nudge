use anyhow::Result;

use super::events::{AgentEvent, UiEvent};
use crate::core::identity::Author;
use crate::core::peer::{PeerFactory, PeerSet};
use crate::core::session::{LoggedMessage, Session, SessionMode};
use crate::llm::{
    CODE_EXECUTION_NOTICE, ContentBlock, Message, Provider, Request, WEB_FETCH_TOOL,
    WEB_SEARCH_TOOL, merge_text_runs, ran_code_execution, web_fetch_result, web_fetch_url,
    web_search_query, web_search_results,
};

mod dispatch;
mod peer_tools;
mod steering;
pub(crate) mod supervision;
#[cfg(test)]
mod tests;
mod types;

pub use types::{AgentConfig, AgentIo, Backend, LoopInput};

use dispatch::dispatch_tools;
use supervision::{PeerInput, attribute_message};

// About 8k tokens: a long paste plus follow-ups still merges, but a flood queued behind
// a long turn can't become one request near the context limit.
const COALESCE_CAP_BYTES: usize = 32 * 1024;

const ASK_FOR_REPLY: &str = "Your last response had no text, so the user saw no reply. Reply to the user now: say what you did and what you found.";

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
    cfg: AgentConfig,
    provider: P,
    mut backend: B,
    session: &mut Session,
    initial_messages: Vec<Message>,
    io: AgentIo,
) -> Result<()> {
    let AgentIo {
        mut ui_rx,
        mut peer_rx,
        agent_tx,
        peers,
        peer_factory,
        self_handle,
        multi_driver,
        state,
        branch,
    } = io;
    let mut messages: Vec<Message> = initial_messages;
    // Rollback point for an undecided check-in: the API rejects consecutive user turns and
    // tool_use turns missing their tool_results.
    let mut last_good_snapshot = Snapshot::of(&messages);

    // A coalesce over-read stashes one input here; the next turn consumes it first.
    let mut pending_input: Option<LoopInput> = None;
    let mut last_context_cleared: Option<String> = None;
    let start = state.borrow().clone();
    let restored = match start.mode {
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
        let req = turn_request(
            &cfg,
            &start.model,
            &backend,
            &peers,
            &peer_factory,
            start.mode,
            &counted,
            None,
        );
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
                    // Read only here, between turns (see `PeerInput`).
                    Some(input) = peer_rx.recv() => {
                        let checkin = match input {
                            PeerInput::CheckIn(checkin) => checkin,
                            PeerInput::Alert(text) => {
                                tracing::info!("peer alert delivered to the model");
                                break (None, text);
                            }
                        };
                        // It waited out the turn, during which its edge may have been
                        // dismissed, replaced or lost; ids are never reused.
                        if !peers.is_supervised(checkin.pid) {
                            tracing::info!(tool_use_id = %checkin.tool_use_id, "check-in dropped: its edge is gone");
                            continue;
                        }
                        let snapshot = state.borrow().clone();
                        steering::run_steering_turn(
                            &cfg,
                            &snapshot.model,
                            &provider,
                            &backend,
                            session,
                            &mut messages,
                            &mut last_good_snapshot,
                            &peers,
                            &agent_tx,
                            &peer_factory,
                            snapshot.mode,
                            checkin,
                        )
                        .await?;
                        continue;
                    }
                },
            };
            match input {
                (who, UiEvent::UserMessage { text }) => break (who, text),
                (_, UiEvent::Quit) => return Ok(()),
                // Terminated at the broker; never forwarded to the loop.
                (_, UiEvent::PermissionResponse { .. } | UiEvent::Command { .. }) => {}
            }
        };

        // Coalesce already-queued messages from the same sender into one turn (fewer
        // tokens), up to a cap; the first input that doesn't fit is stashed for the next
        // turn.
        loop {
            match ui_rx.try_recv() {
                Ok((w, UiEvent::UserMessage { text }))
                    if same_sender(&w, &who)
                        && user_text.len() + text.len() <= COALESCE_CAP_BYTES =>
                {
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
        let mut asked_for_reply = false;
        // Thinking blocks carry model-bound signatures, so a turn keeps one model.
        let model = state.borrow().model.clone();
        for iteration in 0..cfg.max_iterations {
            let mode = state.borrow().mode;
            let req = turn_request(
                &cfg,
                &model,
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
                // `messages` ends on whole messages only (the prompt, a full set of
                // tool_results, or a paused reply), so the turn's finished work is kept.
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "turn stopped: the API call failed");
                    last_good_snapshot = Snapshot::of(&messages);
                    session.commit()?;
                    let _ = agent_tx
                        .send(AgentEvent::Error {
                            message: format!("{e:#}"),
                        })
                        .await;
                    peer_tools::wake_spawner(
                        &peers,
                        who.as_ref(),
                        &messages[turn_start..],
                        &format!("the API call failed ({e:#}); my work so far is kept, so reply 'continue' via MessagePeer to let me resume"),
                        true,
                    )
                    .await;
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
                let ran_tools = messages.len() > turn_start;
                let replied = has_reply_text(&assistant_msg);
                messages.push(assistant_msg);
                // Claude sometimes ends with no text after tool results, leaving the
                // user without a reply.
                if ran_tools && !replied && !asked_for_reply && iteration + 1 < cfg.max_iterations {
                    asked_for_reply = true;
                    let ask = Message {
                        role: "user".into(),
                        content: vec![ContentBlock::Text {
                            text: ASK_FOR_REPLY.into(),
                        }],
                    };
                    session.stage(&ask, None);
                    messages.push(ask);
                    let _ = agent_tx
                        .send(AgentEvent::Notice {
                            log: true,
                            text: "the model ended its turn without a reply; asking it for one"
                                .into(),
                        })
                        .await;
                    continue;
                }
                last_good_snapshot = Snapshot::of(&messages);
                session.commit()?;
                let _ = agent_tx.send(AgentEvent::TurnComplete).await;
                peer_tools::wake_spawner(
                    &peers,
                    who.as_ref(),
                    &messages[turn_start..],
                    "I ended the turn",
                    false,
                )
                .await;
                report_branch(&branch, &backend);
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

            let (mut tool_results, denied) = dispatch_tools(
                &assistant_msg,
                cut_off.as_ref().map(|(id, _)| id.as_str()),
                &agent_tx,
                &mut backend,
                &peers,
                &peer_factory,
                &self_handle,
                &state,
            )
            .await;
            messages.push(assistant_msg);

            // After a denial, wait for guidance and send it in the same tool_results turn.
            let mut guidance_sender: Option<Author> = None;
            if denied {
                let _ = agent_tx.send(AgentEvent::TurnComplete).await;
                report_branch(&branch, &backend);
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
                        // Dropping this turn's uncommitted staged entries is fine: the
                        // store still ends at the last committed turn.
                        (_, UiEvent::Quit) => return Ok(()),
                        (_, UiEvent::PermissionResponse { .. } | UiEvent::Command { .. }) => {}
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
                    true,
                )
                .await;
                report_branch(&branch, &backend);
            }
        }
    }
}

fn report_branch<B: Backend>(branch: &tokio::sync::watch::Sender<Option<String>>, backend: &B) {
    let read = backend.git_branch();
    branch.send_if_modified(|b| {
        let changed = *b != read;
        *b = read;
        changed
    });
}

fn has_reply_text(msg: &Message) -> bool {
    msg.content
        .iter()
        .any(|b| matches!(b, ContentBlock::Text { text } if !text.trim().is_empty()))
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

#[allow(clippy::too_many_arguments)]
fn turn_request<'a, B: Backend>(
    cfg: &'a AgentConfig,
    model: &'a str,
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
        model,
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
