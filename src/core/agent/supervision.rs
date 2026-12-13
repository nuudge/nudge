use tokio::sync::mpsc;

use crate::core::events::{AgentEvent, ControllerEvent};
use crate::core::identity::{ClientIdentity, ClientKind};
use crate::core::peer::{PeerId, PeerRegistration, PeerSet, Registered};

// Pends forever without a registrar, so the select arm stays quiet for a peerless session.
pub(crate) async fn recv_registration(
    rx: &mut Option<mpsc::UnboundedReceiver<PeerRegistration>>,
) -> Option<PeerRegistration> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

// Humans are named only in multi-driver sessions; agents always. Keep the prefix formats
// stable — the model learns to reference them. The session log stores the clean text.
pub(super) fn attribute(who: Option<&ClientIdentity>, text: String, multi: bool) -> String {
    match who {
        Some(w) if w.kind == ClientKind::Agent => {
            format!("[message from peer {}]\n{text}", w.name)
        }
        Some(w) if multi && !w.name.is_empty() => {
            format!("[message from {}]\n{text}", w.name)
        }
        _ => text,
    }
}

pub(super) fn attribute_message(
    who: Option<&ClientIdentity>,
    msg: &mut crate::llm::Message,
    multi: bool,
) {
    for block in &mut msg.content {
        if let crate::llm::ContentBlock::Text { text } = block {
            *text = attribute(who, std::mem::take(text), multi);
        }
    }
}

// A check-in is handed to the loop rather than handled here: steering needs its
// conversation, so it runs there, between turns.
pub(crate) struct CheckIn {
    pub pid: PeerId,
    pub tool_use_id: String,
    pub tool_name: String,
    pub summary: String,
}

// Runs in the broker on every peer event. Only a supervised peer's permission requests
// become check-ins; answering others would let e.g. a child rubber-stamp its parent's
// gated calls via first-responder-wins.
pub(crate) fn supervise_peer_event(
    peers: &PeerSet,
    pid: PeerId,
    ev: Option<ControllerEvent>,
) -> (Vec<AgentEvent>, Option<CheckIn>) {
    let name = peers.display_name(pid);
    match ev {
        // `None` from `disconnect`: the edge was dismissed or replaced, not lost.
        None => match peers.disconnect(pid) {
            Some(name) => (
                vec![AgentEvent::Notice {
                    log: true,
                    text: format!("[peer {name}] disconnected"),
                }],
                None,
            ),
            None => (Vec::new(), None),
        },
        Some(ControllerEvent::PermissionRequest {
            tool_use_id,
            tool_name,
            summary,
        }) => {
            if !peers.is_supervised(pid) {
                return (Vec::new(), None);
            }
            tracing::info!(
                peer = %name,
                session = peers.session_id(pid).map(tracing::field::display),
                tool = %tool_name,
                tool_use_id = %tool_use_id,
                "check-in requested"
            );
            let notice = AgentEvent::Notice {
                log: false,
                text: format!("[peer {name}] checks in — {tool_name}: {summary}"),
            };
            let checkin = CheckIn {
                pid,
                tool_use_id,
                tool_name,
                summary,
            };
            (vec![notice], Some(checkin))
        }
        Some(other) => {
            if let Some(line) = activity_line(&other) {
                peers.record_activity(pid, &line);
            }
            // An unsupervised peer's activity belongs to its own session; narrating it
            // would flood this session's clients. Errors are rare and always surfaced.
            let narrate =
                peers.is_supervised(pid) || matches!(other, ControllerEvent::Error { .. });
            let Some(text) = narrate.then(|| peer_notice(&name, &other)).flatten() else {
                return (Vec::new(), None);
            };
            let (kind, tool) = match &other {
                ControllerEvent::AssistantText { .. } => ("text", None),
                ControllerEvent::ToolUseStart { name, .. } => ("tool_use", Some(name)),
                ControllerEvent::PermissionResolved { tool_name, .. } => {
                    ("permission_resolved", Some(tool_name))
                }
                _ => ("error", None),
            };
            tracing::info!(
                peer = %name,
                session = peers.session_id(pid).map(tracing::field::display),
                kind,
                tool = tool.map(tracing::field::display),
                "peer activity"
            );
            (vec![AgentEvent::Notice { log: false, text }], None)
        }
    }
}

// Resolves the "connecting…" line on both sides.
pub(crate) fn take_registration(reg: PeerRegistration, peers: &PeerSet) -> AgentEvent {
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
    AgentEvent::Notice { log: true, text }
}

// Unprefixed: the check-in header already names the peer.
fn activity_line(ev: &ControllerEvent) -> Option<String> {
    match ev {
        ControllerEvent::AssistantText { text } => Some(format!("said: {text}")),
        // "requested", not "ran": ToolUseStart fires before the peer's permission gate,
        // so past tense would claim the very call being judged already executed.
        ControllerEvent::ToolUseStart {
            name: tool,
            summary,
            ..
        } => Some(format!("requested {tool}: {summary}")),
        ControllerEvent::ToolResult {
            content, is_error, ..
        } => {
            if *is_error {
                let first = content.lines().next().unwrap_or("");
                Some(format!("-> error: {first}"))
            } else {
                Some("-> ok".to_string())
            }
        }
        _ => None,
    }
}

// Text is clipped: a notice is a glance, the full report arrives via MessagePeer.
pub(super) fn peer_notice(name: &str, ev: &ControllerEvent) -> Option<String> {
    const NOTICE_CHARS_CAP: usize = 160;
    match ev {
        ControllerEvent::AssistantText { text } => {
            let mut t: String = text.chars().take(NOTICE_CHARS_CAP).collect();
            if t.chars().count() < text.chars().count() {
                t.push('…');
            }
            Some(format!("[peer {name}] {t}"))
        }
        ControllerEvent::ToolUseStart {
            name: tool,
            summary,
            ..
        } => Some(format!("[peer {name}] uses {tool}: {summary}")),
        ControllerEvent::PermissionResolved { tool_name, allow } => Some(format!(
            "[peer {name}] {} {tool_name}",
            if *allow { "allowed" } else { "denied" }
        )),
        ControllerEvent::Error { message } => Some(format!("[peer {name}] error: {message}")),
        _ => None,
    }
}
