# Peer agents

Connect two independent nudge sessions so their agents can talk to each other — across
directories, machines, or continents — over the same end-to-end-encrypted relay your
phone uses. Each agent stays under its own human's control: your agent consults theirs,
theirs consults yours, and every tool call is still gated on its own side.

nudge has two multi-agent models, and it helps to know which one you want:

| | Subagent | Peer |
| --- | --- | --- |
| What it is | your agent spawns a child and supervises it | two sessions you and a colleague each run, laterally connected |
| Created by | `Spawn` — one side creates the other | `/connect-peer` — two existing sessions consent |
| Edge type | supervised (trust-by-wiring, direction of creation) | unsupervised, both directions — unless the target has no answerer, in which case the first dialer supervises it |
| Lifecycle | the child is its own process, started by the spawner; it outlives the parent, exits 60 s after losing its last answerer, and can be revived | independent lifetimes; disconnect ≠ death |
| Who gates its tools | the parent agent (escalating the scary ones to you) | each session's own human |
| Permission flow | check-ins steered by the parent; escalation up the tree | each agent's **own human** gates it — no cross-agent authority, unless the target has no answerer, in which case the first dialer supervises it |
| Human contact | only via the parent — mediated, by design | each peer already has its own human driver |
| What you buy | the child's **conclusion** — delegate a task, get a result | the peer's **context** — consult an agent that knows its own codebase |
| How it starts | ask your agent to spawn one ([Subagents](subagents.md)) | `/connect-peer`, below |

This page is about **peers**. For the design behind both, see
[multi-agent models](multi-agent-models.md).

## Same machine: connect by session id or name

A session running on this machine needs no code and no relay. Pass its id or its short
id (the first 8 characters, as `/peers` and `--list` show it) from any project, or its
name within this directory:

```
/connect-peer backend-api
```

Or type `/connect-peer` alone to pick from this directory's other top-level sessions
(subagents are reached by name or id): each row
shows whether it's live or ended, its turns and last activity, and whether it's already
a peer. `↑`/`↓` to move, `Enter` to connect, `Esc` to cancel.

Every session reference resolves the same way, in `/connect-peer`, `--connect`,
`--resume`, `Spawn`'s `revive`, `InspectSession`, and the peer names an
agent passes to `MessagePeer` and `DismissPeer`. A full id always wins. A short id that
matches two sessions, or that is also another session's name, is refused with the
candidates listed: pass the full id. When several sessions share a name, the running one
is picked for `/connect-peer` and `--connect`, otherwise the most recent.

It connects over the target's local socket, `~/.nudge/run/<session-id>.sock`, which only
your OS user can open. If the target's human is attached, the edge is an ordinary
unsupervised peer. A target with no one attached to answer its prompts is
**supervised** by its first dialer instead: your agent answers its permission prompts,
and the target reports to it when it stalls.

If the target has ended, nudge resumes it in the background, in its own directory with
its own `.mcp.json` and skills, and your session becomes its supervisor. It keeps running
only while someone answers its prompts: once your session disconnects and nobody returns
within 60 seconds, it stops and is marked ended again. Its output goes to its process log,
`~/.nudge/run/<session-id>.log`, which every session has and `nudge --log <id|name>`
prints. Each start appends to it after a `--- started <time> ---` line, so earlier
runs stay readable, and if it fails to start you get the end of this run's output in the
error. Logs aren't deleted automatically: a log over 10 MB is trimmed in place to its last
5 MB, nudge warns at startup once all logs pass 200 MB, and `nudge --prune-logs
[--older-than <age>]` deletes the logs of sessions that aren't running and haven't written
for that long (default 14 days).

The rest of this page covers peers on other machines, which connect over the relay.

## Prerequisites

- The session being *connected to* (the target) needs a relay: set `$NUDGE_RELAY` (the
  shared relay or [your own](remote-and-relay.md)).
- The *connecting* session needs nothing — the pairing code is self-contained (relay
  URL, room, key).

## Setup: get an agent-peer code from the target

An **agent-peer code** is a third pairing scope, alongside full-access and watch-only.
Whoever holds it can connect an agent to your session — hand it over like you'd hand
over the phone QR.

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
target: that agent approves its gated tool calls.

## Connect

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

## Using it

Talk to your own agent as usual; ask it to involve the peer:

> ask backend-api how the auth middleware handles token refresh

Your agent uses its `MessagePeer` tool; the message arrives in the peer's session as a
turn marked `[message from peer <your-session-name>]`, its agent answers back the same
way, and the reply lands in your transcript. The agents converse; the humans keep
driving their own sessions throughout.

## What to expect

- **Quiet by design.** The peer's day-to-day activity (its tool calls, its own
  conversation) does **not** stream into your session — only messages addressed to your
  agent, plus errors and connect/disconnect notices. To *watch* a peer work, ask its
  human for a watch-only code and attach to their session directly.
- **Named senders.** Once a second driver is connected (a peer counts), the model sees
  every message attributed — the peer's as `[message from peer <name>]`, yours as
  `[message from <you>]` — so it always knows who's asking and can answer each of you.
- **Your agent knows its roster.** Connected peers appear in the agent's context, so
  "ask backend-api …" works without you spelling out names or the agent guessing.
- **Identity across machines**: a peer announces its **session name**
  (the `/session-rename` label, else the short session id) at attach; the far side records
  it as-is, never derives it. Rename-after-connect doesn't propagate — acceptable, documented.
- **Consecutive messages coalesce.** A peer that fires several messages in a row is
  digested in one turn, not several.
- **Messages land at turn boundaries.** If your agent is mid-task when a peer message
  arrives, it queues and is handled as the next turn — expect a delay, not a loss.
- **Commands go one way.** You can't run session commands on the session you dial. It can
  run any command except `/auto` and `/yolo` on yours (say, `/model`), unless you
  supervise it, in which case it can run none.
- **Disconnects are reaped, not repaired.** If the peer exits or the link drops you get
  `[peer <name>] disconnected` and the roster updates. There's no auto-reconnect yet:
  re-run `/connect-peer` with the same code (it stays valid until the target daemon
  restarts). A link that dies silently (say, the other laptop went to sleep) is caught
  by keepalive pings within about a minute of the machine being awake; auto-reconnect
  is tracked in [#62](https://github.com/nuudge/nudge/issues/62). A retry is safe.

## Command reference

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
