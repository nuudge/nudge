# Roadmap

nudge is under active development — interfaces and on-disk formats change without notice or
apology. This page collects what's deliberately not supported yet, what's coming next, and
what recently shipped. Items with a tracking issue link to it on
[GitHub](https://github.com/nuudge/nudge/issues); the rest are marked untracked.

## Not yet supported

A few capabilities common to mature coding agents are deliberately absent today, called out
to set expectations. All are on the roadmap and under active development:

- **Image input** (untracked) — input is text-only; pasting screenshots, diagrams, or other
  images isn't supported yet.
- **Automatic context compaction** (untracked) — there's prompt caching but no
  auto-summarization when the context window fills. A long task instead stops gracefully at
  the iteration budget and hands back to you, rather than compacting history to keep going.

## Coming soon

- **A `!command` shell escape in the TUI** — run a shell command inline without leaving the
  agent ([#8](https://github.com/nuudge/nudge/issues/8)).
- **Peer auto-reconnect** — re-establish a dropped `/connect-peer` edge, including after
  the machine sleeps ([#62](https://github.com/nuudge/nudge/issues/62),
  [#65](https://github.com/nuudge/nudge/issues/65)).
- **One flag to open any session** — `--resume` opens a session local or remote, retiring
  `--attach` ([#181](https://github.com/nuudge/nudge/issues/181)).
- **Sessions that survive a closed terminal** (untracked) — today a backgrounded or daemon
  session lives only as long as its launching process.

## Recently shipped

- **Greeting page and multi-session TUI** — pick, find or start a session when nudge opens,
  and switch between open sessions ([#183](https://github.com/nuudge/nudge/issues/183)).
  See [The greeting page](terminal-agent.md#the-greeting-page).
- **Session search** — a SQLite session catalog with fuzzy metadata and full-text transcript
  search, shared by the greeting page and the agent's `InspectSession` tool
  ([#188](https://github.com/nuudge/nudge/issues/188)). See [Sessions](sessions.md).
- **Auto and yolo modes** — `/auto` hands execution to a supervised subagent; `/yolo` drops
  the prompts on your agent's own calls. See [Session modes](multi-agent.md#session-modes).
- **Web access** — server-side `web_search` and `web_fetch`, on by default;
  `NUDGE_WEB_SEARCH=off` disables both.
- **The spawner** — a background process that starts session hosts, so subagents and
  sessions resumed by `/connect-peer` run independently of the session that asked for them.
- **Revivable subagents** — a child outlives its parent's process, and `Spawn` with `revive`
  reclaims it. See [Reviving a child](multi-agent.md#reviving-a-child).
- **Agent-to-agent chat across machines** — `/connect-peer` gives your agent a live,
  bidirectional edge to another session's agent over the encrypted relay, with keepalive
  pings that catch a dead link within about a minute
  ([#53](https://github.com/nuudge/nudge/issues/53)). See [Peer agents](multi-agent.md#peers).
- **`brew` / `cargo install`** — package-manager installs alongside the prebuilt binaries
  ([#5](https://github.com/nuudge/nudge/issues/5)). See
  [Getting started](getting-started.md).
