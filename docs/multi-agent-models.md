# Multi-agent models: open questions

**These are the maintainer's design notes, not a user guide.** To *use* the multi-agent
features, read [Subagents](subagents.md) and [Peer agents](peers.md);
[Subagent or peer?](peers.md#subagent-or-peer) compares the two models. This page holds
the questions about them that are still open, with the context each one needs.

## Context

**Model 1 — subagents.** A main agent spawns a child and delegates a task. The parent
supervises: approves the child's tool calls, steers its decisions, escalates to the human
when it can't judge. This is a *strict supervision tree*. The human does not interact with
the child directly — a subagent's whole value is that you buy its conclusion without buying
its context, and the mediation is the contract, not a limitation.

**Model 2 — true peers.** Two sessions started independently — say, in two different
repos — connected laterally because their work is related. Neither supervises the other;
both can talk; each is driven (and gated) by its own human. The exception is a peer with no
one to answer its prompts, such as a headless `--daemon` or an ended session resumed in the
background: the first session to connect supervises it, as a parent would a child.

In the code, this distinction is the `supervised: bool` on every peer edge
(`core/peer.rs`). Spawning sets it. On a dialed edge the *target* grants it, and only when
no attached controller can answer its permission prompts. A dialer can't claim it.

**Supervision is separate from communication.** The **supervision relation** (who
supervises whom) carries authority: steering, dismissal, escalation. The **communication
graph** (who holds an edge to whom) was never a tree — mutual attach is already a 2-cycle,
multi-client attach already a fan — and cycles in it are harmless chatter loops, managed by
identity-aware routing at the broker.

## Open questions

1. **Should humans get subagent lifecycle verbs at all?** `/spawn <task>` and `/dismiss
   <peer>` are model-1 operations with no attribution problem (they're not speech), but a
   human-initiated spawn writes no tool_result, so the *agent* wouldn't know its own child
   exists. (The candidate fix shipped for other reasons: the peer roster now rides the
   per-turn context as a trailing system block.) Deferred, not decided.
2. **May a human ever attach directly to a subagent?** The machinery nearly allows it (a
   child has a broker; pairing to it is conceivable). It would break the mediation contract
   and invite micromanaging the thing you delegated — but it might be the honest answer for
   debugging ("wtf did that subagent just do"). The `Ctrl-P` activity panels and the
   `InspectSession` tool already answer much of that without attaching.
3. **What does "buying context" mean mechanically for peers?** Consulting via
   `MessagePeer` is conversation; is that enough, or do peers eventually need a richer
   exchange (transcript excerpts, file-state summaries, capability discovery across the
   edge)? Nothing designed yet.
4. **Supervision cycles among headless sessions.** Supervision is granted, not only created
   by spawning, so sessions with no human in them could supervise each other in a ring
   (A supervises B, B supervises C, C supervises A), approving each other's tool calls
   with no human in the loop. Only one edge per session pair is kept (PR [#112](https://github.com/nuudge/nudge/pull/112)), which rules
   out a two-session cycle; longer rings are possible if every member is headless. Should
   the broker refuse a grant that would close a cycle?
5. **Peer-edge policy.** Model-2 edges carry `UserMessage` both ways between autonomous
   agents. Consecutive same-sender messages now coalesce into one turn, and the MessagePeer
   prompt teaches batching — but nothing *enforces* a budget; two agents can still ping-pong
   indefinitely. Do edges need broker-level throttles?

## Related

- [Symmetric communication](symmetric-communication.md) — the substrate both models share.
- [#44](https://github.com/nuudge/nudge/issues/44) — human peer verbs, runtime and
  cross-machine peer edges (question 1).
