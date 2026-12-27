# Security

nudge is secure by design: the transport is end-to-end encrypted, the tool surface makes
the model declare its intent before it acts, and edits are guarded so the agent can't
silently destroy your files. Everything is open source, and you can host every component
yourself.

## End-to-end encryption

Every frame is end-to-end encrypted (dryoc) before it leaves your device. Phone handoff and
cross-machine attach route through a **relay** — a publicly reachable box both devices dial
out to — but the relay is **ciphertext-blind**: it only ever forwards opaque bytes and could
not read your session if it tried. It keeps no transcript.

The pairing code carries the relay URL, a 128-bit rendezvous id, and the E2E key, all
inside the QR. A code stays valid until its session's host restarts. An unpaired device can
neither find nor decrypt your session, and neither can the relay. Treat the pairing code as
a secret — anyone you hand it to can join.

If you don't want to trust anyone else's box, [run your own relay](../deploy/README.md). It
binds loopback by default (`--listen` changes that), keeps no state, and sits outside the
encryption boundary — so even the machine you own never sees your plaintext.

What each way in grants: the local socket, `~/.nudge/run/<session-id>.sock`, opens only to
your OS user. A pairing code grants its scope — full access, watch-only, or agent peer (see
[Pairing scopes](#pairing-scopes)). The first agent to dial a session
with no one attached to answer its prompts becomes its supervisor and approves its tool
calls. And a `.mcp.json` in a parent directory can define stdio commands that run on your
machine when the server is loaded (see [MCP servers](mcp.md)).

## Pairing scopes

There are **three** pairing scopes, each code its own room and key — which code you hand
over decides what its holder can do:

| Scope | Grants | Hand it to |
| --- | --- | --- |
| **full-access** | see everything, drive, answer permission prompts | yourself (your phone), a trusted co-driver |
| **watch-only** | see everything; cannot drive, run commands, or answer prompts | a teammate who should observe, not steer |
| **agent-peer** | connect another nudge session's *agent* as a peer; if no one attached can answer prompts, that agent answers them | another human, for their session to `/connect-peer` — see [Peer agents](peers.md) |

The
scope is enforced by *which room the connection arrives through* — a code's rights can't be
upgraded by tampering with it.

## Supervision of unattended sessions

- **Permissions stay local while someone can answer them.** While you're attached, a
  peer never approves (or even sees) your tool prompts and can't end your session. A
  session with no one attached, like a headless
  `--daemon --peer`, is supervised by its first dialer, which approves its prompts —
  hand the code to people you trust accordingly.
- **Cross-machine supervision**: connecting to a session that has no
  one to answer its prompts makes you its supervisor, over the local socket or the relay.
  Start `nudge --daemon --peer` on a server and `/connect-peer <agent code>` from your
  laptop, and your session approves the daemon's tool calls. That gives supervised remote
  delegation without spawning children on another machine. The trust it requires is
  holding the agent pairing code.

## MCP config

A `.mcp.json` in a parent directory can define stdio commands, and they run on your
machine with your privileges when the server is loaded. Nothing runs at startup, but in
yolo mode the model can call `load_tool` on its own, so review `.mcp.json` files above the
directories you work in.

## The permission model

Shell-executing and file-mutating tools prompt before running; read-only tools auto-allow.
The [session mode](subagents.md#session-modes) decides what happens to a gated call:

| Tools | Normal | Auto | Yolo |
| --- | --- | --- | --- |
| `Read`, `Grep`, `Glob`, `TodoWrite`, `InspectSession`, `use_skill`, MCP tools marked `readOnlyHint`, server-side web search and fetch, `MessagePeer`, `RespondToPeer` | run | run | run |
| `Bash`, `Edit`, `CreateNew`, other MCP tools, `load_tool` | prompt | refused | run |
| `Spawn`, `DismissPeer` | prompt | run | run |

<p align="center">
  <img src="assets/tui_screen_shot_tool_approval.png" alt="the nudge TUI showing a tool approval prompt: the model's stated intent as the action label, the raw command it wants to run, and allow/deny options" width="800">
  <br>
  <em>A permission prompt: the model's stated intent as the label, the raw command it will run, and your allow/deny.</em>
</p>

- **`Bash` declares its intent.** Before running a command the model must state an *intent*
  ("count lines in all Rust files"), shown as the action label — while the permission prompt
  always shows the raw command. You approve what runs, not the label.
- **Permission prompts await a typed reply.** The agent literally `.await`s your decision. A
  denial cancels the rest of the tool batch and pauses for your next instruction, which
  rides back in the same turn — denial means "I want something different", not "retry".
- **Under multi-attach**, a permission prompt goes to every attached client and the first
  answer wins, so an approval clears everywhere.
- **Subagent escalation.** A parent supervising a subagent can approve routine calls itself,
  but anything destructive, irreversible, or off-task is escalated to *your* prompt. A
  subagent can never approve its own way around a human. See [Subagents](subagents.md).

## Safe-by-construction file tools

There is deliberately **no generic `Write` tool**. Tools partition by file-state
precondition:

- **`Edit`** requires an existing file.
- **`CreateNew`** requires a non-existing path.

There is no create-or-overwrite primitive, because wholesale-overwriting a file the model
hasn't read would let it silently destroy content.

**Read-before-write is enforced.** The agent tracks which files it has read and refuses to
`Edit` a file it hasn't seen (or that changed since), so an edit is always made against known
content.

## Reporting vulnerabilities

nudge handles end-to-end-encrypted sessions, so please report security issues **privately**
to the maintainer rather than in a public issue, to allow a fix before disclosure. See
[CONTRIBUTING.md](../CONTRIBUTING.md#reporting-bugs-and-security-issues).
