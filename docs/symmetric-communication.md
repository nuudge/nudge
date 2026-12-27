# Symmetric agent communications

The design philosophy behind nudge's remote control, multi-client co-op, and subagents:
a human, a phone, and an agent all reach a session the same way. Where the
[Multi-agent](multi-agent.md) doc covers *what the feature does* and
[Architecture](../ARCHITECTURE.md) covers *how the code is laid out*, this doc explains the
single idea all of it falls out of — and why the same small protocol that lets you drive an
agent from your phone is also the entire multi-agent story.

## The thesis

There should be exactly **one** way to talk to an agent, and it should not matter whether a
human or another agent is on the other end.

A human at a terminal, a phone over the relay, and another agent driving a sub-task all
reach an agent through the *same* mechanism, over the *same* transports, with the *same*
protocol. Get that right and subagents, multi-client collaboration, remote control, and
watch-mode stop being four features and become one.

## Five principles

Everything below is downstream of these, in priority order.

1. **An agent is just another client.** Whatever is on the other end of a connection —
   human, phone, or peer agent — is indistinguishable to the agent loop. It emits the same
   events and accepts input over the same channel. Roles like *parent/child*,
   *supervisor/worker*, or *human/agent* are **emergent** from the direction of a connection
   and the system prompt an agent runs under — never encoded in a type or a branch. There is
   no `if peer { … } else { … }`.
2. **One mechanism, every transport.** Reaching an agent is always `attach → Controller`,
   whether the transport is an in-process channel, a Unix socket, or an encrypted relay
   websocket. Local vs. remote is a transport substitution, not a separate code path.
3. **Compose primitives; don't add channels.** Every capability — watching, driving,
   supervising, discussing, spawning, remote control — is a composition of two primitive
   half-channels (**observe** and **drive**) over uniform connections. When a new capability
   comes up, the question is "which composition of the existing primitives is this?" — not
   "what new channel do we add?"
4. **Bidirectional by construction, not by feature.** A single *relationship* is one-way:
   A drives and observes B. Two-way collaboration is *two directed edges*, not a merged
   channel with blended semantics. Symmetry between two agents means each holds an edge to
   the other — nothing more. The two edges of a mutual pair *may share one transport
   connection* (a duplex socket carrying direction-tagged frames — the duplex peer
   transport): that is bundling, not a third kind of relationship. Each direction keeps its
   own drive/observe halves, its own profile, and its own replay cursor.
5. **The symmetry test.** If you cannot tell whether a human or an agent is on the other end
   of a connection, and it does not change how you behave, the design is right.

## One mechanism: `attach → Controller`

A `SessionHost` owns the agent loop and a **broker**; the loop's channels terminate at the
broker, not at any front-end, so clients attach and detach without ending the session.
Reaching a session goes through one trait:

```rust
trait SessionHandle {
    async fn attach(&self, who: ClientIdentity) -> Option<Controller>;
}
```

implemented by the Unix-socket clients (`SocketClient`, and `OwnerHandle` for the
session's owner), the relay websocket client (`RelayClient`), and the TUI's `Link`, which
wraps one of the three. `SessionHost` and its `BrokerHandle` implement it in-process too,
but only tests use that: the TUI always attaches over a socket to a host the spawner
starts. Every one returns the same `Controller`:

```rust
struct Controller {
    events: Receiver<ControllerEvent>,  // what the agent emits  (observe)
    ui_tx:  Sender<UiEvent>,            // what you send it       (drive)
}
```

The TUI is generic over `SessionHandle` and literally cannot tell which transport it got —
local versus remote is a transport swap, not a code path. The `ControllerEvent` / `UiEvent`
pair *is* the serializable wire protocol that crosses the socket and the relay, so the
Rust terminal and the Kotlin phone app speak the exact same events (pinned by byte-for-byte
serialization tests).

## Every relationship is an attach

Each agent is simultaneously a **server** (a broker others attach to) and a **client** (it
attaches to peers). A relationship is a directed edge, and an edge *is* one `attach`. All
three connections below are the identical operation:

```mermaid
graph TD
  H["human front-end<br/>(TUI / phone)"]
  subgraph A["agent A"]
    ABr["broker"]
  end
  subgraph B["agent B"]
    BBr["broker"]
  end
  H -->|"attach → Controller"| ABr
  A -. "attach → Controller" .-> BBr
  B -. "attach → Controller" .-> ABr
```

- `H → A`: a human drives A.
- `A → B`: A drives and observes B — A is a client of B.
- `B → A`: B drives and observes A — B is a client of A.

Two agents collaborating as equals is just both dotted edges existing at once. There is no
duplex relationship type — only two ordinary client attachments pointing opposite ways,
which may share one transport connection. Spawning
a child *is* this: create an agent, then mutually attach.

## Two half-channels: supervision vs. conversation

Every `Controller` carries the same two half-channels, and they cleanly separate the two
things one agent does with another:

| Half-channel | Direction | Carries | Purpose |
| --- | --- | --- | --- |
| **observe** (`ControllerEvent`) | peer → me | `AssistantText`, `ToolUseStart`, `ToolResult`, `PermissionRequest` | **supervision** — watch the peer work; answer its permission check-ins |
| **drive** (`UiEvent`) | me → peer | `UserMessage`, `Command`, `PermissionResponse` | **conversation & control** — send instructions/replies; slash-commands; return verdicts |

This split is why discussion "just works." When B wants to *address* A, it sends a
`UserMessage` up A's drive channel — the exact path a human's message takes. That already
folds into the agent's context **and** triggers a turn, so no special "fold the peer's words
into my transcript and wake me up" machinery is needed; it's the human input path, reused
unchanged. Supervision stays on the observe channel and never entangles with it. A's
broker tags the message with B's role relative to A (supervisor, supervised or peer), which
the TUI uses only to color the sender.

Control is symmetric the same way. A `/…` line rides the drive channel as
`Command { line }` and is parsed **server-side** — so a phone, an `--attach` TUI, and a peer
agent all reach every command by sending the line they typed, with no per-front-end grammar.
What each client can *render* (a model picker, the MCP catalog) comes back on the observe
channel as `Capabilities`, seeded into the replay buffer so menus are built from the daemon's
own data, not a compiled-in copy.

## Identity at the boundary, not in the loop

The `ClientKind` announced at attach is not a branch inside the agent loop — principle 1
holds, there is still no `if peer` in the loop. It is a **routing and authority policy at the
broker boundary**: the broker withholds supervision chatter (`Notice`) from agent-kind
controllers, which is what lets an agent narrate a peer's activity to its own front-end
without that narration amplifying back around a mutual attach — no special-casing in the
supervision path is needed. The same boundary holds each client's rights, as a
`ClientProfile` (`core/profile.rs`) assigned by provenance — the room or socket a client
arrived through, or who spawned whom — and never claimed: a client's announced identity
carries attribution only. The profile gates `Quit` (it ends the session, so only a human
client may send it), driving, slash-commands (`CommandScope`), and `/auto` and `/yolo`,
which pre-approve tool calls and so also need the right to answer permissions. The policy
table stays minimal — only the verbs that exist today — and lives in exactly one place.


## The handshake

Attach is a symmetric identity exchange, applied to **every** client — human or agent — so
the two remain the same protocol, not two that merely look alike. Each client announces
itself as it attaches:

```rust
Attach { after_seq, who: ClientIdentity { kind, name, session_id, task }, reverse_offer }
```

`kind` is `Human` or `Agent`. A spawned agent carries its `session_id` and the `task` it was
assigned; a human just carries a name. The broker records it and stamps every turn with who
sent it, which is what turns an opaque "peer 0" into a named collaborator and lets a shared
session attribute every message to its sender. Because it's the *same* frame for both, the
human path and the agent path stay one protocol. `reverse_offer` asks for the return edge
of a peer pair on the same connection; ordinary clients leave it off.

## What this unifies

Because a peer is only a client, capabilities that would otherwise each be a bespoke
subsystem collapse into compositions of the primitives above:

- **Remote control** — a human driving a headless session from a phone or another machine is
  `attach` over the relay transport instead of the local socket.
- **Multi-client co-op** — several clients on one session is just the broker fanning events
  to N controllers and merging their input. A permission prompt goes to everyone attached and
  the first answer wins, so an approval clears everywhere.
- **Watch-mode** — a human observing while a peer drives is not a mode; it's a second attach
  (shipped as the watch-only pairing scope: same code mechanism, a profile that observes but
  cannot drive).
- **Subagents** — spawn is *create an agent + mutually attach*. Supervision rides the observe
  channel; conversation rides the drive channel; roles follow from who spawned whom.
- **Cross-machine multi-agent** — an agent driving another agent across the network is the
  same operation with the relay transport, exactly the encrypted path your phone already
  uses. Shipped: `/connect-peer` dials an agent-scoped pairing and both directed edges of
  the pair ride one duplex socket — see [Peer agents](multi-agent.md#peers) for the user-facing guide.

## Why it matters

Most agent stacks treat sub-agents as a bespoke construct: a spawn API, a privileged parent,
a side-band message bus. Then remote control is another bespoke construct, human-in-the-loop
another, multi-agent another — every mode its own subsystem.

nudge takes the opposite bet: define *one* way to talk to an agent, make humans and agents
equal citizens of it, and let every richer behavior emerge as a composition of the same two
primitives over the same uniform connections. If the symmetry test holds — you genuinely
cannot tell, and need not care, whether a human or an agent is on the other end — then the
same small protocol that drives an agent from your phone also drives an agent from another
agent across the world, and the second subsystem never gets written.

---

*The story of how this design emerged from a bug is in the blog post
[An agent is just another client](https://blog.nuudge.workers.dev/an-agent-is-just-another-client/).
For the runtime that implements it, see [Architecture](../ARCHITECTURE.md); for the
subagent feature it powers, see [Subagents](multi-agent.md#subagents).*
