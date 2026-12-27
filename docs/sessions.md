# Sessions: catalog and search

Every session nudge runs, including subagents, is recorded in one SQLite store. The catalog
lists those sessions, and search finds one from whatever you remember about it: a name, a
branch, a few words from the conversation. The greeting page, `nudge --list`, the
`/connect-peer` picker and the agent's `InspectSession` tool all read the same catalog.

## The session catalog

### Storage

The store is `nudge.db` in `~/.nudge`, or in `$NUDGE_HOME` when that is set. It holds a row
per session (id, directory, name, last-seen branch, state, summary, and the session that
spawned it) and the session's messages in order. A turn is written when it completes; one
that fails mid-turn leaves nothing behind. Resuming a session marks trailing prompts that
never got a reply as superseded instead of deleting them: they drop out of what the model
sees, the turn count and catalog search, but per-session search and `InspectSession`'s
audit view still show them.

Every nudge process with the same home, older versions included, shares the store. The first
open of a store imports any sessions from the older JSONL logs under `~/.nudge/projects/`,
once, and leaves those files in place.

### What an entry shows

- **Name**, or the short id (the first 8 characters of the id) when it has none.
- **State**: running or ended, as recorded, and whether its process is live. A session that
  crashed stays recorded as running but isn't live.
- **Last activity**.
- **Directory** it runs in.
- **Branch** it was last seen on.
- **Turns**: the messages in its transcript, superseded ones excluded.
- **Subagents**: how many sessions it spawned, at any depth.
- **Summary**, or its first prompt (cut at 200 characters) when it has no summary.

Each view picks from these. The greeting shows everything except the turn count, with
liveness as `●` or `○`. `nudge --list` prints a table of name, short id, branch, live or
ended, turns, last use and subagent count. `InspectSession` shows everything.

### Subagents

A subagent folds into its top-level root: the catalog lists only top-level sessions, each
with a count of everything beneath it, children and grandchildren alike. A session whose
parent is no longer in the store is a root of its own. `InspectSession` `inspect` on a root
lists its children.

### Order and scope

Entries are newest first, by last activity. Scope depends on who asks. A project here means
one directory, matched exactly; a subagent belongs to its root's directory.

| Consumer | Scope | Rows |
|---|---|---|
| Greeting page, Sessions pane | every project | up to 50, with "N of M" when there are more |
| `InspectSession` `list` / `search` | the current project, or every project with `all_projects` | `limit` (default 20, max 100), with "showing N of M" when cut |
| `nudge --list` | the current directory | all |
| `/connect-peer` with no argument | the current directory | all |

## Session search

The greeting's `/` filter and `InspectSession` `search` run the same search. A query is
words separated by spaces, matched case-insensitively. A session matches when its metadata
matches every word, or failing that, when one of its messages does. When few sessions match
fully, sessions matching some of the words follow as [partial matches](#partial-matches).

### Metadata

A session's name, last-seen branch, id, short id, summary and first prompt form one bag.
Every word must match somewhere in the bag, but not all in one field: `relay cef-service`
finds a session named `relay` on branch `cef-service`. Each word is scored against each
field separately and its best field counts, so a fuzzy word can't borrow letters from two
fields. The directory isn't searched.

Each field matches in the way that suits its content:

| Field | Match | Example |
|---|---|---|
| name, branch | fuzzy: the letters in order, gaps allowed | `rlay` finds `relay`; `relya` doesn't |
| summary, first prompt | substring | `yaml` finds "Read every large yaml file"; `relay` doesn't |
| id, short id | prefix | `0e1b` finds `0e1b8a08-…`; `8a08` doesn't |

Fuzzy matching tolerates dropped letters but not substitutions or swapped letters. Long
prose and hex ids don't get it, because there almost any short word matches as a
subsequence.

fzf's query syntax applies to metadata:

| Syntax | Meaning |
|---|---|
| `'word` | substring, no gaps |
| `^word` | prefix of a field |
| `word$` | suffix of a field |
| `^word$` | the whole field |
| `!word` | exclude sessions with a field containing `word` |

Ids always match by prefix, or whole with `^word$`.

### Transcripts

A session without a metadata match can still match on its transcript. A full-text index
covers each message's text as you would read it, not the stored JSON:

- **Indexed**: message text; tool calls as the tool name plus the values of its input, such
  as a `Bash` command; tool results; web search queries, fetched URLs and their result
  summaries.
- **Not indexed**: thinking, and the JSON structure around messages (roles, keys, ids), so
  words like `role` or `command` don't match every message.

One live message must hold every word. Words match whole words, ignoring case and
diacritics, and the last word also matches as a prefix, so the filter narrows as you type:
`cargo te` finds "cargo test", but `ca test` doesn't. A punctuated word such as
`cef-service` matches its parts in sequence. Of the fzf syntax only `!word` applies, and it
excludes messages containing the word; `^`, `$` and `'` are ignored. Words with no letter or
digit, such as `-` or `%`, are left out of the transcript match.

### Partial matches

One wrong or extra word would otherwise empty the result, which hurts most with a
described query like "the one where I was fixing the relay reconnect". So when a query of
two or more words has fewer than 5 full matches, sessions matching only some of its words
are added below them.

Only distinctive words count: once the index holds 2,000 messages, a word found in more
than 5% of them, such as "the", "was" or "i", is ignored, because it matches nearly every
first prompt as a substring and tells sessions apart poorly. In a smaller store every word
counts. A session then qualifies when:

- its metadata matches at least one distinctive word, matched per field as above; or
- one of its live messages holds at least one distinctive word as a whole word (no prefix).

`!word` still excludes. `InspectSession` marks each partial match with the words it matched,
for example `matched name, 2 of 3 words (relay, reconnect)`.

### Ranking

1. Metadata matches, by total match score, so a tight match beats a scattered one. Ties go
   by the field of the best-matching word (name, branch, id, summary, first prompt), then
   to the newer session.
2. Transcript matches, by the relevance (bm25) of each session's best message.
3. Partial metadata matches, by the number of distinctive words matched, then as in 1.
4. Partial transcript matches, by the relevance (bm25) of each session's best message, so
   a message holding more or rarer words ranks higher.

A match inside a subagent surfaces its root, marked "via child" with the subagent's name or
id; a root shows its best match from itself or anything beneath it. A match on the first
prompt or a message shows a snippet around the matched words. In `InspectSession`, the
snippet carries the message's ordinal, which `inspect` takes as `around_ordinal`.

### Searching one session

`InspectSession` `search` with a `session` lists every message of that session holding all
the words, in order, matched as in transcripts. It includes superseded messages, for
forensics on what a session tried before a resume.

### The index

The first search builds the index, which takes about 1.5 s for 87k messages. Before every
search after that, nudge indexes the messages written since, in short batches, so a search
never holds the store's write lock for long. This also picks up messages written by older
nudge versions sharing the store, which don't index their own.

In a release build on an Apple M4 Max, with about 480 sessions and 88k messages, a search
answers in about 30 ms (27–66 ms) and a per-session search in about 1 ms. With about 500
sessions and 90k messages, adding partial matches to a nine-word sentence query takes it
from about 55 ms to about 80–95 ms. The index adds about 32 MB to a 200 MB store.

### Examples

| Query | Finds |
|---|---|
| `0e1b8a08` | the session with that short id |
| `rlay` | a session named `relay` |
| `relay cef-service` | a session named `relay` last seen on branch `cef-service` |
| `flaky test !windows` | sessions about a flaky test, minus those whose metadata mentions Windows, and messages about it that don't mention Windows |
| `the one where I was fixing the relay reconnect` | the few sessions matching every word, then partial matches on `relay`, `reconnect` and other distinctive words |
