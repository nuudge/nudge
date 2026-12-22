use crate::core::identity::{ClientIdentity, ClientKind};
use crate::core::peer::PeerId;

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

// Broker input the loop takes only between turns: steering and alerts add to its
// conversation, which mid-turn would split a tool_use from its tool_result.
pub(crate) enum PeerInput {
    CheckIn(CheckIn),
    // A supervised peer was lost or went silent. It becomes an unattributed user turn, so
    // it never wakes a spawner.
    Alert(String),
}

// A check-in is handed to the loop rather than handled here: steering needs its
// conversation, so it runs there, between turns.
pub(crate) struct CheckIn {
    pub pid: PeerId,
    pub tool_use_id: String,
    pub tool_name: String,
    pub summary: String,
}
