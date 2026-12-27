# Remote control & relay

The agent loop is decoupled from the UI, so a session outlives any front-end. You can
detach it, reattach from another terminal, hand it off to your phone, or have several
clients drive it at once — all over an end-to-end-encrypted link that only ever sees
ciphertext.

<p align="center">
  <img src="assets/tui_handoff.png" alt="the nudge TUI pair screen after /background: a QR code encoding the relay URL, rendezvous id, and end-to-end key, plus the pairing code to scan or paste" width="800">
  <br>
  <em>After <code>/background</code>: the pair screen shows a QR (and pairing code) to hand the live session to a phone (or another TUI of your teammate).</em>
</p>

## Detaching a session

The session outlives its front-end. Inside the TUI, `/background` (alias `/bg`) detaches it
— the agent keeps running and buffering output — and pressing `Enter` reattaches, replaying
the full history.

You can also start a session with no TUI at all: `nudge --daemon` hosts it headless over
the relay, so it needs `NUDGE_RELAY`; `nudge --daemon --local` serves only this machine. For
now a backgrounded or daemon session lives only as long as its launching process —
surviving a closed terminal is planned (see the [Roadmap](roadmap.md)). Subagents, and ended
sessions that `/connect-peer` resumes in the background, are different: they run under the
spawner and exit 60 seconds after the last client that can answer their prompts leaves. See
[Subagents](subagents.md#reviving-a-child).

## Phone handoff

When `NUDGE_RELAY` is set, `/background` dials the relay and shows a pairing QR. Scan it
with the [Android app](mobile-app.md) (or paste the code into `nudge --attach <code>`) to
drive the *live* session from your phone or another machine. Approve an edit
from the bus or review a stack trace at dinner — the permission prompt finds you wherever
you're attached. If no relay is configured, `/background` still pauses the session — it just
shows no QR.

The pairing code (a 128-bit rendezvous secret carried inside the QR) is the whole key to
the session: anyone you hand it to can join, and no one else — not even the relay — can
find or decrypt it. See [Security](security.md).

## Pairing scopes

There are **three** pairing scopes, each code its own room and key — which code you hand
over decides what its holder can do:

| Scope | Grants | Hand it to |
| --- | --- | --- |
| **full-access** | see everything, drive, answer permission prompts | yourself (your phone), a trusted co-driver |
| **watch-only** | see everything; cannot drive, run commands, or answer prompts | a teammate who should observe, not steer |
| **agent-peer** | connect another nudge session's *agent* as a peer; if no one attached can answer prompts, that agent answers them | another human, for their session to `/connect-peer` — see [Peer agents](peers.md) |

On the `/background` pair screen, press `w` to cycle which code is shown. Headless, `nudge
--daemon` prints the full-access code; add `--watch` and/or `--peer` for the others. The
scope is enforced by *which room the connection arrives through* — a code's rights can't be
upgraded by tampering with it.

## Multi-client co-op

Sessions are multi-attach. The daemon lives behind a broker, not a terminal, so your
teammate, your phone, and your laptop can all attach to the same running agent at once.
Everyone sees the same event stream, anyone can drive, and a permission you approve on one
client clears on all of them. It's real multi-client concurrency, not screen-sharing —
co-op mode for a coding agent. Each client announces an identity when it attaches, so the
shared transcript shows who said what — and once a second driver connects, the *agent* sees
senders named too, so it can tell you and your teammate apart and answer each by name.

## Attaching on the same machine, without a relay

Every session, TUI or `--daemon`, listens on a local socket at
`~/.nudge/run/<session-id>.sock` that only your OS user can open. Open it from another
terminal with `--resume`, which joins a running session as a guest:

```bash
nudge --daemon --local         # headless, with no relay legs
nudge --resume backend-api     # join it by name (this directory), id or short id
```

`--attach` takes only pairing codes, for sessions on other machines. Without a relay
there's no phone or off-box handoff.

## The relay

Phone handoff and cross-machine attach route through a **relay**: a publicly reachable box
both devices dial *out* to, so they meet even when both sit behind NAT. It's
ciphertext-blind — every frame is end-to-end encrypted before it leaves your device, so the
relay only ever forwards opaque bytes and could not read your session if it tried. You have
two ways to get one.

### Use the shared relay

Fresh installs get this by default: the `~/.nudge/config.env` template that nudge creates
on first run points `NUDGE_RELAY` at the maintainer's relay box, so phone handoff and
remote peers work out of the box. If your config predates this (or you deleted the line),
set it in `~/.nudge/config.env`, a project `.env`, or your shell:

```bash
NUDGE_RELAY=wss://35.244.115.57.sslip.io
```

The relay can't read your traffic (it's end-to-end encrypted) and is only dialed when you
use `/background`, `--daemon`, or `/connect-peer` — but it does see connection metadata
(your IP, timing), and you're trusting that machine to be online and honest. To opt out,
delete the `NUDGE_RELAY` line from your config. For truly sensitive workloads, run your
own.

### Run your own

The relay is a separate workspace crate, so it builds without dragging in the agent's
dependency tree:

```bash
cargo build --release -p relay      # → target/release/relay
```

That binary is a plain `ws://` loopback pipe. To expose it on the public internet you front
it with TLS (a domain + reverse proxy); the full walk-through — Caddy for automatic HTTPS and
a hardened systemd unit — is in [`deploy/README.md`](../deploy/README.md). Then point nudge at it:

```bash
NUDGE_RELAY=wss://your-relay.example.com
```
