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
conversation and session log (it shows up in `nudge --list` and the `/connect-peer`
picker, live while it runs). It runs in the same directory under a role prompt that
tells it who spawned it and that its one obligation is to deliver its result back. The
only differences from a normal session are that its parent supervises it and that it
cannot spawn subagents of its own. It follows the project's `AGENTS.md`, with one
adjustment: wherever those instructions say to ask the user, it asks its parent instead.

While the child works:

- **You watch** — its activity streams into your TUI as `[peer ab12cd34]` notices, named
  by its short session id until it's renamed.
- **The parent supervises** — the child's gated tool calls (shell, file writes) check in
  with the parent, which decides each one *with its full conversation as context*: routine
  calls are approved, wrong turns are **denied with a corrective instruction** the child
  picks up as its next input, and anything the parent can't judge — destructive,
  irreversible, off-task — is **escalated to your permission prompt**, named (`peer ab12cd34
  — rm -rf …`), exactly like the parent's own gated calls. The parent cannot approve a
  spawn's way around you: escalations and spawns always terminate at a human. If the
  parent fails to reach a verdict at all (an API error, or no answer after a retry), the
  call is escalated to you too, with the reason — never silently denied. (In
  [auto mode](#auto-mode) these become skip-and-report instead, so nothing waits on you.)
- **They converse** — either side can message the other (`MessagePeer`); a message arrives
  as the peer's next instruction, so you can have the parent redirect the child mid-task,
  or the child ask its parent a clarifying question.
- **It reports and retires** — the child messages its result back when done (or when
  blocked); the parent can then keep it around for follow-ups or dismiss it (`DismissPeer`,
  also gated). Dismissal lets go of the child: with no one left to answer its prompts, its
  process exits about a minute later. Its session log persists.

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
- **Later**, the child has ended; reviving starts it again in the background from its
  session log, up to its last completed turn, and the parent supervises it.
- **If someone else answers its prompts** (you `--attach`ed to it, `--resume`d it, or
  another agent supervises it), revive fails with an "already taken" error that points at
  `/connect-peer`.

However a child is started — spawned, revived, `--resume`d or reached with
`/connect-peer` — it runs under its subagent role and cannot spawn, because its session
records which session spawned it.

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

A session is in one of three modes. Pick by where you'll be while the agent works:

- **Normal** (the default): you're watching and want to approve each risky step. Every
  gated call (shell commands, file writes, spawning or dismissing a subagent) waits for
  your `y`.
- **Auto** (`/auto`): you're stepping away. The agent delegates all execution to a
  supervised subagent and nothing waits on you; risky steps are set aside for you.
- **Yolo** (`/yolo`): you're here and want speed. The agent's own calls stop asking, and it
  delegates larger work to a supervised subagent that can still escalate to you.

| | normal | auto | yolo |
|---|---|---|---|
| your agent's own gated calls | ask you | refused; it delegates | run without asking |
| subagent check-ins | parent decides; may escalate to you | parent approves or denies; risky steps skipped and reported | parent decides; may escalate to you |
| prompts you see | every gated call, plus escalations | none | escalations only |
| use it when | you want to approve each step | you're away for a while | you're present and the prompts are friction |

`/auto` and `/yolo` each switch their mode on, or back to normal when it's already on, so
the two are never on together. The mode survives `--resume`, which restores it and says
so, and shows as an **AUTO** or red **YOLO** badge in the terminal and phone headers. Only a
client that may answer permission prompts can change it: not a supervising parent, and not
a peer agent connected with `/connect-peer`. Both modes need a session that can spawn
subagents. Subagents never inherit a mode: their gated calls always check in with their
parent, and they follow the project's `AGENTS.md` just as the main agent does.

### Auto mode

Other agents' auto mode is a global auto-accept that approves every tool call. nudge's
`/auto` keeps judgment switched on by making delegation the default, so you come back to
finished work rather than an agent stalled on a prompt. The agent still answers
conversation and questions itself (it can read and search the code), but anything that
changes files or runs commands goes to a subagent it supervises. It keeps that one subagent
for the whole session and dismisses it only when you ask. The supervisor knows your
intent, the conversation, the child's activity and `AGENTS.md`, and it decides every
check-in itself:

- **approve** — calls that serve the task within the working directory: edits, builds,
  tests, local git operations;
- **deny with a correction** — wrong turns; the correction is the child's next instruction;
- **deny with "skip it and report it"** — risky steps such as deletions, `git push` and
  history rewrites, writes outside the directory, package installs, and network access the
  task doesn't call for. The child carries on with the rest, and the final report ends with
  a **Needs you** list of everything skipped.

There is no escalation to your prompt: a check-in the supervisor fails to decide is skipped
and reported the same way, spawning and dismissing need no approval, and the main agent's
own shell and file-writing tools are refused with a reminder to delegate. Nothing
irreversible happens without you; you read about it in the report and do it yourself.

### Yolo mode

`/yolo` turns off permission prompts for your agent's own tool calls, including spawning
and dismissing subagents. Executing work without gates is riskier than having it
supervised, so the safety moves into delegation: the agent does research, code survey,
planning and small fixes itself, and hands multi-file or long-running work to a subagent
whose check-ins and result it reviews, escalating destructive or off-task calls to you.
Its own destructive or hard-to-reverse actions still need your say-so: it asks in the
conversation first.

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
encrypted relay (the thing your phone already uses) will carry agent-to-agent edges across
the network. That one small protocol is the entire multi-agent story.

## Further reading

- The full design write-up, including the five principles and the build order, lives in
  [Symmetric communication](symmetric-communication.md).
- The story of how this design emerged from a bug is in the blog post
  [*An agent is just another client*](../blog_posts/an-agent-is-just-another-client.refined.md).
