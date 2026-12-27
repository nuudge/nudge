use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::control::peers::register_edge;
use super::super::events::{AgentEvent, UiEvent};
use super::super::host::BrokerHandle;
use super::super::peer::{PeerFactory, PeerSet, SpawnRequest};
use crate::core::identity::Author;
use crate::core::session::SessionMode;
use crate::llm::{ContentBlock, Message, SystemBlock};

pub(super) const MESSAGE_PEER: &str = "MessagePeer";
pub(super) const SPAWN: &str = "Spawn";
pub(super) const RESPOND_TO_PEER: &str = "RespondToPeer";
pub(super) const DISMISS_PEER: &str = "DismissPeer";

pub(super) fn is_peer_tool(name: &str) -> bool {
    name == MESSAGE_PEER || name == SPAWN || name == RESPOND_TO_PEER || name == DISMISS_PEER
}

// Sent as a trailing, uncached system block so roster changes never bust the cached prefix.
pub(super) fn roster_system_text(peers: &PeerSet) -> Option<String> {
    let infos = peers.infos();
    if infos.is_empty() {
        return None;
    }
    let mut out = String::from(
        "You are connected to these peer agents. Address one by its exact \
             name with the MessagePeer tool:",
    );
    let parent = peers.spawner_id().map(|id| peers.display_name(id));
    for p in infos {
        let role = if p.supervised {
            "subagent you spawned"
        } else if parent.as_ref() == Some(&p.name) {
            "your parent"
        } else {
            "peer"
        };
        out.push_str(&format!("\n- {} ({role})", p.name));
    }
    Some(out)
}

// Spawn spends tokens and dismissal kills in-flight work, so the human gates both;
// enabling auto or yolo mode is their consent. MessagePeer and RespondToPeer need no gate.
pub(super) fn requires_permission(name: &str, mode: SessionMode) -> bool {
    mode == SessionMode::Normal && (name == SPAWN || name == DISMISS_PEER)
}

// An error result, not a denial: a denial parks the loop waiting for human guidance,
// while an error lets the model delegate in the same turn.
pub(super) fn auto_mode_refusal(name: &str) -> String {
    format!(
        "Auto mode is on: you supervise and do not run {name} yourself. Send the work to \
         your subagent with MessagePeer, or Spawn one if you have none. Read, Grep, Glob \
         and other read-only tools remain available."
    )
}

// Trailing and uncached like the roster block, so toggling a mode never busts the
// cached stable prefix.
pub(super) fn mode_system_block(mode: SessionMode) -> Option<SystemBlock> {
    let text = match mode {
        SessionMode::Normal => return None,
        SessionMode::Auto => AUTO_MODE_TEXT,
        SessionMode::Yolo => YOLO_MODE_TEXT,
    };
    Some(SystemBlock {
        text: text.into(),
        cache: false,
    })
}

const AUTO_MODE_TEXT: &str = "## Auto mode is on

The user has stepped away and asked you to work hands-off. Nothing reaches the user until you report — no permission prompts, no escalations. Your own calls to any tool that would normally ask permission — Bash, Edit, CreateNew, load_tool, and MCP tools that aren't read-only — are refused in auto mode; Read, Grep, Glob and other read-only tools work.

Deciding what to do with each user message:
- Answer it yourself when it is conversation, or a question you can answer from what you know or with a quick look using Read, Grep and Glob.
- Delegate it to your subagent when it changes files or needs commands (builds, tests, git, scripts), or when it is a large investigation whose details you don't need in your own context.

Working with your subagent:
- Keep one subagent for the whole session. Spawn it the first time you need to delegate, then send every later task to it with MessagePeer, even unrelated ones. Spawn another only if it was dismissed or has ended, or the user asks for parallel work.
- Dismiss a subagent only when the user asks you to — never just because its task is done.
- Make each task self-contained: the goal, the relevant context from this conversation, constraints, and what to report back. Then end your turn; the subagent's check-ins and report wake you.
- If the user messages you while the subagent is working, relay what matters to it with MessagePeer.
- When the subagent reports, check the result and tell the user what was done. End with a \"Needs you\" list of every step that was skipped for the user to handle, or say there is none.

Deciding check-ins with RespondToPeer (approve or deny — there is no escalate in auto mode):
- approve: calls that serve the assigned task and stay within the working directory — edits, builds, tests, read-only commands, local git operations such as add, commit, and diff.
- deny, with a message saying what to do instead: off-task work, retrying an approach that already failed, anything against the project instructions.
- deny, with a message to skip the step, continue with the rest, and list it under \"Needs you\" in its report: deleting anything the task did not create, git push or history rewrites (reset --hard, rebase, force), writes outside the working directory, installing or upgrading packages, network access to hosts the task doesn't call for, and anything irreversible or that you are unsure about.";

const YOLO_MODE_TEXT: &str = "## Yolo mode is on

The user is here and has turned off permission prompts for your own tool calls: they run without asking. That makes executing work yourself riskier, so delegate it.

- Do directly: answering, research and code survey (Read, Grep, Glob, read-only commands), discussing the approach with the user, writing a `PLAN-*.md`, and small, obvious fixes.
- Delegate to a subagent: multi-file changes, long-running work, anything with a written plan, and any task you'd want reviewed. Give it a self-contained task (goal, context, constraints, what to report), then review its check-ins and its result before telling the user it's done. Escalate a check-in to the user when it's destructive, irreversible or outside the task.
- Permissions being off doesn't change the rule on destructive or hard-to-reverse actions: ask the user in the conversation first.";

pub(super) fn permission_summary(name: &str, input: &Value) -> String {
    match name {
        SPAWN => {
            let task = input.get("task").and_then(Value::as_str);
            match input.get("revive").and_then(Value::as_str) {
                Some(child) => format!(
                    "revive subagent {child}{}",
                    task.map(|t| format!(" — task: {t}")).unwrap_or_default()
                ),
                None => format!("spawn a subagent — task: {}", task.unwrap_or("?")),
            }
        }
        DISMISS_PEER => {
            let peer = input.get("peer").and_then(Value::as_str).unwrap_or("?");
            format!("dismiss subagent {peer} (it exits a minute later; transcript persists)")
        }
        _ => summary(name, input),
    }
}

// Appended after the backend's tools so the cached stable prefix is never invalidated.
pub(super) fn schemas(peers: &PeerSet, factory: &Option<PeerFactory>, auto: bool) -> Vec<Value> {
    let mut out = Vec::new();
    if factory.is_some() {
        out.push(json!({
            "name": SPAWN,
            "description": "Spawn a subagent: a full peer agent in this directory with \
                the same tools, skills and project instructions as you, started on the \
                given task. The result reports its name (e.g. 'ab12cd34') and \
                session id — the spawn is now part of your conversation, so you can refer \
                to it later. A subagent runs as its own process and outlives this \
                session: after a restart, or once you hold no edge to it, pass its name \
                or session id as 'revive' to supervise it again with its context intact \
                ('task', if given, is then sent as its next message). Only your own \
                subagents can be revived. The \
                subagent works autonomously; its activity surfaces to you as \
                '[peer …]' notices, and you can address it with MessagePeer. It has a \
                standing obligation to message you its result when done or blocked — \
                still state in the task what you expect back and in what form. Its \
                messages and check-ins arrive on their own and wake you — never poll, \
                sleep, or busy-wait for it; simply end your turn. Use a subagent for \
                a self-contained task that can proceed in parallel; do not spawn one \
                for work you can do directly in a few steps.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "The subagent's assignment. Self-contained and \
                            specific: a new subagent starts with no context beyond this text."
                    },
                    "revive": {
                        "type": "string",
                        "description": "Name, short id or session id of a subagent you spawned \
                            earlier, to reclaim instead of spawning a new one."
                    }
                }
            }
        }));
    }
    if factory.is_some() || !peers.is_empty() {
        out.push(json!({
            "name": MESSAGE_PEER,
            "description": "Send a message to a peer agent you hold a connection to (a \
                subagent you spawned, or the agent that spawned you). The message arrives \
                as that agent's next instruction and triggers a turn on its side; use it to \
                assign follow-up work, ask a question, or report a result. Put everything \
                you have for one peer in a single message — consecutive messages to the same \
                peer are merged into one turn, so extra calls only cost tokens. Message a peer \
                only when it advances the task — never to acknowledge an acknowledgment or \
                exchange pleasantries: needless replies ping-pong between agents \
                indefinitely. Peer names appear in your transcript (e.g. in '[message from \
                peer …]' turns).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "peer": {
                        "type": "string",
                        "description": "The peer's name, e.g. 'ab12cd34'."
                    },
                    "message": {
                        "type": "string",
                        "description": "What to tell the peer. Self-contained: the peer sees \
                            your message, not your transcript."
                    }
                },
                "required": ["peer", "message"]
            }
        }));
    }
    if peers.has_supervised() {
        // Nothing may wait on the absent human in auto mode.
        let (verdicts, escalate_text) = if auto {
            (json!(["approve", "deny"]), "")
        } else {
            (
                json!(["approve", "deny", "escalate"]),
                " 'escalate' hands the decision to your own user when you cannot judge \
                 it (irreversible actions, unclear intent, anything destructive).",
            )
        };
        out.push(json!({
            "name": RESPOND_TO_PEER,
            "description": format!("Deliver your verdict on a subagent's pending permission \
                check-in. Only meaningful while a check-in is being decided; calling it \
                at any other time is an error. Verdicts: \
                'approve' lets the subagent's tool call run; 'deny' blocks it — set \
                'message' to explain or redirect (it arrives as the subagent's next \
                instruction).{escalate_text}"),
            "input_schema": {
                "type": "object",
                "properties": {
                    "verdict": {
                        "type": "string",
                        "enum": verdicts
                    },
                    "message": {
                        "type": "string",
                        "description": "For 'deny': the correction or redirect the \
                            subagent should follow instead. Ignored otherwise."
                    }
                },
                "required": ["verdict"]
            }
        }));
        out.push(json!({
            "name": DISMISS_PEER,
            "description": "Let go of a subagent you spawned. With no one left to \
                supervise it, it exits about a minute later (any in-flight work stops); \
                its transcript persists on disk, and Spawn with 'revive' reclaims it. \
                Use it when the subagent's task is done and you no longer need it, or \
                when it is stuck beyond redirection. Only subagents you spawned can be \
                dismissed.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "peer": {
                        "type": "string",
                        "description": "The subagent's name, e.g. 'ab12cd34'."
                    }
                },
                "required": ["peer"]
            }
        }));
    }
    out
}

pub(super) fn summary(name: &str, input: &Value) -> String {
    match name {
        SPAWN => match input.get("revive").and_then(Value::as_str) {
            Some(child) => format!("revive {child}"),
            None => truncated(input.get("task").and_then(Value::as_str).unwrap_or("?"), 80),
        },
        RESPOND_TO_PEER => {
            let verdict = input.get("verdict").and_then(Value::as_str).unwrap_or("?");
            verdict.to_string()
        }
        DISMISS_PEER => {
            let peer = input.get("peer").and_then(Value::as_str).unwrap_or("?");
            format!("dismiss {peer}")
        }
        _ => {
            let peer = input.get("peer").and_then(Value::as_str).unwrap_or("?");
            let msg = input.get("message").and_then(Value::as_str).unwrap_or("");
            format!("to {peer}: {}", truncated(msg, 80))
        }
    }
}

fn truncated(s: &str, max: usize) -> String {
    let mut t: String = s.chars().take(max).collect();
    if t.len() < s.len() {
        t.push('…');
    }
    t
}

// Notices and plain text never reach the spawner's model, so a turn it asked for that
// ends without a MessagePeer back would leave it idle. A human's turn isn't its business.
// A `failed` turn (API error, iteration limit) always wakes it: an earlier "on it" in the
// turn didn't report the failure.
pub(super) async fn wake_spawner(
    peers: &PeerSet,
    who: Option<&Author>,
    turn: &[Message],
    reason: &str,
    failed: bool,
) {
    let Some(spawner) = peers.spawner_id() else {
        return;
    };
    let author_session = who.and_then(|a| a.who.session_id.as_deref());
    if author_session.is_none() || author_session != peers.session_id(spawner).as_deref() {
        return;
    }
    let reported = turn.iter().flat_map(|m| &m.content).any(|b| match b {
        ContentBlock::ToolUse { name, input, .. } if name == MESSAGE_PEER => input
            .get("peer")
            .and_then(Value::as_str)
            .is_some_and(|p| matches!(peers.find(p), Ok(Some(id)) if id == spawner)),
        _ => false,
    });
    if reported && !failed {
        return;
    }
    let mut text = if failed {
        format!("My turn stopped early: {reason}.")
    } else {
        format!("My turn ended without a MessagePeer to you: {reason}.")
    };
    let last_text = turn
        .iter()
        .rev()
        .filter(|m| m.role == "assistant")
        .flat_map(|m| m.content.iter().rev())
        .find_map(|b| match b {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        });
    if let Some(last) = last_text {
        text.push_str(&format!(
            "\n\nMy last text:\n{}",
            truncated(last.trim(), 400)
        ));
    }
    let _ = peers.drive(spawner, UiEvent::UserMessage { text }).await;
}

// The Spawn tool_result is what makes the parent durably aware of its child. MessagePeer
// drives the same path a human message takes into that agent.
pub(super) async fn execute(
    name: &str,
    input: &Value,
    peers: &PeerSet,
    factory: &Option<PeerFactory>,
    self_handle: &BrokerHandle,
    agent_tx: &mpsc::Sender<AgentEvent>,
) -> Result<String> {
    match name {
        SPAWN => {
            let task = input.get("task").and_then(Value::as_str).map(String::from);
            let request = match input.get("revive").and_then(Value::as_str) {
                Some(child) => SpawnRequest::Revive {
                    child: child.to_string(),
                    task: task.clone(),
                },
                None => match &task {
                    Some(task) => SpawnRequest::New { task: task.clone() },
                    None => bail!("Spawn requires a 'task' or a 'revive' string"),
                },
            };
            let Some(factory) = factory else {
                bail!("this agent cannot spawn subagents");
            };
            // Reclaiming would be refused anyway: this session is already its answerer.
            if let SpawnRequest::Revive { child, task } = &request
                && let Some(id) = peers.find(child)?
                && peers.is_supervised(id)
            {
                let name = peers.display_name(id);
                let Some(text) = task.clone() else {
                    return Ok(format!("already supervising {name}"));
                };
                peers
                    .drive(id, UiEvent::UserMessage { text: text.clone() })
                    .await?;
                return Ok(format!(
                    "already supervising {name}; it is now working on: {text}"
                ));
            }
            let revived = matches!(request, SpawnRequest::Revive { .. });
            let reg = factory(request, self_handle.clone()).await?;
            let peer_name = reg.who.name.clone();
            let session_id = reg.who.session_id.clone().unwrap_or_default();
            let (_, backfill) = register_edge(reg, peers);
            for ev in backfill {
                let _ = agent_tx.send(ev).await;
            }
            let verb = if revived { "revived" } else { "spawned" };
            Ok(match task {
                Some(task) => format!(
                    "{verb} peer {peer_name} (session {session_id}); it is now working on: {task}"
                ),
                None => format!(
                    "{verb} peer {peer_name} (session {session_id}); you supervise it again"
                ),
            })
        }
        // During steering the verdict call is handled by the steering turn, never here.
        RESPOND_TO_PEER => bail!("no pending peer check-in to respond to"),
        // Dropping the edge leaves the child with no answerer, so its process exits after
        // the linger.
        DISMISS_PEER => {
            let Some(peer) = input.get("peer").and_then(Value::as_str) else {
                bail!("DismissPeer requires a 'peer' string");
            };
            let Some(id) = peers.find(peer)? else {
                if let Some(name) = peers.find_disconnected(peer) {
                    bail!("peer {name} has disconnected");
                }
                bail!(
                    "no peer named '{peer}'; current peers: {}",
                    peers.roster().join(", ")
                );
            };
            if !peers.is_supervised(id) {
                bail!("cannot dismiss '{peer}': not a subagent you spawned");
            }
            peers.remove(id);
            Ok(format!(
                "dismissed {peer}; it exits within a minute unless revived (the transcript persists on disk)"
            ))
        }
        _ => {
            let Some(peer) = input.get("peer").and_then(Value::as_str) else {
                bail!("MessagePeer requires a 'peer' string");
            };
            let Some(message) = input.get("message").and_then(Value::as_str) else {
                bail!("MessagePeer requires a 'message' string");
            };
            let Some(id) = peers.find(peer)? else {
                if let Some(name) = peers.find_disconnected(peer) {
                    bail!("peer {name} has disconnected");
                }
                let roster = peers.roster();
                if roster.is_empty() {
                    bail!("no peer named '{peer}': you currently hold no peers");
                }
                bail!(
                    "no peer named '{peer}'; current peers: {}",
                    roster.join(", ")
                );
            };
            peers
                .drive(
                    id,
                    UiEvent::UserMessage {
                        text: message.to_string(),
                    },
                )
                .await?;
            Ok(format!("message sent to {peer}"))
        }
    }
}
