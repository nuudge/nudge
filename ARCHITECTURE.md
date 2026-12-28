# Architecture

`nudge` is a from-scratch coding agent in Rust — the loop, the tool-use protocol,
and the wire protocol all hand-rolled, no agent SDK underneath. It's organized in
dependency layers. The bottom two are strict: `llm` names nothing in the crate, and
`core` names only `llm` (outside its tests). The agent loop (`core`) is UI- and
tool-agnostic; the concrete coding behavior (`coding`) and the wire protocol
(`transport`) are both built on top of it, and the front-end (`tui`) is generic over
how it reaches a session. Above `core` a few edges cross sideways: `tui` uses
`coding`'s tool display rules and `config`'s theme mode, `coding` reads process logs
through `logging`, and `config` takes its iteration cap from `run` and its `Thinking`
type from `cli`.

## Module map

```mermaid
graph TD
  main["main.rs + run/<br/>composition root · CLI (clap)<br/>wires everything, picks run mode<br/>spawner · TUI client · hosts<br/>models · sessions"]

  tui["tui/<br/>ratatui + crossterm front-end<br/>generic over Opener / SessionHandle"]
  transport["transport/<br/>wire protocol · daemon · client<br/>encryption · pairing (QR)"]
  coding["coding/<br/>CodingBackend · tools · mcp<br/>prompt · context · file_state · catalog"]
  core["core/<br/>agent loop · SessionHost/broker<br/>session + SQLite store · event types · traits"]
  llm["llm/<br/>Provider trait<br/>AnthropicProvider · Message model"]
  support["config · logging<br/>(support modules)"]

  main --> tui
  main --> transport
  main --> coding
  main --> core

  tui --> core
  tui --> coding
  tui --> support
  transport --> core
  coding --> core
  coding --> llm
  coding --> support
  support --> core
  support -. "config: MAX_ITERATIONS, Thinking" .-> main
  core --> llm

  subgraph external [external processes]
    api["Anthropic API"]
    mcpsrv["MCP servers<br/>(child / HTTP)"]
    relay["relay binary<br/>(relay/src/main.rs)<br/>ciphertext-blind WS relay"]
  end

  llm -. https .-> api
  coding -. rmcp .-> mcpsrv
  transport -. wss .-> relay
```

| Module | Role |
|---|---|
| `src/main.rs`, `src/cli.rs`, `src/run/`, `src/models.rs`, `src/sessions.rs` | the composition root: CLI parsing, session create/resume, run-mode wiring (TUI client / owned host / daemon / connect), the spawner, and the subagent factory; `models.rs` holds the model list, `sessions.rs` the one-shot `--list`, `--log` and `--prune-logs` |
| `src/llm/` | provider-agnostic LLM API: a neutral message model + `Provider` trait, with `AnthropicProvider` owning all Anthropic wire shaping (cache-breakpoint placement, the floating breakpoint, the HTTP calls) |
| `src/core/` | the generic harness: the turn executor (build request → call provider → dispatch tools → repeat) + a `Backend` trait, the agent↔UI event contract, the multi-client broker that is each session's control plane (session state, commands, MCP control, peer edges, summaries — `core/control/`), the peer system (holding/steering/messaging other agents), and the session mechanism (the SQLite store in `store.rs`; resume marks unanswered trailing prompts superseded and closes an interrupted turn with an error `tool_result`), resolving a session or peer by id, short id or name (`reference.rs`), per-client rights (`profile.rs`) and client identity and attribution (`identity.rs`) — knows nothing about concrete tools or prompts |
| `src/coding/` | the coding agent: implements `Backend` — system prompt, project/env context, the tool registry + dispatch + permission classification, skills (`skills/`, the `use_skill` tool), the MCP client, file-state tracking, and the sessions: opening the store (with the one-time legacy JSONL import, `import.rs`), resolving a session by id, short id or name, and the session catalog and search (`catalog.rs`) |
| `src/transport/` | lets a front-end drive a session from another process: a small framed wire protocol over a local socket or the relay, with daemon (host) and client ends that implement `SessionHandle` |
| `src/tui/` | ratatui app, always a client process: the workspace of session pages and the greeting, semantic log entries, collapsed/expanded rendering, permission modal, session replay |
| support modules | `config.rs` (env and `.env` loading, model and theme settings), `logging.rs` (the tracing process log) |

The `core` loop is generic over both the `Provider` and the `Backend`, so a different model
backend or a non-coding agent could reuse it untouched.

## Runtime: the session host, broker, and front-ends

A `SessionHost` owns two long-lived tokio tasks, plus the channels between them:

- the **broker** — the session's **control plane** (`core/host.rs`, logic in
  `core/control/`). It is always responsive: it attaches and detaches clients,
  buffers and fans out the event stream, owns the session's state (`SessionMeta`:
  model, mode, name, branch, summary — persisted on its own store connection),
  answers every command, reads every peer edge, controls MCP, and keeps the
  summary fresh. It never awaits slow work: model calls, MCP connects, peer dials
  and the session lister run in spawned tasks whose results re-enter its `select!`.
- the **agent loop** (`run_agent`) — the **turn executor**. It owns the
  conversation (`messages`): model requests, tool execution, steering turns. Its
  input is conversation only: user and peer messages (coalesced, capped per turn)
  and supervised peers' check-ins and alerts (a child lost or gone silent mid-turn), which it
  reads only between turns.

The rule for where work goes: anything that reads or writes the conversation runs
in the loop; everything else runs in the control plane. So nothing waits for a
turn to end — `/peers`, `/mcp`, `/model` answer mid-turn, and peer activity is
live. The loop reads settings as snapshots of `SessionMeta`: the mode per tool call
(a mid-turn `/yolo` applies to the rest of that turn) and the model per turn
(thinking blocks are signed per model). The loop's channels terminate at the
broker, not at any front-end, so a front-end attaching and detaching never ends
the session. The loop ends only on an explicit `Quit`.

```mermaid
graph LR
  subgraph host [SessionHost · one process]
    loop["agent loop · run_agent<br/>OUTER: per user turn<br/>INNER: model + tool calls<br/>until non-tool stop"]
    broker["broker task (control plane)<br/>replay buffer · fan-out<br/>AgentEvent → ControllerEvent<br/>session state · settings commands · summarizer"]
    session["Session<br/>SQLite session store<br/>~/.nudge/nudge.db"]
  end

  backend["CodingBackend<br/>tools · permissions · MCP<br/>system prompt + context"]
  provider["AnthropicProvider"]

  loop -->|"complete() / count_tokens()"| provider
  loop -->|"execute / schemas / permission"| backend
  loop -->|"log(message)"| session
  loop -->|"AgentEvent (+ oneshot for permission)"| broker
  loop -->|"git branch (watch)"| broker
  broker -->|"user messages, Quit, check-ins, alerts"| loop
  broker -->|"SessionMeta: model, mode (watch)"| loop

  subgraph fe [front-end · a separate client process]
    controller["Controller<br/>events: mpsc::UnboundedReceiver&lt;ControllerEvent&gt;<br/>ui_tx: Sender&lt;UiEvent&gt;"]
    ui["tui::run (ratatui)"]
  end

  broker -->|"ControllerEvent (Clone, Serialize)"| controller
  controller -->|"UiEvent"| broker
  controller <--> ui
```

### Event vocabulary (`core/events.rs`)

- **`UiEvent`** - front-end → broker: `UserMessage`, `Command { line }` (a raw
  `/…` slash-command line parsed server-side by `core/control/command.rs`),
  `PermissionResponse`, `Quit`. One command surface for every client — the grammar
  lives in one place, not re-implemented per front-end. The broker answers every
  command and permission response itself (in `core/control/`) without waiting for
  the loop, so they work mid-turn, and forwards only `UserMessage` and `Quit` to the
  loop.
- **`AgentEvent`** - loop → broker: assistant text/thinking, tool start/result,
  usage, `PermissionRequest` (carries a `oneshot` reply slot), `Notice`, `Error`.
  The loop also publishes its git branch at each turn end on a `watch`; the broker
  folds it into its session state and emits `SessionInfo` when that state changes.
  The broker reads every peer edge itself (narration, disconnects, registrations, in
  `core/control/peers.rs`), hands supervised peers' check-ins and alerts to the loop
  between turns, and emits `Capabilities` (the command/model/MCP catalog plus the roster)
  after a roster change or an MCP load or unload. Deliberately **not** serializable.
- **`ControllerEvent`** - broker → front-end: a `Clone + Serialize` mirror of
  `AgentEvent` with the `oneshot` terminated and `UserMessage` echoes +
  `PermissionResolved` markers injected, so any controller (live or
  attach-replay) reconstructs the whole transcript from this one stream. The
  broker routes it by the attaching client's `ClientIdentity`: supervision
  `Notice`s are never delivered to agent-kind controllers, and `Quit` is gated to
  human clients. Each `UserMessage` echo carries a `SenderRole` (supervisor,
  supervised or peer) that the broker assigned when the sender attached.

## The coding agent (`coding/`)

`CodingBackend` implements `core::Backend` — the only thing the loop knows about
tools. It owns:

- **`tools/`** - `Bash`, `Read`, `Edit`, `CreateNew`, `Grep`, `Glob`,
  `TodoWrite`, `InspectSession`, dispatched by name. Read-only tools (`Read`/`Grep`/`Glob`/
  `TodoWrite`/`InspectSession`) auto-allow; the rest gate on a per-call permission prompt.
  The peer tools (`Spawn`, `MessagePeer`, `DismissPeer`, `RespondToPeer`) live in
  `core/agent/peer_tools.rs`.
- **`skills/`** - the `use_skill` tool: skill names and descriptions sit in its schema,
  and a skill's body comes back as a tool result.
- **`mcp/`** - one lazy catalog of built-in servers and those from layered
  `.mcp.json` files (`~/.nudge/`, then `/` down to the cwd); nothing connects
  until `load_tool` or `/mcp load`. The loop's backend and the broker (through
  the core `McpControl` trait) share one registry, which never holds its lock
  across a connect or a tool call, so an unload lets an in-flight call finish.
- **`prompt` / `context`** - assembles the system prompt with fresh env, git,
  and directory context each turn.
- **`file_state`** - tracks read files to enforce the read-before-edit
  invariant.

Outside the backend, `coding` holds the session plumbing: `open_store` with the legacy
import (`import.rs`) and the catalog (`catalog.rs`), described in
[Session store and catalog](#session-store-and-catalog).

## How a front-end reaches the session: `SessionHandle`

Every TUI is a client process of a host the spawner starts: `main.rs` hands every
interactive run to `run::client::run`, the only caller of `tui::run<O: Opener>`. The TUI holds a
**workspace** (`tui/workspace.rs`): session pages and the greeting page, one shown at a
time. A page owns its `App`, its controller channels and a link to its session. Every page
keeps draining its events, so a hidden page stays current, and only the shown page
redraws. Pages come from an `Opener` (`open(OpenTarget)`, `find(query)` for the greeting's
list, `ask(message)` and `reset_ask()` for the greeting's agent pane), whose `Link` type must implement
`SessionHandle`, so the tui names no transport. `run/client.rs` implements it as
`ClientOpener`, whose `Link` is `Owner(OwnerHandle)`, `Guest(SocketClient)` or
`Relay(RelayClient)`. Its `ask` drives the **greeting agent** (`run/greeting.rs`), a small
tool loop of its own over `llm::Provider` rather than `run_agent`, since it runs before any
session exists and writes nothing but its log, `~/.nudge/run/greeting.log` (one line per
model call, tool call and reply). Its tools are `InspectSession`, with the main agent's schema
and `inspect_session::run` but every project unless the model asks otherwise, and its own
`open` and `ask`, which end each round; the greeting shows `ask`'s candidates as
suggestions. `open` and `ask` take only ids a tool result showed, a child's standing for its
root. Summarized thinking reaches the Ask pane through the activity channel. Its
conversation ends on `open` and on every showing of the greeting. Dropping a page drops
its link: an owner page's lease closes and its session ends, a guest page only detaches.
A page whose session ends closes, and the TUI exits when the last one does.

```mermaid
graph TD
  tuirun["tui::run&lt;O: Opener&gt;"]

  tuirun --> link{"ClientOpener's Link: SessionHandle"}

  link --> owner["OwnerHandle<br/>(plain nudge)<br/>socket attach + owner lease"]
  link --> sock["SocketClient<br/>(--resume of a running session)<br/>local session socket"]
  link --> relayc["RelayClient<br/>(--attach pairing-code)<br/>E2E-encrypted WebSocket"]

  owner -. "newline-JSON frames" .-> daemon
  sock -. "newline-JSON frames" .-> daemon["session socket<br/>(every host)"]
  relayc -. "sealed Ws frames" .-> relaybox["relay binary"]
  relaybox -. "sealed Ws frames" .-> daemonr["transport relay daemon<br/>(--daemon / $NUDGE_RELAY,<br/>or an owned host after /background)"]
  daemon --> brokerd["broker_handle()"]
  daemonr --> brokerd
```

The `SessionHandle` trait exposes three operations:

- **`attach`** — bind a front-end; every attach is admitted and starts with a full
  replay. `None` means the transport or broker is gone.
- **`attach_force`** — same as `attach` today; an inert seam for a future
  local-TUI reclaim policy, called by the workspace when a page is foregrounded.
- **`detach`** — release the front-end without ending the session (`/background`);
  the loop keeps running headless and buffers events for the next `attach`.

The `transport` layer puts the broker's in-memory `Controller` stream onto a
wire. `wire` defines the framed protocol over a transport-agnostic seam
(`FrameReader`/`FrameWriter`) with two codecs: newline-JSON for the local Unix
socket and a `Ws` codec for the relayed WebSocket. `encryption` (dryoc) seals
frames for the relay path - the relay box only ever sees ciphertext; `pairing`
mints/encodes the QR that carries the relay URL, room id, and E2E key to a
device.

## The spawner and the owner lease

Plain `nudge` opening a fresh session, then `/background`:

```mermaid
sequenceDiagram
  participant C as nudge (TUI client)
  participant S as spawner
  participant H as host (nudge --owned)
  participant R as relay

  C->>S: Hello { version, protocol }
  S-->>C: Hello { version, protocol, exe_missing }
  C->>S: Ensure { exe, args: --owned --resume ID, cwd, env, socket, log }
  Note over S: take the session's slot, probe the socket
  S->>H: spawn with env_clear + the caller's env, in cwd
  Note over S,H: poll until the session socket listens
  S-->>C: Running { started: true }
  C->>H: Own (lease connection)
  H-->>C: Owned { codes }
  C-xS: close the spawner connection, freeing the slot
  C->>H: Attach { after_seq: None, who } (second connection)
  H-->>C: Attached, then Event { seq, event } replay and live
  Note over C: the page's link is an OwnerHandle
  C->>H: Handoff (on the lease, from /background)
  H->>R: dial the relay legs
  H-->>C: Handoff(Connecting / Connected / Failed)
  C-xH: close the lease (quit or terminal closed)
  Note over H: the host shuts down
```

### Spawner protocol

Every session host is a process of its own, started by the **spawner** (`run/spawner.rs`,
`transport/spawner.rs`): one per-user background process (`nudge --spawner`, socket
`~/.nudge/run/spawner.sock`, log `spawner.log`). The first `nudge` that needs it starts it
detached (double-forked so init is its parent, `setsid`, inherited fds closed, only `HOME`,
`NUDGE_HOME` and `NUDGE_LOG` in its environment), and it runs until `nudge --spawner-stop` or reboot. An
exclusive flock on `spawner.lock` keeps it single. Each connection opens with a `Hello`
each way carrying the crate version and `PROTOCOL` (bumped on any change to the spawner's
requests or replies; a Hello without it reads as 0). A client replaces a spawner whose
`(version, protocol)` is lexicographically older than its own and keeps an equal or newer
one, so spawner requests only ever grow: a newer spawner keeps serving older clients. The
spawner's Hello also says whether its own binary is gone (a removed worktree, `cargo
clean`); a client replaces such a spawner too, since it can no longer start hosts.

Every per-user path (`~/.nudge` in this document) comes from `core::nudge_home()`:
`$NUDGE_HOME` when set, else `~/.nudge`. A different `NUDGE_HOME` is a separate instance with
its own spawner, sockets, store, config and logs. Sessions inherit it through the caller
environment the spawner passes on, or, for a captured environment, from the spawner itself.

Callers never decide whether a session needs starting: they send `Ensure` for the session's
socket, carrying the binary (the caller's invoked path, so an upgrade's symlink wins over a
stale Cellar path), args, cwd and the caller's whole environment. The spawner takes that
session's **slot**, probes the socket, and if nothing listens runs exactly that command with
`env_clear` first. It answers `Running { started }` once the socket listens, or `Failed`
with the host log's tail. The slot stays held for that caller until it closes the
connection (at most 30 s), which callers do only after dialing. So the caller that brought a
session up dials it first, and its broker grants that caller supervision; a racing caller
waits for the slot, gets `started: false`, and dials second. The spawner holds no other
session state and no credentials, so sessions outlive it, and a restarted spawner finds
them by their sockets.

### Ensure vs EnsureInDir: the login-shell environment

Plain `nudge` creates or resolves the session row. For a new session, or one from its own
cwd, it sends `Ensure` for `--owned --resume <id>` in its cwd with its environment, which is
exact and costs no shell start. A `--resume` of a session from another directory sends
`EnsureInDir` for the session's own directory instead (the host still refuses a cwd that
isn't its session's). `--thinking` and `--connect` reach the host either way, as args or as
`HostMode` fields.

`EnsureInDir { session, cwd, host }` is the request a caller with no shell of
its own may send, and the one a relayed request will use; raw `Ensure` runs whatever the
caller names, so it stays on the local socket. The caller names only the session, its
directory and a `HostMode`: `Owned { thinking, connect }` becomes `--owned --resume <id>`
plus `--thinking <mode>` and `--connect=<ref>` (typed fields, never a command line; the
reference only has to be non-empty with no NUL or newline, and the host resolves it in its
own cwd). The spawner picks the rest:
its own invoked path as the binary (the stable path its launching client resolved; a spawner
is never older than its clients), the socket and log from the session id, and, only when the
session must start, the environment of the user's **login shell** in that directory
(`run/login_env.rs`). The shell comes from the passwd entry, since the spawner has no
`SHELL`, and only bash, zsh and fish are accepted. It runs as `<shell> -l -i -c <script>` in
`cwd` with just `HOME`, `USER`, `LOGNAME`, `SHELL` and `TERM=dumb`, stdin `/dev/null`,
output to unlinked temp files (a background job from an rc file can't hold a pipe open), in
a new session (`setsid`, so an interactive shell has no terminal to take), killed as a group
after 10 s. The script applies `direnv export` and `mise env` (their prompt hooks never fire
under `-c`), then prints a NUL-delimited marker and `env -0`, so rc-file noise is skipped.
`NUDGE_HOME` is then forced to the spawner's own. A timeout, a non-zero exit or a missing
marker fails the request with the shell's stderr tail; there is no fallback. The host loads
its project `.env` and the instance's `config.env` as always, so the API key comes from the
user's rc files or `config.env` and the spawner stays keyless.

### Owner lease and guests

When the spawner answers `started: true`, the client, still holding the slot, opens the
**owner lease**: a second socket connection sending `Own`, answered with `Owned { codes }`
(the pairing QRs and codes when `$NUDGE_RELAY` is set). It attaches over the socket like any
client, and the TUI page it opens gets an `OwnerHandle` as its link, whose `detach`
(`/background`) sends `Handoff` on the lease: the host dials its relay legs so a phone can
attach, and streams `HandoffStatus` (`connecting` → `connected` → `failed`) back for the
pair screen. The host shuts down when the lease closes for any reason, so quitting the TUI
or closing its terminal ends the session, while a backgrounded TUI keeps it up. A host
nobody claims within 30 s exits, and only one lease is granted.

`started: false` means the session is already running, owned by another TUI or running
headless. The client then attaches as a **guest**: no lease, `is_owner:
false`, and quitting only detaches. If the attach fails because the session ended after the
spawner answered, the client goes back through `Ensure` (up to three tries), so a session
that is gone by then is started and owned. `--thinking` and `--connect` only configure a
starting host, so if the spawner answers `started: false` with either given, the client
fails ("session X is already running; … only apply when starting it") and attaches nothing,
in any directory.

### Session socket and peer edges

Every host also listens on a Unix socket at
`~/.nudge/run/<session-id>.sock` (mode 0600, so the trust boundary is the OS user)
and unlinks it on exit. It serves clients concurrently and accepts reverse-edge peer
offers. The target's broker picks the dialer's profile at attach: if no attached
controller can answer permissions, the dialer becomes its `supervisor`; otherwise it is
a plain `agent_peer`. A TUI session (its human is attached) therefore yields an
unsupervised mutual edge, and an unattended one is supervised by its first dialer.
`ReverseAttach` tells the dialer which it got. A relay agent-scope leg grants a
reverse-offering dialer the same way, so a headless `--daemon --peer` is supervised by
its first relay dialer. A
second host resuming the same session is refused because the socket is live.

`/connect-peer` (which `--connect` issues at startup) routes by its argument: a `nudge:` pairing code dials
the relay, and anything else is resolved as a session id or name (`run::local_peer`) and
dialed over that session's socket, after an `Ensure` that has the spawner start a headless
host for it if none runs, in its stored cwd (`--daemon --local --needs-answerer --resume
<id>`, logging to `<id>.log`) with the dialer's environment. The dialer holds the slot
until its own handshake completes, so the dialer that started
the host becomes its supervisor and a racing dialer gets a plain
peer edge. The hidden `--needs-answerer` makes the daemon exit, marking the session
ended, when none of the controllers that can answer its permission prompts (a human TUI or
a supervising agent) attaches within a grace period, or none returns within 60 s of the
last one leaving. A target that grants `supervised` registers its edge back to the dialer
as its spawner, so it reports stalls up that edge.

### Spawn and subagents

`Spawn` uses the same path (`run::local_peer::spawn_child`). A new child gets a session
row with `spawned_by`/`spawn_task`; a revive looks up one of this
session's own children by id or name. Either way the factory runs `ensure_then` with the
spawner `Ensure` and the socket dial, requires the returned edge to be `supervised`
(otherwise it drops the edge and fails as taken), sends the task, and hands the edge to
the `Spawn` tool to register. A session whose row has `spawned_by` is hosted with no
factory and with the subagent role note, however it was started. The note names no one:
the roster marks the spawner edge as "your parent", so a rename can't make them disagree.

## Session store and catalog

Every session's transcript and metadata live in one SQLite database, `~/.nudge/nudge.db`
(`core/store.rs`), opened in WAL mode so hosts, clients and the spawner's children read
while one writes. `SCHEMA_VERSION` guards it: `open` refuses a database written by a newer
schema, and defaulted columns are added in place. The store is append-only (a resume marks
unanswered trailing rows `superseded` rather than deleting them), keeps each message's
`content` byte-exact, and has one writer per session (a second fails on the primary key).
`core/session.rs` wraps it for the loop: `Session::open` marks an unanswered trailing
prompt superseded and closes an interrupted tool turn with an error `tool_result`, so the
transcript is one the Messages API accepts.

Transcript search uses `message_fts`, a contentless FTS5 table. Nothing indexes on append;
`index_messages` catches the index up from a watermark in batches before each search, so
rows written by older binaries are covered too. `coding::open_store` (`coding/mod.rs`) runs
a one-time import of the legacy JSONL sessions under `~/.nudge/projects` (`coding/import.rs`)
and records a marker only once it succeeds.

`coding::catalog` reads the store for every session list: `recent` (top-level sessions,
newest first, optionally one project's) and `search` (fuzzy metadata match, then FTS
transcript fallback). Its consumers are the greeting page (`run/client.rs`) and its agent
(`run/greeting.rs`), `nudge --list`
(`sessions.rs`), the `/connect-peer` picker (the broker's lister, wired in `run/mod.rs`) and
the `InspectSession` tool. The matching and ranking rules are in
[docs/sessions.md](docs/sessions.md).

## Process logs

Every session host writes one log, `~/.nudge/run/<id>.log`, through `tracing`
(`src/logging.rs`, installed by `logging::init` once the session id is known). The
transcript records what the model saw and said; the log records what the process did:
startup, peers and controllers attaching (always with the other session's id), turns
committed or rolled back with the error chain, API calls with their `request-id`, tool
calls, permission prompts and who answered them, and why the session stopped. It never
holds credentials, pairing codes, or message and tool bodies, so agents read it without a
permission prompt (`InspectSession` `mode: "log"`); humans use `nudge --log <id|name>`.

`NUDGE_LOG` sets the filter (`EnvFilter` syntax, default `nudge=info,warn`). A `--daemon`
run from a terminal writes the file and mirrors to stderr. A host started by the spawner
finds its stderr already is the log (same device and inode, opened by the
spawner), so it writes through stderr and doesn't reopen the file. Each run starts with a
`--- started` separator, and readers show only the current run. Opening a log over 10 MB
trims it in place to its last 5 MB. Nothing is pruned automatically: past 200 MB of logs
the TUI shows a Notice, and `nudge --prune-logs [--older-than 14d]` deletes the logs of
sessions that aren't running.

## Run modes (selected in `main.rs`)

| Invocation                                   | Topology                                                                                          |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `nudge`                                      | The greeting page (no session yet): recent sessions from every project, filtered through `coding::catalog`. Fresh, the default, opens a TUI client (`OwnerHandle`) on an `--owned` host the spawner starts in this cwd with this environment; the session ends when the TUI does. `/background` has the host dial `$NUDGE_RELAY` and arm three scoped pairing legs — full-access, watch-only, agent-peer (`w` cycles the QR). |
| `nudge --resume <ref>`                       | As `nudge`, for an existing session from any directory: one from this cwd is started with this environment, one from elsewhere with a login shell's environment in its own directory (`EnsureInDir`), and a running one is joined as a guest (`SocketClient`). |
| `nudge --daemon`                             | Headless host on its session socket that also dials **out** to `$NUDGE_RELAY`, which it requires; mints a room + key and prints a QR. `--watch` / `--peer` mint and park the watch-only / agent-peer scopes too. |
| `nudge --daemon --local`                     | Headless host on its session socket only, with no relay legs even if `$NUDGE_RELAY` is set.       |
| `nudge --attach <pairing-code>`              | Front-end only (`RelayClient`) over the relay; the code carries relay + room + key.               |
| `nudge [--resume <a>] --connect <target>`    | Modifier on a TUI or `--daemon` run: once the host starts, it issues `/connect-peer <target>` to its own broker, so the dial runs in the background and a failure is a Notice. |
| `nudge --print-prompt`                       | Standalone one-shot action, then exit.                                                            |
| `nudge --list` / `--log <id\|name>` / `--prune-logs [--older-than <age>]` | One-shot actions that need no API key or session (`sessions.rs`): list sessions, print a session's current process log, delete logs of sessions that aren't running. |
| `nudge --spawner-stop`                       | Stops the spawner; running sessions keep running.                                                 |

Each pairing scope is a distinct room + key mapped daemon-side to a `ClientProfile`
(rights are the room's, never the client's claim). An agent-peer room accepts
`/connect-peer` dials: both directed edges of the resulting peer relationship ride the one
socket (the duplex `ReverseAttach`/`ReverseEvent`/`ReverseCommand` frames, offered at
attach and invisible to non-offering clients like the phone), and the finished edge is
handed to the running session through its broker's peer registrar.

## Selected design decisions

- **Permission prompts await a typed reply.** The `PermissionRequest` event embeds a
  `oneshot::Sender<bool>`; the agent literally `.await`s your decision. A denial cancels the
  rest of the tool batch and pauses for your next instruction, which rides back in the same
  turn — denial means "I want something different", not "retry".
- **`Edit`/`CreateNew` instead of a `Write` tool.** Tools partition by file-state
  precondition: `Edit` requires an existing file, `CreateNew` requires a non-existing path.
  There is deliberately no create-or-overwrite primitive — wholesale-overwriting a file the
  model hasn't read would let it silently destroy content.
- **Crash-safe conversation state.** On API failure mid-turn, the in-memory message vec
  rolls back to the last completed turn so the conversation always stays on a valid
  alternating-role boundary. The turn's messages are staged and reach the session store
  only when the turn completes, so the store never holds a half-finished turn.
- **Floating cache breakpoint.** Model output never changes once emitted, so each request
  moves a `cache_control` marker to the latest assistant message; the entire stable history
  is then a cache read (~0.1× input price) and only the newest messages pay full price.
- **TUI stores meaning, not pixels.** The log holds semantic entries (`ToolCall { id, name,
  summary, result }`), re-rendered per frame — that's what makes expand/collapse instant and
  lets session replay render identically to live. All foreign text (tool output, summaries,
  model text) is sanitized before it reaches a terminal cell, because cell-grid renderers
  don't interpret control characters.
- **A broker decouples the loop from the front-end.** The loop's event/command channels
  terminate at a long-lived broker rather than the UI, so attaching or detaching a front-end
  never ends the session — only an explicit quit does. The broker buffers the event stream
  (a reattaching front-end replays the whole transcript) and fans it out to every attached
  client; each attach announces an identity, so a shared session attributes every message to
  its sender. The TUI also renders user turns and allow/deny lines *from that stream*, not
  optimistically on the keypress, so one code path serves both live input and replay — and
  `/background` plus the `--daemon`/`--attach` split fall out of it without the loop knowing
  which front-end, if any, is watching.
- **A control plane separate from the turn executor.** A session is not one loop that
  reads input between turns. The broker owns everything that isn't conversation —
  settings, commands, MCP, peer edges, the summary — and never awaits slow work; the loop
  owns only the conversation. So a command never queues behind a running turn, and peer
  narration and disconnects arrive live. What must stay ordered with the conversation still
  does: a supervised peer's check-in is decided by a steering turn between turns, never
  between a `tool_use` and its `tool_result`. The split is symmetric: a peer edge is a
  client of the peer's control plane exactly as a TUI is a client of yours, so local and
  relay peers behave the same.
- **A subagent is just another client.** There is no bespoke sub-agent runtime: spawning a
  child means starting a second session in its own process and mutually attaching over its
  socket — the parent attaches to the child the same way your phone attaches to the
  parent, and the child attaches back.
  Roles (who supervises whom, who may dismiss whom) follow from who spawned whom, not from a
  type in the code, so the same mechanism extends unchanged to peers on other machines.
  Supervision is context-frugal by design: the parent decides a child's permission check-ins
  with one inference over its own (cached) transcript, and records only a one-line verdict —
  a subagent's whole value is that you buy its conclusion without buying its context.
- **Authority never crosses an edge to a session that has an answerer.** A supervised edge
  comes only from spawning, or from a target with no attached answerer granting its first
  dialer. A session with a human or a supervisor attached keeps its own permission flow, so
  a peer can talk to it but never approve its tool calls. The mechanism is the `supervised`
  flag every peer edge carries (`core/peer.rs`): spawning sets it, on a dialed edge the
  target's broker grants it only when no attached controller can answer its permission
  prompts (`core/host.rs`), and a dialer can't claim it.
- **No human verb relays speech into a child.** A `/message <child> <text>` would reach the
  child on the parent's edge, indistinguishable from the parent agent and unseen by it. You
  ask the parent agent to tell the child instead; a peer needs no such verb, since it has its
  own human.
- **Subagents don't spawn.** A child is hosted with no peer factory (`run/mod.rs`), so the
  tree is one level deep; recursive spawn with a depth budget was declined (#54).
