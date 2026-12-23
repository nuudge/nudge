# Spawner daemon

One long-lived, per-user background process, the **spawner**, starts every nudge session
host: a plain `nudge` run, and every subagent spawn or revive. Sessions stay separate
processes with their own sockets. The spawner is a launcher only, holding no session
state and no credentials.

Later features build on it: a picker for new, resume, attach and find; a TUI with tabs;
starting sessions from the phone; an agent inside the spawner.

## Decisions

- **Lifecycle.** The first `nudge` run starts the spawner detached (`setsid`). It runs until
  reboot or `nudge --spawner-stop`. There are no launchd or systemd units.
- **Stateless.** Running sessions survive a spawner crash, restart or upgrade. The
  handshake carries the version and a protocol number, and a client restarts a spawner
  whose `(version, protocol)` is **older** than its own. The protocol number catches a
  same-version build whose requests changed.
  It never restarts a newer one: a long-lived pre-upgrade session that spawns a child
  must not downgrade the spawner, and requests are additive, so a newer spawner serves
  an older client.
- **No behavior change.** Closing the TUI ends an owner's session and detaches a guest.
  Subagents keep `--needs-answerer`. Spawn, revive and `/connect-peer` work as before.
- **Environment.** A session gets the environment it would get if the user ran nudge in
  that directory. The caller sends its full environment and the spawner starts the
  session with exactly that environment and cwd.
- **Credentials** stay in each session process, read from its own environment.

## Processes and sockets

```
 nudge (thin TUI client) ──Ensure──▶ spawner ──fork/exec──▶ session host (--owned)
        │  ▲                 ~/.nudge/run/spawner.sock          ~/.nudge/run/<id>.sock
        │  └─────── Own lease + Attach over <id>.sock ───────────────┘
 parent session ──Ensure──▶ spawner ──fork/exec──▶ child host (--daemon --local --needs-answerer)
        └────────── peer dial over <child>.sock (unchanged) ──────────┘
```

- `~/.nudge/run/spawner.sock` (mode 0600) uses the same newline-JSON codec as session
  sockets. It serves one request per connection.
- `~/.nudge/run/spawner.lock` is an exclusive flock the spawner holds for its whole life.
  A second spawner fails to take it and exits, so only the lock holder ever binds the socket.
- `~/.nudge/run/spawner.log` is the spawner's tracing log, opened by the launcher as its
  stderr, the same as the spawner does for session logs.

## Protocol (`transport/spawner.rs`)

```
client → Hello { version, protocol }   spawner → Hello { version, protocol }
client → Ensure(EnsureRequest)         spawner → Running { started } | Failed { error }
client → Stop                          spawner → Stopping, then exits
```

`protocol` is `transport::spawner::PROTOCOL`. It must be bumped on any change to the
request or reply enums, and a Hello without it reads as 0. Changes stay additive (new
variants, `serde(default)` fields), because a newer spawner keeps serving older clients.
This exists because a same-version client met a spawner that predated `Ensure`: comparing
versions alone kept the old spawner, which then rejected the request.

`EnsureRequest { exe, args, cwd, env: Vec<(String, String)>, socket, log }` asks for the
session at `socket` to be available. Callers never probe or decide whether it needs
starting. The spawner:
- takes the session's slot (one per socket path; a waiter gives up after 65 s);
- if `socket` listens, replies `Running { started: false }`;
- otherwise opens `log` as the child's stdout and stderr, runs `exe args` with
  `env_clear().envs(env)`, `current_dir(cwd)` and its own process group, and replies
  `Running { started: true }` once `socket` listens, or `Failed` with the log tail if the
  child exits or 30 s pass;
- reaps the child in a task and logs its exit status;
- keeps the slot until the caller closes the connection, at most 30 s.

The slot carries the supervisor guarantee. Callers close the connection only after dialing,
so whoever brought a session up dials it first, and the target broker grants supervision to
the first dialer when nothing else answers its prompts. A racing caller waits on the slot,
gets `started: false`, and dials second: a plain peer edge, so a revive by it fails as
"already taken". Plain `nudge` joins a `started: false` session as a guest, and otherwise
holds the slot until its owner lease is taken.

The client sends `exe`, its own *stable* path: `argv[0]` when it contains a `/`, made
absolute, else looked up on `PATH`, else `current_exe()`. For Homebrew that is the
`bin/nudge` symlink rather than the Cellar path, so a session spawned after
`brew upgrade` runs the new binary. A dev build spawns itself. The spawner runs
whatever `exe` it's given; anyone who can open the 0600 socket is already the same OS user.

Env entries that aren't UTF-8 are dropped, because the frames are JSON. They're rare,
and each drop is logged.

## Lifecycle

`run::spawner::connect()` is used by every caller:
1. Connect and send Hello. If the spawner answers and its `(version, protocol)` isn't
   older, use it.
2. If it is older: send `Stop`, then wait for its socket to stop answering.
3. Launch `stable_exe --spawner`: `setsid`, stdin null, stdout and stderr to
   `spawner.log`, cwd `$HOME`, only `HOME`, `NUDGE_HOME` and `NUDGE_LOG` in its environment
   so no API key sits in a process that never needs one, and every inherited fd above 2
   marked close-on-exec, so it never pins a pipe or tty fd of whatever launched it.
   Then wait up to 5 s for the socket and Hello again.

All of `~/.nudge` is really `core::nudge_home()`: `$NUDGE_HOME` (absolute) when set, else
`~/.nudge`. Each nudge home is a separate instance with its own spawner, sockets, store,
config and logs, which also makes side-by-side testing safe.

`nudge --spawner` forks at the top of `main`, before the tokio runtime exists. The first
process exits at once, and the launcher reaps it within its 5 s bound. The forked child is
the spawner: re-parented to init, never a session leader, and never left as a zombie under
whichever session launched it.

Racing clients both launch, the loser fails the flock and exits, and both connect to the
winner. `main` handles `--spawner` before `load_dotenv`, so the spawner never loads
`~/.nudge/config.env` and its key. On SIGTERM or `Stop` it unlinks its socket and exits.
Sessions it started are unaffected: they're in their own process groups, and init
re-parents them.

## Environment (decision 4)

**(a) Caller env, built now.** The caller sends `std::env::vars_os()` at spawn time, after
its own `load_dotenv`. A child therefore sees what it inherits today. The session then
runs `load_dotenv` in its own cwd as today, so `.env` precedence is unchanged
(shell > project `.env` > `~/.nudge/config.env`, never overriding a set var).

**(b) Login-shell env, slot only.** No caller needs it yet, and a capture can't be tested
end to end without real rc files. It will be an additive request variant,
`StartInDir { cwd, args }`, which is also the only kind of request a relay-originated
caller may send (see below). The spawner resolves its env with
`$SHELL -i -l -c 'cd DIR && <hooks>; printf "\0NUDGE\0"; env -0'` under a timeout. The
sentinel skips rc-file noise. `<hooks>` runs `direnv export`/`mise env` when those tools
exist, because `-c` never fires the prompt hooks they rely on. The result goes into the
same spawn path as (a). Adding a variant rather than changing `env`'s type keeps older
clients working.

## Thin-client `nudge` with owner parity

Plain `nudge [--resume r] [--connect t] [--thinking m]`:
1. Checks the config the host will read (`Config::from_env` over the same environment),
   resolves `--resume` with the same cwd check as today, and connects to the spawner.
   Only then does it create a new session's row, so a failed start leaves none.
2. Sends `Ensure` for `--owned --resume <id>`, with `--connect` and `--thinking` passed
   through. `started: false` means the session is already running: the client attaches as a
   guest (no lease, `is_owner: false`), and steps 3–4 don't apply.
3. Still holding the slot, takes the **owner lease**: a second connection to `<id>.sock` sending `ClientFrame::Own`.
   The host answers `ServerFrame::Owned { codes }`, the three pairing QRs and codes when
   `$NUDGE_RELAY` is set.
4. Attaches over the socket as usual (`is_owner: true`) and runs `tui::run`. The handle's
   `detach()` (`/background`) sends `ClientFrame::Handoff` on the lease. The host dials
   its relay legs, exactly what the in-process handoff hook did, and streams
   `ServerFrame::Handoff(HandoffStatus)` back to the pair screen.
5. On exit it drops the lease and waits briefly for the socket to close, then prints the
   resume hint.

Rules for the `--owned` host:
- When the lease closes for any reason (quit, crash, terminal closed), the host shuts
  down, as the in-process TUI host did.
- If no lease is taken within 30 s (the client died during startup), the host exits.
- Only one lease is granted.

`--daemon`, `--attach` and `--print-prompt` don't change. The in-process TUI path
(`run/local.rs`) and `SessionHost::set_handoff_hook` are removed.

### What keeps a session alive today, and under the lease

| Host | Alive while | Under the spawner |
|---|---|---|
| plain `nudge` (in-process) | the TUI process runs, foreground or on the `/background` pair screen; `local::run` calls `host.shutdown()` when `tui::run` returns, so Ctrl-C on the pair screen ends it and drops a paired phone | the lease is held by the client process, not by an attach, so the same: alive while backgrounded, ended when the client exits |
| `--daemon` | until a signal | unchanged, no lease |
| `--daemon --local --needs-answerer` (children, `/connect-peer` targets) | until no answerer for 60 s | unchanged, no lease |

A handoff does not outlive the TUI today, so it transfers no ownership. A "keep running
for the phone after I quit" mode would be a new feature: the client sends `Release` on
the lease before closing it, and the host drops to `--needs-answerer` rules. It is not
built here.

### Failing fast

Plain `nudge` has no in-process fallback. Every spawner wait is bounded: the launch,
listen and handshake each take 5 s at most, and a host start 30 s. A failure exits
before the TUI takes the screen, with an error that names `~/.nudge/run/spawner.log`
and quotes its tail, or the session log's tail when the host failed.

## Future features

- **Phone launches (i).** The spawner's request handler is generic over
  `FrameReader`/`FrameWriter`, the seam the session relay legs use. A spawner relay leg
  is `relay_dial_loop` driving that handler. Relay-originated requests are restricted to
  `StartInDir`/`List`, never a raw `exe`/`args`. The phone then attaches to the new
  session's own relay leg.
- **Tabbed TUI (ii).** Each tab is a `(SocketClient, Controller)`, plus an owner lease for
  the sessions it started. A `List` request (store plus socket probes, what
  `list_sessions` does) and `Ensure` cover new, resume and attach. Owner parity is what
  makes a socket tab equal to today's TUI.
- **Later phases, not built here:** a picker (new, resume, attach, find) over `List` and
  `Ensure`, then a short-lived agent in the spawner that uses `InspectSession` and hands
  back an id to attach.

## Phases (one commit each)

1. **Lifecycle:** `transport/spawner.rs` frames; `run/spawner.rs` serve, connect, launch
   and stop; hidden `--spawner`; `--spawner-stop`.
2. **Spawn behind the spawner:** `local_peer` asks the spawner with the caller's env, and
   the wait-for-socket logic moves into the spawner. Later: the spawner owns the
   start-or-not decision (`Ensure`), replacing the caller-side `<id>.lock`.
3. **Thin client:** `--owned`, the lease frames, `run/client.rs`, removal of
   `run/local.rs`, docs.

## Files

`src/main.rs`, `src/cli.rs`, `src/run/{mod,spawner,client,local_peer,attach}.rs`, delete
`src/run/local.rs`, `src/transport/{spawner,wire,daemon,client,pairing,mod}.rs`,
`src/core/host.rs` (`HandoffStatus` serde, drop the handoff hook), `src/coding/mod.rs`
(resume resolution shared with the client), `Cargo.toml` (`libc` for `setsid`),
`ARCHITECTURE.md`, `docs/subagents.md`, `docs/terminal-agent.md`.

## Risks

- **First-run latency.** A cold `nudge` launches the spawner, then the host. Expect around
  100 ms on top of the host's MCP bootstrap, which the TUI already waited for.
- **A spawner restarting mid-request** drops that request's reply. The caller fails the
  same way a failed start did before the spawner.
- **First lease wins.** Any same-user process could claim an unclaimed owned host in its
  first moments. The trust boundary is the OS user, as for every socket here.
- **Two hops to debug.** A failed start shows the session log tail. The spawner's own
  failures go to `spawner.log`.
- **Owner semantics.** The TUI no longer waits for the host to finish its shutdown. The
  client waits until the socket closes, so a prompt `--resume` doesn't see "already running".
