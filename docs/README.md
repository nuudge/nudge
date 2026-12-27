# nudge documentation

Everything beyond the [project README](../README.md). Read **Start here** in order, then
pick up whichever feature you need.

## Start here

- **[Getting started](getting-started.md)** — install the agent (Homebrew, from source,
  `cargo install`, or a prebuilt binary), configure your API key, and run your first session.
- **[Terminal agent](terminal-agent.md)** — the core binary: CLI flags, TUI controls,
  slash commands, the header (session and model), the session card (directory, branch,
  context use), per-turn token display, thinking modes, web search and fetch, the greeting
  page, and sessions and resuming.
- **[Sessions: catalog and search](sessions.md)** — where sessions are stored, what the
  catalog lists in each view, and how search matches metadata and transcripts.

## Features

- **[Remote control & relay](remote-and-relay.md)** — detach a session, hand it off to
  your phone, run multi-client co-op, and use the shared relay or host your own.
- **[Mobile app (Android)](mobile-app.md)** — turn your phone into a live front-end:
  features, install (prebuilt APK or build from source), and pairing.
- **[Subagents](subagents.md)** — spawn, supervise, converse with, and dismiss child
  agents, and the symmetric-communication design they fall out of.
- **[Peer agents](peers.md)** — connect your agent to a colleague's agent on another
  machine: setup, `/connect-peer`, and what to expect.
- **[MCP servers](mcp.md)** — connect external Model Context Protocol servers: the
  lazy loading, `/mcp` commands, and the full `.mcp.json` config reference.
- **[Skills](skills.md)** — package reusable expertise as loadable folders.

## Concepts

- **[Security](security.md)** — end-to-end encryption, the ciphertext-blind relay, the
  permission model, and the tool-design choices that keep edits safe.
- **[Symmetric agent communications](symmetric-communication.md)** — the design philosophy behind
  remote control, multi-client co-op, and multi-agent: a human, a phone, and an agent are
  the same client.

## Developers

- **[Architecture](../ARCHITECTURE.md)** — the layered module design, the session
  host/broker runtime, and selected design decisions (developer-facing).
- **[Multi-agent models](multi-agent-models.md)** — the maintainer's design notes on
  subagents vs. peers: decisions, reasoning, and open questions (developer-facing).
- **[Contributing](../CONTRIBUTING.md)** — toolchain, local checks, and the PR workflow.
- **[Deploying the relay](../deploy/README.md)** — stand up your own public relay box
  with TLS.

**[Roadmap](roadmap.md)** — what's deliberately not supported yet and what's coming,
with links to the tracking issues.
