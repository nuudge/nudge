use crate::core::events::{ControllerEvent, ModelInfo};
use crate::llm::{ContentBlock, Response};

const TAIL_CHARS: usize = 4000;
const FIRST_CHARS: usize = 800;
const SUMMARY_TARGET_CHARS: usize = 300;
// Slack over the requested length, so a slight overrun is kept whole rather than cut.
const SUMMARY_CHARS: usize = 360;

// A resumed history replays steering check-ins as user lines; they describe a peer's
// request, not this session's task.
pub(super) fn conversation_text(ev: &ControllerEvent) -> Option<&str> {
    let text = match ev {
        ControllerEvent::UserMessage { text, .. } if !text.starts_with("[check-in from peer") => {
            text
        }
        ControllerEvent::AssistantText { text } => text,
        _ => return None,
    };
    Some(text.trim()).filter(|t| !t.is_empty())
}

// The Models API lists newest first, so this is the newest Haiku.
pub(super) fn summary_model(models: &[ModelInfo], current: &str) -> String {
    models
        .iter()
        .find(|m| m.id.contains("haiku"))
        .map_or(current, |m| &m.id)
        .to_string()
}

// The first request says what the session is for; the tail says what it's doing now.
pub(super) fn summary_prompt(history: &[ControllerEvent]) -> Option<String> {
    let mut texts = history.iter().filter_map(conversation_text);
    let first = texts.next()?;
    let mut tail = Vec::new();
    let mut len = 0;
    for text in texts.rev() {
        if len >= TAIL_CHARS {
            break;
        }
        len += text.chars().count();
        tail.push(text);
    }
    tail.reverse();
    let tail = tail.join("\n");
    let skip = tail.chars().count().saturating_sub(TAIL_CHARS);
    let tail: String = tail.chars().skip(skip).collect();
    let first: String = first.chars().take(FIRST_CHARS).collect();
    Some(format!(
        "Below is a coding session: its first request, then its most recent messages.\n\n<first>\n{first}\n</first>\n\n<recent>\n{tail}\n</recent>\n\nSummarize the session in 2-3 short sentences (at most {SUMMARY_TARGET_CHARS} characters in total): the overall goal, what is done, and the current focus. Plain prose, no quotes, no preamble, no lists."
    ))
}

pub(super) fn summary_from_response(resp: &Response) -> Option<String> {
    let text = resp
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= SUMMARY_CHARS {
        return Some(text);
    }
    let mut cut: String = text.chars().take(SUMMARY_CHARS - 1).collect();
    if let Some(space) = cut.rfind(' ') {
        cut.truncate(space);
    }
    Some(format!("{}…", cut.trim_end_matches([',', ';', ':', ' '])))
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

    fn assistant(text: &str) -> ControllerEvent {
        ControllerEvent::AssistantText { text: text.into() }
    }

    fn model(id: &str) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            label: id.into(),
            context_window: None,
        }
    }

    fn text_response(blocks: &[&str]) -> Response {
        Response {
            content: blocks
                .iter()
                .map(|t| ContentBlock::Text { text: (*t).into() })
                .collect(),
            stop_reason: "end_turn".into(),
            usage: Default::default(),
            container_id: None,
            warning: None,
            context_cleared: None,
        }
    }

    #[test]
    fn the_newest_haiku_is_picked_else_the_session_model() {
        let models = [
            model("claude-opus-4-6"),
            model("claude-haiku-4-5"),
            model("claude-3-5-haiku"),
        ];
        assert_eq!(summary_model(&models, "cur"), "claude-haiku-4-5");
        assert_eq!(summary_model(&models[..1], "cur"), "cur");
    }

    #[test]
    fn the_prompt_keeps_the_first_request_and_a_capped_tail() {
        assert!(summary_prompt(&[]).is_none());
        assert!(summary_prompt(&[user("[check-in from peer ab] wants Bash")]).is_none());

        let mut history = vec![
            user("[check-in from peer ab] wants Bash"),
            user("fix the login bug"),
        ];
        history.extend((0..80).map(|i| assistant(&format!("step{i:02} {}", "x".repeat(90)))));
        let prompt = summary_prompt(&history).unwrap();
        assert!(!prompt.contains("check-in"), "{prompt}");
        assert!(prompt.contains("<first>\nfix the login bug\n</first>"));
        assert!(prompt.contains("step79"));
        assert!(!prompt.contains("step30"), "the tail is capped");
        let recent = prompt.split("<recent>\n").nth(1).unwrap();
        let recent = recent.split("\n</recent>").next().unwrap();
        assert_eq!(recent.chars().count(), TAIL_CHARS);
    }

    #[test]
    fn the_summary_joins_its_lines_and_keeps_every_sentence() {
        let resp = text_response(&["\n  Fixing the login bug.  \nTests pass;\n", "now on docs."]);
        assert_eq!(
            summary_from_response(&resp).as_deref(),
            Some("Fixing the login bug. Tests pass; now on docs.")
        );
        assert!(summary_from_response(&text_response(&["  \n"])).is_none());
    }

    #[test]
    fn an_overlong_summary_is_cut_at_a_word_with_an_ellipsis() {
        let long = "alpha beta, ".repeat(60);
        let summary = summary_from_response(&text_response(&[&long])).unwrap();
        assert!(summary.chars().count() <= SUMMARY_CHARS, "{summary}");
        assert!(
            summary.ends_with("alpha…") || summary.ends_with("beta…"),
            "cut at a whole word, trailing comma dropped: {summary}"
        );
    }
}
