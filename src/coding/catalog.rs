use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::Serialize;
use serde_json::Value;

use crate::core::control::short_id;
pub use crate::core::store::SessionCard;
use crate::core::store::{CatalogRow, MessageMatch, SessionStore};
use crate::llm::{
    CODE_EXECUTION_NOTICE, ContentBlock, Message, WEB_FETCH_TOOL, WEB_SEARCH_TOOL,
    web_fetch_result, web_fetch_url, web_search_query, web_search_results,
};

const FIRST_PROMPT_CHARS: usize = 200;
const SNIPPET_CHARS: usize = 150;
const PARTIAL_BELOW: usize = 5;
// Words in a larger share of the indexed messages don't count toward partial hits: they add
// little to bm25, walk long posting lists in an OR query, and match most metadata as substrings.
const COMMON_SHARE: f64 = 0.05;
// Below this many messages every word counts: a word must then be in 100+ messages to be
// common, more than a few sessions on one topic produce.
const COMMON_MIN_MESSAGES: i64 = 2000;

// Declaration order breaks ties between equal match scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Name,
    Branch,
    Id,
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
    pub partial: Option<Partial>,
}

// Which of the query's `words` positive words a partial hit matched.
#[derive(Debug, Clone, Serialize)]
pub struct Partial {
    pub matched: Vec<String>,
    pub words: usize,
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

// The card of the top-level session `id` belongs to: its own, or its root's for a child.
pub fn root_card(
    store: &SessionStore,
    id: &str,
    live: impl Fn(&str) -> bool,
) -> Result<Option<SessionCard>> {
    let catalog = Catalog::load(store)?;
    let Some(i) = catalog.rows.iter().position(|r| r.row.id == id) else {
        return Ok(None);
    };
    catalog.card(store, catalog.roots[i], &live).map(Some)
}

// Matches the query (fzf syntax) against each session's metadata as one bag: every positive
// atom must match some field, no negated atom any (`Term` says how each field matches).
// Sessions without a metadata hit fall back to their best transcript message by bm25
// (`transcript_query`). Metadata hits rank first by score, then field, then recency;
// transcript hits follow by bm25. With fewer than `PARTIAL_BELOW` such full hits, a
// multi-word query adds partial hits below them, counting only words no more common than
// `COMMON_SHARE` (any word in a store under `COMMON_MIN_MESSAGES`): metadata matching some
// of them, by how many, then score, field and recency; then transcripts matching any of
// them, by bm25. A child's match surfaces its root.
pub fn search(
    store: &SessionStore,
    query: &str,
    scope: Option<&str>,
    limit: usize,
    live: impl Fn(&str) -> bool,
) -> Result<Page<Hit>> {
    let (negative, positive): (Vec<Term>, Vec<Term>) =
        Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart)
            .atoms
            .into_iter()
            .map(Term::new)
            .partition(|t| t.fuzzy.negative);
    if positive.is_empty() {
        return Ok(Page {
            total: 0,
            items: Vec::new(),
        });
    }
    let needles: Vec<String> = positive
        .iter()
        .map(|t| t.fuzzy.needle_text().to_string())
        .collect();
    let words: Vec<&str> = needles.iter().map(String::as_str).collect();
    let catalog = Catalog::load(store)?;
    let prompts: HashMap<String, MessageMatch> = store
        .first_user_messages()?
        .into_iter()
        .map(|m| (m.session_id.clone(), m))
        .collect();
    // Best first, so the position stands in for the bm25 score.
    let transcript_matches =
        |fts: Option<(String, Vec<String>)>| -> Result<HashMap<String, (u32, MessageMatch)>> {
            let Some((fts, _)) = fts else {
                return Ok(HashMap::new());
            };
            store.index_messages(index_text)?;
            Ok(store
                .best_message_matches(&fts)?
                .into_iter()
                .enumerate()
                .map(|(pos, m)| (m.session_id.clone(), (u32::MAX - pos as u32, m)))
                .collect())
        };
    let mut transcript = transcript_matches(transcript_query(query, None))?;
    let metadata = |i: usize, hits: &[(u16, Field)], matched: Option<Vec<String>>| {
        let field = hits
            .iter()
            .min_by_key(|&&(s, f)| (Reverse(s), f))
            .unwrap()
            .1;
        Found {
            rank: (
                if matched.is_some() { 2 } else { 0 },
                Reverse(matched.as_ref().map_or(0, |m| m.len() as u32)),
                Reverse(hits.iter().map(|(s, _)| *s as u32).sum()),
                field,
            ),
            at: i,
            field,
            message: (field == Field::FirstPrompt)
                .then(|| prompts[&catalog.rows[i].row.id].clone()),
            matched,
        }
    };

    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut best: HashMap<usize, Found> = HashMap::new();
    // Rows without a full hit, with their first prompt's text and the words' scores up to
    // the first miss.
    let mut rest = Vec::new();
    for (i, row) in catalog.rows.iter().enumerate() {
        let root = catalog.roots[i];
        if !catalog.in_scope(root, scope) {
            continue;
        }
        let first_prompt = prompts.get(&row.row.id).map(|m| prompt_text(&m.content));
        let fields = fields(row, first_prompt.as_deref());
        // A negated atom scores `None` on a field it matches.
        let excluded = negative.iter().any(|term| {
            fields.iter().any(|&(field, text)| {
                text.is_some_and(|t| {
                    term.atom(field)
                        .score(Utf32Str::new(t, &mut buf), &mut matcher)
                        .is_none()
                })
            })
        });
        if excluded {
            continue;
        }
        let mut scores = Vec::new();
        for term in &positive {
            let score = best_field(term, &fields, &mut matcher, &mut buf);
            scores.push(score);
            if score.is_none() {
                break;
            }
        }
        if let Some(scores) = scores.iter().copied().collect::<Option<Vec<_>>>()
            && scores.len() == positive.len()
        {
            offer(&mut best, root, metadata(i, &scores, None));
            continue;
        }
        match transcript.remove(&row.row.id) {
            Some((score, m)) => offer(
                &mut best,
                root,
                Found {
                    rank: (1, Reverse(score), Reverse(0), Field::Transcript),
                    at: i,
                    field: Field::Transcript,
                    message: Some(m),
                    matched: None,
                },
            ),
            None => rest.push((i, first_prompt, scores)),
        }
    }

    let mut rare: Vec<String> = Vec::new();
    if positive.len() > 1 && best.len() < PARTIAL_BELOW {
        let mut rare_terms = Vec::new();
        let messages = store.message_count()?;
        for (w, needle) in needles.iter().enumerate() {
            if messages < COMMON_MIN_MESSAGES
                || store.word_docs(needle)? as f64 <= COMMON_SHARE * messages as f64
            {
                rare_terms.push(w);
                rare.push(needle.clone());
            }
        }
        let mut any = transcript_matches(transcript_query(
            query,
            Some(&|w| rare.iter().any(|r| r == w)),
        ))?;
        for (i, first_prompt, scores) in rest {
            let fields = fields(&catalog.rows[i], first_prompt.as_deref());
            let (hits, matched): (Vec<(u16, Field)>, Vec<String>) = rare_terms
                .iter()
                .filter_map(|&w| {
                    scores
                        .get(w)
                        .copied()
                        .unwrap_or_else(|| {
                            best_field(&positive[w], &fields, &mut matcher, &mut buf)
                        })
                        .map(|hit| (hit, needles[w].clone()))
                })
                .unzip();
            let found = if hits.is_empty() {
                any.remove(&catalog.rows[i].row.id).map(|(score, m)| Found {
                    rank: (3, Reverse(score), Reverse(0), Field::Transcript),
                    at: i,
                    field: Field::Transcript,
                    message: Some(m),
                    matched: None,
                })
            } else {
                Some(metadata(i, &hits, Some(matched)))
            };
            if let Some(found) = found {
                offer(&mut best, catalog.roots[i], found);
            }
        }
    }
    let mut ranked: Vec<_> = best.into_iter().collect();
    ranked.sort_by_key(|(root, found)| (found.rank, *root));
    let total = ranked.len();
    let items = ranked
        .into_iter()
        .take(limit)
        .map(|(root, found)| {
            let via = (found.at != root).then(|| ChildRef {
                id: catalog.rows[found.at].row.id.clone(),
                name: catalog.rows[found.at].row.name.clone(),
            });
            let partial = (found.rank.0 >= 2).then(|| Partial {
                matched: found
                    .matched
                    .unwrap_or_else(|| words_in(&found.message.as_ref().unwrap().content, &rare)),
                words: positive.len(),
            });
            Ok(Hit {
                card: catalog.card(store, root, &live)?,
                field: found.field,
                via,
                excerpt: found.message.map(|m| Excerpt {
                    ordinal: m.ordinal,
                    text: snippet(&m.content, &words),
                }),
                partial,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Page { total, items })
}

fn fields<'a>(row: &'a CatalogRow, first_prompt: Option<&'a str>) -> [(Field, Option<&'a str>); 6] {
    [
        (Field::Name, row.row.name.as_deref()),
        (Field::Branch, row.row.branch.as_deref()),
        (Field::Id, Some(row.row.id.as_str())),
        (Field::Id, Some(short_id(&row.row.id))),
        (Field::Summary, row.summary.as_deref()),
        (Field::FirstPrompt, first_prompt),
    ]
}

// A root keeps its best-ranked hit; on a tie its own beats a child's.
fn offer(best: &mut HashMap<usize, Found>, root: usize, found: Found) {
    let better = best
        .get(&root)
        .is_none_or(|b| (found.rank, found.at != root) < (b.rank, b.at != root));
    if better {
        best.insert(root, found);
    }
}

struct Found {
    // Tier (full metadata, full transcript, partial metadata, partial transcript), then two
    // keys descending, then field order.
    rank: (u8, Reverse<u32>, Reverse<u32>, Field),
    at: usize,
    field: Field,
    // The first prompt or transcript message that matched, for the excerpt.
    message: Option<MessageMatch>,
    // A partial metadata hit's words; a partial transcript hit's come from its message.
    matched: Option<Vec<String>>,
}

// The needles whose words all occur in the message's indexed text: which words of an FTS5
// OR query the message matched, give or take diacritics.
fn words_in(content: &str, needles: &[String]) -> Vec<String> {
    let text = index_text(content).to_lowercase();
    let tokens: HashSet<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
    needles
        .iter()
        .filter(|needle| {
            needle
                .split(|c: char| !c.is_alphanumeric())
                .all(|p| p.is_empty() || tokens.contains(p))
        })
        .cloned()
        .collect()
}

// One query atom, in the kind each field matches it with: fuzzy on the short name and branch;
// substring on summary and first prompt, where a fuzzy subsequence matches most sessions; prefix
// on the hex ids, which most short words subsequence-match. An explicit fzf kind is kept except
// on ids, which allow only prefix or exact.
struct Term {
    fuzzy: Atom,
    long: Atom,
    id: Atom,
}

impl Term {
    fn new(fuzzy: Atom) -> Self {
        let with_kind = |kind| {
            let mut atom = Atom::new(
                &fuzzy.needle_text().to_string(),
                CaseMatching::Ignore,
                Normalization::Smart,
                kind,
                false,
            );
            atom.negative = fuzzy.negative;
            atom
        };
        let long = with_kind(match fuzzy.kind {
            AtomKind::Fuzzy => AtomKind::Substring,
            kind => kind,
        });
        let id = with_kind(match fuzzy.kind {
            AtomKind::Exact => AtomKind::Exact,
            _ => AtomKind::Prefix,
        });
        Self { fuzzy, long, id }
    }

    fn atom(&self, field: Field) -> &Atom {
        match field {
            Field::Name | Field::Branch => &self.fuzzy,
            Field::Id => &self.id,
            Field::Summary | Field::FirstPrompt | Field::Transcript => &self.long,
        }
    }
}

// Fields are scored separately so a fuzzy atom can't stitch letters across their boundaries.
// Ties go to the earlier field.
fn best_field(
    term: &Term,
    fields: &[(Field, Option<&str>)],
    matcher: &mut Matcher,
    buf: &mut Vec<char>,
) -> Option<(u16, Field)> {
    let mut top: Option<(u16, Field)> = None;
    for &(field, text) in fields {
        let Some(text) = text else { continue };
        if let Some(score) = term.atom(field).score(Utf32Str::new(text, buf), matcher)
            && top.is_none_or(|(s, _)| score > s)
        {
            top = Some((score, field));
        }
    }
    top
}

// The query's FTS5 expression and its positive atoms' text, or None without a positive atom.
// Positive atoms are ANDed phrases, the last a prefix for search-as-you-type; negated atoms
// are NOTed. With `any`, the positive atoms it keeps are ORed instead, as whole words.
// Quoting makes punctuated atoms (`cef-service`) phrases of their words. An atom without a
// word character would be an empty phrase, which matches nothing, so it's dropped.
pub(crate) fn transcript_query(
    query: &str,
    any: Option<&dyn Fn(&str) -> bool>,
) -> Option<(String, Vec<String>)> {
    let (negative, positive): (Vec<_>, Vec<_>) =
        Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart)
            .atoms
            .into_iter()
            .map(|a| (a.negative, a.needle_text().to_string()))
            .filter(|(negative, text)| {
                text.chars().any(char::is_alphanumeric)
                    && (*negative || any.is_none_or(|keep| keep(text)))
            })
            .partition(|(negative, _)| *negative);
    if positive.is_empty() {
        return None;
    }
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let phrases: Vec<String> = positive.iter().map(|(_, text)| quote(text)).collect();
    let mut fts = match any {
        Some(_) => format!("({})", phrases.join(" OR ")),
        None => format!("({}*)", phrases.join(" AND ")),
    };
    for (_, text) in &negative {
        fts.push_str(&format!(" NOT {}", quote(text)));
    }
    Some((fts, positive.into_iter().map(|(_, text)| text).collect()))
}

// What a snippet shows, minus thinking (noisy, mostly signature bytes) and the tool tags and
// input keys, which would match every tool call.
pub(crate) fn index_text(content: &str) -> String {
    let Ok(msg) = serde_json::from_str::<Message>(content) else {
        return content.to_string();
    };
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => None,
            ContentBlock::ToolUse { name, input, .. } => {
                let mut words = vec![name.clone()];
                string_values(input, &mut words);
                Some(words.join(" "))
            }
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            other => Some(block_text(other)),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn string_values(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| string_values(v, out)),
        Value::Object(map) => map.values().for_each(|v| string_values(v, out)),
        _ => {}
    }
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
        .map(block_text)
        .collect::<Vec<_>>()
        .join(" ")
}

fn block_text(block: &ContentBlock) -> String {
    match block {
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
    }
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
        s.append_message(id, "user", &text("user", prompt), None, false)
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
    fn search_ranks_metadata_by_score_then_recency_above_transcript() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "by-name", "/p", None, "unrelated");
        s.set_name("by-name", "relay-fix", None).unwrap();
        session(&mut s, "in-transcript", "/p", None, "unrelated");
        s.append_message(
            "in-transcript",
            "assistant",
            &text("assistant", "the Relay keeps dropping"),
            None,
            false,
        )
        .unwrap();
        session(&mut s, "by-prompt", "/p", None, "fix the relay please");
        session(&mut s, "by-summary", "/p", None, "unrelated");
        s.set_summary("by-summary", "Debugging the relay.").unwrap();
        session(&mut s, "scattered", "/p", None, "unrelated");
        s.set_name("scattered", "r-e-l-a-y", None).unwrap();
        session(&mut s, "miss", "/p", None, "nothing here");

        // Equal clean matches fall to field order; the newer scattered name match scores
        // lower, so it ranks below even a first-prompt match.
        assert_eq!(
            search_ids(&s, "relay"),
            [
                "by-name",
                "by-summary",
                "by-prompt",
                "scattered",
                "in-transcript"
            ]
        );
        let hits = search(&s, "relay", None, 10, |_| false).unwrap();
        let fields: Vec<Field> = hits.items.iter().map(|h| h.field).collect();
        assert_eq!(
            fields,
            [
                Field::Name,
                Field::Summary,
                Field::FirstPrompt,
                Field::Name,
                Field::Transcript
            ]
        );
        let prompt = hits.items[2].excerpt.as_ref().unwrap();
        assert_eq!(
            (prompt.ordinal, prompt.text.as_str()),
            (0, "fix the relay please")
        );
        assert!(hits.items[0].excerpt.is_none());
        let excerpt = hits.items[4].excerpt.as_ref().unwrap();
        assert_eq!(excerpt.ordinal, 1);
        assert_eq!(excerpt.text, "the Relay keeps dropping");
    }

    #[test]
    fn words_match_across_fields_and_a_dropped_letter_still_finds_the_name() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "spread", "/p", None, "deploy the worker");
        s.set_name("spread", "relay", None).unwrap();
        s.set_branch("spread", "cef-service").unwrap();
        session(&mut s, "half", "/p", None, "unrelated");
        s.set_name("half", "relay", None).unwrap();

        let full = |query: &str| -> Vec<String> {
            let page = search(&s, query, None, 10, |_| false).unwrap();
            page.items
                .into_iter()
                .filter(|h| h.partial.is_none())
                .map(|h| h.card.id)
                .collect()
        };
        assert_eq!(full("relay cef-service"), ["spread"]);
        assert_eq!(full("worker relay"), ["spread"]);
        let hit = &search(&s, "relay cef-service", None, 10, |_| false)
            .unwrap()
            .items[0];
        assert_eq!(hit.field, Field::Branch);

        let typo = search(&s, "rlay", None, 10, |_| false).unwrap();
        assert_eq!(ids(&typo, |h| &h.card.id), ["half", "spread"]);
        assert_eq!(typo.items[0].field, Field::Name);
    }

    #[test]
    fn long_fields_match_substrings_not_scattered_letters() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "scattered", "/p", None, "read the large yaml");
        s.set_summary("scattered", "Read every large yaml file.")
            .unwrap();
        assert!(search_ids(&s, "relay").is_empty());
        assert_eq!(search_ids(&s, "yaml"), ["scattered"]);
    }

    #[test]
    fn ids_match_by_prefix_only() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "0e1b8a08-aaaa-bbbb", "/p", None, "unrelated");
        session(&mut s, "ffff0000-cccc-dddd", "/p", None, "unrelated");

        for query in ["0e1b8a08", "0E1B", "0e1b8a08-aaaa-bbbb", "^0e1b8a08$"] {
            let hits = search(&s, query, None, 10, |_| false).unwrap();
            assert_eq!(
                ids(&hits, |h| &h.card.id),
                ["0e1b8a08-aaaa-bbbb"],
                "{query}"
            );
            assert_eq!(hits.items[0].field, Field::Id);
        }
        // Subsequences and inner substrings of the hex id don't match.
        assert!(search_ids(&s, "eba").is_empty());
        assert!(search_ids(&s, "8a08").is_empty());
    }

    #[test]
    fn fzf_syntax_exact_prefix_and_negation() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "fix-relay", "/p", None, "other");
        s.set_name("fix-relay", "fix-relay", None).unwrap();
        session(&mut s, "relay-fix", "/p", None, "other");
        s.set_name("relay-fix", "relay-fix", None).unwrap();
        session(&mut s, "said-it", "/p", None, "other");
        s.set_name("said-it", "fix notes", None).unwrap();
        s.append_message(
            "said-it",
            "assistant",
            &text("assistant", "relay down"),
            None,
            false,
        )
        .unwrap();
        // The transcript fallback matches the atoms' bare text, so look at metadata hits.
        let meta = |query: &str| -> Vec<String> {
            let page = search(&s, query, None, 10, |_| false).unwrap();
            page.items
                .into_iter()
                .filter(|h| h.field != Field::Transcript)
                .map(|h| h.card.id)
                .collect()
        };

        assert_eq!(meta("rlay").len(), 2);
        assert!(meta("'rlay").is_empty());
        assert_eq!(meta("^rel"), ["relay-fix"]);
        assert_eq!(meta("relay !^relay"), ["fix-relay"]);
        // A negated atom excludes the session from transcript matches too.
        assert_eq!(
            search_ids(&s, "relay"),
            ["relay-fix", "fix-relay", "said-it"]
        );
        assert_eq!(search_ids(&s, "relay !notes"), ["relay-fix", "fix-relay"]);
        assert!(search_ids(&s, "!relay").is_empty());
    }

    #[test]
    fn search_breaks_rank_ties_by_recency_and_ranks_partial_matches_last() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "older", "/p", None, "relay reconnect bug");
        session(&mut s, "newer", "/p", None, "the reconnect of the RELAY");
        session(&mut s, "partial", "/p", None, "relay only");
        session(&mut s, "touched", "/p", None, "relay reconnect, again");
        s.append_message("older", "user", &text("user", "later"), None, false)
            .unwrap();

        assert_eq!(
            search_ids(&s, "relay reconnect"),
            ["older", "touched", "newer", "partial"]
        );
        assert!(search_ids(&s, "   ").is_empty());

        let page = search(&s, "relay reconnect", None, 2, |_| false).unwrap();
        assert_eq!(page.total, 4);
        assert_eq!(page.items.len(), 2);
    }

    #[test]
    fn scarce_full_hits_gain_partial_ones_below_by_rare_words_matched() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "filler", "/p", None, "the was");
        for _ in 0..COMMON_MIN_MESSAGES {
            s.append_message("filler", "user", &text("user", "the was it"), None, false)
                .unwrap();
        }
        session(&mut s, "said", "/p", None, "unrelated");
        s.append_message(
            "said",
            "assistant",
            &text("assistant", "websocket dropped"),
            None,
            false,
        )
        .unwrap();
        session(&mut s, "one-word", "/p", None, "fix the relay please");
        session(&mut s, "two-words", "/p", None, "unrelated");
        s.set_name("two-words", "relay-reconnect", None).unwrap();
        session(&mut s, "full", "/p", None, "relay reconnect websocket");
        let partial = |query: &str| -> Vec<(String, Option<Vec<String>>)> {
            search(&s, query, None, 10, |_| false)
                .unwrap()
                .items
                .into_iter()
                .map(|h| (h.card.id, h.partial.map(|p| p.matched)))
                .collect()
        };
        let words = |w: &[&str]| Some(w.iter().map(|w| w.to_string()).collect());

        assert_eq!(
            partial("relay reconnect websocket"),
            [
                ("full".into(), None),
                ("two-words".into(), words(&["relay", "reconnect"])),
                ("one-word".into(), words(&["relay"])),
                ("said".into(), words(&["websocket"])),
            ]
        );
        let page = search(&s, "relay reconnect websocket", None, 10, |_| false).unwrap();
        assert_eq!(page.total, 4);
        assert_eq!(page.items[1].partial.as_ref().unwrap().words, 3);
        assert_eq!(page.items[3].excerpt.as_ref().unwrap().ordinal, 1);

        // "the" and "was" fill the transcripts, so they don't count, not even toward the
        // first prompt "fix the relay please".
        assert_eq!(
            partial("the was websocket"),
            [
                ("full".into(), words(&["websocket"])),
                ("said".into(), words(&["websocket"])),
            ]
        );
        assert!(partial("the was zebra").is_empty());
        assert_eq!(
            partial("relay reconnect websocket !please").len(),
            3,
            "negation still excludes"
        );
        assert!(partial("relay").iter().all(|(_, p)| p.is_none()));

        for id in ["f2", "f3", "f4", "f5"] {
            session(&mut s, id, "/p", None, "relay reconnect websocket");
        }
        let page = search(&s, "relay reconnect websocket", None, 10, |_| false).unwrap();
        assert_eq!(page.total, PARTIAL_BELOW);
        assert!(page.items.iter().all(|h| h.partial.is_none()));
    }

    #[test]
    fn a_small_store_counts_every_word_toward_partial_hits() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "prompt", "/p", None, "the relay is down");
        session(&mut s, "said", "/p", None, "unrelated");
        s.append_message(
            "said",
            "assistant",
            &text("assistant", "relay restarted"),
            None,
            false,
        )
        .unwrap();

        // "relay" is in two of three messages, far above `COMMON_SHARE`.
        let page = search(&s, "relay zebra", None, 10, |_| false).unwrap();
        let hits: Vec<(&str, Field, &[String])> = page
            .items
            .iter()
            .map(|h| {
                let partial = h.partial.as_ref().unwrap();
                (h.card.id.as_str(), h.field, partial.matched.as_slice())
            })
            .collect();
        let relay = ["relay".to_string()];
        assert_eq!(
            hits,
            [
                ("prompt", Field::FirstPrompt, &relay[..]),
                ("said", Field::Transcript, &relay[..]),
            ]
        );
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
        s.append_message("plain", "assistant", &text("assistant", "ok"), None, false)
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

    #[test]
    fn transcript_query_quotes_atoms_prefixes_the_last_and_nots_negations() {
        let fts = |q: &str| transcript_query(q, None).map(|(fts, _)| fts);
        assert_eq!(
            fts("relay cef-service").unwrap(),
            r#"("relay" AND "cef-service"*)"#
        );
        assert_eq!(fts(r#"say"hi"#).unwrap(), r#"("say""hi"*)"#);
        assert_eq!(
            fts("^rel !draft 'x").unwrap(),
            r#"("rel" AND "x"*) NOT "draft""#
        );
        let any = transcript_query("^rel !draft 'x the", Some(&|w| w != "the")).unwrap();
        assert_eq!(any.0, r#"("rel" OR "x") NOT "draft""#);
        assert_eq!(transcript_query("the", Some(&|w| w != "the")), None);
        assert_eq!(fts("!only"), None);
        assert_eq!(fts("  "), None);
        assert_eq!(transcript_query("^Rel !x", None).unwrap().1, ["rel"]);
    }

    #[test]
    fn transcripts_match_extracted_words_not_json_or_thinking() {
        let mut s = SessionStore::open_in_memory().unwrap();
        s.insert_session("a", "/p", None, None).unwrap();
        let msg = Message {
            role: "assistant".into(),
            content: vec![
                ContentBlock::Thinking {
                    thinking: "pondering zebras".into(),
                    signature: "sigbytes".into(),
                },
                ContentBlock::Text {
                    text: "running the suite".into(),
                },
                ContentBlock::ToolUse {
                    id: "toolu_01AbCdEf".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command": "cargo test store"}),
                },
            ],
        };
        s.append_message(
            "a",
            "assistant",
            &serde_json::to_string(&msg).unwrap(),
            None,
            false,
        )
        .unwrap();
        let transcript = |q: &str| {
            search(&s, q, None, 10, |_| false)
                .unwrap()
                .items
                .iter()
                .filter(|h| h.field == Field::Transcript && h.partial.is_none())
                .count()
        };

        assert_eq!(transcript("suite"), 1);
        assert_eq!(transcript("bash cargo test"), 1);
        assert_eq!(transcript("car"), 1, "the last word is a prefix");
        assert_eq!(transcript("ca test"), 0, "earlier words are whole");
        for structural in ["role", "assistant", "toolu_01AbCdEf", "zebras", "sigbytes"] {
            assert_eq!(transcript(structural), 0, "{structural}");
        }
        assert_eq!(transcript("suite !cargo"), 0);
    }

    #[test]
    fn tool_calls_index_their_name_and_values_not_tags_or_keys() {
        let mut s = SessionStore::open_in_memory().unwrap();
        s.insert_session("a", "/p", None, None).unwrap();
        let command = format!("{} cargo nextest", "echo filler; ".repeat(30));
        let call = Message {
            role: "assistant".into(),
            content: vec![ContentBlock::ToolUse {
                id: "toolu_1".into(),
                name: "Bash".into(),
                input: serde_json::json!({"command": command, "opts": [{"timeout": "slow"}]}),
            }],
        };
        let result = Message {
            role: "user".into(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".into(),
                content: "all green".into(),
                is_error: true,
            }],
        };
        for msg in [&call, &result] {
            s.append_message(
                "a",
                &msg.role,
                &serde_json::to_string(msg).unwrap(),
                None,
                false,
            )
            .unwrap();
        }
        let excerpt = |q: &str| {
            search(&s, q, None, 10, |_| false)
                .unwrap()
                .items
                .into_iter()
                .find(|h| h.field == Field::Transcript)
                .map(|h| h.excerpt.unwrap())
        };

        for structural in [
            "command",
            "tool_use",
            "tool",
            "opts",
            "timeout",
            "tool_result",
            "error",
        ] {
            assert!(excerpt(structural).is_none(), "{structural}");
        }
        for hit in ["bash", "slow", "all green"] {
            assert!(excerpt(hit).is_some(), "{hit}");
        }
        let nextest = excerpt("nextest").unwrap();
        assert_eq!(nextest.ordinal, 0);
        assert!(
            nextest.text.starts_with('…') && nextest.text.contains("cargo nextest"),
            "{}",
            nextest.text
        );
    }

    #[test]
    fn atoms_without_word_characters_leave_the_transcript_query() {
        let fts = |q: &str| transcript_query(q, None).map(|(fts, _)| fts);
        assert_eq!(fts("relay -").unwrap(), r#"("relay"*)"#);
        assert_eq!(fts("relay !% !-x").unwrap(), r#"("relay"*) NOT "-x""#);
        assert_eq!(fts("- %"), None);

        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "a", "/p", None, "unrelated");
        s.append_message(
            "a",
            "assistant",
            &text("assistant", "relay is up"),
            None,
            false,
        )
        .unwrap();
        s.set_name("a", "x-y", None).unwrap();
        let hits = search(&s, "relay -", None, 10, |_| false).unwrap();
        assert_eq!(hits.items[0].field, Field::Transcript);
        let meta = search(&s, "-", None, 10, |_| false).unwrap();
        assert_eq!(meta.items[0].field, Field::Name);
    }

    #[test]
    fn transcript_hits_rank_by_their_best_message() {
        let mut s = SessionStore::open_in_memory().unwrap();
        session(&mut s, "weak", "/p", None, "unrelated");
        s.append_message(
            "weak",
            "assistant",
            &text(
                "assistant",
                "the relay came up once in a long and wordy message",
            ),
            None,
            false,
        )
        .unwrap();
        session(&mut s, "strong", "/p", None, "unrelated");
        s.append_message(
            "strong",
            "assistant",
            &text("assistant", "filler"),
            None,
            false,
        )
        .unwrap();
        s.append_message(
            "strong",
            "assistant",
            &text("assistant", "relay relay"),
            None,
            false,
        )
        .unwrap();
        session(&mut s, "dropped", "/p", None, "unrelated");
        s.append_message(
            "dropped",
            "assistant",
            &text("assistant", "relay"),
            None,
            false,
        )
        .unwrap();
        s.mark_superseded_after("dropped", 0).unwrap();

        let hits = search(&s, "relay", None, 10, |_| false).unwrap();
        assert_eq!(ids(&hits, |h| &h.card.id), ["strong", "weak"]);
        assert_eq!(hits.items[0].excerpt.as_ref().unwrap().ordinal, 2);
    }

    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn transcript_search_latency_on_a_large_store() {
        let dir = std::env::temp_dir().join(format!("catalog-{}", uuid::Uuid::new_v4()));
        let mut s = SessionStore::open(&dir.join("nudge.db")).unwrap();
        for i in 0..500 {
            let id = format!("s{i}");
            s.insert_session(&id, "/p", None, None).unwrap();
            for j in 0..200 {
                let body = format!("message {j} of session {i} about topic{} and more", j % 97);
                s.append_message(&id, "user", &text("user", &body), None, false)
                    .unwrap();
            }
        }
        let start = std::time::Instant::now();
        search(&s, "warmup", None, 20, |_| false).unwrap();
        let build = start.elapsed();
        let start = std::time::Instant::now();
        let page = search(&s, "topic42 sess", None, 20, |_| false).unwrap();
        let query = start.elapsed();
        println!("100k messages: build {build:?}, query {query:?}");
        assert_eq!(page.total, 500);
        assert!(query < std::time::Duration::from_millis(500), "{query:?}");
        std::fs::remove_dir_all(&dir).ok();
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
