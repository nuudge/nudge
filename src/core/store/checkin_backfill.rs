use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::{SessionStore, now};
use crate::llm::{ContentBlock, Message};

const MARKER: &str = "checkin_backfill";

impl SessionStore {
    // Marks the steering turns saved before messages carried `checkin`, recognised by
    // shape. Runs once per database; the marker commits with the marks.
    pub fn backfill_checkins(&mut self) -> Result<()> {
        // Checked before taking the write lock, which every later open would otherwise
        // contend for; re-checked under it in case another process just finished.
        if marker_set(&self.conn)? {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("starting check-in backfill")?;
        if marker_set(&tx)? {
            return Ok(());
        }
        let prompts = tx
            .prepare(
                "SELECT session_id, ordinal, content FROM messages
                 WHERE role = 'user' AND sender_kind IS NULL AND superseded = 0
                   AND instr(content, '[check-in from peer ') > 0",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("finding check-in prompts")?;
        let mut next = tx.prepare(
            "SELECT content FROM messages
             WHERE session_id = ?1 AND ordinal BETWEEN ?2 + 1 AND ?2 + 3 AND superseded = 0
             ORDER BY ordinal",
        )?;
        let mut marked = Vec::new();
        for (session_id, ordinal, prompt) in prompts {
            let mut turn = vec![prompt];
            turn.extend(
                next.query_map(params![session_id, ordinal], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
            // Unparseable rows are no match: Session::open reports them on resume.
            let messages: Option<Vec<Message>> =
                turn.iter().map(|c| serde_json::from_str(c).ok()).collect();
            if messages.is_some_and(|m| is_steering_turn(&m)) {
                marked.push((session_id, ordinal));
            }
        }
        drop(next);
        for (session_id, ordinal) in &marked {
            tx.execute(
                "UPDATE messages SET checkin = 1
                 WHERE session_id = ?1 AND ordinal BETWEEN ?2 AND ?2 + 3",
                params![session_id, ordinal],
            )
            .context("marking a check-in turn")?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            params![MARKER, now()],
        )
        .context("recording check-in backfill marker")?;
        tx.commit().context("committing check-in backfill")?;
        tracing::info!(turns = marked.len(), "check-in turns backfilled");
        Ok(())
    }
}

fn marker_set(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM meta WHERE key = ?1", params![MARKER], |_| {
            Ok(())
        })
        .optional()
        .context("reading check-in backfill marker")?
        .is_some())
}

// The tool name is spelled out: this matches what older binaries saved.
fn is_steering_turn(turn: &[Message]) -> bool {
    let [prompt, call, result, close] = turn else {
        return false;
    };
    let opens = prompt.role == "user"
        && matches!(prompt.content.as_slice(),
            [ContentBlock::Text { text }] if text.starts_with("[check-in from peer "));
    let call_id = match call.content.as_slice() {
        [ContentBlock::ToolUse { id, name, .. }]
            if call.role == "assistant" && name == "RespondToPeer" =>
        {
            id
        }
        _ => return false,
    };
    let answered = result.role == "user"
        && matches!(result.content.as_slice(),
            [ContentBlock::ToolResult { tool_use_id, is_error: false, .. }] if tool_use_id == call_id);
    let closes = close.role == "assistant"
        && matches!(close.content.as_slice(), [ContentBlock::Text { .. }]);
    opens && answered && closes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::events::SenderRole;
    use crate::core::identity::{Author, ClientIdentity};

    fn append(s: &mut SessionStore, session: &str, message: Message) {
        let json = serde_json::to_string(&message).unwrap();
        s.append_message(session, &message.role, &json, None, false)
            .unwrap();
    }

    fn text(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn steering_turn(id: &str, is_error: bool) -> [Message; 4] {
        [
            text("user", "[check-in from peer c1] wants to run Bash: ls"),
            Message {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse {
                    id: id.into(),
                    name: "RespondToPeer".into(),
                    input: serde_json::json!({"verdict": "approve"}),
                }],
            },
            Message {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: id.into(),
                    content: "Approved c1's Bash call.".into(),
                    is_error,
                }],
            },
            text("assistant", "Approved c1's Bash call."),
        ]
    }

    fn marks(s: &SessionStore, session: &str) -> Vec<bool> {
        s.load_transcript(session)
            .unwrap()
            .iter()
            .map(|r| r.checkin)
            .collect()
    }

    #[test]
    fn marks_steering_turns_by_shape_only() {
        let mut s = SessionStore::open_in_memory().unwrap();
        s.insert_session("a", "/p", None, None).unwrap();
        append(&mut s, "a", text("user", "fix it"));
        append(&mut s, "a", text("assistant", "on it"));
        for m in steering_turn("tu1", false) {
            append(&mut s, "a", m);
        }
        append(
            &mut s,
            "a",
            text("user", "[check-in from peer c1] typed by hand"),
        );
        append(&mut s, "a", text("assistant", "odd, but ok"));
        for m in steering_turn("tu2", true) {
            append(&mut s, "a", m);
        }

        s.insert_session("b", "/p", None, None).unwrap();
        for m in steering_turn("tu3", false) {
            append(&mut s, "b", m);
        }
        s.mark_superseded_after("b", -1).unwrap();

        s.insert_session("c", "/p", None, None).unwrap();
        let human = Author {
            who: ClientIdentity::human("alice"),
            role: SenderRole::Supervisor,
        };
        let [prompt, rest @ ..] = steering_turn("tu4", false);
        let json = serde_json::to_string(&prompt).unwrap();
        s.append_message("c", "user", &json, Some(&human), false)
            .unwrap();
        for m in rest {
            append(&mut s, "c", m);
        }

        s.backfill_checkins().unwrap();

        let (f, t) = (false, true);
        assert_eq!(
            marks(&s, "a"),
            [f, f, t, t, t, t, f, f, f, f, f, f],
            "the real turn only: not the typed prefix, not the erroring call"
        );
        let superseded: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'b' AND checkin = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(superseded, 0, "superseded rows are left alone");
        assert_eq!(
            marks(&s, "c"),
            [f; 4],
            "a prompt with a sender is not a check-in"
        );
    }

    #[test]
    fn runs_once() {
        let mut s = SessionStore::open_in_memory().unwrap();
        s.insert_session("a", "/p", None, None).unwrap();
        s.backfill_checkins().unwrap();
        for m in steering_turn("tu1", false) {
            append(&mut s, "a", m);
        }
        s.backfill_checkins().unwrap();
        assert_eq!(marks(&s, "a"), [false; 4]);
    }
}
