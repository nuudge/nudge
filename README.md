# nudge

**A coding agent you can connect to other agent sessions, drive from your phone, and share with your whole team.**

Scan a QR and your running session becomes a live controller in your pocket, over an
end-to-end-encrypted link that only ever sees ciphertext — approve an edit from the bus,
redirect it from the couch. Your laptop, your phone, and your teammate can all attach to the
*same* running agent at once: everyone sees the same stream, anyone can drive. And agents
attach too — spawn a supervised subagent, or paste one code and your agent is consulting a
colleague's agent on another machine. Switch on `/auto` and walk away: a supervising agent
approves the routine, corrects wrong turns, and sets the risky steps aside for you. It's
co-op mode for a coding agent — one that doesn't sleep, doesn't quit, and follows you home.

*(Want to run it right now? Jump to the [Quick start](#quick-start).)*

<p align="center">
  <video src="https://github.com/user-attachments/assets/17d6523d-d66f-4ec2-b3eb-6075815539a2" controls width="800"></video>
  <br>
  <em>A live session hands off to a phone: scan the QR, approve an edit from your pocket, reattach on the laptop.</em>
</p>

All of that is **one idea, not a pile of features: agent communications are symmetric.** There is
exactly one way to reach a nudge session — attach to it, observe what it does, send it
input — and it doesn't matter whether the thing attaching is your terminal, your phone, a
teammate, or another agent. Every capability below is that one connection pointed in a
different direction.

<table align="center">
  <tr>
    <td width="50%" align="center" valign="top">
      <img src="docs/assets/tui_screenshot_basic.png" alt="the nudge TUI overview: a header line above the conversation; a per-turn line shows token usage (input, output, cache read/write); tool calls render as collapsed action groups">
      <br>
      <em>On your laptop — the TUI: session and model in the header; per-turn token usage; collapsed tool-call groups.</em>
    </td>
    <td width="50%" align="center" valign="top">
      <img src="docs/assets/phone_basic.png" alt="the nudge Android app: waiting to attach before pairing, then attached and streaming the same live conversation as the terminal">
      <br>
      <em>On your phone — the same live session, streamed and driveable after a QR scan.</em>
    </td>
  </tr>
</table>

<p align="center"><em>One session, two clients — your laptop and your phone see the same stream, and either can drive.</em></p>

## Session modes

Pick a mode by where you'll be while your agent works:

- **Normal** (the default): you're watching, and you approve each risky call before it runs.
- **Auto** (`/auto`): you're stepping away. Execution goes to a supervised subagent and
  nothing waits on you.
- **Yolo** (`/yolo`): you're here and want speed. Your agent's own calls stop asking, and
  larger work goes to a supervised subagent.

A risky call is a shell command, a file write, an MCP action that isn't read-only, or
spawning or dismissing a subagent. A subagent's risky calls go to the agent that spawned
it, which can pass them up to you.

| | normal | auto | yolo |
|---|---|---|---|
| your agent's own risky calls | ask you | refused (except spawning and dismissing subagents); it delegates | run without asking |
| a subagent's risky calls | your agent decides; may pass them to you | your agent approves or denies; risky steps are skipped and listed for you | your agent decides; may pass them to you |
| prompts you see | every risky call, plus ones passed up | none | only ones passed up |
| use it when | you want to approve each step | you're away for a while | you're present and the prompts are friction |

### Auto mode, with a supervisor

Most agents' auto mode is a blanket yes: every tool call approved, judgment switched off.
nudge's `/auto` keeps the judgment and moves it. Your agent hands the work to a subagent and
decides each call it asks permission for, with your intent, the whole conversation, the
subagent's recent activity and your project's `AGENTS.md` in view:

- **Routine calls are approved**: edits, builds, tests, local git in the working directory.
- **Wrong turns are denied with a correction**, which becomes the subagent's next
  instruction.
- **Risky steps are skipped, not stalled**: pushes, history rewrites, deletions, writes
  outside the repo, installs. The final report lists them under **Needs you**.

You never come back to an agent frozen on a permission prompt, and your agent is told to set
aside anything irreversible for you. Under the hood it's the same one connection again:
supervision is your agent attached to its subagent, answering its permission prompts the way
you would from your phone. → [The case study that started it](https://blog.nuudge.workers.dev/i-didnt-build-an-auto-mode/)

### Yolo mode

`/yolo` is the explicit no-gates choice: your agent's own shell commands, file edits and MCP
actions run without asking. Its safety comes from delegation, which your agent is told to use
rather than forced to: it plans with you, does small fixes itself, and hands larger work to a
subagent whose risky calls it reviews, passing the scary ones up to you.

→ [How the modes work](docs/subagents.md#session-modes)

## One connection, every direction

Every arrow in this picture is the same operation — `attach`, whether the transport
underneath is an in-process channel, a Unix socket, or the encrypted relay:

```mermaid
graph LR
  T["your terminal"] -->|attach| ABr
  P["your phone (relay)"] -->|attach| ABr
  W["a teammate (watch-only)"] -->|attach| ABr
  subgraph A["your session"]
    ABr["broker"]
  end
  subgraph C["a subagent it spawned"]
    CBr["broker"]
  end
  subgraph R["a peer agent on another machine"]
    RBr["broker"]
  end
  A -.->|attach| CBr
  C -.->|attach| ABr
  A -.->|"attach (relay)"| RBr
  R -.->|"attach (relay)"| ABr
```

- **Phone control** — scan a QR, approve an edit from the bus. The same connection, over an
  E2E-encrypted relay that only ever sees ciphertext.
  → [Remote & relay](docs/remote-and-relay.md), [Mobile app](docs/mobile-app.md)
- **Multi-client co-op** — laptop, phone, and a teammate on one running agent; anyone drives,
  an approval clears everywhere, and the agent answers each of you by name. The same
  connection, N of them at once: events fan out to every client, input merges back.
  → [Remote & relay](docs/remote-and-relay.md)
- **Watch-mode** — hand someone a code to observe without driving. The same connection, with
  a pairing scope that can observe but not drive.
  → [Remote & relay](docs/remote-and-relay.md)
- **Supervised subagents** — spawn a worker; its parent reviews every tool call and escalates
  the scary ones to you (or, in [auto mode](#auto-mode-with-a-supervisor), sets them aside
  for your report). The same connection, pointed at a child, plus one pointing back —
  supervision rides *observe*, conversation rides *drive*.
  → [Subagents](docs/subagents.md)
- **Peer agents across machines** — paste one code; your agent consults a colleague's agent
  about the codebase it actually knows. The same connection, on the phone's relay transport
  with the return edge offered — both directions over one socket.
  → [Peer agents](docs/peers.md)

The design test behind all of it: if you can't tell whether a human or an agent is on the
other end of a connection — and nothing behaves differently — the design is right. The full
write-up is [Symmetric agent communications](docs/symmetric-communication.md); the story of how it
emerged from a bug is
[on the blog](https://blog.nuudge.workers.dev/an-agent-is-just-another-client/).

## Symmetry has a boundary

One protocol for everyone doesn't mean everyone can do everything. Every client announces an
identity when it attaches, and its capabilities come from the pairing scope you handed out —
full-access, watch-only, or agent-peer — never from what the client claims. A peer agent
never sees your permission prompts, let alone answers them: every tool call is gated by its
own session's human. For the same reason only you can switch on auto or yolo mode; a
connected peer agent can't. The whole transport is end-to-end encrypted and the relay is
ciphertext-blind. And the file tools make the dangerous thing unrepresentable: no generic
`Write` tool (only `Edit` and `CreateNew`), read-before-edit enforced, and `Bash` declares
its *intent* next to the raw command you approve. → [Security](docs/security.md)

## A from-scratch agent underneath

The thing all those clients attach to is a coding agent written in Rust from scratch — no
agent SDK, no framework, no abstraction tax, just the raw LLM API over HTTP. Every moving
part is out in the open: the loop, the tool-use protocol, prompt-cache economics, session
persistence, permission gating. No 50-layer call stack to trace at 2am; just readable code,
easy to see when and where it decides to `rm -rf` your weekend.

It keeps the key numbers upfront — token consumption on every turn (input, output, cache
read, cache write), the session and model in the header, and the directory, git branch and
context use on a session card a keypress away; thinking is shown (truncated) and expandable.
It speaks MCP and packages reusable expertise as
skills. → [Terminal agent](docs/terminal-agent.md), [MCP servers](docs/mcp.md),
[Skills](docs/skills.md)

It can also search the web for current information (release versions, docs, advisories)
through Anthropic's server-side web search tool (`web_search_20260318`). Anthropic bills it
at about $10 per 1,000 searches plus the result tokens, capped at 5 searches per request.
Searches run inside the API call, so no permission prompt gates them. Set
`NUDGE_WEB_SEARCH=off` to disable it (this also disables web fetch).

It can then read a whole page or PDF with Anthropic's server-side web fetch tool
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

## Quick start

Requires an Anthropic API key.

Install with Homebrew (macOS on Apple Silicon, Linux x86-64) and run:

```bash
brew install nuudge/tap/nudge      # if brew says "untrusted tap": brew trust nuudge/tap
nudge      # first run creates ~/.nudge/config.env — add your ANTHROPIC_API_KEY there
```

Use the full `nuudge/tap/nudge` name — a bare `brew install nudge` resolves to an
unrelated cask.

All per-user state lives in `~/.nudge`; set `NUDGE_HOME` to an absolute path for a separate
instance (see [Getting started](docs/getting-started.md#a-separate-nudge-home)).

Or install straight from git (requires Rust, edition 2024, via [rustup](https://rustup.rs)):

```bash
cargo install --git https://github.com/nuudge/nudge nudge
```

Or build from a clone:

```bash
git clone https://github.com/nuudge/nudge.git && cd nudge
cargo run
```

Prebuilt builds are on the [releases page](https://github.com/nuudge/nudge/releases). Full
install matrix, API-key configuration, the relay, and the Android app are in
**[Getting started](docs/getting-started.md)**.

## Components

nudge has three main components and one communication protocol — three different ways to reach
the same running session. The terminal agent is a self-contained tool on its own; you can also
opt into the other components to extend nudge's capabilities. I have some interesting case
studies that showcase what I did with nudge and demonstrate the power of a single communication
protocol — see [The build log](#the-build-log).

- **[Terminal agent](docs/terminal-agent.md)** — the core Rust binary: the agentic loop, the
  built-in tool surface, an MCP client, subagent orchestration, and a
  [ratatui](https://ratatui.rs) TUI.
- **[Remote control & relay](docs/remote-and-relay.md)** — a session can run headless behind
  a daemon and be reached from elsewhere over an end-to-end-encrypted, ciphertext-blind
  relay; pairing is a single QR scan.
- **[Mobile app (Android)](docs/mobile-app.md)** — a native Kotlin + Jetpack Compose client
  that turns your phone into a live front-end for a running session.

## The build log

nudge is built in public; the design story reads best in order:

1. [I made a coding agent you can drive from my phone](https://blog.nuudge.workers.dev/drive-a-coding-agent-from-your-phone/)
   — decoupling the loop from the terminal, and the encrypted relay that fell out.
2. [An agent is just another client](https://blog.nuudge.workers.dev/an-agent-is-just-another-client/)
   — the symmetric-communication idea, and the bug that forced it.
3. [I didn't build an auto mode — I used a supervisor instead](https://blog.nuudge.workers.dev/i-didnt-build-an-auto-mode/)
   — case study: a subagent under agent supervision through a risky history-rewriting
   refactor; the experiment that became `/auto`.
4. [My Mac taught my new Linux box my dev setup](https://blog.nuudge.workers.dev/my-mac-taught-my-new-linux-box/)
   — case study: two peer agents porting a dev environment across machines and operating systems.

The canonical design doc is
[Symmetric agent communications](docs/symmetric-communication.md); the internals are in
[Architecture](ARCHITECTURE.md).

## Documentation

- **[Getting started](docs/getting-started.md)** — install and configure the agent.
- **[Terminal agent](docs/terminal-agent.md)** — CLI, TUI controls, slash commands, the
  greeting page and resume.
- **[Sessions: catalog and search](docs/sessions.md)** — where sessions are stored, what the
  catalog lists, and how search matches.
- **[Remote control & relay](docs/remote-and-relay.md)** — detach, phone handoff, co-op,
  self-hosting a relay.
- **[Mobile app](docs/mobile-app.md)** — the Android client.
- **[Subagents](docs/subagents.md)** — spawn, supervise, converse, auto mode, and the design
  behind them.
- **[Peer agents](docs/peers.md)** — connect two sessions' agents across machines.
- **[MCP servers](docs/mcp.md)** — connect external Model Context Protocol servers.
- **[Skills](docs/skills.md)** — package reusable expertise.
- **[Security](docs/security.md)** — encryption, the permission model, safe file tools.
- **[Roadmap](docs/roadmap.md)** — what's not supported yet and what's coming.
- **[Architecture](ARCHITECTURE.md)** — the internals (developer-facing).
- **[Contributing](CONTRIBUTING.md)** — toolchain, checks, and the PR workflow.

The full docs index lives in [`docs/`](docs/README.md).

## Status

Under active development — interfaces and on-disk formats change without notice or apology.
The terminal agent, remote control, and Android app all cover their core flows; expect sharp
edges. Open an issue and it might get fixed by the very thing that caused it.

## License

[MIT](LICENSE) © 2026 Hongtao Yang
