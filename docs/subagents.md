# Subagents

Ask the agent to spawn a subagent and it delegates: the child is a full peer agent with
its own session, working the task in parallel while the parent (and you) watch its activity
stream. There is no special subagent runtime — a child agent attaches to its parent the
exact same way as any other client (a TUI, the Android app). Same handshake, same wire. The
entire multi-agent story is one tiny protocol.

Subagents are one of nudge's two multi-agent models: a subagent is *spawned and
supervised* — you buy its conclusion, not its context. The other model is a **peer**: an
agent in someone else's independently-run session, laterally connected with
`/connect-peer` — you buy its context, not its conclusion. This page covers subagents; see
[Peer agents](peers.md) for peers, and [multi-agent models](multi-agent-models.md) for the
design behind both. `/peers` lists both kinds.

## How it works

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
  its full activity in a side panel, one per child: the focused one fills the column and
  the others shrink to their latest line (`Tab` cycles focus, `PgUp` `PgDn` or `Alt-↑`
  `Alt-↓` scroll, `Esc` closes; in vim mode `Tab` and `Esc` act from normal mode); on a
  terminal under 100 columns the focused panel covers the conversation instead. A
  child's check-ins show in its panel, highlighted; errors, disconnects, escalations to
  you and the child's reports stay in the conversation. A panel goes away when its child
  is dismissed or disconnects, and comes back with the child's last 300 lines of activity,
  read from its own transcript, when it is revived — after a restart of your session too.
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
- **They converse** — either side can message the other (`MessagePeer`); a message arrives
  as the peer's next instruction, so you can have the parent redirect the child mid-task,
  or the child ask its parent a clarifying question.
- **It reports and retires** — the child messages its result back when done (or when
  blocked); the parent can then keep it around for follow-ups or dismiss it (`DismissPeer`,
  also gated). Dismissal lets go of the child: with no one left to answer its prompts, its
  process exits about a minute later. Its transcript persists.

The economics are the point: the child burns its own context reading files and running
commands, and the parent's transcript records only the spawn, compact supervision verdicts,
and the final report — you get parallel work without paying twice for the same context.

## Reviving a child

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

To see what an ended or dismissed child did, the agent's `InspectSession` tool reads its
transcript (`inspect`) and its process log (`log`). See [Sessions](sessions.md).

## In practice

Beyond parallelism, spawning a subagent is the way to get **hands-off autonomy without
turning off the safety rail**. When you delegate a task, the child's gated tool calls check
in with the *parent*, not with you — and the parent clears the routine ones from its own
context, only escalating the genuinely dangerous ones to your prompt. You approve the plan
once (the spawn); the parent handles the stream of approvals that would otherwise land on
you.

### Autonomous loops (e.g. polling an endpoint)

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
the README. This section covers how they work.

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

## The design: an agent is just another client

There is no special subagent machinery under the hood — no spawn runtime, no side-band
message bus, no privileged parent object. The whole feature rests on one bet:

> Whatever is on the other end of a connection — a human at a terminal, a phone over the
> relay, or another agent — should be **indistinguishable** to the agent loop. If you
> cannot tell which it is, and it doesn't change how anything behaves, the design is right.

Everything above falls out of four consequences of that bet:

- **One mechanism, every party.** Reaching an agent is always the same operation: attach to
  its session, announce who you are, receive the event stream, send input back. A subagent
  attaches to its parent *exactly* the way your phone does — same handshake, same identity,
  same protocol — which is why humans and agents can share one session with every message
  attributed to its sender.
- **Connections compose; channels don't multiply.** Watching, driving, supervising,
  conversing, spawning — each is a composition of the two primitive half-channels every
  connection already has (*observe* the event stream, *drive* the input). Watch-mode isn't a
  mode, it's a second attach. A subagent's message to its parent isn't a new pathway — it
  lands on the same input as your keyboard.
- **Bidirectional means two connections, not a special duplex.** Spawning a child mutually
  attaches: the parent holds an ordinary connection to the child (watch it, steer it), and
  the child holds one back (report, ask questions). Two one-way edges — there is no
  "parent/child channel" type anywhere in the code.
- **Roles are emergent, not typed.** Parent and child run the same loop, the same tools,
  the same code paths. What makes the child a *subagent* is only the direction of creation
  (who spawned whom — which is what grants supervision and dismissal rights) and the role
  prompt it runs under. Swap the prompt and the same machinery is a peer, a reviewer, a
  pair-programmer.

The payoff for the discipline: capabilities compose for free. Because a peer is just a
client, agents on *different machines* need no new design — the same attach over the
encrypted relay (the thing your phone already uses) carries agent-to-agent edges across
the network, as [`/connect-peer`](peers.md). That one small protocol is the entire
multi-agent story.

## Further reading

- The full design write-up, including the five principles and the build order, lives in
  [Symmetric communication](symmetric-communication.md).
- The story of how this design emerged from a bug is in the blog post
  [*An agent is just another client*](https://blog.nuudge.workers.dev/an-agent-is-just-another-client/).
