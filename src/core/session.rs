use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::core::events::SenderRole;
use crate::core::identity::{Author, ClientIdentity};
use crate::core::store::{SessionState, SessionStore};
use crate::llm::{ContentBlock, Message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    Normal,
    Auto,
    Yolo,
}

// Name and mode live in the control plane's `SessionMeta`; this keeps only what the
// loop needs to log the conversation.
pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    store: SessionStore,
    // The in-flight turn's entries, flushed on `commit` or dropped on `rollback`, so the
    // store only ever holds the committed prefix the live model kept.
    staged: Vec<(Message, Option<Author>, bool)>,
}

// Stored text is clean: attribution (peer prefix, UI stamp) is derived from `sender`
// at build time. Entries without a sender may carry an already-baked prefix.
pub struct LoggedMessage {
    pub message: Message,
    pub sender: Option<ClientIdentity>,
    // `None` for messages logged before roles were recorded.
    pub sender_role: Option<SenderRole>,
    // Part of a turn that decided a supervised peer's check-in.
    pub checkin: bool,
}

pub struct Resumed {
    pub session: Session,
    // Metadata on the row only; the uuid stays the identity, so renaming never breaks resume.
    pub name: Option<String>,
    pub mode: SessionMode,
    pub summary: Option<String>,
    pub entries: Vec<LoggedMessage>,
    pub dropped: usize,
    // Closing entries appended to finish an interrupted turn.
    pub added: usize,
}

impl Session {
    pub fn create(cwd: PathBuf, store: SessionStore) -> Result<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        store.insert_session(&id, &cwd.display().to_string(), None, None)?;
        Ok(Self {
            id,
            cwd,
            store,
            staged: Vec::new(),
        })
    }

    // Brings the transcript to a state the Messages API accepts: an unanswered trailing
    // prompt is marked superseded, and an interrupted turn is closed rather than dropped.
    pub fn open(id: &str, cwd: PathBuf, store: SessionStore) -> Result<Resumed> {
        let row = store
            .session(id)?
            .with_context(|| format!("no session {id} in the store"))?;
        let mode = store.mode(id)?;
        let summary = store.summary(id)?;
        store.set_state(id, SessionState::Running)?;

        let mut ordinals = Vec::new();
        let mut entries: Vec<LoggedMessage> = Vec::new();
        for msg_row in store.load_transcript(id)? {
            let message: Message = serde_json::from_str(&msg_row.content).with_context(|| {
                format!(
                    "invalid message at ordinal {} of session {id}",
                    msg_row.ordinal
                )
            })?;
            ordinals.push(msg_row.ordinal);
            entries.push(LoggedMessage {
                message,
                sender: msg_row.sender,
                sender_role: msg_row.sender_role,
                checkin: msg_row.checkin,
            });
        }

        let original_len = entries.len();
        drop_unanswered_prompts(&mut entries);
        let dropped = original_len - entries.len();
        if dropped > 0 {
            let last_kept = match entries.len() {
                0 => -1,
                n => ordinals[n - 1],
            };
            store.mark_superseded_after(id, last_kept)?;
        }

        let mut session = Self {
            id: id.to_string(),
            cwd,
            store,
            staged: Vec::new(),
        };
        // Persisted so the store keeps matching what the model is sent.
        let closing = closing_message(&entries);
        let added = usize::from(closing.is_some());
        if let Some(message) = closing {
            session.log_from(&message, None)?;
            entries.push(LoggedMessage {
                message,
                sender: None,
                sender_role: None,
                checkin: false,
            });
        }

        Ok(Resumed {
            session,
            name: row.name,
            mode,
            summary,
            entries,
            dropped,
            added,
        })
    }

    // Computed daemon-side (it knows HOME) so a remote client just renders the string.
    pub fn cwd_display(&self) -> String {
        tilde_path(&self.cwd)
    }

    // `message` must be the clean, unattributed form (see `LoggedMessage`). Serialized
    // once and stored byte-exact, which the floating cache breakpoint depends on.
    pub fn log_from(&mut self, message: &Message, sender: Option<&Author>) -> Result<i64> {
        self.append(message, sender, false)
    }

    fn append(&mut self, message: &Message, sender: Option<&Author>, checkin: bool) -> Result<i64> {
        let content = serde_json::to_string(message).context("serializing message")?;
        self.store
            .append_message(&self.id, &message.role, &content, sender, checkin)
    }

    // `message` must be the clean, unattributed form (see `LoggedMessage`).
    pub fn stage(&mut self, message: &Message, sender: Option<&Author>) {
        self.staged.push((message.clone(), sender.cloned(), false));
    }

    pub fn stage_checkin(&mut self, message: &Message) {
        self.staged.push((message.clone(), None, true));
    }

    pub fn commit(&mut self) -> Result<()> {
        let mut ordinals = None;
        for (message, sender, checkin) in std::mem::take(&mut self.staged) {
            let ordinal = self.append(&message, sender.as_ref(), checkin)?;
            ordinals = Some((ordinals.map_or(ordinal, |(first, _)| first), ordinal));
        }
        if let Some((first, last)) = ordinals {
            tracing::info!(first, last, "turn committed");
        }
        Ok(())
    }

    pub fn rollback(&mut self) {
        self.staged.clear();
    }

    // A crash never reaches this, leaving 'running'; last_activity is the staleness signal.
    pub fn end(&self) -> Result<()> {
        self.store.set_state(&self.id, SessionState::Ended)
    }
}

// Lives in `core` so the daemon seed and the agent loop format the cwd identically.
pub fn tilde_path(path: &Path) -> String {
    let display = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => match display.strip_prefix(&home) {
            Some("") => "~".into(),
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => display,
        },
        _ => display,
    }
}

// Drops trailing prompts that never got a reply; kept, they would be merged into the
// next prompt as if sent with it.
fn drop_unanswered_prompts(entries: &mut Vec<LoggedMessage>) {
    while entries.last().is_some_and(|e| {
        e.message.role == "user"
            && !e
                .message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
    }) {
        entries.pop();
    }
}

// Error tool_results for the tool calls an interrupted turn left unanswered, so the API
// accepts the transcript. The next prompt is merged into this user turn.
fn closing_message(entries: &[LoggedMessage]) -> Option<Message> {
    let last = entries.last().filter(|e| e.message.role == "assistant")?;
    let results: Vec<ContentBlock> = last
        .message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: "Interrupted: this tool call did not run.".into(),
                is_error: true,
            }),
            _ => None,
        })
        .collect();
    (!results.is_empty()).then(|| Message {
        role: "user".into(),
        content: results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::identity::ClientKind;

    // File-backed so `open` can attach a second connection to the same data.
    fn temp_db() -> PathBuf {
        std::env::temp_dir().join(format!("nudge-session-{}.db", uuid::Uuid::new_v4()))
    }

    fn store_at(db: &Path) -> SessionStore {
        SessionStore::open(db).unwrap()
    }

    fn cwd() -> PathBuf {
        PathBuf::from("/proj")
    }

    fn text_msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    #[test]
    fn log_from_persists_sender_and_open_restores_it() {
        let db = temp_db();
        let mut s = Session::create(cwd(), store_at(&db)).unwrap();
        let id = s.id.clone();
        let who = ClientIdentity {
            kind: ClientKind::Agent,
            name: "child-abc".into(),
            session_id: None,
            task: None,
        };
        let author = Author {
            who,
            role: SenderRole::Supervised,
        };
        s.log_from(&text_msg("user", "clean text"), Some(&author))
            .unwrap();
        s.log_from(&text_msg("assistant", "ok"), None).unwrap();

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.entries.len(), 2);
        match &resumed.entries[0].message.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "clean text"),
            other => panic!("expected clean text block, got {other:?}"),
        }
        let sender = resumed.entries[0]
            .sender
            .as_ref()
            .expect("sender persisted");
        assert_eq!(sender.name, "child-abc");
        assert_eq!(sender.kind, ClientKind::Agent);
        assert_eq!(resumed.entries[0].sender_role, Some(SenderRole::Supervised));
        assert!(resumed.entries[1].sender.is_none());

        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn staged_checkin_messages_reload_marked() {
        let db = temp_db();
        let mut s = Session::create(cwd(), store_at(&db)).unwrap();
        let id = s.id.clone();
        s.stage(&text_msg("user", "fix it"), None);
        s.stage(&text_msg("assistant", "on it"), None);
        s.commit().unwrap();
        s.stage_checkin(&text_msg("user", "[check-in from peer c1] wants Bash"));
        s.stage_checkin(&tool_use_msg("tu1"));
        s.stage_checkin(&tool_result_msg("tu1"));
        s.stage_checkin(&text_msg("assistant", "Approved c1's Bash call."));
        s.commit().unwrap();

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        let marks: Vec<bool> = resumed.entries.iter().map(|e| e.checkin).collect();
        assert_eq!(marks, [false, false, true, true, true, true]);

        std::fs::remove_file(&db).ok();
    }

    // The control plane writes name, mode and summary on its own connection.
    #[test]
    fn mode_persists_and_open_restores_it() {
        let db = temp_db();
        let id = Session::create(cwd(), store_at(&db)).unwrap().id;
        assert_eq!(
            Session::open(&id, cwd(), store_at(&db)).unwrap().mode,
            SessionMode::Normal
        );
        for mode in [SessionMode::Auto, SessionMode::Yolo] {
            store_at(&db).set_mode(&id, mode).unwrap();
            let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
            assert_eq!(resumed.mode, mode);
        }

        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn open_reloads_persisted_summary() {
        let db = temp_db();
        let id = Session::create(cwd(), store_at(&db)).unwrap().id;
        assert_eq!(
            Session::open(&id, cwd(), store_at(&db)).unwrap().summary,
            None
        );
        store_at(&db)
            .set_summary(&id, "Fixing the login bug.")
            .unwrap();
        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.summary.as_deref(), Some("Fixing the login bug."));

        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn open_reloads_persisted_name() {
        let db = temp_db();
        let id = {
            let mut s = Session::create(cwd(), store_at(&db)).unwrap();
            // A clean assistant turn so open()'s truncation keeps the transcript.
            s.log_from(&text_msg("assistant", "hi"), None).unwrap();
            store_at(&db).set_name(&s.id, "my-label", None).unwrap();
            s.id.clone()
        };

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.name.as_deref(), Some("my-label"));

        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn rename_before_first_turn_is_resumable() {
        let db = temp_db();
        let id = Session::create(cwd(), store_at(&db)).unwrap().id;
        store_at(&db).set_name(&id, "early-name", None).unwrap();
        assert_eq!(
            store_at(&db).sessions_named("/proj", "early-name").unwrap()[0].id,
            id
        );
        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.name.as_deref(), Some("early-name"));
        assert!(resumed.entries.is_empty());

        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn open_of_never_logged_session_is_empty_and_unknown_id_errors() {
        let db = temp_db();
        let id = Session::create(cwd(), store_at(&db)).unwrap().id;

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert!(resumed.entries.is_empty());
        assert!(resumed.name.is_none());

        assert!(Session::open("ghost", cwd(), store_at(&db)).is_err());

        std::fs::remove_file(&db).ok();
    }

    // The second open proves the dropped prompt was persisted as superseded.
    #[test]
    fn open_supersedes_an_unanswered_trailing_prompt() {
        let db = temp_db();
        let mut s = Session::create(cwd(), store_at(&db)).unwrap();
        let id = s.id.clone();
        s.log_from(&text_msg("user", "hi"), None).unwrap();
        s.log_from(&text_msg("assistant", "ok"), None).unwrap();
        s.log_from(&text_msg("user", "no reply yet"), None).unwrap();

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.dropped, 1);
        assert_eq!(resumed.added, 0);
        assert_eq!(resumed.entries.len(), 2);

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.dropped, 0);
        assert_eq!(resumed.added, 0);
        assert_eq!(resumed.entries.len(), 2);

        std::fs::remove_file(&db).ok();
    }

    fn tool_use_msg(id: &str) -> Message {
        Message {
            role: "assistant".into(),
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "CreateNew".into(),
                input: serde_json::json!({"file_path": "/proj/big.py"}),
            }],
        }
    }

    fn tool_result_msg(id: &str) -> Message {
        Message {
            role: "user".into(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: "ok".into(),
                is_error: false,
            }],
        }
    }

    // One long turn where every assistant message calls a tool, ending in a tool_use
    // that never got a result: the turn is closed, not dropped.
    #[test]
    fn open_closes_an_interrupted_tool_turn_and_persists_the_repair() {
        let db = temp_db();
        let mut s = Session::create(cwd(), store_at(&db)).unwrap();
        let id = s.id.clone();
        s.log_from(&text_msg("user", "write it"), None).unwrap();
        for i in 0..5 {
            s.log_from(&tool_use_msg(&format!("t{i}")), None).unwrap();
            s.log_from(&tool_result_msg(&format!("t{i}")), None)
                .unwrap();
        }
        s.log_from(&tool_use_msg("cut"), None).unwrap();

        let resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(resumed.dropped, 0);
        assert_eq!(resumed.added, 1);
        let msgs: Vec<&Message> = resumed.entries.iter().map(|e| &e.message).collect();
        assert_eq!(msgs.len(), 13);
        match msgs[12].content.as_slice() {
            [
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error: true,
                    ..
                },
            ] => assert_eq!(tool_use_id, "cut"),
            other => panic!("expected an error tool_result for the cut call, got {other:?}"),
        }
        assert!(
            msgs.windows(2).all(|w| w[0].role != w[1].role),
            "roles must alternate"
        );
        for (i, m) in msgs.iter().enumerate() {
            for b in &m.content {
                if let ContentBlock::ToolUse { id, .. } = b {
                    assert!(
                        msgs[i + 1].content.iter().any(|r| matches!(
                            r,
                            ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id
                        )),
                        "tool_use {id} has no tool_result in the next message"
                    );
                }
            }
        }

        let reopened = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(reopened.added, 0);
        assert_eq!(reopened.entries.len(), 13, "the repair is persisted once");

        std::fs::remove_file(&db).ok();
    }

    fn logged(message: Message) -> LoggedMessage {
        LoggedMessage {
            message,
            sender: None,
            sender_role: None,
            checkin: false,
        }
    }

    #[test]
    fn closing_message_is_only_the_missing_tool_results() {
        let interrupted = [logged(text_msg("user", "go")), logged(tool_use_msg("a"))];
        let closing = closing_message(&interrupted).expect("the cut call needs a result");
        assert_eq!(closing.role, "user");
        assert!(matches!(
            closing.content.as_slice(),
            [ContentBlock::ToolResult { tool_use_id, is_error: true, .. }] if tool_use_id == "a"
        ));

        let ended_on_results = [
            logged(text_msg("user", "go")),
            logged(tool_use_msg("a")),
            logged(tool_result_msg("a")),
        ];
        assert!(closing_message(&ended_on_results).is_none());
    }

    #[test]
    fn end_marks_row_ended_and_open_marks_running_again() {
        let db = temp_db();
        let s = Session::create(cwd(), store_at(&db)).unwrap();
        let id = s.id.clone();
        let state = |db: &Path| store_at(db).session(&id).unwrap().unwrap().state;

        assert_eq!(state(&db), SessionState::Running);
        s.end().unwrap();
        assert_eq!(state(&db), SessionState::Ended);

        let _resumed = Session::open(&id, cwd(), store_at(&db)).unwrap();
        assert_eq!(state(&db), SessionState::Running);

        std::fs::remove_file(&db).ok();
    }
}
