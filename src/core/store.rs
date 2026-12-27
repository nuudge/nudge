use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

use crate::core::events::SenderRole;
use crate::core::identity::{Author, ClientIdentity, ClientKind};
use crate::core::session::SessionMode;

mod checkin_backfill;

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

// A catalog listing of one top-level session (`coding::catalog`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionCard {
    pub id: String,
    pub name: Option<String>,
    /// The last branch the session's cwd was seen on.
    pub branch: Option<String>,
    pub cwd: String,
    pub last_activity: String,
    pub turns: i64,
    pub state: SessionState,
    pub live: bool,
    pub summary: Option<String>,
    pub first_prompt: Option<String>,
    // Every session spawned beneath this one, at any depth.
    pub children: usize,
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
    // Part of a turn that decided a supervised peer's check-in.
    pub checkin: bool,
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
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
                 text, content = '', tokenize = 'unicode61 remove_diacritics 2'
             )",
        )
        .context("creating the transcript index")?;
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
        checkin: bool,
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
                sender_kind, sender_name, sender_session_id, sender_task, sender_role, checkin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
                checkin,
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
                        sender_kind, sender_name, sender_session_id, sender_task, sender_role,
                        checkin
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
                        checkin, role, superseded
                 FROM messages
                 WHERE session_id = ?1 AND (?3 OR superseded = 0)
                 ORDER BY ordinal DESC LIMIT ?2",
            )
            .context("preparing transcript tail query")?;
        let mut rows = stmt
            .query_map(params![session_id, limit, include_superseded], |r| {
                Ok(InspectRow {
                    row: message_row(r)?,
                    role: r.get(9)?,
                    superseded: r.get::<_, i64>(10)? != 0,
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
                        checkin, role, superseded
                 FROM messages
                 WHERE session_id = ?1 AND ordinal >= ?2 AND (?4 OR superseded = 0)
                 ORDER BY ordinal ASC LIMIT ?3",
            )
            .context("preparing transcript window query")?;
        let rows = stmt
            .query_map(params![session_id, start, limit, include_superseded], |r| {
                Ok(InspectRow {
                    row: message_row(r)?,
                    role: r.get(9)?,
                    superseded: r.get::<_, i64>(10)? != 0,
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

    // Older binaries append without indexing, so the index catches up from the `fts_rowid`
    // watermark before each search, in batches that hold the write lock briefly. Rowids only
    // grow: messages are never deleted.
    pub fn index_messages(&self, extract: impl Fn(&str) -> String) -> Result<()> {
        const BATCH: usize = 2000;
        const WATERMARK: &str = "COALESCE((SELECT CAST(value AS INTEGER) FROM meta
                                            WHERE key = 'fts_rowid'), 0)";
        let behind: bool = self
            .conn
            .query_row(
                &format!("SELECT COALESCE(MAX(rowid), 0) > {WATERMARK} FROM messages"),
                [],
                |r| r.get(0),
            )
            .context("checking the transcript index")?;
        if !behind {
            return Ok(());
        }
        loop {
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .context("starting an index transaction")?;
            let mut last = None;
            let mut count = 0;
            {
                let mut select = tx.prepare(&format!(
                    "SELECT rowid, content FROM messages WHERE rowid > {WATERMARK}
                     ORDER BY rowid LIMIT ?1"
                ))?;
                let mut insert =
                    tx.prepare("INSERT INTO message_fts (rowid, text) VALUES (?1, ?2)")?;
                let mut rows = select.query(params![BATCH as i64])?;
                while let Some(row) = rows.next()? {
                    let rowid: i64 = row.get(0)?;
                    insert.execute(params![rowid, extract(row.get_ref(1)?.as_str()?)])?;
                    last = Some(rowid);
                    count += 1;
                }
            }
            let Some(last) = last else { return Ok(()) };
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('fts_rowid', ?1)",
                params![last.to_string()],
            )?;
            tx.commit().context("committing an index batch")?;
            if count < BATCH {
                return Ok(());
            }
        }
    }

    // Per session, its live message that best matches the FTS5 query, best first.
    pub fn best_message_matches(&self, fts_query: &str) -> Result<Vec<MessageMatch>> {
        // SQLite fills bare columns from the row that holds the MIN. `rank` is bm25.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT m.session_id, m.ordinal, m.content
                 FROM (SELECT f.rowid AS id, MIN(f.rank) AS score
                       FROM message_fts f JOIN messages m ON m.rowid = f.rowid
                       WHERE message_fts MATCH ?1 AND m.superseded = 0
                       GROUP BY m.session_id) best
                 JOIN messages m ON m.rowid = best.id
                 ORDER BY best.score, best.id DESC",
            )
            .context("preparing transcript match")?;
        let rows = stmt
            .query_map(params![fts_query], |r| {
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

    // How many indexed messages hold `word`, at most: the least count of its terms, which
    // bounds that of their phrase.
    pub fn word_docs(&self, word: &str) -> Result<i64> {
        self.conn
            .execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS temp.message_vocab
                 USING fts5vocab(main, message_fts, row)",
            )
            .context("opening the transcript vocabulary")?;
        let mut docs = i64::MAX;
        for term in word.split(|c: char| !c.is_alphanumeric()) {
            if term.is_empty() {
                continue;
            }
            let doc: Option<i64> = self
                .conn
                .query_row(
                    "SELECT doc FROM temp.message_vocab WHERE term = ?1",
                    params![term.to_lowercase()],
                    |r| r.get(0),
                )
                .optional()
                .context("reading a term's frequency")?;
            docs = docs.min(doc.unwrap_or(0));
        }
        Ok(docs)
    }

    // Messages are never deleted, so MAX(rowid) counts them.
    pub fn message_count(&self) -> Result<i64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(rowid), 0) FROM messages", [], |r| {
                r.get(0)
            })
            .context("counting messages")
    }

    // Includes superseded rows: this is the forensics view of one session.
    pub fn search_messages(
        &self,
        fts_query: &str,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<SearchHit>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT m.session_id, s.name, m.ordinal, m.timestamp,
                        m.role, m.sender_name, m.content
                 FROM message_fts f
                 JOIN messages m ON m.rowid = f.rowid
                 JOIN sessions s ON s.id = m.session_id
                 WHERE message_fts MATCH ?1 AND m.session_id = ?3
                 ORDER BY m.ordinal
                 LIMIT ?2",
            )
            .context("preparing search query")?;
        let rows = stmt
            .query_map(params![fts_query, limit, session_id], |r| {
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

    pub fn search_message_count(&self, fts_query: &str, session_id: &str) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM message_fts f JOIN messages m ON m.rowid = f.rowid
                 WHERE message_fts MATCH ?1 AND m.session_id = ?2",
                params![fts_query, session_id],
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

    // Every session's first live user message, in one query.
    pub fn first_user_messages(&self) -> Result<Vec<MessageMatch>> {
        // SQLite fills bare columns from the row that holds the MIN.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, MIN(ordinal), content FROM messages
                 WHERE role = 'user' AND superseded = 0
                 GROUP BY session_id",
            )
            .context("preparing first messages query")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MessageMatch {
                    session_id: r.get(0)?,
                    ordinal: r.get(1)?,
                    content: r.get(2)?,
                })
            })
            .context("querying first messages")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("reading first messages")?;
        Ok(rows)
    }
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
        checkin: r.get(8)?,
    })
}

// SCHEMA carries these too, for fresh databases.
fn add_missing_columns(conn: &Connection) -> Result<()> {
    const ADDED: &[(&str, &str, &str)] = &[
        ("sessions", "auto", "INTEGER NOT NULL DEFAULT 0"),
        ("sessions", "yolo", "INTEGER NOT NULL DEFAULT 0"),
        ("sessions", "summary", "TEXT"),
        ("messages", "sender_role", "TEXT"),
        ("messages", "checkin", "INTEGER NOT NULL DEFAULT 0"),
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
    checkin           INTEGER NOT NULL DEFAULT 0,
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
        s.append_message("old", "user", "{}", Some(&author), false)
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
    fn open_adds_checkin_and_old_rows_read_as_unmarked() {
        let path = temp_db();
        {
            let conn = Connection::open(&path).unwrap();
            let without_checkin =
                SCHEMA.replace("    checkin           INTEGER NOT NULL DEFAULT 0,\n", "");
            assert_ne!(without_checkin, SCHEMA, "the replace must strip the column");
            conn.execute_batch(&without_checkin).unwrap();
            conn.execute_batch(
                "INSERT INTO meta (key, value) VALUES ('schema_version', '1');
                 INSERT INTO sessions (id, cwd, created, last_activity) VALUES ('old', '/p', 't', 't');
                 INSERT INTO messages (session_id, ordinal, timestamp, role, content)
                 VALUES ('old', 0, 't', 'user', '{}');",
            )
            .unwrap();
        }
        let mut s = SessionStore::open(&path).unwrap();
        s.append_message("old", "assistant", "{}", None, true)
            .unwrap();
        let marks: Vec<bool> = s
            .load_transcript("old")
            .unwrap()
            .iter()
            .map(|r| r.checkin)
            .collect();
        assert_eq!(marks, [false, true]);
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
        s.append_message("a", "assistant", content, None, false)
            .unwrap();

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
            s.append_message("a", "user", "{}", Some(&author), false)
                .unwrap(),
            0
        );
        assert_eq!(
            s.append_message("a", "assistant", "{}", None, false)
                .unwrap(),
            1
        );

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
            s.append_message("a", "user", &format!("{{\"n\":{i}}}"), None, false)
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

        assert_eq!(s.append_message("a", "user", "{}", None, false).unwrap(), 4);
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
        s.append_message("new", "user", "{}", None, false).unwrap();
        s.insert_session("elsewhere", "/other", None, None).unwrap();
        s.set_name("elsewhere", "dup", None).unwrap();
        assert_eq!(
            ids(s.sessions_named("/proj", "dup").unwrap()),
            ["new", "old"],
            "this cwd only, newest first"
        );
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
            s.append_message("a", "user", "{}", None, false).unwrap();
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
        s.append_message("a", "user", "needle one", None, false)
            .unwrap();
        s.append_message("a", "user", "needle two", None, false)
            .unwrap();
        s.append_message("b", "user", "needle three", None, false)
            .unwrap();
        s.index_messages(str::to_string).unwrap();

        let hits = s.search_messages("needle", "a", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == "a"));
        assert!(!hits[0].timestamp.is_empty());
        assert_eq!(s.search_message_count("needle", "a").unwrap(), 2);
        assert_eq!(s.search_message_count("nothing", "a").unwrap(), 0);
    }

    #[test]
    fn index_catches_up_raw_appends_in_batches_and_keeps_its_watermark() {
        let path = temp_db();
        let s = SessionStore::open(&path).unwrap();
        s.insert_session("a", "/proj", None, None).unwrap();
        // An older binary appends with plain SQL and never indexes.
        s.conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 4499)
                 INSERT INTO messages (session_id, ordinal, timestamp, role, content)
                 SELECT 'a', i, 't', 'user', 'filler ' || i FROM n;",
            )
            .unwrap();
        let indexed = |s: &SessionStore| -> i64 {
            s.conn
                .query_row(
                    "SELECT COUNT(*) FROM message_fts WHERE message_fts MATCH 'filler'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let calls = std::cell::Cell::new(0);
        s.index_messages(|c| {
            calls.set(calls.get() + 1);
            c.to_string()
        })
        .unwrap();
        assert_eq!((calls.get(), indexed(&s)), (4500, 4500));
        drop(s);

        let mut s = SessionStore::open(&path).unwrap();
        s.append_message("a", "user", "late needle", None, false)
            .unwrap();
        calls.set(0);
        s.index_messages(|c| {
            calls.set(calls.get() + 1);
            c.to_string()
        })
        .unwrap();
        assert_eq!(calls.get(), 1, "only the row above the watermark");
        assert_eq!(s.search_message_count("needle", "a").unwrap(), 1);
        assert_eq!(indexed(&s), 4500);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn best_matches_rank_by_bm25_hide_superseded_and_per_session_search_keeps_them() {
        let mut s = store();
        for id in ["a", "b", "c"] {
            s.insert_session(id, "/proj", None, None).unwrap();
        }
        s.append_message(
            "a",
            "user",
            "relay once among many other words here",
            None,
            false,
        )
        .unwrap();
        s.append_message("a", "user", "relay relay reconnect", None, false)
            .unwrap();
        s.append_message(
            "b",
            "user",
            "relay mentioned in passing with filler words",
            None,
            false,
        )
        .unwrap();
        s.append_message("c", "user", "relay relay relay", None, false)
            .unwrap();
        s.mark_superseded_after("c", -1).unwrap();
        s.index_messages(str::to_string).unwrap();

        let found = s.best_message_matches("relay").unwrap();
        let got: Vec<(&str, i64)> = found
            .iter()
            .map(|m| (m.session_id.as_str(), m.ordinal))
            .collect();
        assert_eq!(got, [("a", 1), ("b", 0)], "superseded rows never match");
        assert_eq!(s.search_messages("relay", "c", 10).unwrap().len(), 1);
    }

    #[test]
    fn catalog_queries_read_first_messages_live_only() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.insert_session("kid", "/proj", Some("a"), None).unwrap();
        s.append_message("a", "assistant", "relay intro", None, false)
            .unwrap();
        s.append_message("a", "user", "fix the relay reconnect", None, false)
            .unwrap();
        s.append_message("a", "user", "relay reconnect again", None, false)
            .unwrap();
        s.append_message("kid", "user", "dropped relay reconnect", None, false)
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

        assert_eq!(s.children_of("a").unwrap()[0].id, "kid");
    }
}
