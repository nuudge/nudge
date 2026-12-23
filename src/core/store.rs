use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

use crate::core::events::SenderRole;
use crate::core::identity::{Author, ClientIdentity, ClientKind};
use crate::core::session::SessionMode;

// Bump only for changes an older binary can't safely ignore: `open` refuses a newer
// version. Defaulted columns don't count — every query names its columns, so they're
// added in place by `add_missing_columns`.
const SCHEMA_VERSION: i64 = 1;

// Invariants:
// - append-only: truncation marks rows `superseded`; message rows are never deleted.
// - byte-exact `content`: never re-serialized — resume and the cache breakpoint rely on it.
// - one writer per session: a second writer fails on the primary key, never interleaves.
pub struct SessionStore {
    conn: Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Running,
    Ended,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::Ended => "ended",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "running" => Ok(SessionState::Running),
            "ended" => Ok(SessionState::Ended),
            other => bail!("unknown session state in store: {other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Standard,
    Vim,
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub branch: Option<String>,
    pub created: String,
    pub last_activity: String,
    pub state: SessionState,
    pub spawned_by: Option<String>,
    pub spawn_task: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub ordinal: i64,
    pub timestamp: String,
    pub content: String,
    pub sender: Option<ClientIdentity>,
    pub sender_role: Option<SenderRole>,
}

#[derive(Debug, Clone)]
pub struct InspectRow {
    pub row: MessageRow,
    pub role: String,
    pub superseded: bool,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub session_id: String,
    pub session_name: Option<String>,
    pub ordinal: i64,
    pub timestamp: String,
    pub role: String,
    pub sender_name: Option<String>,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct SessionListing {
    pub row: SessionRow,
    pub turns: i64,
}

#[derive(Debug, Clone)]
pub struct CatalogRow {
    pub row: SessionRow,
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MessageMatch {
    pub session_id: String,
    pub ordinal: i64,
    pub content: String,
}

// Timestamp is recovered from the legacy envelope, not now().
pub struct ImportedMessage {
    pub timestamp: String,
    pub role: String,
    pub content: String,
    pub sender: Option<ClientIdentity>,
}

impl SessionStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create store dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("could not open session store {}", path.display()))?;
        // The pragma returns the resulting mode, so query it rather than execute it.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .context("enabling WAL on session store")?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory().context("opening in-memory store")?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)
            .context("enabling foreign keys")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("setting busy timeout")?;

        let version: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .unwrap_or(None) // no meta table yet: fresh database
            .and_then(|v| v.parse().ok());

        match version {
            None => {
                conn.execute_batch(SCHEMA)
                    .context("creating store schema")?;
                conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                    params![SCHEMA_VERSION.to_string()],
                )
                .context("recording schema version")?;
            }
            Some(v) if v == SCHEMA_VERSION => {}
            Some(v) if v > SCHEMA_VERSION => {
                bail!(
                    "session store schema is version {v}, but this nudge only supports \
                     up to {SCHEMA_VERSION} — it was written by a newer nudge; upgrade"
                );
            }
            Some(v) => bail!("no migration path from session store schema version {v}"),
        }
        add_missing_columns(&conn)?;
        Ok(Self { conn })
    }

    pub fn insert_session(
        &self,
        id: &str,
        cwd: &str,
        spawned_by: Option<&str>,
        spawn_task: Option<&str>,
    ) -> Result<()> {
        let now = now();
        self.conn
            .execute(
                "INSERT INTO sessions (id, cwd, created, last_activity, state, spawned_by, spawn_task)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    cwd,
                    now,
                    SessionState::Running.as_str(),
                    spawned_by,
                    spawn_task
                ],
            )
            .with_context(|| format!("inserting session {id}"))?;
        Ok(())
    }

    pub fn session(&self, id: &str) -> Result<Option<SessionRow>> {
        self.conn
            .query_row(
                "SELECT id, cwd, name, branch, created, last_activity, state, spawned_by, spawn_task
                 FROM sessions WHERE id = ?1",
                params![id],
                session_row,
            )
            .optional()
            .with_context(|| format!("loading session {id}"))
    }

    // Returns false, writing nothing, when the id exists — so a retried import
    // (crash before the marker was set) skips sessions already landed.
    pub fn import_session(
        &mut self,
        row: &SessionRow,
        messages: &[ImportedMessage],
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("starting import transaction")?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1",
                params![row.id],
                |_| Ok(()),
            )
            .optional()
            .context("checking for an existing session")?
            .is_some();
        if exists {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO sessions (id, cwd, name, branch, created, last_activity, state, spawned_by, spawn_task)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.id,
                row.cwd,
                row.name,
                row.branch,
                row.created,
                row.last_activity,
                row.state.as_str(),
                row.spawned_by,
                row.spawn_task,
            ],
        )
        .with_context(|| format!("importing session {}", row.id))?;
        for (ordinal, m) in messages.iter().enumerate() {
            tx.execute(
                "INSERT INTO messages
                   (session_id, ordinal, timestamp, role, content,
                    sender_kind, sender_name, sender_session_id, sender_task)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.id,
                    ordinal as i64,
                    m.timestamp,
                    m.role,
                    m.content,
                    m.sender.as_ref().map(|s| kind_str(&s.kind)),
                    m.sender.as_ref().map(|s| s.name.as_str()),
                    m.sender.as_ref().and_then(|s| s.session_id.as_deref()),
                    m.sender.as_ref().and_then(|s| s.task.as_deref()),
                ],
            )
            .with_context(|| format!("importing message {ordinal} of session {}", row.id))?;
        }
        tx.commit().context("committing import")?;
        Ok(true)
    }

    // Set only after a fully successful import, so a crash mid-import retries.
    pub fn legacy_import_done(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'legacy_jsonl_import'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .context("reading legacy import marker")?
            .is_some())
    }

    pub fn mark_legacy_import_done(&self) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('legacy_jsonl_import', ?1)",
                params![now()],
            )
            .context("recording legacy import marker")?;
        Ok(())
    }

    pub fn input_mode(&self) -> Result<InputMode> {
        let value = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'input_mode'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .context("reading the input mode")?;
        Ok(match value.as_deref() {
            Some("vim") => InputMode::Vim,
            _ => InputMode::Standard,
        })
    }

    pub fn set_input_mode(&self, mode: InputMode) -> Result<()> {
        let value = match mode {
            InputMode::Standard => "standard",
            InputMode::Vim => "vim",
        };
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('input_mode', ?1)",
                params![value],
            )
            .context("saving the input mode")?;
        Ok(())
    }

    pub fn set_name(&self, id: &str, name: &str, branch: Option<&str>) -> Result<()> {
        let n = self
            .conn
            .execute(
                "UPDATE sessions SET name = ?2, branch = ?3, last_activity = ?4 WHERE id = ?1",
                params![id, name, branch, now()],
            )
            .with_context(|| format!("renaming session {id}"))?;
        if n == 0 {
            bail!("cannot rename: no session {id} in the store");
        }
        Ok(())
    }

    // Leaves last_activity alone: noticing a checkout isn't activity.
    pub fn set_branch(&self, id: &str, branch: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE sessions SET branch = ?2 WHERE id = ?1",
                params![id, branch],
            )
            .with_context(|| format!("saving branch of session {id}"))?;
        Ok(())
    }

    pub fn mode(&self, id: &str) -> Result<SessionMode> {
        let (auto, yolo): (bool, bool) = self
            .conn
            .query_row(
                "SELECT auto, yolo FROM sessions WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .with_context(|| format!("reading mode of session {id}"))?;
        Ok(match (auto, yolo) {
            (true, _) => SessionMode::Auto,
            (false, true) => SessionMode::Yolo,
            (false, false) => SessionMode::Normal,
        })
    }

    pub fn set_mode(&self, id: &str, mode: SessionMode) -> Result<()> {
        let n = self
            .conn
            .execute(
                "UPDATE sessions SET auto = ?2, yolo = ?3 WHERE id = ?1",
                params![id, mode == SessionMode::Auto, mode == SessionMode::Yolo],
            )
            .with_context(|| format!("saving mode of session {id}"))?;
        if n == 0 {
            bail!("cannot save mode: no session {id} in the store");
        }
        Ok(())
    }

    pub fn summary(&self, id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT summary FROM sessions WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .with_context(|| format!("reading summary of session {id}"))
    }

    pub fn set_summary(&self, id: &str, summary: &str) -> Result<()> {
        let n = self
            .conn
            .execute(
                "UPDATE sessions SET summary = ?2 WHERE id = ?1",
                params![id, summary],
            )
            .with_context(|| format!("saving summary of session {id}"))?;
        if n == 0 {
            bail!("cannot save summary: no session {id} in the store");
        }
        Ok(())
    }

    pub fn set_state(&self, id: &str, state: SessionState) -> Result<()> {
        self.conn
            .execute(
                "UPDATE sessions SET state = ?2, last_activity = ?3 WHERE id = ?1",
                params![id, state.as_str(), now()],
            )
            .with_context(|| format!("updating state of session {id}"))?;
        Ok(())
    }

    // Ordinal read and insert share an immediate transaction so a concurrent writer
    // errors instead of interleaving; superseded rows count toward the max.
    pub fn append_message(
        &mut self,
        session_id: &str,
        role: &str,
        content_json: &str,
        sender: Option<&Author>,
    ) -> Result<i64> {
        let now = now();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("starting append transaction")?;
        let ordinal: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM messages WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .context("assigning message ordinal")?;
        tx.execute(
            "INSERT INTO messages
               (session_id, ordinal, timestamp, role, content,
                sender_kind, sender_name, sender_session_id, sender_task, sender_role)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session_id,
                ordinal,
                now,
                role,
                content_json,
                sender.map(|s| kind_str(&s.who.kind)),
                sender.map(|s| s.who.name.as_str()),
                sender.and_then(|s| s.who.session_id.as_deref()),
                sender.and_then(|s| s.who.task.as_deref()),
                sender.map(|s| role_str(s.role)),
            ],
        )
        .with_context(|| format!("appending message to session {session_id}"))?;
        tx.execute(
            "UPDATE sessions SET last_activity = ?2 WHERE id = ?1",
            params![session_id, now],
        )
        .context("touching session last_activity")?;
        tx.commit().context("committing append")?;
        Ok(ordinal)
    }

    pub fn load_transcript(&self, session_id: &str) -> Result<Vec<MessageRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT ordinal, timestamp, content,
                        sender_kind, sender_name, sender_session_id, sender_task, sender_role
                 FROM messages
                 WHERE session_id = ?1 AND superseded = 0
                 ORDER BY ordinal",
            )
            .context("preparing transcript query")?;
        let rows = stmt
            .query_map(params![session_id], message_row)
            .context("querying transcript")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("loading transcript of session {session_id}"))?;
        Ok(rows)
    }

    // Bounded in SQL so inspecting a huge transcript never loads it whole.
    pub fn transcript_tail(
        &self,
        session_id: &str,
        limit: i64,
        include_superseded: bool,
    ) -> Result<Vec<InspectRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT ordinal, timestamp, content,
                        sender_kind, sender_name, sender_session_id, sender_task, sender_role,
                        role, superseded
                 FROM messages
                 WHERE session_id = ?1 AND (?3 OR superseded = 0)
                 ORDER BY ordinal DESC LIMIT ?2",
            )
            .context("preparing transcript tail query")?;
        let mut rows = stmt
            .query_map(params![session_id, limit, include_superseded], |r| {
                Ok(InspectRow {
                    row: message_row(r)?,
                    role: r.get(8)?,
                    superseded: r.get::<_, i64>(9)? != 0,
                })
            })
            .context("querying transcript tail")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("loading transcript tail of session {session_id}"))?;
        rows.reverse();
        Ok(rows)
    }

    pub fn transcript_around(
        &self,
        session_id: &str,
        ordinal: i64,
        limit: i64,
        include_superseded: bool,
    ) -> Result<Vec<InspectRow>> {
        let start = ordinal - limit / 2;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT ordinal, timestamp, content,
                        sender_kind, sender_name, sender_session_id, sender_task, sender_role,
                        role, superseded
                 FROM messages
                 WHERE session_id = ?1 AND ordinal >= ?2 AND (?4 OR superseded = 0)
                 ORDER BY ordinal ASC LIMIT ?3",
            )
            .context("preparing transcript window query")?;
        let rows = stmt
            .query_map(params![session_id, start, limit, include_superseded], |r| {
                Ok(InspectRow {
                    row: message_row(r)?,
                    role: r.get(8)?,
                    superseded: r.get::<_, i64>(9)? != 0,
                })
            })
            .context("querying transcript window")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("loading transcript window of session {session_id}"))?;
        Ok(rows)
    }

    pub fn turn_count(&self, session_id: &str) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND superseded = 0",
                params![session_id],
                |r| r.get(0),
            )
            .with_context(|| format!("counting turns of session {session_id}"))
    }

    // Pass -1 to supersede the whole transcript. Rows stay on disk.
    pub fn mark_superseded_after(&self, session_id: &str, last_kept_ordinal: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE messages SET superseded = 1
                 WHERE session_id = ?1 AND superseded = 0 AND ordinal > ?2",
                params![session_id, last_kept_ordinal],
            )
            .with_context(|| format!("superseding truncated tail of session {session_id}"))?;
        Ok(())
    }

    // Ids starting with `<short>-`, from any project.
    pub fn sessions_by_short_id(&self, short: &str) -> Result<Vec<SessionRow>> {
        self.sessions_where("substr(id, 1, length(?1) + 1) = ?1 || '-'", params![short])
            .context("finding sessions by short id")
    }

    // Newest first.
    pub fn sessions_named(&self, cwd: &str, name: &str) -> Result<Vec<SessionRow>> {
        self.sessions_where("cwd = ?1 AND name = ?2", params![cwd, name])
            .context("finding sessions by name")
    }

    fn sessions_where(
        &self,
        condition: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> rusqlite::Result<Vec<SessionRow>> {
        self.conn
            .prepare(&format!(
                "SELECT id, cwd, name, branch, created, last_activity, state, spawned_by, spawn_task
                 FROM sessions WHERE {condition} ORDER BY last_activity DESC"
            ))?
            .query_map(args, session_row)?
            .collect()
    }

    pub fn list_by_cwd(&self, cwd: &str) -> Result<Vec<SessionListing>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.cwd, s.name, s.branch, s.created, s.last_activity,
                        s.state, s.spawned_by, s.spawn_task,
                        (SELECT COUNT(*) FROM messages m
                         WHERE m.session_id = s.id AND m.superseded = 0) AS turns
                 FROM sessions s
                 WHERE s.cwd = ?1
                 ORDER BY s.last_activity DESC",
            )
            .context("preparing list query")?;
        let rows = stmt
            .query_map(params![cwd], |r| {
                Ok(SessionListing {
                    row: session_row(r)?,
                    turns: r.get(9)?,
                })
            })
            .context("querying sessions by cwd")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("listing sessions")?;
        Ok(rows)
    }

    // Includes superseded rows: this is the forensics view of one session.
    pub fn search_messages(
        &self,
        query: &str,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<SearchHit>> {
        let pattern = like_pattern(query);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT m.session_id, s.name, m.ordinal, m.timestamp,
                        m.role, m.sender_name, m.content
                 FROM messages m JOIN sessions s ON s.id = m.session_id
                 WHERE m.session_id = ?3 AND m.content LIKE ?1 ESCAPE '\\'
                 ORDER BY m.ordinal
                 LIMIT ?2",
            )
            .context("preparing search query")?;
        let rows = stmt
            .query_map(params![pattern, limit, session_id], |r| {
                Ok(SearchHit {
                    session_id: r.get(0)?,
                    session_name: r.get(1)?,
                    ordinal: r.get(2)?,
                    timestamp: r.get(3)?,
                    role: r.get(4)?,
                    sender_name: r.get(5)?,
                    content: r.get(6)?,
                })
            })
            .context("querying message search")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("searching messages")?;
        Ok(rows)
    }

    pub fn search_message_count(&self, query: &str, session_id: &str) -> Result<i64> {
        let pattern = like_pattern(query);
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM messages
                 WHERE session_id = ?2 AND content LIKE ?1 ESCAPE '\\'",
                params![pattern, session_id],
                |r| r.get(0),
            )
            .context("counting search matches")
    }

    // Newest first.
    pub fn children_of(&self, id: &str) -> Result<Vec<SessionRow>> {
        self.sessions_where("spawned_by = ?1", params![id])
            .context("listing child sessions")
    }

    // Every session with its summary, newest first: the catalog groups and ranks in memory.
    pub fn catalog_rows(&self) -> Result<Vec<CatalogRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, cwd, name, branch, created, last_activity, state, spawned_by,
                        spawn_task, summary
                 FROM sessions ORDER BY last_activity DESC",
            )
            .context("preparing catalog query")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CatalogRow {
                    row: session_row(r)?,
                    summary: r.get(9)?,
                })
            })
            .context("querying the catalog")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("reading the catalog")?;
        Ok(rows)
    }

    // The stored JSON of the session's first live user message: its opening prompt or task.
    pub fn first_user_message(&self, session_id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT content FROM messages
                 WHERE session_id = ?1 AND role = 'user' AND superseded = 0
                 ORDER BY ordinal LIMIT 1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()
            .with_context(|| format!("reading the first message of session {session_id}"))
    }

    // Per session, its first live message containing every word (case-insensitive for
    // ASCII, like all LIKE matching here).
    pub fn first_message_matching(&self, words: &[&str]) -> Result<Vec<MessageMatch>> {
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let conditions = (1..=words.len())
            .map(|i| format!("content LIKE ?{i} ESCAPE '\\'"))
            .collect::<Vec<_>>()
            .join(" AND ");
        // SQLite fills bare columns from the row that holds the MIN.
        let sql = format!(
            "SELECT session_id, MIN(ordinal), content FROM messages
             WHERE superseded = 0 AND {conditions}
             GROUP BY session_id"
        );
        let patterns: Vec<String> = words.iter().map(|w| like_pattern(w)).collect();
        let mut stmt = self
            .conn
            .prepare(&sql)
            .context("preparing transcript match")?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(patterns.iter()), |r| {
                Ok(MessageMatch {
                    session_id: r.get(0)?,
                    ordinal: r.get(1)?,
                    content: r.get(2)?,
                })
            })
            .context("matching transcripts")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("reading transcript matches")?;
        Ok(rows)
    }
}

// Pairs with `ESCAPE '\'` in the queries that bind it.
fn like_pattern(query: &str) -> String {
    let escaped = query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn kind_str(kind: &ClientKind) -> &'static str {
    match kind {
        ClientKind::Human => "human",
        ClientKind::Agent => "agent",
    }
}

fn role_str(role: SenderRole) -> &'static str {
    match role {
        SenderRole::Supervisor => "supervisor",
        SenderRole::Supervised => "supervised",
        SenderRole::Peer => "peer",
    }
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    let state: String = r.get(6)?;
    Ok(SessionRow {
        id: r.get(0)?,
        cwd: r.get(1)?,
        name: r.get(2)?,
        branch: r.get(3)?,
        created: r.get(4)?,
        last_activity: r.get(5)?,
        state: SessionState::parse(&state).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, e.into())
        })?,
        spawned_by: r.get(7)?,
        spawn_task: r.get(8)?,
    })
}

fn message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    let sender_kind: Option<String> = r.get(3)?;
    let sender = match sender_kind {
        None => None,
        Some(kind) => Some(ClientIdentity {
            kind: match kind.as_str() {
                "human" => ClientKind::Human,
                "agent" => ClientKind::Agent,
                other => {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        anyhow::anyhow!("unknown sender kind in store: {other:?}").into(),
                    ));
                }
            },
            name: r.get(4)?,
            session_id: r.get(5)?,
            task: r.get(6)?,
        }),
    };
    let sender_role = match r.get::<_, Option<String>>(7)?.as_deref() {
        None => None,
        Some("supervisor") => Some(SenderRole::Supervisor),
        Some("supervised") => Some(SenderRole::Supervised),
        Some("peer") => Some(SenderRole::Peer),
        Some(other) => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                anyhow::anyhow!("unknown sender role in store: {other:?}").into(),
            ));
        }
    };
    Ok(MessageRow {
        ordinal: r.get(0)?,
        timestamp: r.get(1)?,
        content: r.get(2)?,
        sender,
        sender_role,
    })
}

// SCHEMA carries these too, for fresh databases.
fn add_missing_columns(conn: &Connection) -> Result<()> {
    const ADDED: &[(&str, &str, &str)] = &[
        ("sessions", "auto", "INTEGER NOT NULL DEFAULT 0"),
        ("sessions", "yolo", "INTEGER NOT NULL DEFAULT 0"),
        ("sessions", "summary", "TEXT"),
        ("messages", "sender_role", "TEXT"),
    ];
    for (table, name, decl) in ADDED {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                params![table, name],
                |r| r.get(0),
            )
            .with_context(|| format!("reading {table} columns"))?;
        if !exists {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {decl}"))
                .with_context(|| format!("adding {table}.{name}"))?;
        }
    }
    Ok(())
}

const SCHEMA: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE sessions (
    id            TEXT PRIMARY KEY,
    cwd           TEXT NOT NULL,
    name          TEXT,
    branch        TEXT,
    created       TEXT NOT NULL,
    last_activity TEXT NOT NULL,
    state         TEXT NOT NULL DEFAULT 'running',
    spawned_by    TEXT REFERENCES sessions(id),
    spawn_task    TEXT,
    auto          INTEGER NOT NULL DEFAULT 0,
    yolo          INTEGER NOT NULL DEFAULT 0,
    summary       TEXT
);
CREATE INDEX sessions_cwd ON sessions(cwd, last_activity DESC);
CREATE INDEX sessions_name ON sessions(name) WHERE name IS NOT NULL;

CREATE TABLE messages (
    session_id        TEXT NOT NULL REFERENCES sessions(id),
    ordinal           INTEGER NOT NULL,
    timestamp         TEXT NOT NULL,
    role              TEXT NOT NULL,
    content           TEXT NOT NULL,
    sender_kind       TEXT,
    sender_name       TEXT,
    sender_session_id TEXT,
    sender_task       TEXT,
    sender_role       TEXT,
    superseded        INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (session_id, ordinal)
);
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn store() -> SessionStore {
        SessionStore::open_in_memory().unwrap()
    }

    fn temp_db() -> PathBuf {
        std::env::temp_dir().join(format!("nudge-store-{}.db", uuid::Uuid::new_v4()))
    }

    #[test]
    fn open_bootstraps_schema_and_reopen_finds_it() {
        let path = temp_db();
        {
            let s = SessionStore::open(&path).unwrap();
            s.insert_session("a", "/proj", None, None).unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        let row = s.session("a").unwrap().expect("session survives reopen");
        assert_eq!(row.cwd, "/proj");
        assert_eq!(row.state, SessionState::Running);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_refuses_newer_schema() {
        let path = temp_db();
        {
            let s = SessionStore::open(&path).unwrap();
            s.conn
                .execute(
                    "UPDATE meta SET value = '999' WHERE key = 'schema_version'",
                    [],
                )
                .unwrap();
        }
        let err = match SessionStore::open(&path) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("open of a newer-schema store must fail"),
        };
        assert!(err.contains("newer nudge"), "unexpected error: {err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn mode_defaults_normal_and_round_trips() {
        let s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        assert_eq!(s.mode("a").unwrap(), SessionMode::Normal);
        for mode in [SessionMode::Auto, SessionMode::Yolo, SessionMode::Normal] {
            s.set_mode("a", mode).unwrap();
            assert_eq!(s.mode("a").unwrap(), mode);
        }
        assert!(s.set_mode("missing", SessionMode::Yolo).is_err());
    }

    #[test]
    fn input_mode_defaults_standard_and_survives_reopen() {
        let path = temp_db();
        {
            let s = SessionStore::open(&path).unwrap();
            assert_eq!(s.input_mode().unwrap(), InputMode::Standard);
            s.set_input_mode(InputMode::Vim).unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.input_mode().unwrap(), InputMode::Vim);
        s.set_input_mode(InputMode::Standard).unwrap();
        assert_eq!(s.input_mode().unwrap(), InputMode::Standard);
        std::fs::remove_file(&path).ok();
    }

    // Older binaries must still open it, so the schema version stays put.
    #[test]
    fn open_adds_the_mode_columns_to_an_older_database() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            let without_modes = SCHEMA.replace(
                "spawn_task    TEXT,\n    auto          INTEGER NOT NULL DEFAULT 0,\n    yolo          INTEGER NOT NULL DEFAULT 0",
                "spawn_task    TEXT",
            );
            assert_ne!(without_modes, SCHEMA, "the replace must strip the columns");
            conn.execute_batch(&without_modes).unwrap();
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', '1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions (id, cwd, created, last_activity) VALUES ('old', '/p', 't', 't')",
                [],
            )
            .unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.mode("old").unwrap(), SessionMode::Normal);
        s.set_mode("old", SessionMode::Yolo).unwrap();
        assert_eq!(s.mode("old").unwrap(), SessionMode::Yolo);
        let version: String = s
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, "1");
        drop(s);
        SessionStore::open(&path).expect("reopening after the columns exist is a no-op");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_adds_sender_role_and_old_rows_read_as_unknown() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            let without_role = SCHEMA.replace("    sender_role       TEXT,\n", "");
            assert_ne!(without_role, SCHEMA, "the replace must strip the column");
            conn.execute_batch(&without_role).unwrap();
            conn.execute_batch(
                "INSERT INTO meta (key, value) VALUES ('schema_version', '1');
                 INSERT INTO sessions (id, cwd, created, last_activity) VALUES ('old', '/p', 't', 't');
                 INSERT INTO messages (session_id, ordinal, timestamp, role, content, sender_kind, sender_name)
                 VALUES ('old', 0, 't', 'user', '{}', 'agent', 'child');",
            )
            .unwrap();
        }
        let mut s = SessionStore::open(&path).unwrap();
        let author = Author {
            who: ClientIdentity::human("alice"),
            role: SenderRole::Supervisor,
        };
        s.append_message("old", "user", "{}", Some(&author))
            .unwrap();
        let rows = s.load_transcript("old").unwrap();
        assert_eq!(rows[0].sender.as_ref().unwrap().name, "child");
        assert_eq!(rows[0].sender_role, None);
        assert_eq!(rows[1].sender_role, Some(SenderRole::Supervisor));
        drop(s);
        SessionStore::open(&path).expect("reopening after the column exists is a no-op");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn summary_round_trips_and_is_added_to_an_older_database() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            let without_summary = SCHEMA.replace(",\n    summary       TEXT", "");
            assert_ne!(without_summary, SCHEMA, "the replace must strip the column");
            conn.execute_batch(&without_summary).unwrap();
            conn.execute_batch(
                "INSERT INTO meta (key, value) VALUES ('schema_version', '1');
                 INSERT INTO sessions (id, cwd, created, last_activity) VALUES ('old', '/p', 't', 't');",
            )
            .unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.summary("old").unwrap(), None);
        s.set_summary("old", "Fixing the login bug.").unwrap();
        assert_eq!(
            s.summary("old").unwrap().as_deref(),
            Some("Fixing the login bug.")
        );
        assert!(s.set_summary("missing", "x").is_err());
        std::fs::remove_file(&path).ok();
    }

    // A database that only gained `auto` gets `yolo` added on open.
    #[test]
    fn open_adds_the_yolo_column_to_a_database_with_only_auto() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            let without_yolo = SCHEMA.replace(
                "auto          INTEGER NOT NULL DEFAULT 0,\n    yolo          INTEGER NOT NULL DEFAULT 0",
                "auto          INTEGER NOT NULL DEFAULT 0",
            );
            assert_ne!(without_yolo, SCHEMA, "the replace must strip the column");
            conn.execute_batch(&without_yolo).unwrap();
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', '1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions (id, cwd, created, last_activity, auto) VALUES ('old', '/p', 't', 't', 1)",
                [],
            )
            .unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.mode("old").unwrap(), SessionMode::Auto);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn legacy_import_marker_round_trips_and_survives_reopen() {
        let path = temp_db();
        {
            let s = SessionStore::open(&path).unwrap();
            assert!(!s.legacy_import_done().unwrap());
            s.mark_legacy_import_done().unwrap();
            assert!(s.legacy_import_done().unwrap());
        }
        let s = SessionStore::open(&path).unwrap();
        assert!(s.legacy_import_done().unwrap());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn import_session_is_atomic_and_skips_existing_ids() {
        let mut s = store();
        let row = SessionRow {
            id: "imp".into(),
            cwd: "/proj".into(),
            name: Some("old-work".into()),
            branch: Some("main".into()),
            created: "2026-01-01T00:00:00+00:00".into(),
            last_activity: "2026-01-02T00:00:00+00:00".into(),
            state: SessionState::Ended,
            spawned_by: None,
            spawn_task: None,
        };
        let messages = vec![
            ImportedMessage {
                timestamp: "t1".into(),
                role: "user".into(),
                content: "{\"a\":1}".into(),
                sender: None,
            },
            ImportedMessage {
                timestamp: "t2".into(),
                role: "assistant".into(),
                content: "{\"b\":2}".into(),
                sender: Some(ClientIdentity {
                    kind: ClientKind::Agent,
                    name: "child-1".into(),
                    session_id: None,
                    task: None,
                }),
            },
        ];
        assert!(s.import_session(&row, &messages).unwrap());

        let got = s.session("imp").unwrap().unwrap();
        assert_eq!(got.state, SessionState::Ended);
        assert_eq!(got.created, "2026-01-01T00:00:00+00:00");
        assert_eq!(got.last_activity, "2026-01-02T00:00:00+00:00");
        let rows = s.load_transcript("imp").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].timestamp, "t1");
        assert_eq!(rows[0].content, "{\"a\":1}");
        assert_eq!(rows[1].sender.as_ref().unwrap().name, "child-1");

        assert!(!s.import_session(&row, &messages).unwrap());
        assert_eq!(s.load_transcript("imp").unwrap().len(), 2);
    }

    #[test]
    fn message_content_round_trips_byte_exact() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        // Key order and spacing differ from serde_json's canonical output.
        let content =
            r#"{"role":"assistant",  "content":[{"type":"text","text":"héllo \u0000"}],"zz":1}"#;
        s.append_message("a", "assistant", content, None).unwrap();

        let rows = s.load_transcript("a").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, content);
    }

    #[test]
    fn append_assigns_ordinals_and_sender_round_trips() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        let who = ClientIdentity {
            kind: ClientKind::Agent,
            name: "child-abc".into(),
            session_id: Some("child-session".into()),
            task: Some("do a thing".into()),
        };
        let author = Author {
            who,
            role: SenderRole::Supervised,
        };
        assert_eq!(
            s.append_message("a", "user", "{}", Some(&author)).unwrap(),
            0
        );
        assert_eq!(s.append_message("a", "assistant", "{}", None).unwrap(), 1);

        let rows = s.load_transcript("a").unwrap();
        let sender = rows[0].sender.as_ref().expect("sender persisted");
        assert_eq!(sender.kind, ClientKind::Agent);
        assert_eq!(sender.name, "child-abc");
        assert_eq!(sender.session_id.as_deref(), Some("child-session"));
        assert_eq!(sender.task.as_deref(), Some("do a thing"));
        assert_eq!(rows[0].sender_role, Some(SenderRole::Supervised));
        assert!(rows[1].sender.is_none());
        assert_eq!(rows[1].sender_role, None);
    }

    #[test]
    fn superseded_rows_are_hidden_not_deleted_and_ordinals_continue() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        for i in 0..4 {
            s.append_message("a", "user", &format!("{{\"n\":{i}}}"), None)
                .unwrap();
        }
        s.mark_superseded_after("a", 1).unwrap();

        let live = s.load_transcript("a").unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(live.last().unwrap().ordinal, 1);

        let total: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 4);

        assert_eq!(s.append_message("a", "user", "{}", None).unwrap(), 4);
        let live = s.load_transcript("a").unwrap();
        assert_eq!(live.len(), 3);
        assert_eq!(live.last().unwrap().ordinal, 4);
    }

    #[test]
    fn set_name_updates_row_and_rename_of_unknown_session_errors() {
        let s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.set_name("a", "auth-fix", Some("main")).unwrap();
        let row = s.session("a").unwrap().unwrap();
        assert_eq!(row.name.as_deref(), Some("auth-fix"));
        assert_eq!(row.branch.as_deref(), Some("main"));

        assert!(s.set_name("ghost", "x", None).is_err());
    }

    #[test]
    fn short_id_and_name_queries() {
        let mut s = store();
        let ids = |rows: Vec<SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        s.insert_session("0e1b8a08-aaaa", "/proj", None, None)
            .unwrap();
        s.insert_session("0e1b8a08-bbbb", "/other", None, None)
            .unwrap();
        s.insert_session("0e1b8a080-cccc", "/proj", None, None)
            .unwrap();
        let mut by_short = ids(s.sessions_by_short_id("0e1b8a08").unwrap());
        by_short.sort();
        assert_eq!(by_short, ["0e1b8a08-aaaa", "0e1b8a08-bbbb"], "any project");

        s.insert_session("old", "/proj", None, None).unwrap();
        s.set_name("old", "dup", None).unwrap();
        s.insert_session("new", "/proj", None, None).unwrap();
        s.set_name("new", "dup", None).unwrap();
        s.append_message("new", "user", "{}", None).unwrap();
        s.insert_session("elsewhere", "/other", None, None).unwrap();
        s.set_name("elsewhere", "dup", None).unwrap();
        assert_eq!(
            ids(s.sessions_named("/proj", "dup").unwrap()),
            ["new", "old"],
            "this cwd only, newest first"
        );
    }

    #[test]
    fn list_by_cwd_scopes_orders_and_counts_live_turns() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.insert_session("b", "/proj", None, None).unwrap();
        s.insert_session("c", "/other", None, None).unwrap();
        s.append_message("a", "user", "{}", None).unwrap();
        s.append_message("a", "assistant", "{}", None).unwrap();
        s.mark_superseded_after("a", 0).unwrap();
        s.append_message("b", "user", "{}", None).unwrap();

        let listings = s.list_by_cwd("/proj").unwrap();
        assert_eq!(listings.len(), 2);
        assert_eq!(listings[0].row.id, "b");
        assert_eq!(listings[0].turns, 1);
        assert_eq!(listings[1].row.id, "a");
        assert_eq!(listings[1].turns, 1);
    }

    #[test]
    fn spawned_by_edge_and_state_transitions_persist() {
        let s = store();
        s.insert_session("parent", "/proj", None, None).unwrap();
        s.insert_session("child", "/proj", Some("parent"), Some("fix the bug"))
            .unwrap();

        let row = s.session("child").unwrap().unwrap();
        assert_eq!(row.spawned_by.as_deref(), Some("parent"));
        assert_eq!(row.spawn_task.as_deref(), Some("fix the bug"));
        assert_eq!(row.state, SessionState::Running);

        s.set_state("child", SessionState::Ended).unwrap();
        let row = s.session("child").unwrap().unwrap();
        assert_eq!(row.state, SessionState::Ended);

        assert!(
            s.insert_session("orphan", "/proj", Some("no-such-parent"), None)
                .is_err()
        );
    }

    #[test]
    fn transcript_around_windows_by_ordinal_and_respects_superseded() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        for _ in 0..20 {
            s.append_message("a", "user", "{}", None).unwrap();
        }

        let ordinals = |rows: &[InspectRow]| rows.iter().map(|e| e.row.ordinal).collect::<Vec<_>>();
        let win = s.transcript_around("a", 10, 5, false).unwrap();
        assert_eq!(ordinals(&win), vec![8, 9, 10, 11, 12]);

        let head = s.transcript_around("a", 0, 5, false).unwrap();
        assert_eq!(ordinals(&head), vec![0, 1, 2, 3, 4]);
        assert!(s.transcript_around("a", 100, 5, false).unwrap().is_empty());

        s.mark_superseded_after("a", 9).unwrap();
        let live = s.transcript_around("a", 10, 5, false).unwrap();
        assert_eq!(ordinals(&live), vec![8, 9]);
        let audit = s.transcript_around("a", 10, 5, true).unwrap();
        assert_eq!(ordinals(&audit), vec![8, 9, 10, 11, 12]);
        assert!(audit.iter().filter(|e| e.superseded).count() == 3);
    }

    #[test]
    fn search_stays_inside_one_session() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.insert_session("b", "/proj", None, None).unwrap();
        s.append_message("a", "user", "needle one", None).unwrap();
        s.append_message("a", "user", "needle two", None).unwrap();
        s.append_message("b", "user", "needle three", None).unwrap();

        let hits = s.search_messages("needle", "a", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == "a"));
        assert!(!hits[0].timestamp.is_empty());
        assert_eq!(s.search_message_count("needle", "a").unwrap(), 2);
        assert_eq!(s.search_message_count("nothing", "a").unwrap(), 0);
    }

    #[test]
    fn catalog_queries_read_first_messages_live_only() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.insert_session("kid", "/proj", Some("a"), None).unwrap();
        s.append_message("a", "assistant", "relay intro", None)
            .unwrap();
        s.append_message("a", "user", "fix the relay reconnect", None)
            .unwrap();
        s.append_message("a", "user", "relay reconnect again", None)
            .unwrap();
        s.append_message("kid", "user", "dropped relay reconnect", None)
            .unwrap();
        s.mark_superseded_after("kid", -1).unwrap();
        s.set_summary("a", "Relay work.").unwrap();

        assert_eq!(
            s.first_user_message("a").unwrap().as_deref(),
            Some("fix the relay reconnect")
        );
        assert_eq!(s.first_user_message("kid").unwrap(), None);

        let rows = s.catalog_rows().unwrap();
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|r| r.row.id == "a").unwrap();
        assert_eq!(a.summary.as_deref(), Some("Relay work."));

        let found = s.first_message_matching(&["RECONNECT", "relay"]).unwrap();
        assert_eq!(found.len(), 1, "superseded rows never match");
        assert_eq!(found[0].session_id, "a");
        assert_eq!(found[0].ordinal, 1);
        assert_eq!(found[0].content, "fix the relay reconnect");
        assert!(s.first_message_matching(&[]).unwrap().is_empty());

        assert_eq!(s.children_of("a").unwrap()[0].id, "kid");
    }
}
