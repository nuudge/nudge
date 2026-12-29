use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::coding::catalog::{
    self, Field, Hit, SessionCard, one_line, snippet, truncate, web_search_summary,
};
use crate::core::store::{InspectRow, SessionStore};
use crate::llm::{
    CODE_EXECUTION_NOTICE, ContentBlock, Message, WEB_FETCH_TOOL, WEB_SEARCH_TOOL,
    ran_code_execution, web_fetch_result, web_fetch_url, web_search_query,
};

const DEFAULT_LAST_N: i64 = 10;
const MAX_LAST_N: i64 = 50;
const DEFAULT_LOG_LINES: i64 = 50;
const MAX_LOG_LINES: i64 = 500;
const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;
const TASK_CHARS: usize = 200;
const TEXT_CHARS: usize = 300;
const TOOL_CHARS: usize = 150;
const RESULT_CHARS: usize = 200;
const BLURB_CHARS: usize = 200;

#[derive(Deserialize)]
struct Input {
    mode: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    last_n: Option<i64>,
    #[serde(default)]
    around_ordinal: Option<i64>,
    #[serde(default)]
    include_superseded: bool,
    #[serde(default)]
    all_projects: bool,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    query: Option<String>,
}

pub fn schema() -> Value {
    json!({
        "name": "InspectSession",
        "description": "Read past agent sessions from the session store (read-only). Four modes:\n- `inspect`: one session's metadata (state, spawn provenance, timestamps) and a compact transcript view — the last N entries by default, or a window centered on `around_ordinal` (e.g. an ordinal from a search hit). `include_superseded` adds the audit view: entries dropped by resume truncation, flagged.\n- `list`: top-level sessions for the current project (or `all_projects`), newest first — id, name, state and whether its process is live, turns, last activity, how many sessions it spawned, and its summary (or first prompt when it has none). Spawned sessions are folded into their root; `inspect` the root to list them.\n- `search`: find sessions where every word of `query` matches somewhere in their metadata — name or last-seen branch (fuzzy: a dropped letter still matches), summary or first prompt (case-insensitive substring), id or short id (prefix) — or else all as words in one live transcript message (the last word also as a prefix). fzf syntax (`'exact`, `^prefix`, `suffix$`, `!exclude`) applies to metadata; transcripts honor only `!exclude`. Metadata matches rank first, by match quality, then name > branch > id > summary > first prompt, then newest first; transcript matches follow, by relevance. When fewer than 5 sessions match fully, a multi-word query also lists partial matches below them, marked \"N of M words (…)\": metadata matching some of the words, then transcripts matching any, by relevance; words common across transcripts (\"the\", \"was\") don't count, so a few distinctive words find a session even when the rest of the query is off. A match inside a spawned session surfaces its root \"via child <id>\"; message matches carry the ordinal and a snippet of the best message. With `session`, instead lists every message of that one session holding all of `query`'s words, matched the same way, superseded entries included, in order.\n- `log`: the last N lines of one session's process log for its current run — startup, peers attaching, turns committed or rolled back with the error, API and tool calls, why it stopped. Use it to tell whether a session is crashed, stuck or done; the transcript only holds committed turns.\nlist/search disclose truncation with a leading \"showing N of M\" line when the limit cut results.\n\nWhen to use: answering \"what did session X actually do?\" for an ENDED, dismissed, or crashed session; finding an old session; recovering context from history. For a LIVE peer you hold a connection to, prefer MessagePeer — the peer compresses with its own reasoning, while a raw transcript is the expensive channel. State honesty: nothing marks a crash, so a 'running' session that list/search don't show as live has crashed or been killed — check `log` for the reason.",
        "input_schema": {
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["inspect", "list", "search", "log"],
                    "description": "What to do: inspect one session, list sessions, search message content, or read one session's log."
                },
                "session": {
                    "type": "string",
                    "description": "inspect and log modes (required) or search mode (optional): session id, its 8-character short id, or a session name (resolved within the current project). In search mode, scopes the search to that one session."
                },
                "last_n": {
                    "type": "integer",
                    "description": "inspect mode: how many transcript entries to show — the trailing N, or the window size around `around_ordinal`. Default 10, max 50. log mode: how many trailing log lines to show. Default 50, max 500."
                },
                "around_ordinal": {
                    "type": "integer",
                    "description": "inspect mode: center the transcript view on this ordinal (as reported by search hits and entry headers) instead of the tail. Window size is `last_n`."
                },
                "include_superseded": {
                    "type": "boolean",
                    "description": "inspect mode: include entries dropped by resume truncation (the audit view), flagged per entry. Default false."
                },
                "all_projects": {
                    "type": "boolean",
                    "description": "list/search modes: cover every project instead of the current directory. Default false."
                },
                "limit": {
                    "type": "integer",
                    "description": "list/search modes: max rows/hits. Default 20, max 100."
                },
                "query": {
                    "type": "string",
                    "description": "search mode: words that must all match (fzf syntax, no regex), or failing that, some of them. With `session`, words matched as in transcripts."
                }
            },
            "required": ["mode"]
        }
    })
}

pub fn summarize(input: &Value) -> String {
    match input["mode"].as_str().unwrap_or("?") {
        "inspect" => format!("inspect {}", input["session"].as_str().unwrap_or("?")),
        "log" => format!("log of {}", input["session"].as_str().unwrap_or("?")),
        "list" => {
            if input["all_projects"].as_bool().unwrap_or(false) {
                "list sessions (all projects)".into()
            } else {
                "list sessions".into()
            }
        }
        "search" => {
            let query = input["query"].as_str().unwrap_or("?");
            match input["session"].as_str() {
                Some(session) => format!("search /{query}/ in {session}"),
                None => format!("search /{query}/"),
            }
        }
        other => format!("{other}?"),
    }
}

pub async fn execute(input: &Value) -> Result<String> {
    let store = crate::coding::open_store()?;
    let cwd = std::env::current_dir()
        .context("could not determine cwd")?
        .display()
        .to_string();
    run(input, &store, &cwd, &crate::coding::is_live)
}

// Split from `execute` so tests can inject a scratch store, cwd and liveness.
pub(crate) fn run(
    input: &Value,
    store: &SessionStore,
    cwd: &str,
    live: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let input: Input =
        serde_json::from_value(input.clone()).context("InspectSession: invalid input shape")?;
    match input.mode.as_str() {
        "inspect" => {
            let Some(reference) = &input.session else {
                bail!("InspectSession: inspect mode requires a `session` (id or name)");
            };
            let last_n = input.last_n.unwrap_or(DEFAULT_LAST_N).clamp(1, MAX_LAST_N);
            inspect(
                store,
                cwd,
                reference,
                last_n,
                input.around_ordinal,
                input.include_superseded,
            )
        }
        "list" => {
            let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
            list(store, cwd, input.all_projects, limit as usize, live)
        }
        "search" => {
            let Some(query) = &input.query else {
                bail!("InspectSession: search mode requires a `query` string");
            };
            let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
            search(
                store,
                cwd,
                query,
                input.session.as_deref(),
                input.all_projects,
                limit,
                live,
            )
        }
        "log" => {
            let Some(reference) = &input.session else {
                bail!("InspectSession: log mode requires a `session` (id or name)");
            };
            let last_n = input
                .last_n
                .unwrap_or(DEFAULT_LOG_LINES)
                .clamp(1, MAX_LOG_LINES);
            log(
                store,
                cwd,
                reference,
                last_n as usize,
                &crate::coding::run_dir()?,
            )
        }
        other => {
            bail!("InspectSession: unknown mode {other:?}; expected inspect | list | search | log")
        }
    }
}

fn log(
    store: &SessionStore,
    cwd: &str,
    reference: &str,
    last_n: usize,
    run_dir: &std::path::Path,
) -> Result<String> {
    let row = crate::coding::resolve_session(store, cwd, reference, |_| false)?;
    let path = run_dir.join(format!("{}.log", row.id));
    let run = match crate::logging::read_current_run(&path) {
        Ok(run) => run,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(format!("session {} has no log", row.id));
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let shown = &run[run.len().saturating_sub(last_n)..];
    let mut out = format!("log of session {} (current run", row.id);
    if shown.len() < run.len() {
        out.push_str(&format!(", last {} of {} lines", shown.len(), run.len()));
    }
    out.push_str(")\n");
    out.push_str(&shown.join("\n"));
    Ok(out)
}

fn inspect(
    store: &SessionStore,
    cwd: &str,
    reference: &str,
    last_n: i64,
    around_ordinal: Option<i64>,
    include_superseded: bool,
) -> Result<String> {
    let row = crate::coding::resolve_session(store, cwd, reference, |_| false)?;
    let id = row.id.clone();
    let turns = store.turn_count(&id)?;

    let mut out = String::new();
    out.push_str(&format!(
        "session {} ({})\n",
        row.id,
        row.name.as_deref().unwrap_or("unnamed")
    ));
    out.push_str(&format!(
        "state: {} | created: {} | last activity: {}\n",
        row.state.as_str(),
        row.created,
        row.last_activity
    ));
    out.push_str(&format!("cwd: {}\n", row.cwd));
    if let Some(parent) = &row.spawned_by {
        out.push_str(&format!(
            "spawned by: {parent} — task: {}\n",
            truncate(row.spawn_task.as_deref().unwrap_or("?"), TASK_CHARS)
        ));
    }
    out.push_str(&format!("live turns: {turns}\n"));
    let children = store.children_of(&id)?;
    if !children.is_empty() {
        let names: Vec<String> = children
            .iter()
            .map(|c| format!("{} ({})", c.id, c.name.as_deref().unwrap_or("unnamed")))
            .collect();
        out.push_str(&format!("children: {}\n", names.join(", ")));
    }

    let entries = match around_ordinal {
        Some(center) => store.transcript_around(&id, center, last_n, include_superseded)?,
        None => store.transcript_tail(&id, last_n, include_superseded)?,
    };
    if entries.is_empty() {
        match around_ordinal {
            Some(center) => out.push_str(&format!("\n(no entries around ordinal {center})\n")),
            None => out.push_str("\n(no transcript entries)\n"),
        }
        return Ok(out);
    }
    match around_ordinal {
        Some(center) => out.push_str(&format!("\nentries around ordinal {center}:\n")),
        None => out.push_str(&format!(
            "\nlast {} entr{}:\n",
            entries.len(),
            plural_ies(entries.len())
        )),
    }
    for entry in &entries {
        out.push_str(&render_entry(entry));
    }
    Ok(out)
}

fn render_entry(entry: &InspectRow) -> String {
    let mut head = format!("[{}] {}", entry.row.ordinal, entry.role);
    if let Some(who) = &entry.row.sender {
        head.push_str(&format!(" (from {})", who.name));
    }
    if entry.superseded {
        head.push_str(" [superseded]");
    }
    head.push_str(&format!("  {}", entry.row.timestamp));
    let mut out = format!("{head}\n");
    match serde_json::from_str::<Message>(&entry.row.content) {
        Ok(msg) => {
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        out.push_str(&format!("  {}\n", truncate(&one_line(text), TEXT_CHARS)));
                    }
                    ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                        out.push_str(&format!(
                            "  (thinking) {}\n",
                            truncate(&one_line(thinking), TOOL_CHARS)
                        ));
                    }
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                        out.push_str("  (thinking)\n");
                    }
                    ContentBlock::ToolUse { name, input, .. } => {
                        out.push_str(&format!(
                            "  tool_use {name}: {}\n",
                            truncate(&one_line(&input.to_string()), TOOL_CHARS)
                        ));
                    }
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => {
                        let tag = if *is_error { " (error)" } else { "" };
                        out.push_str(&format!(
                            "  tool_result{tag}: {}\n",
                            truncate(&one_line(content), RESULT_CHARS)
                        ));
                    }
                    ContentBlock::ServerToolUse { name, input, .. } if name == WEB_SEARCH_TOOL => {
                        out.push_str(&format!(
                            "  web search: {}\n",
                            truncate(&web_search_query(input), TOOL_CHARS)
                        ));
                    }
                    ContentBlock::WebSearchToolResult { content, .. } => {
                        out.push_str(&format!("  {}\n", web_search_summary(content)));
                    }
                    ContentBlock::ServerToolUse { name, input, .. } if name == WEB_FETCH_TOOL => {
                        out.push_str(&format!(
                            "  web fetch: {}\n",
                            truncate(&web_fetch_url(input), TOOL_CHARS)
                        ));
                    }
                    ContentBlock::WebFetchToolResult { content, .. } => {
                        out.push_str(&format!("  {}\n", web_fetch_result(content).0));
                    }
                    ContentBlock::ServerToolUse { .. } | ContentBlock::Other(_) => {}
                }
            }
            if ran_code_execution(&msg.content) {
                out.push_str(&format!("  ({CODE_EXECUTION_NOTICE})\n"));
            }
        }
        Err(_) => out.push_str(&format!(
            "  (unparsed) {}\n",
            truncate(&one_line(&entry.row.content), TEXT_CHARS)
        )),
    }
    out
}

fn list(
    store: &SessionStore,
    cwd: &str,
    all_projects: bool,
    limit: usize,
    live: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let scope = (!all_projects).then_some(cwd);
    let page = catalog::recent(store, scope, limit, live)?;
    if page.items.is_empty() {
        return Ok(if all_projects {
            "(no sessions in the store)".into()
        } else {
            "(no sessions for this project)".into()
        });
    }
    let mut out = String::new();
    if page.total > page.items.len() {
        out.push_str(&format!(
            "showing {} of {} sessions\n",
            page.items.len(),
            page.total
        ));
    }
    for card in &page.items {
        out.push_str(&render_card(card, all_projects));
    }
    Ok(out)
}

pub(crate) fn render_card(card: &SessionCard, with_cwd: bool) -> String {
    let mut out = format!("{}  {}", card.id, card.name.as_deref().unwrap_or("-"));
    if let Some(branch) = &card.branch {
        out.push_str(&format!("  last seen on {branch}"));
    }
    out.push_str(&format!(
        "  {}{}  {} turns  last {}",
        card.state.as_str(),
        if card.live { " (live)" } else { "" },
        card.turns,
        card.last_activity
    ));
    match card.children {
        0 => {}
        1 => out.push_str("  +1 child"),
        n => out.push_str(&format!("  +{n} children")),
    }
    if with_cwd {
        out.push_str(&format!("  ({})", card.cwd));
    }
    out.push('\n');
    if let Some(summary) = &card.summary {
        out.push_str(&format!(
            "  summary: {}\n",
            truncate(&one_line(summary), BLURB_CHARS)
        ));
    } else if let Some(prompt) = &card.first_prompt {
        out.push_str(&format!("  first prompt: {prompt}\n"));
    }
    out
}

fn search(
    store: &SessionStore,
    cwd: &str,
    query: &str,
    session: Option<&str>,
    all_projects: bool,
    limit: i64,
    live: &dyn Fn(&str) -> bool,
) -> Result<String> {
    if let Some(reference) = session {
        let id = crate::coding::resolve_session(store, cwd, reference, |_| false)?.id;
        return search_session(store, &id, query, limit);
    }
    let scope = (!all_projects).then_some(cwd);
    let page = catalog::search(store, query, scope, limit as usize, live)?;
    if page.items.is_empty() {
        return Ok("(no matches)".into());
    }
    let mut out = String::new();
    if page.total > page.items.len() {
        out.push_str(&format!(
            "showing {} of {} sessions\n",
            page.items.len(),
            page.total
        ));
    }
    for hit in &page.items {
        out.push_str(&render_hit(hit, all_projects));
    }
    Ok(out)
}

pub(crate) fn render_hit(hit: &Hit, with_cwd: bool) -> String {
    let field = match hit.field {
        Field::Name => "name",
        Field::Branch => "branch",
        Field::Id => "id",
        Field::Summary => "summary",
        Field::FirstPrompt => "first prompt",
        Field::Transcript => "transcript",
    };
    let mut out = format!("matched {field}");
    if let Some(partial) = &hit.partial {
        out.push_str(&format!(
            ", {} of {} words ({})",
            partial.matched.len(),
            partial.words,
            partial.matched.join(", ")
        ));
    }
    if let Some(child) = &hit.via {
        out.push_str(&format!(
            " via child {} ({})",
            child.id,
            child.name.as_deref().unwrap_or("unnamed")
        ));
    }
    out.push_str(":\n");
    out.push_str(&render_card(&hit.card, with_cwd));
    if let Some(excerpt) = &hit.excerpt {
        out.push_str(&format!("  [{}] {}\n", excerpt.ordinal, excerpt.text));
    }
    out
}

fn search_session(store: &SessionStore, id: &str, query: &str, limit: i64) -> Result<String> {
    let Some((fts, needles)) = catalog::transcript_query(query, None) else {
        return Ok("(no matches)".into());
    };
    store.index_messages(catalog::index_text)?;
    let hits = store.search_messages(&fts, id, limit)?;
    if hits.is_empty() {
        return Ok("(no matches)".into());
    }
    let words: Vec<&str> = needles.iter().map(String::as_str).collect();
    let mut out = String::new();
    let total = store.search_message_count(&fts, id)?;
    if total > hits.len() as i64 {
        out.push_str(&format!("showing {} of {} hits\n", hits.len(), total));
    }
    for h in &hits {
        let who = h.sender_name.as_deref().unwrap_or(&h.role);
        out.push_str(&format!(
            "{} ({}) [{}] {}  {}: {}\n",
            h.session_id,
            h.session_name.as_deref().unwrap_or("unnamed"),
            h.ordinal,
            h.timestamp,
            who,
            snippet(&h.content, &words),
        ));
    }
    Ok(out)
}

fn plural_ies(n: usize) -> &'static str {
    if n == 1 { "y" } else { "ies" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SenderRole;
    use crate::core::identity::{Author, ClientIdentity, ClientKind};

    fn store() -> SessionStore {
        SessionStore::open_in_memory().unwrap()
    }

    fn run(input: &Value, store: &SessionStore, cwd: &str) -> Result<String> {
        super::run(input, store, cwd, &|_| false)
    }

    fn text_content(role: &str, text: &str) -> String {
        serde_json::to_string(&Message {
            role: role.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
        })
        .unwrap()
    }

    fn who(name: &str) -> ClientIdentity {
        ClientIdentity {
            kind: ClientKind::Agent,
            name: name.into(),
            session_id: None,
            task: None,
        }
    }

    #[test]
    fn inspect_renders_metadata_sender_and_truncations() {
        let mut s = store();
        s.insert_session("parent", "/proj", None, None).unwrap();
        let long_task = "t".repeat(500);
        s.insert_session("child", "/proj", Some("parent"), Some(&long_task))
            .unwrap();
        s.set_name("child", "worker", Some("main")).unwrap();
        let long_text = "x".repeat(400);
        s.append_message(
            "child",
            "user",
            &text_content("user", &long_text),
            Some(&Author {
                who: who("parent-1"),
                role: SenderRole::Supervisor,
            }),
            false,
        )
        .unwrap();
        s.append_message(
            "child",
            "assistant",
            &text_content("assistant", "done"),
            None,
            false,
        )
        .unwrap();

        let out = run(&json!({"mode": "inspect", "session": "child"}), &s, "/proj").unwrap();

        assert!(out.contains("session child (worker)"), "{out}");
        assert!(out.contains("state: running"), "{out}");
        assert!(out.contains("spawned by: parent"), "{out}");
        assert!(out.contains("live turns: 2"), "{out}");
        assert!(out.contains("(from parent-1)"), "{out}");
        assert!(
            out.contains(&format!("{}…", "t".repeat(TASK_CHARS))),
            "{out}"
        );
        assert!(!out.contains(&"t".repeat(TASK_CHARS + 1)), "{out}");
        assert!(
            out.contains(&format!("{}…", "x".repeat(TEXT_CHARS))),
            "{out}"
        );
        assert!(!out.contains(&"x".repeat(TEXT_CHARS + 1)), "{out}");

        let parent = run(
            &json!({"mode": "inspect", "session": "parent"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(parent.contains("children: child (worker)\n"), "{parent}");
    }

    #[test]
    fn inspect_resolves_names_and_unknown_reference_errors() {
        let mut s = store();
        s.insert_session("abc", "/proj", None, None).unwrap();
        s.set_name("abc", "my-work", None).unwrap();
        s.append_message("abc", "user", &text_content("user", "hi"), None, false)
            .unwrap();

        let out = run(
            &json!({"mode": "inspect", "session": "my-work"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(out.contains("session abc (my-work)"), "{out}");

        let err = run(
            &json!({"mode": "inspect", "session": "my-work"}),
            &s,
            "/other",
        )
        .unwrap_err();
        assert!(err.to_string().contains("no session"), "{err}");
    }

    #[test]
    fn inspect_last_n_bounds_the_tail() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        for i in 0..5 {
            s.append_message(
                "a",
                "user",
                &text_content("user", &format!("msg{i}")),
                None,
                false,
            )
            .unwrap();
        }
        let out = run(
            &json!({"mode": "inspect", "session": "a", "last_n": 2}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(!out.contains("msg2"), "{out}");
        assert!(out.contains("msg3") && out.contains("msg4"), "{out}");
        assert!(out.contains("live turns: 5"), "{out}");
    }

    #[test]
    fn include_superseded_shows_the_flagged_audit_tail() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.append_message("a", "user", &text_content("user", "kept-user"), None, false)
            .unwrap();
        s.append_message(
            "a",
            "assistant",
            &text_content("assistant", "kept-reply"),
            None,
            false,
        )
        .unwrap();
        s.append_message("a", "user", &text_content("user", "orphaned"), None, false)
            .unwrap();
        s.mark_superseded_after("a", 1).unwrap();

        let live = run(&json!({"mode": "inspect", "session": "a"}), &s, "/proj").unwrap();
        assert!(!live.contains("orphaned"), "{live}");
        assert!(!live.contains("[superseded]"), "{live}");

        let audit = run(
            &json!({"mode": "inspect", "session": "a", "include_superseded": true}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(audit.contains("orphaned"), "{audit}");
        assert!(audit.contains("[2] user [superseded]"), "{audit}");
        assert!(!audit.contains("[1] assistant [superseded]"), "{audit}");
    }

    #[test]
    fn list_scopes_to_cwd_unless_all_projects_and_folds_children() {
        let mut s = store();
        s.insert_session("older", "/proj", None, None).unwrap();
        s.insert_session("here", "/proj", None, None).unwrap();
        s.insert_session("kid", "/proj", Some("here"), Some("subtask"))
            .unwrap();
        s.insert_session("elsewhere", "/other", None, None).unwrap();
        s.append_message("here", "user", &text_content("user", "hi"), None, false)
            .unwrap();
        s.set_summary("older", "Older work.").unwrap();

        let scoped = run(&json!({"mode": "list"}), &s, "/proj").unwrap();
        assert!(
            scoped.starts_with("here  -  running  1 turns  last "),
            "{scoped}"
        );
        assert!(
            scoped.contains("  +1 child\n  first prompt: hi\n"),
            "{scoped}"
        );
        assert!(scoped.contains("  summary: Older work.\n"), "{scoped}");
        assert!(
            !scoped.contains("kid"),
            "children fold into their root: {scoped}"
        );
        assert!(!scoped.contains("elsewhere"), "{scoped}");
        assert!(!scoped.contains("showing"), "{scoped}");

        let all = run(&json!({"mode": "list", "all_projects": true}), &s, "/proj").unwrap();
        assert!(
            all.contains("elsewhere") && all.contains("(/other)"),
            "{all}"
        );

        let capped = run(&json!({"mode": "list", "limit": 1}), &s, "/proj").unwrap();
        assert!(
            capped.starts_with("showing 1 of 2 sessions\nhere "),
            "{capped}"
        );
        assert!(!capped.contains("older"), "{capped}");

        s.set_branch("here", "feature-x").unwrap();
        let branched = run(&json!({"mode": "list"}), &s, "/proj").unwrap();
        assert!(
            branched.starts_with("here  -  last seen on feature-x  running  "),
            "{branched}"
        );

        let live = super::run(&json!({"mode": "list"}), &s, "/proj", &|id| id == "here").unwrap();
        assert!(
            live.starts_with("here  -  last seen on feature-x  running (live)  "),
            "{live}"
        );
    }

    #[test]
    fn search_matches_punctuation_and_scopes_to_cwd_unless_all_projects() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.set_name("a", "hay", None).unwrap();
        s.append_message(
            "a",
            "user",
            &text_content("user", "progress: 100% done"),
            None,
            false,
        )
        .unwrap();
        s.append_message(
            "a",
            "user",
            &text_content("user", "progress: 100x done"),
            None,
            false,
        )
        .unwrap();
        s.insert_session("b", "/other", None, None).unwrap();
        s.append_message(
            "b",
            "user",
            &text_content("user", "100% elsewhere"),
            None,
            false,
        )
        .unwrap();

        // `%` matches only itself — the `100x` row must not hit.
        let out = run(&json!({"mode": "search", "query": "100%"}), &s, "/proj").unwrap();
        assert!(out.contains("100% done"), "{out}");
        assert!(!out.contains("100x"), "{out}");
        assert!(!out.contains("elsewhere"), "scoped to cwd: {out}");
        assert!(
            out.starts_with("matched first prompt:\na  hay  running  2 turns"),
            "{out}"
        );
        assert!(out.contains("  [0] progress: 100% done\n"), "{out}");

        let all = run(
            &json!({"mode": "search", "query": "100%", "all_projects": true}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(
            all.contains("elsewhere") && all.contains("(/other)"),
            "{all}"
        );

        // `_` is likewise literal: "a_b" must not match "axb".
        s.append_message("a", "user", &text_content("user", "axb"), None, false)
            .unwrap();
        let out = run(&json!({"mode": "search", "query": "a_b"}), &s, "/proj").unwrap();
        assert!(out.contains("(no matches)"), "{out}");
    }

    #[test]
    fn search_snippet_centers_on_the_match_in_long_content() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        let long = format!("{} NEEDLE {}", "before ".repeat(100), "after ".repeat(100));
        s.append_message("a", "user", &text_content("user", &long), None, false)
            .unwrap();

        let out = run(&json!({"mode": "search", "query": "NEEDLE"}), &s, "/proj").unwrap();
        assert!(out.contains("NEEDLE"), "{out}");
        assert!(
            out.contains("  [0] …"),
            "windowed, not the whole row: {out}"
        );
        assert!(out.lines().all(|l| l.len() < 400), "{out}");
    }

    #[test]
    fn unknown_mode_and_missing_args_error_cleanly() {
        let s = store();
        assert!(run(&json!({"mode": "nope"}), &s, "/proj").is_err());
        assert!(run(&json!({"mode": "inspect"}), &s, "/proj").is_err());
        assert!(run(&json!({"mode": "search"}), &s, "/proj").is_err());
    }

    #[test]
    fn search_scopes_to_one_session_by_name_and_rejects_unknown() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.set_name("a", "alpha", None).unwrap();
        s.insert_session("b", "/proj", None, None).unwrap();
        s.append_message(
            "a",
            "user",
            &text_content("user", "NEEDLE in a"),
            None,
            false,
        )
        .unwrap();
        s.append_message(
            "b",
            "user",
            &text_content("user", "NEEDLE in b"),
            None,
            false,
        )
        .unwrap();

        let scoped = run(
            &json!({"mode": "search", "query": "NEEDLE", "session": "alpha"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(scoped.contains("NEEDLE in a"), "{scoped}");
        assert!(!scoped.contains("NEEDLE in b"), "{scoped}");

        // A session filter reaches by id even across projects.
        s.insert_session("c", "/other", None, None).unwrap();
        s.append_message(
            "c",
            "user",
            &text_content("user", "NEEDLE in c"),
            None,
            false,
        )
        .unwrap();
        let by_id = run(
            &json!({"mode": "search", "query": "NEEDLE", "session": "c"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(by_id.contains("NEEDLE in c"), "{by_id}");
        assert!(!by_id.contains("NEEDLE in a"), "{by_id}");

        let err = run(
            &json!({"mode": "search", "query": "NEEDLE", "session": "ghost"}),
            &s,
            "/proj",
        )
        .unwrap_err();
        assert!(err.to_string().contains("no session"), "{err}");
    }

    #[test]
    fn session_search_matches_words_in_order_including_superseded() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        for text in ["relay draft", "unrelated", "the relay reconnects", "relays"] {
            s.append_message("a", "user", &text_content("user", text), None, false)
                .unwrap();
        }
        s.mark_superseded_after("a", 2).unwrap();
        let search = |query: &str| {
            run(
                &json!({"mode": "search", "query": query, "session": "a"}),
                &s,
                "/proj",
            )
            .unwrap()
        };

        let out = search("relay");
        let ordinals: Vec<&str> = out
            .lines()
            .map(|l| l.split(['[', ']']).nth(1).unwrap())
            .collect();
        assert_eq!(ordinals, ["0", "2", "3"], "{out}");
        assert!(!search("relay !draft").contains("[0]"));
        assert!(search("elay").contains("(no matches)"));
    }

    #[test]
    fn search_hits_carry_the_entry_timestamp() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.append_message("a", "user", &text_content("user", "NEEDLE"), None, false)
            .unwrap();
        let stored_ts = s.transcript_tail("a", 1, false).unwrap()[0]
            .row
            .timestamp
            .clone();

        let out = run(
            &json!({"mode": "search", "query": "NEEDLE", "session": "a"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(out.contains(&stored_ts), "{out}");
    }

    #[test]
    fn around_ordinal_windows_the_middle_and_handles_out_of_range() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        for i in 0..30 {
            s.append_message(
                "a",
                "user",
                &text_content("user", &format!("msg{i}")),
                None,
                false,
            )
            .unwrap();
        }

        let out = run(
            &json!({"mode": "inspect", "session": "a", "around_ordinal": 15, "last_n": 5}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(out.contains("entries around ordinal 15:"), "{out}");
        // start = 15 - 5/2, five entries.
        for i in 13..=17 {
            assert!(out.contains(&format!("msg{i}\n")), "{out}");
        }
        assert!(
            !out.contains("msg12\n") && !out.contains("msg18\n"),
            "{out}"
        );

        let past_end = run(
            &json!({"mode": "inspect", "session": "a", "around_ordinal": 500}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(
            past_end.contains("(no entries around ordinal 500)"),
            "{past_end}"
        );

        let at_start = run(
            &json!({"mode": "inspect", "session": "a", "around_ordinal": 0, "last_n": 4}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(
            at_start.contains("msg0\n") && at_start.contains("msg3\n"),
            "{at_start}"
        );
        assert!(!at_start.contains("msg4\n"), "{at_start}");
    }

    #[test]
    fn search_snippet_shows_block_text_free_of_json_escapes() {
        let mut s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.append_message(
            "a",
            "user",
            &text_content("user", "line1\nline2 \"quoted\""),
            None,
            false,
        )
        .unwrap();

        let out = run(&json!({"mode": "search", "query": "line2"}), &s, "/proj").unwrap();
        assert!(out.contains("[0] line1 line2 \"quoted\""), "{out}");
        assert!(!out.contains("\\n") && !out.contains("\\\""), "{out}");
    }

    #[test]
    fn search_disclosure_line_appears_only_when_hits_were_cut() {
        let mut s = store();
        for id in ["a", "b", "c"] {
            s.insert_session(id, "/proj", None, None).unwrap();
            s.append_message(id, "user", &text_content("user", "NEEDLE"), None, false)
                .unwrap();
        }

        let cut = run(
            &json!({"mode": "search", "query": "NEEDLE", "limit": 2}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(cut.starts_with("showing 2 of 3 sessions\n"), "{cut}");
        assert_eq!(cut.matches("matched ").count(), 2, "{cut}");

        let full = run(&json!({"mode": "search", "query": "NEEDLE"}), &s, "/proj").unwrap();
        assert!(!full.contains("showing"), "{full}");
    }

    #[test]
    fn search_surfaces_a_childs_match_on_its_root_with_the_ordinal() {
        let mut s = store();
        s.insert_session("root", "/proj", None, None).unwrap();
        s.set_name("root", "release", None).unwrap();
        s.insert_session("kid", "/proj", Some("root"), Some("changelog"))
            .unwrap();
        s.set_name("kid", "changelog", None).unwrap();
        s.append_message(
            "kid",
            "user",
            &text_content("user", "write it"),
            None,
            false,
        )
        .unwrap();
        s.append_message(
            "kid",
            "assistant",
            &text_content("assistant", "bumped the relay crate"),
            None,
            false,
        )
        .unwrap();

        let out = run(
            &json!({"mode": "search", "query": "relay crate"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(
            out.starts_with("matched transcript via child kid (changelog):\nroot  release  "),
            "{out}"
        );
        assert!(out.contains("+1 child"), "{out}");
        assert!(out.contains("  [1] bumped the relay crate\n"), "{out}");
    }

    #[test]
    fn search_labels_a_partial_hit_with_the_words_it_matched() {
        let s = store();
        s.insert_session("a", "/proj", None, None).unwrap();
        s.set_name("a", "relay-reconnect", None).unwrap();

        let out = run(
            &json!({"mode": "search", "query": "relay reconnect websocket"}),
            &s,
            "/proj",
        )
        .unwrap();
        assert!(
            out.starts_with("matched name, 2 of 3 words (relay, reconnect):\na  relay-reconnect  "),
            "{out}"
        );
    }

    #[test]
    fn log_mode_returns_only_the_current_runs_tail() {
        let s = store();
        s.insert_session("abc", "/proj", None, None).unwrap();
        s.insert_session("quiet", "/proj", None, None).unwrap();
        let dir = std::env::temp_dir().join(format!("is-log-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&dir).unwrap();
        let sep = crate::logging::RUN_SEPARATOR;
        std::fs::write(
            dir.join("abc.log"),
            format!("{sep}1 ---\nold run\n{sep}2 ---\none\ntwo\nthree\n"),
        )
        .unwrap();

        let out = log(&s, "/proj", "abc", 50, &dir).unwrap();
        assert!(out.contains("one\ntwo\nthree"), "{out}");
        assert!(!out.contains("old run"), "{out}");
        let tail = log(&s, "/proj", "abc", 2, &dir).unwrap();
        assert!(
            tail.ends_with("two\nthree") && !tail.contains("one"),
            "{tail}"
        );
        assert!(
            log(&s, "/proj", "quiet", 50, &dir)
                .unwrap()
                .contains("no log")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
