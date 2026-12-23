use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::core::store::{CatalogRow, SessionState, SessionStore};
use crate::llm::{
    CODE_EXECUTION_NOTICE, ContentBlock, Message, WEB_FETCH_TOOL, WEB_SEARCH_TOOL,
    web_fetch_result, web_fetch_url, web_search_query, web_search_results,
};

const FIRST_PROMPT_CHARS: usize = 200;
const SNIPPET_CHARS: usize = 150;

#[derive(Debug, Clone, Serialize)]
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

// Declared in rank order: the derived `Ord` ranks hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Name,
    Branch,
    Summary,
    FirstPrompt,
    Transcript,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub card: SessionCard,
    pub field: Field,
    pub via: Option<ChildRef>,
    pub excerpt: Option<Excerpt>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChildRef {
    pub id: String,
    pub name: Option<String>,
}

// A message match: the ordinal is in the `via` child when there is one.
#[derive(Debug, Clone, Serialize)]
pub struct Excerpt {
    pub ordinal: i64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Page<T> {
    pub total: usize,
    pub items: Vec<T>,
}

// Top-level sessions newest first; `scope` keeps one project's.
pub fn recent(
    store: &SessionStore,
    scope: Option<&str>,
    limit: usize,
    live: impl Fn(&str) -> bool,
) -> Result<Page<SessionCard>> {
    let catalog = Catalog::load(store)?;
    let tops: Vec<usize> = (0..catalog.rows.len())
        .filter(|&i| catalog.roots[i] == i && catalog.in_scope(i, scope))
        .collect();
    let items = tops
        .iter()
        .take(limit)
        .map(|&i| catalog.card(store, i, &live))
        .collect::<Result<_>>()?;
    Ok(Page {
        total: tops.len(),
        items,
    })
}

// Sessions whose name, last-seen branch, summary, first prompt or one transcript message
// holds every word, ranked in that order, newest first within a rank. A child's match surfaces
// its root.
pub fn search(
    store: &SessionStore,
    query: &str,
    scope: Option<&str>,
    limit: usize,
    live: impl Fn(&str) -> bool,
) -> Result<Page<Hit>> {
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Ok(Page {
            total: 0,
            items: Vec::new(),
        });
    }
    let lowered: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let catalog = Catalog::load(store)?;
    let mut transcript: HashMap<String, _> = store
        .first_message_matching(&words)?
        .into_iter()
        .map(|m| (m.session_id.clone(), m))
        .collect();

    let mut best: HashMap<usize, (Field, usize, Option<Excerpt>)> = HashMap::new();
    for (i, row) in catalog.rows.iter().enumerate() {
        let root = catalog.roots[i];
        if !catalog.in_scope(root, scope) {
            continue;
        }
        let label = [row.row.name.as_deref(), row.row.branch.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let found = if contains_all(row.row.name.as_deref(), &lowered) {
            (Field::Name, None)
        } else if contains_all(row.row.branch.as_deref(), &lowered) {
            (Field::Branch, None)
        } else if contains_all(Some(&label), &lowered) {
            (Field::Name, None)
        } else if contains_all(row.summary.as_deref(), &lowered) {
            (Field::Summary, None)
        } else if let Some(m) = transcript.remove(&row.row.id) {
            let first = store.first_user_message(&row.row.id)?;
            let field = if contains_all(first.as_deref().map(prompt_text).as_deref(), &lowered) {
                Field::FirstPrompt
            } else {
                Field::Transcript
            };
            let excerpt = Excerpt {
                ordinal: m.ordinal,
                text: snippet(&m.content, &words),
            };
            (field, Some(excerpt))
        } else {
            continue;
        };
        let better = best
            .get(&root)
            .is_none_or(|(field, at, _)| (found.0, i != root) < (*field, *at != root));
        if better {
            best.insert(root, (found.0, i, found.1));
        }
    }

    let mut ranked: Vec<_> = best.into_iter().collect();
    ranked.sort_by_key(|(root, (field, ..))| (*field, *root));
    let total = ranked.len();
    let items = ranked
        .into_iter()
        .take(limit)
        .map(|(root, (field, at, excerpt))| {
            let via = (at != root).then(|| ChildRef {
                id: catalog.rows[at].row.id.clone(),
                name: catalog.rows[at].row.name.clone(),
            });
            Ok(Hit {
                card: catalog.card(store, root, &live)?,
                field,
                via,
                excerpt,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Page { total, items })
}

struct Catalog {
    // Newest first, so a lower index is more recent.
    rows: Vec<CatalogRow>,
    roots: Vec<usize>,
    children: HashMap<usize, usize>,
}

impl Catalog {
    fn load(store: &SessionStore) -> Result<Self> {
        let rows = store.catalog_rows()?;
        let index: HashMap<&str, usize> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.row.id.as_str(), i))
            .collect();
        let roots: Vec<usize> = (0..rows.len())
            .map(|mut i| {
                while let Some(&parent) =
                    rows[i].row.spawned_by.as_deref().and_then(|p| index.get(p))
                {
                    i = parent;
                }
                i
            })
            .collect();
        let mut children = HashMap::new();
        for (i, &root) in roots.iter().enumerate() {
            if root != i {
                *children.entry(root).or_default() += 1;
            }
        }
        Ok(Self {
            rows,
            roots,
            children,
        })
    }

    fn in_scope(&self, i: usize, scope: Option<&str>) -> bool {
        scope.is_none_or(|cwd| self.rows[i].row.cwd == cwd)
    }

    fn card(
        &self,
        store: &SessionStore,
        i: usize,
        live: &impl Fn(&str) -> bool,
    ) -> Result<SessionCard> {
        let CatalogRow { row, summary } = &self.rows[i];
        let first_prompt = store
            .first_user_message(&row.id)?
            .map(|content| prompt_text(&content))
            .filter(|text| !text.is_empty())
            .map(|text| truncate(&text, FIRST_PROMPT_CHARS));
        Ok(SessionCard {
            id: row.id.clone(),
            name: row.name.clone(),
            branch: row.branch.clone(),
            cwd: row.cwd.clone(),
            last_activity: row.last_activity.clone(),
            turns: store.turn_count(&row.id)?,
            state: row.state,
            live: live(&row.id),
            summary: summary.clone(),
            first_prompt,
            children: self.children.get(&i).copied().unwrap_or(0),
        })
    }
}

fn contains_all(text: Option<&str>, lowered_words: &[String]) -> bool {
    text.is_some_and(|text| {
        let text = text.to_lowercase();
        lowered_words.iter().all(|w| text.contains(w.as_str()))
    })
}

fn prompt_text(content: &str) -> String {
    match serde_json::from_str::<Message>(content) {
        Ok(msg) => one_line(
            &msg.content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
        Err(_) => one_line(content),
    }
}

// Windows the blocks' display text, not the stored JSON, so envelope syntax
// (roles, tool_use ids) can't leak into snippets. Centers on the earliest needle.
pub(crate) fn snippet(content: &str, needles: &[&str]) -> String {
    let flat = match serde_json::from_str::<Message>(content) {
        Ok(msg) => one_line(&flat_text(&msg)),
        Err(_) => one_line(content),
    };
    let lowered = flat.to_lowercase();
    match needles
        .iter()
        .filter_map(|n| lowered.find(&n.to_lowercase()))
        .min()
    {
        Some(byte_pos) => {
            // Lowercasing can change byte lengths (İ → i̇), so never index
            // `flat` with an offset from `lowered`.
            let chars_before = lowered[..byte_pos].chars().count();
            let start = chars_before.saturating_sub(SNIPPET_CHARS / 2);
            let windowed: String = flat.chars().skip(start).take(SNIPPET_CHARS).collect();
            let prefix = if start > 0 { "…" } else { "" };
            let suffix = if flat.chars().count() > start + SNIPPET_CHARS {
                "…"
            } else {
                ""
            };
            format!("{prefix}{windowed}{suffix}")
        }
        None => truncate(&flat, SNIPPET_CHARS),
    }
}

// Tagged like InspectSession's entries so tool activity stays recognizable in a snippet.
fn flat_text(msg: &Message) -> String {
    msg.content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                format!("(thinking) {thinking}")
            }
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                "(thinking)".into()
            }
            ContentBlock::ToolUse { name, input, .. } => format!("tool_use {name}: {input}"),
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let tag = if *is_error { " (error)" } else { "" };
                format!("tool_result{tag}: {content}")
            }
            ContentBlock::ServerToolUse { name, input, .. } if name == WEB_SEARCH_TOOL => {
                format!("web search: {}", web_search_query(input))
            }
            ContentBlock::ServerToolUse { name, input, .. } if name == WEB_FETCH_TOOL => {
                format!("web fetch: {}", web_fetch_url(input))
            }
            ContentBlock::ServerToolUse { .. } => format!("({CODE_EXECUTION_NOTICE})"),
            ContentBlock::WebSearchToolResult { content, .. } => web_search_summary(content),
            ContentBlock::WebFetchToolResult { content, .. } => web_fetch_result(content).0,
            ContentBlock::Other(_) => String::new(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn web_search_summary(content: &Value) -> String {
    match web_search_results(content) {
        (error, true) => error,
        (lines, false) => format!("web search: {} results", lines.lines().count()),
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{head}…")
    }
}

pub(crate) fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(role: &str, text: &str) -> String {
        serde_json::to_string(&Message {
            role: role.into(),
            content: vec![ContentBlock::Text { text: text.into() }],
        })
        .unwrap()
    }

    fn session(s: &mut SessionStore, id: &str, cwd: &str, parent: Option<&str>, prompt: &str) {
        s.insert_session(id, cwd, parent, None).unwrap();
        s.append_message(id, "user", &text("user", prompt), None)
            .unwrap();
        // RFC 3339 timestamps order lexically; space them so recency is unambiguous.
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    fn ids<T>(page: &Page<T>, id: impl Fn(&T) -> &str) -> Vec<String> {
        page.items.iter().map(|t| id(t).to_string()).collect()
    }

    fn search_ids(s: &SessionStore, query: &str) -> Vec<String> {
        ids(&search(s, query, None, 10, |_| false).unwrap(), |h| {
            &h.card.id
        })
    }

    #[test]
    fn search_ranks_name_then_summary_then_first_prompt_then_transcript() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "by-name", "/p", None, "unrelated");
        s.set_name("by-name", "relay-fix", None).unwrap();
        session(&mut s, "in-transcript", "/p", None, "unrelated");
        s.append_message(
            "in-transcript",
            "assistant",
            &text("assistant", "the Relay keeps dropping"),
            None,
        )
        .unwrap();
        session(&mut s, "by-prompt", "/p", None, "fix the relay please");
        session(&mut s, "by-summary", "/p", None, "unrelated");
        s.set_summary("by-summary", "Debugging the relay.").unwrap();
        session(&mut s, "miss", "/p", None, "nothing here");

        assert_eq!(
            search_ids(&s, "relay"),
            ["by-name", "by-summary", "by-prompt", "in-transcript"]
        );
        let hits = search(&s, "relay", None, 10, |_| false).unwrap();
        let fields: Vec<Field> = hits.items.iter().map(|h| h.field).collect();
        assert_eq!(
            fields,
            [
                Field::Name,
                Field::Summary,
                Field::FirstPrompt,
                Field::Transcript
            ]
        );
        let excerpt = hits.items[3].excerpt.as_ref().unwrap();
        assert_eq!(excerpt.ordinal, 1);
        assert_eq!(excerpt.text, "the Relay keeps dropping");
    }

    #[test]
    fn search_breaks_rank_ties_by_recency_and_needs_every_word() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "older", "/p", None, "relay reconnect bug");
        session(&mut s, "newer", "/p", None, "the reconnect of the RELAY");
        session(&mut s, "partial", "/p", None, "relay only");
        session(&mut s, "touched", "/p", None, "relay reconnect, again");
        s.append_message("older", "user", &text("user", "later"), None)
            .unwrap();

        assert_eq!(
            search_ids(&s, "relay reconnect"),
            ["older", "touched", "newer"]
        );
        assert!(search_ids(&s, "   ").is_empty());

        let page = search(&s, "relay reconnect", None, 2, |_| false).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 2);
    }

    #[test]
    fn children_fold_into_their_root_with_a_count_and_via() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "root", "/p", None, "plan the release");
        s.set_name("root", "release", None).unwrap();
        session(&mut s, "kid", "/p", Some("root"), "update the changelog");
        s.set_name("kid", "changelog", None).unwrap();
        session(&mut s, "grandkid", "/p", Some("kid"), "tag v2 and push");
        session(&mut s, "solo", "/p", None, "other work");

        let recent = recent(&s, None, 10, |_| false).unwrap();
        assert_eq!(ids(&recent, |c| &c.id), ["solo", "root"]);
        assert_eq!(recent.items[1].children, 2);
        assert_eq!(recent.items[0].children, 0);

        let hits = search(&s, "tag v2", None, 10, |_| false).unwrap();
        assert_eq!(hits.total, 1);
        let hit = &hits.items[0];
        assert_eq!(hit.card.id, "root");
        assert_eq!(hit.field, Field::FirstPrompt);
        assert_eq!(hit.via.as_ref().unwrap().id, "grandkid");

        // The root's own match wins over an equally ranked child's.
        let own = search(&s, "the", None, 10, |_| false).unwrap();
        let root = own.items.iter().find(|h| h.card.id == "root").unwrap();
        assert!(root.via.is_none(), "{:?}", root.via);

        // A better-ranked child match beats a worse root one.
        let by_name = search(&s, "changelog", None, 10, |_| false).unwrap();
        assert_eq!(by_name.items[0].field, Field::Name);
        assert_eq!(by_name.items[0].via.as_ref().unwrap().id, "kid");
    }

    #[test]
    fn branch_matches_just_below_the_name() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "on-branch", "/p", None, "unrelated");
        s.set_name("on-branch", "relay", None).unwrap();
        s.set_branch("on-branch", "feature-x").unwrap();
        session(&mut s, "says-it", "/p", None, "merge feature-x");

        let hits = search(&s, "feature-x", None, 10, |_| false).unwrap();
        assert_eq!(ids(&hits, |h| &h.card.id), ["on-branch", "says-it"]);
        assert_eq!(hits.items[0].field, Field::Branch);
        assert_eq!(hits.items[0].card.branch.as_deref(), Some("feature-x"));
        assert_eq!(search_ids(&s, "relay feature-x"), ["on-branch"]);
        let both = search(&s, "relay feature-x", None, 10, |_| false).unwrap();
        assert_eq!(both.items[0].field, Field::Name);

        session(&mut s, "named-it", "/p", None, "unrelated");
        s.set_name("named-it", "feature-x-notes", None).unwrap();
        let ranked = search(&s, "feature-x", None, 10, |_| false).unwrap();
        assert_eq!(
            ids(&ranked, |h| &h.card.id),
            ["named-it", "on-branch", "says-it"]
        );
    }

    #[test]
    fn a_child_whose_parent_is_gone_is_its_own_root() {
        let dir = std::env::temp_dir().join(format!("catalog-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nudge.db");
        let mut s = SessionStore::open(&path).unwrap();
        session(&mut s, "root", "/p", None, "plan");
        // The store enforces the edge; only a raw writer with foreign keys off can orphan.
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.pragma_update(None, "foreign_keys", false).unwrap();
        raw.execute(
            "INSERT INTO sessions (id, cwd, created, last_activity, state, spawned_by)
                 VALUES ('orphan', '/p', '2099-01-01', '2099-01-01', 'ended', 'gone')",
            [],
        )
        .unwrap();

        let page = recent(&s, None, 10, |_| false).unwrap();
        assert_eq!(ids(&page, |c| &c.id), ["orphan", "root"]);
        assert_eq!(page.items[1].children, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scope_is_global_unless_a_project_is_given() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "here", "/a", None, "relay");
        session(&mut s, "there", "/b", None, "relay");

        assert_eq!(
            ids(&recent(&s, None, 10, |_| false).unwrap(), |c| &c.id),
            ["there", "here"]
        );
        assert_eq!(search_ids(&s, "relay"), ["there", "here"]);
        assert_eq!(
            ids(&recent(&s, Some("/a"), 10, |_| false).unwrap(), |c| &c.id),
            ["here"]
        );
        let scoped = search(&s, "relay", Some("/b"), 10, |_| false).unwrap();
        assert_eq!(ids(&scoped, |h| &h.card.id), ["there"]);
    }

    #[test]
    fn card_carries_summary_or_the_cut_first_prompt_and_liveness() {
        let mut s = SessionStore::open_in_memory().unwrap();
        let long = format!("{} {}", "word".repeat(30), "tail ".repeat(60));
        session(&mut s, "plain", "/p", None, &long);
        s.append_message("plain", "assistant", &text("assistant", "ok"), None)
            .unwrap();
        session(&mut s, "summed", "/p", None, "first ask");
        s.set_summary("summed", "Shipping the catalog.").unwrap();
        s.insert_session("empty", "/p", None, None).unwrap();

        let page = recent(&s, None, 10, |id| id == "summed").unwrap();
        let card = |id: &str| page.items.iter().find(|c| c.id == id).unwrap();

        let plain = card("plain");
        assert_eq!(plain.summary, None);
        let prompt = plain.first_prompt.as_deref().unwrap();
        assert_eq!(prompt.chars().count(), FIRST_PROMPT_CHARS + 1);
        assert!(prompt.ends_with('…'), "{prompt}");
        assert_eq!(plain.turns, 2);
        assert!(!plain.live);

        let summed = card("summed");
        assert_eq!(summed.summary.as_deref(), Some("Shipping the catalog."));
        assert_eq!(summed.first_prompt.as_deref(), Some("first ask"));
        assert!(summed.live);

        assert_eq!(card("empty").first_prompt, None);

        let json = serde_json::to_value(summed).unwrap();
        assert_eq!(json["state"], "running");
        assert_eq!(json["summary"], "Shipping the catalog.");
    }

    // İ (U+0130) lowercases to two chars, growing the byte length.
    #[test]
    fn snippet_survives_case_folding_that_changes_byte_length() {
        let content = format!("{} NEEDLE after the dotted capital", "İ".repeat(40));
        let out = snippet(&content, &["needle"]);
        assert!(out.contains("NEEDLE"), "{out}");
    }

    #[test]
    fn snippet_renders_parsed_blocks_not_envelope_json() {
        let content = r#"{"role":"assistant","content":[{"type":"text","text":"running the suite"},{"type":"tool_use","id":"toolu_01AbCdEf","name":"Bash","input":{"command":"cargo test store::"}}]}"#;
        let out = snippet(content, &["cargo test"]);
        assert!(out.contains("tool_use Bash:"), "{out}");
        assert!(out.contains("cargo test store::"), "{out}");
        assert!(!out.contains("toolu_01AbCdEf"), "{out}");
        assert!(!out.contains(r#""role""#), "{out}");

        // A match found only in JSON structure falls back to the text's prefix.
        let structural = snippet(content, &["toolu_01AbCdEf"]);
        assert!(structural.starts_with("running the suite"), "{structural}");
    }
}
