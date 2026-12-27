use std::path::Path;

use crate::core::events::ControllerEvent;
use crate::llm::{ContentBlock, Response};

pub(crate) fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

pub(super) fn fallback_name(cwd: &Path, id: &str) -> String {
    cwd.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(sanitize_title)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| short_id(id).to_string())
}

pub(super) fn title_prompt(history: &[ControllerEvent]) -> Option<String> {
    let digest = conversation_digest(history)?;
    Some(format!(
        "Below is the start of a coding session.\n\n{digest}\n\nReply with ONLY a short, lowercase, kebab-case title (3-6 words joined by hyphens) describing the task. No quotes, no punctuation, no explanation."
    ))
}

pub(super) fn title_from_response(resp: &Response) -> Option<String> {
    let raw = resp.content.iter().find_map(|b| match b {
        ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    })?;
    let title = sanitize_title(raw);
    (!title.is_empty()).then_some(title)
}

// A resumed history replays steering check-ins as user lines; they describe a peer's
// request, not this session's task.
fn conversation_digest(history: &[ControllerEvent]) -> Option<String> {
    const CAP: usize = 1500;
    let mut out = String::new();
    for ev in history {
        let text = match ev {
            ControllerEvent::UserMessage { text, .. }
                if !text.starts_with("[check-in from peer") =>
            {
                text
            }
            ControllerEvent::AssistantText { text } => text,
            _ => continue,
        };
        if !text.trim().is_empty() {
            out.push_str(text.trim());
            out.push('\n');
        }
        if out.len() >= CAP {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(CAP).collect())
    }
}

fn sanitize_title(raw: &str) -> String {
    const MAX_LEN: usize = 60;
    let mut out = String::new();
    let mut pending_hyphen = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_hyphen && !out.is_empty() {
                out.push('-');
            }
            pending_hyphen = false;
            out.push(c.to_ascii_lowercase());
        } else {
            pending_hyphen = true;
        }
    }
    // All ASCII, so a byte truncation is char-safe.
    out.truncate(MAX_LEN);
    out.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::events::SenderRole;

    fn user(text: &str) -> ControllerEvent {
        ControllerEvent::UserMessage {
            text: text.into(),
            sender: String::new(),
            role: SenderRole::Supervisor,
        }
    }

    #[test]
    fn sanitize_title_kebabs_and_trims() {
        assert_eq!(
            sanitize_title("Fix the Auth Retry Logic!"),
            "fix-the-auth-retry-logic"
        );
        assert_eq!(sanitize_title("  --Hello,  World--  "), "hello-world");
        assert_eq!(sanitize_title("add-user-login"), "add-user-login");
        assert_eq!(sanitize_title("!!! ??? ..."), "");
    }

    #[test]
    fn sanitize_title_caps_length() {
        let long = "word ".repeat(40);
        assert!(sanitize_title(&long).len() <= 60);
    }

    #[test]
    fn title_from_response_normalizes_first_text() {
        let resp = Response {
            content: vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: "sig".into(),
                },
                ContentBlock::Text {
                    text: "  Add User Login Flow  ".into(),
                },
            ],
            stop_reason: "end_turn".into(),
            usage: Default::default(),
            container_id: None,
            warning: None,
            context_cleared: None,
        };
        assert_eq!(
            title_from_response(&resp).as_deref(),
            Some("add-user-login-flow")
        );
    }

    #[test]
    fn title_prompt_none_without_text() {
        assert!(title_prompt(&[]).is_none());
        // Events carrying no conversation text have nothing to summarize.
        let toolish = ControllerEvent::ToolUseStart {
            id: "t".into(),
            name: "Bash".into(),
            summary: "ls".into(),
        };
        assert!(title_prompt(&[toolish]).is_none());
    }

    #[test]
    fn title_prompt_embeds_conversation_digest() {
        let prompt = title_prompt(&[user("Please refactor the parser")]).unwrap();
        assert!(prompt.contains("Please refactor the parser"));
        assert!(prompt.contains("kebab-case"));
    }

    #[test]
    fn title_prompt_skips_replayed_check_ins() {
        let prompt = title_prompt(&[
            user("[check-in from peer ab12] wants to run Bash: ls"),
            user("Fix the login bug"),
        ])
        .unwrap();
        assert!(!prompt.contains("check-in"), "{prompt}");
        assert!(prompt.contains("Fix the login bug"));
    }
}
