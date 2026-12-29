# Terminal agent

The core Rust binary: the agentic loop, the built-in tool surface, an MCP client,
subagent orchestration, and a [ratatui](https://ratatui.rs) TUI. It's the whole product
on its own — everything else (relay, phone, subagents) just removes your remaining
excuses.

<p align="center">
  <img src="assets/tui_screenshot_basic.png" alt="the nudge TUI overview: a header line above the conversation; a per-turn line shows token usage (input, output, cache read/write); tool calls render as collapsed action groups" width="800">
  <br>
  <em>Key info upfront: the header, per-turn token usage, and collapsed tool-call groups.</em>
</p>

## The agentic loop

The model plans, calls tools, observes results, and iterates until the task is done,
bounded by an iteration budget that ends gracefully (the agent explains it hit the cap and
asks how to proceed).

## Tool surface

`Bash`, `Read`, `Edit` (modify + append modes), `CreateNew`, `Grep` (structured ripgrep),
`Glob`, `TodoWrite`, and `InspectSession`, which lists, searches and reads past sessions
(see [Sessions](sessions.md)). Tool names and field shapes are wire-compatible with Claude
Code where they overlap, so your muscle memory transfers — only the bill changes.

Anthropic's server-side `web_search` and `web_fetch` tools run inside the API call; see
[Web search and fetch](#web-search-and-fetch) for cost, limits and
`NUDGE_WEB_SEARCH=off`. `Spawn` and the peer tools are covered in [Subagents](multi-agent.md#subagents),
`use_skill` in [Skills](skills.md), and `load_tool` and MCP tools in [MCP servers](mcp.md).

Shell-executing and file-mutating tools prompt before running in normal mode; auto mode
refuses them and yolo mode runs them unprompted (see [Session modes](multi-agent.md#session-modes)).
Read-only tools auto-allow.
See [Security](security.md) for the full permission model and the `Edit`/`CreateNew`
design.

## Web search and fetch

nudge can search the web for current information (release versions, docs, advisories)
through Anthropic's server-side web search tool (`web_search_20260318`). Anthropic bills it
at about $10 per 1,000 searches plus the result tokens, capped at 5 searches per request.
Searches run inside the API call, so no permission prompt gates them. Set
`NUDGE_WEB_SEARCH=off` to disable it (this also disables web fetch).

nudge can also read a whole page or PDF with Anthropic's server-side web fetch tool
(`web_fetch_20260318`). Fetch costs nothing beyond the tokens of the fetched content, and
nudge caps each web page at about 25,000 tokens (longer pages are cut off without a marker).
That cap doesn't apply to PDFs: they come back whole, up to Anthropic's PDF page and size
limits (`content_too_large` beyond them), and can cost 100k+ tokens, so nudge steers Claude
toward HTML pages (e.g. an arXiv abstract page). On models that support context editing,
Anthropic clears old fetch results server-side once a request passes ~100k input tokens,
and nudge shows a notice when it does; your stored session keeps them. Fetch only works
on URLs you typed or that came from a web search or fetch result. nudge refuses URLs that
appear only in a file or command output: otherwise a prompt injection in your repo could
make a tool print a URL carrying your secrets and have Anthropic's servers fetch it, past
any local firewall. Paste such a link into the chat instead. Fetch doesn't run JavaScript,
can't reach localhost or private pages, and Anthropic caches results, so they can be stale.

On models that support it, search uses dynamic filtering: Claude writes and runs code in an
Anthropic-hosted sandbox to filter results before they reach its context, which cuts input
tokens and improves accuracy (that code execution is free when used with web search).
nudge reads each model's capabilities from the Models API. Models without programmatic tool
calling (e.g. Haiku 4.5) get plain direct search, and models without web search get none.
If a model's capabilities can't be read, nudge falls back to direct search and shows a
notice once. Dynamic filtering is not eligible for Zero Data Retention or HIPAA; turn web
search off if your organization relies on those.

## What shows on screen

The TUI keeps key information upfront so you always know what the agent is doing and what
it's costing you.

- **Header** — an `owner` or `guest` badge, `AUTO` / `YOLO` badges when those modes are
  on, then `nudge · <session name, or id if unnamed> · <model>`.
- **Session card** — `Ctrl-S` opens it over the log: name, id, your role and the mode; the
  model, thinking display and context use; the directory, git branch and platform; and
  connected peers.
- **Status row** — just above the input box: a context-usage pill (a bar and the percentage
  of the model's window used, or the token count when the window is unknown), any activity,
  and right-aligned pills for `thinking: <mode>`, `expanded` (after `Ctrl-O`), and, in a
  guest TUI, `guest: leaving keeps the session running`.
- **Per-turn token consumption** — input, output, cache read, and cache write shown on
  every turn, so you know what you're spending.
- **Collapsed-by-default actions** — each tool call is one compact group with a live
  status bullet (spinner → ok/error) and a one-line result row.
- **Thinking** — the model's reasoning is shown (truncated) and expandable; `--thinking
  omitted` hides it entirely for faster first tokens at the same cost.

`Ctrl-O` expands or collapses tool results and thinking.

## CLI

```
nudge [OPTIONS]

OPTIONS:
    --resume <id-or-name>   Resume a session by id, short id, or name (this directory),
                            from any directory; the id is on the session card (Ctrl-S)
    --list                  List this project's saved sessions (name, id, branch, state,
                            turns, last used, subagents), most-recent-first, then exit
    --thinking <mode>       Thinking display: summarized (default) or omitted
    --print-prompt          Print the system prompt, tool schemas and their token cost,
                            then exit
    --daemon                Run the session headless (no TUI) on its local socket and
                            over $NUDGE_RELAY, which must be set unless --local is given
    --attach <pairing-code> Attach a TUI to a remote session by the pairing code from its
                            host's QR
    --connect <id|name|pairing-code>
                            At startup, make another session a peer of this one (as with
                            /connect-peer)
    --watch, --peer         (--daemon) Also mint a watch-only / agent-peer pairing code
    --local                 (--daemon) Serve only the local socket; open no relay legs
    --prune-logs            Delete the logs of sessions that aren't running and haven't
                            written for --older-than, then exit
    --older-than <age>      (--prune-logs) Minimum log age, e.g. 7d or 12h (default 14d;
                            0d takes them all)
    --log <id|name>         Print the current run's log of a session, then exit
    --spawner-stop          Stop the background spawner; running sessions keep running
    -h, --help              Show help
    -V, --version           Show the version
```

`--resume` is covered in [Sessions & resuming](#sessions--resuming). The `--daemon` /
`--attach` flags are about headless sessions and remote control — see
[Remote control & relay](remote-and-relay.md). `--connect` is covered in
[Peer agents](multi-agent.md#peers).

## The greeting page

Plain `nudge` opens a greeting page instead of a session. It has two panes, and the one with
the highlighted border takes your typing; `Tab` moves between them.

<p align="center">
  <img src="assets/nudge-greeting-page.png" alt="the nudge greeting page: a Sessions pane with New session above recent sessions from every project, each with its state, last activity, directory, branch and summary, and an Ask pane for finding a session by describing it" width="800">
  <br>
  <em>Start a new session, reopen a recent one, or ask for one by describing it.</em>
</p>

- **Sessions** (focused at start). **New session** is selected, so `Enter` starts one in
  the current directory right away. Below it are your recent sessions from every project,
  newest first: name (or short id), `●` running or `○` ended, when it was last active, its
  directory, the branch it was last seen on, how many subagents it spawned, and its summary
  (or first prompt). Typing goes to the `/` filter line at the bottom of the pane, which
  [searches](sessions.md#session-search) session metadata, then transcripts, and selects
  the best match. `↑` `↓`
  (`PgUp` `PgDn`, `Ctrl-P` `Ctrl-N`, the wheel over the list) move, `Enter` opens, `Esc` clears the
  filter and, on an empty one, goes back to the session you came from. Opening a session
  works as [`--resume`](#sessions--resuming) does.
- **Ask** takes a message describing a session, such as "the relay reconnect fix", for an
  agent that finds it. The agent reads your sessions in every project with the
  [`InspectSession`](sessions.md) tool: it searches across them, searches inside a likely
  one, and reads the transcript around a hit. Then it opens the one you mean or, when it
  isn't sure, asks: up to three candidates replace the list as
  **Suggested**, each noted with why it may be the one. When nothing convincing turns up, it
  asks for something concrete instead, such as the project or roughly when. A subagent's
  session stands for the session that spawned it. `Enter` there opens the selected
  one. Typing in the filter narrows the suggestions; `Esc` clears it, then brings back the
  full list. Typing in Ask again answers its question.
  `Enter` sends, `Esc` clears the message. Above the message line, the pane keeps the
  conversation: your messages, the agent's replies, and dimmed lines for each step it takes
  (`searching "homebrew tap"`, `inspecting 9ffcddaa around 466`) and for a summary of its
  thinking (`thinking: …`). It follows the newest line; `PgUp`
  `PgDn` or the wheel over the pane scroll back. The agent runs on `claude-haiku-5-5`
  (`NUDGE_GREETING_MODEL` picks another) with your `ANTHROPIC_API_KEY`, and makes up to
  eight model calls per message; the list, its `/` filter and an empty message make none.
  Each showing of the greeting starts a new conversation. Its model calls (latency and
  tokens), tool calls and replies are logged to `~/.nudge/run/greeting.log`.

`Ctrl-C` quits from either pane, as does `Ctrl-D` when the focused pane's input is empty.

One TUI can hold several sessions. `Ctrl-T` or `/sessions` shows the greeting again without
leaving the current session, and `Esc` or `Ctrl-T` there goes back to it. A session opened from there is
added beside the others, which keep running and stay current while hidden; picking one
that is already open shows it. Quitting closes them all: sessions this TUI started end, and
ones it joined as a guest keep running. `--resume`, `--attach`, `--connect` and `--thinking`
skip the greeting and open their session directly.

## TUI controls

Keys and slash commands. A single-line message starting with `/` is a slash command; an
unrecognized one is answered with "unknown command" and not sent to the model. Multi-line
input that starts with `/` (e.g. a pasted multi-line path list) goes to the model as a
message. After `/vim` the input box is a modal editor (see
[Vim input mode](#vim-input-mode)): its insert mode keeps the editing keys below, normal mode
uses vim's, and the rows below note the other differences.

| Key | Command | Action |
|---|---|---|
| `Enter` | — | send the message (vim: insert a newline in insert mode, send in normal mode) |
| `Shift+Enter` or trailing `\` + `Enter` | — | insert a newline (paste keeps newlines; standard mode only) |
| `←` `→` | — | move the cursor one character |
| `↑` `↓` | — | move the cursor one display row (follows wrapped lines); on the first / last row, step through [message history](#message-history) (vim: see [Vim input mode](#vim-input-mode)) |
| `Backspace` | — | delete the character before the cursor |
| `Ctrl-A` / `Ctrl-E` | — | jump to start / end of line (vim normal mode: `Ctrl-E` edits the draft in your editor — see [Vim input mode](#vim-input-mode)) |
| `Ctrl-U` / `Ctrl-K` | — | delete to start / end of line |
| `Ctrl-W` | — | delete the previous word |
| mouse wheel / `PgUp` `PgDn` | — | `PgUp` `PgDn` scroll the session card if open, else the focused subagent panel if open, else the log; the wheel scrolls whichever is under the pointer |
| `Home` / `End` | — | jump to the top / resume following the tail (vim: start / end of line; `PgUp` / `PgDn` still scroll the log) |
| `Ctrl-O` | — | expand / collapse tool results and thinking |
| `Ctrl-S` | — | show / hide the [session card](#what-shows-on-screen); `Alt-↑` `Alt-↓` scroll it a row at a time, `Esc` closes (vim: in normal mode) |
| `Ctrl-G` / `Ctrl-Shift-G` | `/view` | open the conversation in your editor — see [Copying text](#copying-text) |
| `Ctrl-P` | — | show / hide the subagent activity panels; `Tab` focuses the next (vim: in normal mode), `Alt-↑` `Alt-↓` scroll the focused one a row at a time (the session card instead, while it's open), `Esc` closes — see [Subagents](multi-agent.md#subagents) |
| `y` / `n`, `Esc` or `Enter` | — | allow / deny the pending tool call; `Enter` denies (the prompt replaces the input box; `↑` `↓` `PgUp` `PgDn` and the mouse wheel scroll its detail) |
| — | `/model` | open the model picker (`↑` `↓`, `Enter` / `Esc`); `/model <id>` switches directly |
| — | `/mcp` | list loaded MCP servers and the ones available to load |
| — | `/mcp load <name>` / `/mcp unload <name>` | connect / disconnect an MCP server mid-session |
| — | `/session-rename [name]` | rename the session; bare, the agent derives a name (git branch + short id in a repo, else an LLM-suggested summary) |
| — | `/peers` | list connected peer agents and spawned subagents |
| — | `/connect-peer [id\|name\|code]` | connect a peer: a local session by id, short id or name, a remote one by pairing code; bare, pick one of this directory's other sessions (`↑` `↓`, `Enter` / `Esc`) — see [Peer agents](multi-agent.md#peers) |
| — | `/auto` | toggle auto mode, for stepping away: work is delegated to a supervised subagent and nothing waits on you — see [Session modes](multi-agent.md#session-modes) |
| — | `/yolo` | toggle yolo mode, for when you're present and want speed: your agent's own calls stop asking, and it's told to delegate larger work — see [Session modes](multi-agent.md#session-modes) |
| — | `/background` (alias `/bg`) | detach and run the agent headless; with `NUDGE_RELAY` set, also shows a pairing QR. While backgrounded: `Enter` returns to the foreground, `w` cycles full-access → watch-only → agent-peer, `Ctrl-C` quits |
| — | `/vim` | switch the input box between vim and standard mode in this terminal; the choice is remembered for new and resumed sessions — see [Vim input mode](#vim-input-mode) |
| `Ctrl-T` | `/sessions` | show the [greeting page](#the-greeting-page) to start or open another session; this one stays open, `Tab` there moves between its panes, and `Esc` or `Ctrl-T` returns here |
| — | `/help` | list the slash commands and keys in a popup; `Esc` closes it |
| `Ctrl-C` (or `Ctrl-D` on empty input) | — | quit (every open session); `Ctrl-C` works from anywhere, including an open prompt or picker. Typing `exit` and `Enter` also quits |

> **Shift+Enter** needs a terminal that speaks the kitty keyboard protocol (kitty,
> Ghostty, WezTerm, iTerm2, Alacritty 0.16+). Elsewhere, trailing `\` + `Enter`
> always works.
>
> tmux doesn't speak the kitty protocol, so inside tmux it only forwards
> Shift+Enter with extended keys forced on:
>
> ```tmux
> set -s extended-keys always
> set -s extended-keys-format csi-u
> set -as terminal-features ',*:extkeys'
> ```
>
> tmux requests extended keys from the outer terminal with xterm's
> modifyOtherKeys, which Alacritty doesn't implement. Under tmux in Alacritty,
> also bind Shift+Enter in `alacritty.toml`:
> `{ key = "Return", mods = "Shift", chars = "\u001b[13;2u" }`.

> **tmux users**: plugins that bind `C-h/j/k/l` for pane navigation (e.g.
> vim-tmux-navigator) intercept `Ctrl-K` before nudge sees them. Add `nudge` to
> the plugin's pass-through pattern, e.g.
> `set -g @vim_navigator_pattern '(\S+/)?g?\.?(view|l?n?vim?x?|fzf|nudge)(diff)?(-wrapped)?'`.

### Message history

`↑` on the input's first row (or in an empty box) recalls your previous message or slash
command; keep pressing to go further back. `↓` on the last row steps forward, and past the
newest entry it brings back what you were typing. A recalled multi-line entry opens with
the cursor at its end, so `↑` walks its lines before going further back.

Sending a recalled entry, edited or not, adds it as a new entry and leaves the original
unchanged. Edits are dropped if you move to another entry or back to your draft without
sending. A repeat of the newest entry isn't added twice, and messages from peers or other
users never appear.

History lives in memory and ends when nudge quits. `--resume` brings back the messages you
sent earlier in the session, but not slash commands.

### Vim input mode

`/vim` makes the input box a modal editor built on [edtui](https://github.com/preiter93/edtui);
`/vim` again switches back to standard editing. It affects only your terminal, and nudge
remembers the choice, so new and resumed sessions open in the mode you last used. The box
title shows the mode with a short key hint, and the pattern while searching with `/`.

- The box starts in insert mode, where `Enter` inserts a newline. `Esc` switches to normal
  mode, where `Enter` sends. After sending, the box is empty and back in insert mode.
- In normal mode, `k` or `↑` on the first line and `j` or `↓` on the last line step through
  [message history](#message-history); lines are the box's lines, not wrapped rows. In insert
  mode the arrows only move the cursor.
- `Ctrl-E` in normal mode opens the draft in your editor, chosen as for `/view`. Save and
  quit (`:wq`), then press `Enter` to send; nothing is sent on its own. Quitting with an
  error (`:cq`) leaves the draft as it was.
- Yanks and deletes in normal and visual mode (`yy`, `dd`, `y` on a selection, …) also go to
  the system clipboard over OSC 52 and `p` / `P` paste the last one; insert-mode `Ctrl-W` /
  `Ctrl-U` touch neither. Under tmux, OSC 52 needs `set -g set-clipboard on`.
  A terminal paste lands at the cursor in any mode.
- Motions and operators are edtui's; see its
  [keybindings](https://docs.rs/edtui/0.11.10/edtui/#keybindings).
- `Ctrl-C`, `Ctrl-D` on an empty box, `Ctrl-O`, `Ctrl-G`, `Ctrl-S`, `Ctrl-P`, `PgUp` / `PgDn`
  and the mouse wheel keep their meaning in every mode. `Home` / `End` move within the line,
  so scroll back to the newest output with `PgDn`.

### Themes

nudge ships two [Catppuccin](https://catppuccin.com) themes: Mocha (dark) and Latte (light).
`NUDGE_THEME` picks one: `dark`, `light`, or `auto` (the default). With `auto`, nudge asks
the terminal for its background color at startup and uses Latte on a light background.
When the terminal doesn't answer (no TTY, some multiplexers), it uses Mocha.

To change individual colors, create `~/.nudge/theme.toml`. Roles at the top level apply in
both modes; roles under `dark.` or `light.` apply in that mode only and win over the top
level:

```toml
[sender_peer]   # messages from other agents, in both modes
fg = "#e5c07b"
bold = true

[light.muted]   # tool output, the status row; light mode only
fg = 244
```

A role you set replaces the built-in one entirely, so list every key you want it to keep;
roles you don't set keep their defaults. A role takes `fg` and `bg` colors and `bold`,
`italic`, `dim` and `underline` flags. A color is an ANSI name (`cyan`, `dark_gray`,
`light_red`, …), `"#rrggbb"` or a 0–255 index. `gradient` (or `dark.gradient` /
`light.gradient`) lists the `"#rrggbb"` stops of the startup logo. The built-in
[`src/tui/themes/mocha.toml`](../src/tui/themes/mocha.toml) is the full role list, and
[`latte.toml`](../src/tui/themes/latte.toml) sets the same roles. An unknown role or key, or
a bad color, stops nudge at startup with an error naming the file and the key.

A message's sender prefix is colored by how the sender relates to the session you're viewing:
`sender_supervisor` for you, any other human, or the agent supervising the session (mauve
in dark mode, blue in light); `sender_supervised` for an agent the session supervises (pink,
teal); and `sender_peer` for any other agent (maroon, pink). Messages logged before these
roles existed are shown by sender kind on `--resume`: humans as supervisors, agents as peers.

When `COLORTERM` isn't `truecolor` or `24bit`, every `#rrggbb` color is shown as the nearest
of the terminal's 256 colors, and the logo is drawn in one color instead of a gradient.

### Copying text

Press `Ctrl-G` (or type `/view`) to open the conversation in your editor. In vi, vim, nvim,
nano, emacs, VS Code (`code`) and Sublime Text (`subl`) the cursor lands on the last reply;
other editors open at the top. Select and yank as usual, then quit the editor to return to
nudge. Messages and replies appear in full as markdown, and tool calls as one-line
summaries (thinking, tool output and notices are left out). It's a throwaway copy: edits
are discarded and the file is deleted when you quit.

The editor is `$VISUAL`, then `$EDITOR`, otherwise the first of `nvim`, `vim`,
`emacs -nw`, `vi` on your `PATH`. GUI editors (VS Code, Sublime Text) are untested.

For a quick selection without the editor, hold `Shift` while dragging (`Option` in iTerm2).
nudge captures the mouse for scrolling, so a plain drag doesn't select.

## Sessions & resuming

Every conversation is stored in a SQLite database, `~/.nudge/nudge.db` (under
`$NUDGE_HOME` when set). `--list` shows this directory's sessions, most-recent-first. See
[Sessions: catalog and search](sessions.md) for what the catalog lists and how search
matches.

On API failure mid-turn the in-memory conversation rolls back to the last completed turn,
so it always stays on a valid alternating-role boundary. A turn reaches the store only when
it completes, so the store matches what the model is sent.

### Resuming

`--resume <ref>` opens a saved session by id, short id or name, from any directory. A name
only matches the current directory's sessions, so elsewhere pass the id or short id; both
are on the session card (`Ctrl-S`). Opening a session from the greeting page does the same.

- **An ended session** starts again in its own directory. An unanswered trailing prompt is
  marked superseded, and tool calls an interrupted turn left unanswered get error results,
  so the transcript is one the API accepts.
- **A running session** (open in another terminal, or a headless `--daemon`) is joined as
  a **guest**: the header shows a `guest` badge and the status row says leaving keeps the
  session running. Quitting a guest TUI only detaches; the session stays up under whoever
  owns or supervises it, and nudge prints how to rejoin it. `/background` in a guest TUI
  only pauses your view, since the phone handoff belongs to the owner.

An ended session resumed from another directory gets the environment a new terminal there
would have: the spawner runs your login shell (bash, zsh or fish, from your account's
passwd entry) with `-l -i` in that directory, applies `direnv` and `mise` if they are
installed, and hands the result to the session, with `NUDGE_HOME` kept. The session then
loads its project `.env` and `~/.nudge/config.env` as usual, so the API key comes from your
shell's rc files or `config.env`; a key exported only in the current terminal doesn't reach
it. The login shell gets 10 s; if it fails, times out or prints no environment, `--resume`
fails with the end of its stderr. Resuming in the same directory skips the login shell and
passes your current environment, as a fresh `nudge` does.

`--thinking` and `--connect` set up a session as it starts, from any directory. Given for a
session that is already running, they are an error and nothing attaches: resume it without
them to join as a guest.

### Session processes

Every session runs in a process of its own, started by the spawner, a background process
that the first `nudge` starts and that stays up until reboot or `nudge --spawner-stop`. A
session gets the cwd and environment of the `nudge` that asked for it, so it behaves as if
it ran in your shell. Quitting the TUI or closing its terminal still ends the session. If
the spawner can't be reached, `nudge` exits with an error naming
`~/.nudge/run/spawner.log`.

## Prompt caching

Layered `cache_control` breakpoints on the system prompt plus a floating breakpoint that
walks forward along the chat history. At ~100-message depth this cuts billed input ~7× and
shortens time-to-first-token accordingly.
