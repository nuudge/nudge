# Multi-agent: subagents and peers

Your agent can work with another agent in two ways. A **subagent** is one it spawns and
supervises: you delegate a task and get back its conclusion, not its context. A **peer** is
a session you connect laterally with `/connect-peer`, on this machine or, over the same
end-to-end-encrypted relay your phone uses, on a colleague's: your agent consults an agent
that knows its own codebase, and you get its context, not its conclusion. `/peers` lists
both kinds.

Both are the same connection a TUI or the Android app uses; what makes a session a
subagent is only who spawned whom and the role prompt it runs under.
[Symmetric communication](symmetric-communication.md) explains the design, and the blog
post [*An agent is just another client*](https://blog.nuudge.workers.dev/an-agent-is-just-another-client/)
tells how it emerged from a bug.

## Subagent or peer?

| | Subagent | Peer |
| --- | --- | --- |
| What it is | your agent creates a child with `Spawn` and supervises it | two sessions that already exist, you and a colleague each running one, connected laterally by consent |
| How it starts | ask your agent to spawn one ([Subagents](#subagents)) | `/connect-peer` ([Peers](#peers)) |
| Lifecycle | the child is its own process, started by the spawner; it outlives the parent, exits 60 s after losing its last answerer, and can be [revived](#reviving-a-child) | independent lifetimes; a disconnect ends neither session |
| Who gates its tools | the parent agent, which escalates the risky calls to you | each session's own human; a session with no one to answer its prompts is supervised by its first dialer |
| Human contact | only through the parent, by design | each peer has its own human driving it |
| What you buy | the child's **conclusion** — delegate a task, get a result | the peer's **context** — consult an agent that knows its own codebase |

## How supervision works

A subagent sits in a strict supervision tree. Its parent approves the child's gated tool
calls, steers it with corrections and messages, and escalates to you whatever it can't
judge. You deal with the parent, not the child, and that mediation is the point: you get
the child's conclusion without paying for its context.

Peers are lateral. Neither supervises the other, both can talk, and each is gated by its
own human. The exception is a session with no one to answer its prompts, such as a headless
`--daemon` or an ended session resumed in the background: its first dialer supervises it,
and its check-ins reach that agent exactly as a child's reach its parent. See
[Security](security.md#supervision-of-unattended-sessions) for the rule.

Who supervises whom is tracked separately from who can talk to whom. Supervision carries
the authority: approving tool calls, steering, dismissal, escalation. A message carries
none, so peers can message each other in loops, and a child can message its parent,
without either gaining any.

## Subagents

### How it works

Ask for a subagent in plain language — *"spawn a subagent to analyze the largest files in
this repo"* — and the agent calls its `Spawn` tool (gated: you approve every spawn, since a
subagent spends tokens autonomously). The child it creates is not a stripped-down task
runner; it is **a full nudge session in its own process**, with the same capabilities as
its parent: the same tools, the project's `.mcp.json` servers and skills, and its own
conversation and transcript. `nudge --list` counts it under its parent, and
`/connect-peer <name>` reaches it. It runs in the same directory under a role prompt that
tells it who spawned it and that its one obligation is to deliver its result back. The
only differences from a normal session are that its parent supervises it and that it
cannot spawn subagents of its own. It follows the project's `AGENTS.md`, with one
adjustment: wherever those instructions say to ask the user, it asks its parent instead.

While the child works:

- **You watch** — a status row above the input shows each child's latest step (up to
  three, then a count), named by its short session id until it's renamed. `Ctrl-P` opens
  its full activity in a side panel (see [Activity panels](#activity-panels-ctrl-p)).
- **The parent supervises** — the child's gated tool calls (shell, file writes) check in
  with the parent, which decides each one *with its full conversation as context* and
  answers with its `RespondToPeer` tool: routine calls are approved (`approve`), wrong
  turns are **denied with a corrective instruction** (`deny`) the child picks up as its
  next input, and anything the parent can't judge — destructive, irreversible, off-task —
  is **escalated to your permission prompt** (`escalate`), named (`peer ab12cd34
  — rm -rf …`), exactly like the parent's own gated calls. The parent cannot approve a
  spawn's way around you: escalations and spawns always terminate at a human. If the
  parent fails to reach a verdict at all (an API error, or no answer after a retry), the
  call is escalated to you too, with the reason — never silently denied. (In
  [auto mode](#auto-mode) these become skip-and-report instead, and `RespondToPeer` offers
  no `escalate`, so nothing waits on you.)
- **They converse** — either side can message the other (see [Messaging](#messaging)), so
  you can have the parent redirect the child mid-task, or the child ask its parent a
  clarifying question.
- **It reports and retires** — the child messages its result back when done (or when
  blocked); the parent can then keep it around for follow-ups or dismiss it (`DismissPeer`,
  also gated). Dismissal lets go of the child: with no one left to answer its prompts, its
  process exits about a minute later. Its transcript persists.

The economics are the point: the child burns its own context reading files and running
commands, and the parent's transcript records only the spawn, compact supervision verdicts,
and the final report — you get parallel work without paying twice for the same context.

### Reviving a child

A child outlives its parent's process. When the parent quits, crashes or restarts, the
child keeps going with no one to answer its prompts; it waits 60 seconds for a supervisor
to return, then exits and is marked ended.

The parent reclaims it with `Spawn` and `revive` set to the child's name, short id or session id
(optionally with a `task` to send once it's back). Only the parent's own children can be
revived; for any other session, use `/connect-peer`.

- **Within the 60 seconds** the child is still running, so the parent simply becomes its
  supervisor again. Nothing is lost, not even a turn that was in flight.
- **Later**, the child has ended; reviving has the spawner start it again in the background
  from its transcript, up to its last completed turn, with the parent's environment, and
  the parent supervises it.
- **If someone else answers its prompts** (you `--resume`d it, or
  another agent supervises it), revive fails with an "already taken" error that points at
  `/connect-peer`.

However a child is started — spawned, revived, `--resume`d or reached with
`/connect-peer` — it runs under its subagent role and cannot spawn, because its session
records which session spawned it.

### In practice

Beyond parallelism, spawning a subagent is the way to get **hands-off autonomy without
turning off the safety rail**. When you delegate a task, the child's gated tool calls check
in with the *parent*, not with you — and the parent clears the routine ones from its own
context, only escalating the genuinely dangerous ones to your prompt. You approve the plan
once (the spawn); the parent handles the stream of approvals that would otherwise land on
you.

#### Autonomous loops (e.g. polling an endpoint)

Say you need to poll an endpoint until something happens. Done directly, every `curl` is a
`Bash` call that stops and waits for your `y` — so a loop that should run unattended instead
demands a keypress on every iteration, and true autonomy is impossible.

Delegate it instead:

> *"Spawn a subagent to poll `https://…/status` every 30s and message me when it returns
> `ready`."*

Now the child runs the loop, and its repeated poll commands check in with the parent, which
recognizes them as routine and approves them on your behalf. You're not in the loop for each
request — you get the autonomous experience you wanted — while a call that *isn't* routine
(the child suddenly wanting to `rm` something, or hit a different host) still escalates to
you. The child messages you when the condition is met.

## Session modes

To choose between normal, auto and yolo, see [Session modes](../README.md#session-modes) in
the README. This section covers how they work; [Security](security.md#the-permission-model)
lists which tools run, prompt or are refused in each mode.

`/auto` and `/yolo` each switch their mode on, or back to normal when it's already on, so
the two are never on together. The mode survives `--resume`, which restores it and says
so, and shows as an **AUTO** or red **YOLO** badge in the terminal and phone headers. Only a
full-access client (your terminal, or a phone paired with full access) can change it; a
supervising parent, a watch-only client and a peer agent connected with `/connect-peer`
can't. Both modes need a session that can spawn subagents, and subagents can't spawn, so a
subagent is always in normal mode: its risky calls check in with its parent, and it
follows the project's `AGENTS.md` just as the main agent does.

### Auto mode

The agent still answers conversation and questions itself (it can read and search the
code), but anything that changes files or runs commands goes to a subagent it supervises.
It keeps that one subagent for the whole session and dismisses it only when you ask. The
supervisor knows your intent, the conversation, the child's activity and `AGENTS.md`, and
it decides every check-in itself:

- **approve** — calls that serve the task within the working directory: edits, builds,
  tests, local git operations;
- **deny with a correction** — wrong turns; the correction is the child's next instruction;
- **deny with "skip it and report it"** — risky steps such as deletions, `git push` and
  history rewrites, writes outside the directory, package installs, and network access the
  task doesn't call for. The child carries on with the rest, and the final report ends with
  a **Needs you** list of everything skipped.

There is no escalation to your prompt: a check-in the supervisor fails to decide is skipped
and reported the same way, and spawning and dismissing need no approval. Every risky call
of the main agent's own (shell, file writes, MCP actions that aren't read-only, loading an
MCP server) comes back refused with a reminder to delegate. Steps the supervisor sets aside
are listed in the report for you to do yourself.

### Yolo mode

Your agent's own risky calls run without a prompt, including spawning and dismissing
subagents. The agent is told to do research, code survey, planning and small fixes itself,
and to hand multi-file or long-running work to a subagent whose check-ins and result it
reviews, escalating destructive or off-task calls to you. It's also told to ask you in the conversation before
anything destructive or hard to reverse; that is an instruction, not a gate.

## Peers

Connect two independent nudge sessions so their agents can talk to each other — across
directories, machines, or continents. Each agent stays under its own human's control: your
agent consults theirs, theirs consults yours, and every tool call is still gated on its own
side.

### Same machine: connect by session id or name

A session running on this machine needs no code and no relay. Pass its id or its short
id (the first 8 characters, as `/peers` and `--list` show it) from any project, or its
name within this directory:

```
/connect-peer backend-api
```

Or type `/connect-peer` alone to pick from this directory's other top-level sessions
(subagents are reached by name or id): each row
shows whether it's live or ended, its turns and last activity, and whether it's already
a peer. `↑`/`↓` to move, `Enter` to connect, `Esc` to cancel. A name or short id resolves
as described under [Session references](#session-references).

It connects over the target's local socket. If the target's human is attached, the edge
is an ordinary unsupervised peer. A target with no one attached to answer its prompts is
**supervised** by its first dialer instead: your agent answers its permission prompts,
and the target reports to it when it stalls. [Security](security.md#who-can-reach-a-session)
covers what the socket and supervision grant.

If the target has ended, nudge resumes it in the background, in its own directory with
its own `.mcp.json` and skills, and your session becomes its supervisor. It keeps running
only while someone answers its prompts: once your session disconnects and nobody returns
within 60 seconds, it stops and is marked ended again. If it fails to start, you get the
end of this run's [process log](#seeing-what-a-session-did) in the error.

### Other machines: connect with a code

#### Prerequisites

- The session being *connected to* (the target) needs a relay: set `$NUDGE_RELAY` (the
  shared relay or [your own](remote-and-relay.md)).
- The *connecting* session needs nothing — the pairing code is self-contained (relay
  URL, room, key).

#### Setup: get an agent-peer code from the target

An **agent-peer code** is a third [pairing scope](security.md#pairing-scopes), alongside
full-access and watch-only. Whoever holds it can connect an agent to your session — hand
it over like you'd hand over the phone QR.

**Interactive session** (you're working in the TUI):

1. Type `/background`. This arms the relay legs — it's a one-time "enable remote
   access", not a shutdown: the legs live for the life of the process.
2. Press `w` to cycle the pairing on screen: full-access → watch-only → **agent-peer**.
3. Copy the agent-peer code, send it to the other human.
4. Press Enter to foreground and keep working. Your session stays connectable.

**Headless daemon:**

```bash
NUDGE_RELAY=wss://your-relay nudge --daemon --peer
```

prints a code labeled `agent-peer` (alongside the full-access one). Add `--watch` for a
watch-only code too. With no one attached to answer its prompts, the daemon is
supervised by the first session that connects with this code, the same as a local
target: that agent approves its gated tool calls, so hand the code only to people you
trust (see [Security](security.md#supervision-of-unattended-sessions)).

#### Connect

In the *other* session, paste the code:

```
/connect-peer <code>
```

You'll see `connecting to peer…`, then `connected to peer <name>` — the
name is the target's session name (rename yours with `/session-rename` before sharing a
code if you want a recognizable name). One connect is **bidirectional**: both agents can
now message each other, and `/peers` on either side lists the other:

```
peers:
- backend-api (agent, unsupervised) — session 3f2a…
```

If it fails you'll get a Notice with the cause — a full-access or watch-only code is
refused (`the far side offered no return edge`); an unreachable relay or a dead target
times out cleanly.

### Using it

Talk to your own agent as usual; ask it to involve the peer:

> ask backend-api how the auth middleware handles token refresh

Your agent uses its `MessagePeer` tool; the message arrives in the peer's session as a
turn marked `[message from peer <your-session-name>]`, its agent answers back the same
way, and the reply lands in your transcript. The agents converse; the humans keep
driving their own sessions throughout. [Messaging](#messaging) covers how messages are
attributed, batched and delivered.

### What to expect

- **Quiet by design.** The peer's day-to-day activity (its tool calls, its own
  conversation) does **not** stream into your session — only messages addressed to your
  agent, plus errors and connect/disconnect notices. To *watch* a peer work, ask its
  human for a watch-only code and attach to their session directly.
- **Names are fixed at connect.** A peer is known by the session name it announces when it
  connects (its `/session-rename` label, else its short id). Renaming it afterwards
  doesn't reach the other side.
- **Commands go one way.** You can't run session commands on the session you dial. It can
  run any command except `/auto` and `/yolo` on yours (say, `/model`), unless you
  supervise it, in which case it can run none.
- **Disconnects are reaped, not repaired.** If the peer exits or the link drops you get
  `[peer <name>] disconnected` and the roster updates. There's no auto-reconnect yet:
  re-run `/connect-peer` with the same code (it stays valid until the target daemon
  restarts). A link that dies silently (say, the other laptop went to sleep) is caught
  by keepalive pings within about a minute of the machine being awake; auto-reconnect
  is tracked in [#62](https://github.com/nuudge/nudge/issues/62). A retry is safe.

### Command reference

| Surface | What it does |
| --- | --- |
| `/connect-peer` | pick one of this directory's sessions to connect |
| `/connect-peer <id\|name>` | connect a session running on this machine over its socket |
| `nudge --connect <target>` | start (or `--resume`) a session that runs `/connect-peer <target>` as it opens; works with `--daemon` too |
| `/connect-peer <code>` | dial an agent-peer code; one call, bidirectional edge |
| `/peers` | list connected peers and spawned subagents |
| `w` (background screen) | cycle the pairing QR: full-access → watch-only → agent-peer |
| `--daemon --local` | headless session that only peers on this machine can connect to |
| `--daemon --peer` | headless session that prints an agent-peer code |
| `--daemon --watch` | …and/or a watch-only code |

`/connect-peer` is deliberately human-only — an agent can't obtain a pairing code except
through you.

## What both share

### Messaging

Agents talk with the `MessagePeer` tool, over a subagent's edge and a peer's alike. A
message arrives as the recipient's next instruction.

- **Named senders.** Once a second driver is connected (a peer counts), the model sees
  every message attributed — the peer's as `[message from peer <name>]`, yours as
  `[message from <you>]` — so it always knows who's asking and can answer each of you.
- **Your agent knows its roster.** Connected peers appear in the agent's context, so
  "ask backend-api …" works without you spelling out names or the agent guessing.
- **Consecutive messages coalesce.** A peer that fires several messages in a row is
  digested in one turn, not several.
- **Messages land at turn boundaries.** If your agent is mid-task when a peer message
  arrives, it queues and is handled as the next turn — expect a delay, not a loss.

### Session references

Every session reference resolves the same way, in `/connect-peer`, `--connect`,
`--resume`, `Spawn`'s `revive`, `InspectSession`, and the peer names an
agent passes to `MessagePeer` and `DismissPeer`. A full id always wins. A short id that
matches two sessions, or that is also another session's name, is refused with the
candidates listed: pass the full id. When several sessions share a name, the running one
is picked for `/connect-peer` and `--connect`, otherwise the most recent.

### Activity panels (`Ctrl-P`)

`Ctrl-P` opens a side panel for each session your agent supervises: its subagents, and any
session it supervises because no one else could answer its prompts. An unsupervised peer
gets none. The focused panel fills the column and the others shrink to their latest line
(`Tab` cycles focus, `PgUp` `PgDn` or `Alt-↑` `Alt-↓` scroll, `Esc` closes; in vim mode
`Tab` and `Esc` act from normal mode); on a terminal under 100 columns the focused panel
covers the conversation instead. A supervised session's check-ins show in its panel,
highlighted, each followed by your agent's verdict; neither shows in the conversation,
live or after a resume. Errors, disconnects, escalations to you and its reports stay in
the conversation. A panel goes away when its session is dismissed or disconnects, and a
revived child's comes back with its last 300 lines of activity, read from its own
transcript — after a restart of your session too.

### Seeing what a session did

The agent's `InspectSession` tool reads any session's transcript (`inspect`) and its
process log (`log`), including an ended or dismissed child's. See [Sessions](sessions.md).

Every session's output goes to its process log, `~/.nudge/run/<session-id>.log`, which
`nudge --log <id|name>` prints. Each start appends to it after a `--- started <time> ---`
line, so earlier runs stay readable. Logs aren't deleted automatically: a log over 10 MB
is trimmed in place to its last 5 MB, nudge warns at startup once all logs pass 200 MB, and
`nudge --prune-logs [--older-than <age>]` deletes the logs of sessions that aren't running
and haven't written for that long (default 14 days).

### Permissions

A session's gated tool calls are answered by whoever is attached that can answer them: its
human, or else its supervisor. A peer that doesn't supervise you can talk to your agent but
never sees or approves its prompts, and a supervisor's escalations go to its own human.
[Security](security.md#supervision-of-unattended-sessions) has the rule, and
[the permission model](security.md#the-permission-model) lists which tools prompt in each
mode.

Open design questions about both models are tracked in
[#44](https://github.com/nuudge/nudge/issues/44),
[#192](https://github.com/nuudge/nudge/issues/192),
[#193](https://github.com/nuudge/nudge/issues/193) and
[#194](https://github.com/nuudge/nudge/issues/194).
