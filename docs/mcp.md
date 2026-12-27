# MCP servers

nudge is an [MCP](https://modelcontextprotocol.io) client: it can connect to external
Model Context Protocol servers and merge their tools into the model's tool list,
indistinguishable from the built-ins (namespaced `server__tool`). Permission follows
each tool's `readOnlyHint` annotation — read-only tools auto-allow, the rest prompt.
Both local **stdio** subprocesses and remote **Streamable HTTP** servers are supported,
the latter with static-token, OAuth (dynamic registration), or OAuth (pre-registered
client) auth.

## Lazy loading

Every MCP server, built-in or from `.mcp.json`, is lazy: nothing connects at startup.
The model sees one `load_tool` tool whose description lists every server with a one-line
description, and calls it when a task needs one of them; the server's tools join the tool
list on the next turn. `load_tool` always asks your permission in normal mode, since
connecting can start a subprocess or an OAuth browser flow, and it's refused in auto mode.
You can do the same from the prompt:

```
/mcp                  list loaded servers and the ones available to load
/mcp load <name>      connect a server (tools appear next turn)
/mcp unload <name>    disconnect it (kills the subprocess / closes the transport)
```

The native tools and `load_tool` form the stable part of the tool array, fixed at startup
and sitting behind a cache breakpoint. Loaded MCP tools come after it, so a load or unload
re-processes only that tail.

Connection errors surface when a server is loaded; config errors surface at startup.

The built-in catalog (`src/coding/mcp/catalog.rs`) holds only `everything`, the MCP
reference server. A `.mcp.json` entry with the same name replaces a built-in.

## Configuring servers (`.mcp.json`)

nudge reads `.mcp.json` from these places, in order:

1. `~/.nudge/.mcp.json` (or `$NUDGE_HOME/.mcp.json`), for servers you want everywhere.
2. `.mcp.json` in every directory from `/` down to the working directory.

A later (nearer) file replaces same-named servers from earlier ones, the same precedence
as `AGENTS.md`. A path is read once even if it appears in both lists. A missing file is
skipped. A file that isn't valid JSON is reported at startup, naming the file, and
skipped; a bad entry (say, an unset `token_env`) is reported with its file and server
name, and only that entry is skipped. Everything else still loads. Copy the template to
get started:

```bash
cp .mcp.example.json .mcp.json
```

A `.mcp.json` in a parent directory can define stdio commands, and they run on your
machine with your privileges when the server is loaded. Nothing runs at startup, but in
yolo mode the model can call `load_tool` on its own, so review `.mcp.json` files above the
directories you work in.

The MCP *protocol* is standardized, but **how a client is configured is not** — there is
no spec for the config file, so each client (Claude Desktop, Cursor, this one) has its own
schema. The top-level shape follows the de-facto `mcpServers` convention, so server
identity and transport fields paste in from other clients directly; the **auth fields are
nudge–specific** and documented below. Unknown keys are ignored, so a config carrying
another client's extra fields still loads.

## Config reference

Each entry under `mcpServers` is one server. The transport is inferred: a `url` makes it
**remote HTTP**, otherwise a `command` makes it a local **stdio** subprocess.

| Field | Applies to | Meaning |
|---|---|---|
| `description` | both | One line shown to the model in `load_tool`, so it knows when to load the server. Defaults to `MCP server at <url>` or `MCP server (<command>)`; write a real one, or the model may never load it. |
| `command` | stdio | Executable to launch (e.g. `npx`). |
| `args` | stdio | Argument list. |
| `env` | stdio | Extra environment variables for the subprocess. |
| `url` | http | Streamable HTTP endpoint. Presence of this field selects the HTTP transport. |
| `headers` | http | Extra HTTP headers sent on every MCP request, as `{ "Name": "value" }` (same shape as Claude Code). Not sent on OAuth discovery or token requests. |
| `auth` | http | `"oauth"` runs the OAuth flow; absent (or anything else) uses the static token below. |
| `token` | http | Literal bearer token. Convenient, but keep it out of committed files. |
| `token_env` | http | Name of an env var holding the bearer token — preferred over `token` for secrets. |
| `scopes` | http (oauth) | OAuth scopes to request. Optional; empty lets the server choose. |
| `client_id` | http (oauth) | Pre-registered OAuth client id. **Present ⇒ pre-registered flow** (e.g. Google, which doesn't support dynamic registration); **absent ⇒ dynamic client registration (DCR)**. |
| `client_secret_env` | http (oauth) | Name of an env var holding the pre-registered client secret (kept out of the file). |

**Secrets** go through env-var indirection (`token_env`, `client_secret_env`), not literals
in the file. **OAuth tokens** are obtained interactively once (a browser opens for
consent), then cached in the OS keychain (Windows Credential Manager, or the Secret Service
on Linux) under service `nudge-mcp`, account `<server>`, and reused on later runs. Where no
keychain is reachable (macOS, Android, headless Linux, SSH without a desktop session) they
go to `~/.nudge/mcp-auth/<server>.json` (or under `$NUDGE_HOME`; mode `0600`); a later keychain save removes that
file. macOS is excluded because its Keychain ties an item to the creating binary's code
signature, and unsigned nudge builds can't be granted access after an upgrade. The OAuth redirect is a fixed loopback `http://127.0.0.1:8765/callback` — for a
pre-registered client, register that URI verbatim with the provider.

The OAuth cache is keyed by server name only, so two different servers with the same
name in different `.mcp.json` files share one cached token.

## Examples

```json
{
  "mcpServers": {
    "everything": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-everything"]
    },
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_TOKEN": "ghp_..." }
    },
    "static-remote": {
      "url": "https://example.com/mcp",
      "token_env": "EXAMPLE_MCP_TOKEN"
    },
    "gitlab": {
      "url": "https://gitlab.com/api/v4/mcp",
      "auth": "oauth",
      "headers": {
        "X-Gitlab-Enabled-Mcp-Server-Toolsets": "core,merge_requests,work_items,repository,ci,orbit"
      }
    },
    "gmail": {
      "url": "https://gmailmcp.googleapis.com/mcp/v1",
      "auth": "oauth",
      "client_id": "<...>.apps.googleusercontent.com",
      "client_secret_env": "GMAIL_MCP_SECRET",
      "scopes": [
        "https://www.googleapis.com/auth/gmail.readonly",
        "https://www.googleapis.com/auth/gmail.compose"
      ]
    }
  }
}
```

`gitlab` uses OAuth with dynamic client registration (no `client_id` — the agent registers
itself at runtime) and uses `headers` to opt into GitLab's `orbit` toolset, which is off
by default. `gmail` uses OAuth with a pre-registered client, which requires a
Google Cloud OAuth client (client id + secret, with `http://127.0.0.1:8765/callback` as a
registered redirect URI).

Loaded servers' tools appear as `server__tool`. Keep `.mcp.json` out of version control
if it holds credentials.
