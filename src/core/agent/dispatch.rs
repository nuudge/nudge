use std::time::Instant;
use tokio::sync::{mpsc, oneshot, watch};

use crate::core::control::SessionMeta;
use crate::core::events::AgentEvent;
use crate::core::host::BrokerHandle;
use crate::core::peer::{PeerFactory, PeerSet};
use crate::core::session::SessionMode;
use crate::llm::{ContentBlock, Message};

use super::{Backend, peer_tools};

// Peer tools are executed here, never by the backend: they act on the loop's `PeerSet`.
// `cut_off` names a tool_use truncated by max_tokens: it is answered with an error, not run.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_tools<B: Backend>(
    assistant_msg: &Message,
    cut_off: Option<&str>,
    agent_tx: &mpsc::Sender<AgentEvent>,
    backend: &mut B,
    peers: &PeerSet,
    factory: &Option<PeerFactory>,
    self_handle: &BrokerHandle,
    state: &watch::Receiver<SessionMeta>,
) -> (Vec<ContentBlock>, bool) {
    let mut tool_results: Vec<ContentBlock> = Vec::new();
    let mut denied = false;

    for block in &assistant_msg.content {
        let ContentBlock::ToolUse { id, name, input } = block else {
            continue;
        };
        let is_peer_tool = peer_tools::is_peer_tool(name);
        let summary = if is_peer_tool {
            peer_tools::summary(name, input)
        } else {
            backend.tool_summary(name, input)
        };
        let _ = agent_tx
            .send(AgentEvent::ToolUseStart {
                id: id.clone(),
                name: name.clone(),
                summary,
            })
            .await;
        tracing::info!(tool = %name, tool_use_id = %id, "tool started");
        let started = Instant::now();

        if cut_off == Some(id.as_str()) {
            let content = "Not run: this tool call was cut off by the output token limit, so its input is incomplete. Split the work into smaller calls (e.g. create the file with part of the content, then append the rest).".to_string();
            tracing::warn!(tool = %name, tool_use_id = %id, "tool call cut off by max_tokens; not run");
            let _ = agent_tx
                .send(AgentEvent::ToolResult {
                    id: id.clone(),
                    content: content.clone(),
                    is_error: true,
                })
                .await;
            tool_results.push(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content,
                is_error: true,
            });
            continue;
        }

        if denied {
            // The API requires a tool_result per tool_use_id.
            let content =
                "Cancelled: a prior tool call in this turn was denied by the user.".to_string();
            tracing::info!(tool = %name, tool_use_id = %id, "tool cancelled after a denial");
            let _ = agent_tx
                .send(AgentEvent::ToolResult {
                    id: id.clone(),
                    content: content.clone(),
                    is_error: true,
                })
                .await;
            tool_results.push(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content,
                is_error: true,
            });
            continue;
        }

        // Read per call, so a mode toggled mid-turn governs the rest of the turn.
        let mode = state.borrow().mode;
        let needs_permission = if is_peer_tool {
            peer_tools::requires_permission(name, mode)
        } else {
            backend.requires_permission(name)
        };
        let (content, is_error) = if mode == SessionMode::Auto && needs_permission {
            (peer_tools::auto_mode_refusal(name), true)
        } else {
            let allowed = if needs_permission && mode != SessionMode::Yolo {
                let summary = if is_peer_tool {
                    peer_tools::permission_summary(name, input)
                } else {
                    backend.permission_summary(name, input)
                };
                let (tx, rx) = oneshot::channel();
                if agent_tx
                    .send(AgentEvent::PermissionRequest {
                        tool_use_id: id.clone(),
                        tool_name: name.clone(),
                        summary,
                        respond: tx,
                    })
                    .await
                    .is_err()
                {
                    return (tool_results, true);
                }
                rx.await.unwrap_or(false)
            } else {
                true
            };

            if allowed {
                let outcome = if is_peer_tool {
                    peer_tools::execute(name, input, peers, factory, self_handle, agent_tx).await
                } else {
                    backend.execute(name, input, agent_tx).await
                };
                match outcome {
                    Ok(c) => (c, false),
                    Err(e) => (format!("Tool execution error: {e:#}"), true),
                }
            } else {
                denied = true;
                // Neutral wording: the denier may be a human or a supervising agent.
                ("Permission to run this tool was denied.".into(), true)
            }
        };

        tracing::info!(
            tool = %name,
            tool_use_id = %id,
            duration_ms = started.elapsed().as_millis() as u64,
            ok = !is_error,
            output_bytes = content.len(),
            "tool finished"
        );
        let _ = agent_tx
            .send(AgentEvent::ToolResult {
                id: id.clone(),
                content: content.clone(),
                is_error,
            })
            .await;

        tool_results.push(ContentBlock::ToolResult {
            tool_use_id: id.clone(),
            content,
            is_error,
        });
    }

    (tool_results, denied)
}
