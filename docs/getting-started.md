# Getting started

nudge is three components: the **terminal agent** (the whole product on its own), an
optional **relay** (the public meeting point that enables phone handoff and cross-machine
attach), and the optional **Android app**. Build whichever you need — the agent stands
alone.

This page covers installing and configuring the agent and running your first session. For
the relay see [Remote control &
relay](remote-and-relay.md); for the phone client see [Mobile app](mobile-app.md).

Whichever installation method you choose, you need to [add your Anthropic API key](#configure-your-api-key).

## Install with Homebrew (macOS on Apple Silicon, Linux x86-64)

```bash
brew install nuudge/tap/nudge
```

Recent Homebrew versions refuse third-party taps until you trust them — if you see
"untrusted tap", run `brew trust nuudge/tap` and install again.

Always use the full `nuudge/tap/nudge` name: a bare `brew install nudge` resolves to an
**unrelated cask** (macadmins' Nudge, a macOS update-enforcement tool). Upgrades arrive
with `brew upgrade nuudge/tap/nudge`; every release updates the
[tap](https://github.com/nuudge/homebrew-tap) automatically.

## Run from source

Requires Rust (edition 2024, install via [rustup](https://rustup.rs)). CI builds on stable Rust.

```bash
git clone https://github.com/nuudge/nudge.git && cd nudge
cargo run
```

The agent operates in whatever directory you launch it from:

```bash
cd /path/to/your/project
cargo run --manifest-path /path/to/nudge/Cargo.toml
```

## Install the binary

`cargo install` builds an optimized `nudge` binary into `~/.cargo/bin` so you can run it
from any directory:

```bash
cargo install --path .                                      # from a local checkout
cargo install --git https://github.com/nuudge/nudge nudge   # straight from git
```

## Download a prebuilt binary

To skip the Rust toolchain, grab a released build for your platform from [the releases
page](https://github.com/nuudge/nudge/releases) (built by CI from the tagged source). Pick
the asset for your OS and CPU, make it executable, and put it on your `PATH`:

```bash
# Linux x86-64 — needs glibc 2.35+ (Ubuntu 22.04 / Debian 12 or newer)
curl -fL -o nudge "https://github.com/nuudge/nudge/releases/latest/download/nudge-x86_64-unknown-linux-gnu"
# macOS — Apple Silicon (M-series)
curl -fL -o nudge "https://github.com/nuudge/nudge/releases/latest/download/nudge-aarch64-apple-darwin"

chmod +x nudge && sudo mv nudge /usr/local/bin/   # or anywhere on your PATH
```

Each binary ships a matching `.sha256` on the release if you want to verify the download.
The binaries are **not code-signed**, so on macOS Gatekeeper blocks the first launch — clear
the quarantine flag with `xattr -d com.apple.quarantine /usr/local/bin/nudge` (or right-click
→ Open once; Homebrew installs skip this entirely). No prebuilt is published for older Linux
(glibc < 2.35), Linux on ARM, Intel Macs, or Windows — build from source with `cargo install`
above.

## Configure your API key

The installed binary reads `ANTHROPIC_API_KEY` from the environment. There are three
sources, in increasing precedence:

1. **Global config** at `~/.nudge/config.env` — so you don't set it per project. nudge
   writes this file on first run as a working config with sensible defaults; the only
   thing missing is your API key. Uncomment the `ANTHROPIC_API_KEY` line and fill it in.

2. **A `.env` in the current directory** — takes precedence over the global config.

3. **An exported shell variable** — overrides both:

   ```bash
   export ANTHROPIC_API_KEY=sk-ant-...
   nudge
   ```

   A key exported only in the current terminal doesn't reach an ended session you
   [resume from another directory](terminal-agent.md#sessions--resuming), which starts with
   a fresh login shell's environment, so prefer `config.env` or your shell's rc files.

## Global defaults

The generated `~/.nudge/config.env` starts you on these defaults — edit the file (or
override per project / per shell via the sources above) to change them. Removing a line
falls back to the built-in default, except `NUDGE_RELAY`, which has none: removing it
disables the relay.

| Variable | Default | Meaning |
|---|---|---|
| `NUDGE_MODEL` | `claude-fable-5` | Model a new session starts on (change live with `/model`) |
| `NUDGE_THINKING` | `summarized` | Thinking display: `summarized` or `omitted` (the `--thinking` flag overrides) |
| `NUDGE_MAX_ITERATIONS` | `50` | Model calls allowed per turn before the agent pauses for guidance |
| `NUDGE_WEB_SEARCH` | `on` | Anthropic's server-side web search and fetch: `on` or `off` (commented out in the generated file) — see [Web search and fetch](terminal-agent.md#web-search-and-fetch) |
| `NUDGE_NAME` | `$USER` | Your display name in transcripts (commented out in the generated file) |
| `NUDGE_THEME` | `auto` | Colors: `auto` (follow the terminal's background), `dark` or `light`; commented out in the generated file — see [Themes](terminal-agent.md#themes) |
| `NUDGE_RELAY` | the shared relay, in the generated file only; unset means no relay | Relay WebSocket URL for phone handoff and remote peers — see [Remote control & relay](remote-and-relay.md) |

## A separate nudge home

Everything nudge keeps per user lives in `~/.nudge`: `config.env`, the session store,
session sockets and logs, the background spawner, MCP tokens, `theme.toml`, `.mcp.json`
and personal skills. Set `NUDGE_HOME` to an absolute path to use another directory
instead, which gives a fully separate instance with its own spawner, sessions and config:

```bash
NUDGE_HOME=/tmp/nudge-scratch nudge
```

Set it in your shell or a project `.env`; `config.env` can't move itself. Sessions and
subagents started from that instance inherit it.

## First run

Run `nudge` in the directory you want the agent to work in. It opens a greeting page with
**New session** selected; press `Enter` to start one there. The greeting also lists your
recent sessions to reopen — see [The greeting page](terminal-agent.md#the-greeting-page).

Every session is saved to `~/.nudge/nudge.db`. `nudge --list` shows this directory's
sessions, and `nudge --resume <id-or-name>` reopens one by id, short id, or name; a name
only matches this directory's sessions. See [Sessions](sessions.md) for the catalog and
search.

## Next steps

- [Terminal agent](terminal-agent.md) — CLI flags, TUI controls, and slash commands.
- [Sessions: catalog and search](sessions.md) — where sessions live and how to find them.
- [Remote control & relay](remote-and-relay.md) — detach a session and drive it from
  elsewhere.
- [MCP servers](mcp.md) — give the agent extra tools.
