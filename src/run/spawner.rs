use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tracing::info;

use super::login_env::{self, Env, LoginShell};
use crate::coding;
use crate::core::is_listening;
use crate::logging;
use crate::transport;
use crate::transport::spawner::{
    EnsureInDirRequest, EnsureRequest, HostMode, PROTOCOL, SpawnerConn, SpawnerReply,
    SpawnerRequest, serve_spawner_conn,
};
use crate::transport::wire::{LineReader, LineWriter};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SOCKET: &str = "spawner.sock";
const LOCK: &str = "spawner.lock";
const LOG: &str = "spawner.log";
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(5);
// Covers the MCP bootstrap, which runs before a host binds its socket.
const START_TIMEOUT: Duration = Duration::from_secs(30);
// How long a caller may keep a session's slot after the reply: enough to dial it.
const SLOT_HOLD: Duration = Duration::from_secs(30);
// A waiter outlasts one holder's start plus its hold.
const SLOT_WAIT: Duration = Duration::from_secs(65);
// Covers an old spawner still exiting after a version-mismatch Stop.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOG_TAIL_LINES: usize = 10;
// Everything else stays out, so no API key sits in a process that never uses one.
// NUDGE_HOME keeps the spawner in its launcher's instance.
const SPAWNER_ENV: &[&str] = &["HOME", "NUDGE_HOME", "NUDGE_LOG"];

// `nudge --spawner`: runs until `Stop` or a signal. Sessions it started outlive it.
pub async fn serve() -> Result<()> {
    let dir = coding::run_dir()?;
    let Some(_lock) = take_lock(&dir.join(LOCK), LOCK_WAIT).await? else {
        // Stderr is spawner.log, which a failing client quotes.
        eprintln!(
            "another spawner holds {} past {}s; exiting",
            dir.join(LOCK).display(),
            LOCK_WAIT.as_secs()
        );
        return Ok(());
    };
    logging::init(&dir.join(LOG), logging::Mode::Headless)?;
    let hosting = Arc::new(Hosting {
        exe: stable_exe()?,
        login: LoginShell::current().map_err(|e| format!("{e:#}")),
        nudge_home: crate::core::nudge_home()?,
        run_dir: dir.clone(),
    });
    let socket = dir.join(SOCKET);
    let listener = transport::bind_listener(&socket)?;
    info!(
        version = VERSION,
        pid = std::process::id(),
        "spawner listening"
    );
    let reason = tokio::select! {
        r = accept_loop(listener, hosting) => r,
        _ = super::daemon::shutdown_signal() => "shutdown signal received",
    };
    info!("spawner stopping: {reason}");
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

// `None` = another spawner holds the lock past `wait`; it serves, so this one bows out.
// The file is never unlinked, so the lock always guards the same inode.
async fn take_lock(path: &Path, wait: Duration) -> Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// What `EnsureInDir` starts a host with. `exe` is the spawner's own invoked path: the stable
// path the client that launched it resolved, and a spawner is never older than its clients.
struct Hosting {
    exe: PathBuf,
    login: std::result::Result<LoginShell, String>,
    nudge_home: PathBuf,
    run_dir: PathBuf,
}

async fn accept_loop(listener: UnixListener, hosting: Arc<Hosting>) -> &'static str {
    let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
    let slots = Slots::default();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(handle_conn(
                        stream,
                        stop_tx.clone(),
                        slots.clone(),
                        hosting.clone(),
                    ));
                }
                // Errors like EMFILE persist; without a pause this would spin a core.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            _ = stop_rx.recv() => return "asked to stop",
        }
    }
}

async fn handle_conn(
    stream: UnixStream,
    stop: mpsc::Sender<()>,
    slots: Slots,
    hosting: Arc<Hosting>,
) {
    let (read_half, write_half) = stream.into_split();
    let exe_missing = !hosting.exe.is_file();
    let hello = move || SpawnerReply::Hello {
        version: VERSION.into(),
        protocol: PROTOCOL,
        exe_missing,
    };
    let served = serve_spawner_conn(
        LineReader::new(BufReader::new(read_half)),
        LineWriter(write_half),
        hello(),
        SLOT_HOLD,
        |request| async move {
            match request {
                SpawnerRequest::Ensure(request) => {
                    let socket = request.socket.clone();
                    running(ensure(&slots, &socket, || start(request.into())).await)
                }
                SpawnerRequest::EnsureInDir(request) => {
                    running(ensure_with_login_env(&slots, &hosting, request).await)
                }
                SpawnerRequest::Stop => {
                    let _ = stop.try_send(());
                    (SpawnerReply::Stopping, None)
                }
                SpawnerRequest::Hello { .. } => (hello(), None),
            }
        },
    )
    .await;
    if let Err(e) = served {
        tracing::warn!(error = %format!("{e:#}"), "spawner request failed");
    }
}

fn running(
    ensured: Result<(bool, OwnedMutexGuard<()>)>,
) -> (SpawnerReply, Option<OwnedMutexGuard<()>>) {
    match ensured {
        Ok((started, slot)) => (SpawnerReply::Running { started }, Some(slot)),
        Err(e) => (
            SpawnerReply::Failed {
                error: format!("{e:#}"),
            },
            None,
        ),
    }
}

// The login shell runs only when the session must start: a running one is just reported.
async fn ensure_with_login_env(
    slots: &Slots,
    hosting: &Hosting,
    request: EnsureInDirRequest,
) -> Result<(bool, OwnedMutexGuard<()>)> {
    let EnsureInDirRequest { session, cwd, host } = request;
    // The id becomes a file name in the run dir.
    anyhow::ensure!(
        !session.is_empty()
            && session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "not a session id: {session:?}"
    );
    anyhow::ensure!(
        cwd.is_absolute(),
        "not an absolute directory: {}",
        cwd.display()
    );
    let args = host.args(&session)?;
    let socket = hosting.run_dir.join(format!("{session}.sock"));
    ensure(slots, &socket, || async {
        anyhow::ensure!(
            hosting.exe.is_file(),
            "the spawner's nudge binary at {} is gone; run `nudge --spawner-stop` and retry",
            hosting.exe.display()
        );
        let login = hosting.login.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        let env = login
            .env(&cwd, &hosting.nudge_home, login_env::TIMEOUT)
            .await?;
        start(Launch {
            exe: hosting.exe.clone(),
            args: args.clone(),
            cwd: cwd.clone(),
            env,
            socket: socket.clone(),
            log: socket.with_extension("log"),
        })
        .await
    })
    .await
}

// One slot per session socket. Whoever holds it decides whether the session starts, and
// keeps it while dialing: so the caller that brought a session up dials it first and is
// granted its supervision, and a racing caller waits, then finds it running.
#[derive(Clone, Default)]
struct Slots(Arc<std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>);

impl Slots {
    async fn take(&self, socket: &Path) -> OwnedMutexGuard<()> {
        let slot = self
            .0
            .lock()
            .expect("slots lock")
            .entry(socket.to_path_buf())
            .or_default()
            .clone();
        slot.lock_owned().await
    }
}

async fn ensure<S, F>(slots: &Slots, socket: &Path, start: S) -> Result<(bool, OwnedMutexGuard<()>)>
where
    S: FnOnce() -> F,
    F: Future<Output = Result<()>>,
{
    let slot = tokio::time::timeout(SLOT_WAIT, slots.take(socket))
        .await
        .context("another caller held the session past its bound")?;
    if is_listening(socket) {
        return Ok((false, slot));
    }
    start().await?;
    Ok((true, slot))
}

struct Launch {
    exe: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    env: Env,
    socket: PathBuf,
    log: PathBuf,
}

impl From<EnsureRequest> for Launch {
    fn from(r: EnsureRequest) -> Self {
        Self {
            exe: r.exe,
            args: r.args,
            cwd: r.cwd,
            env: r
                .env
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            socket: r.socket,
            log: r.log,
        }
    }
}

// Ok once the host listens on `socket`. The env is the request's alone, never the
// spawner's own. The host then runs unwatched; a task only reaps it.
async fn start(request: Launch) -> Result<()> {
    info!(cwd = %request.cwd.display(), args = ?request.args, "starting a session host");
    let log = logging::open_run_log(&request.log, chrono::Local::now())?;
    let mut child = tokio::process::Command::new(&request.exe)
        .args(&request.args)
        .env_clear()
        .envs(request.env)
        .current_dir(&request.cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group, so a signal sent to the spawner's group spares it.
        .process_group(0)
        .spawn()
        .with_context(|| format!("running {}", request.exe.display()))?;

    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        if is_listening(&request.socket) {
            break;
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "exited ({status}) before it started listening:\n{}",
                logging::log_tail(&request.log, LOG_TAIL_LINES)
            );
        }
        if tokio::time::Instant::now() >= deadline {
            // Unbound means unsupervised, so nothing else would ever stop it.
            let _ = child.kill().await;
            anyhow::bail!(
                "didn't start within {}s:\n{}",
                START_TIMEOUT.as_secs(),
                logging::log_tail(&request.log, LOG_TAIL_LINES)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pid = child.id();
    tokio::spawn(async move {
        match child.wait().await {
            Ok(status) => info!(pid, %status, "session host exited"),
            Err(e) => tracing::warn!(pid, error = %e, "waiting on a session host"),
        }
    });
    Ok(())
}

// The session is listening once this returns. The caller holds its slot until `Ensured`
// drops, which it does after dialing. Uses this process's environment and the given cwd,
// which is what running nudge there would give the session.
pub struct Ensured {
    pub started: bool,
    _slot: SpawnerConn,
}

pub async fn ensure_session(
    conn: SpawnerConn,
    args: Vec<String>,
    cwd: &Path,
    socket: &Path,
) -> Result<Ensured> {
    let request = EnsureRequest {
        exe: stable_exe()?,
        args,
        cwd: cwd.to_path_buf(),
        env: caller_env(),
        socket: socket.to_path_buf(),
        log: socket.with_extension("log"),
    };
    let bound = SLOT_WAIT + START_TIMEOUT + LAUNCH_TIMEOUT;
    ensured(conn, SpawnerRequest::Ensure(request), bound).await
}

// For a session from another directory, which this process's environment doesn't describe:
// the spawner starts it in `cwd` with a login shell's environment there, as an owned host.
pub async fn ensure_in_dir(
    conn: SpawnerConn,
    session: &str,
    cwd: &Path,
    host: HostMode,
) -> Result<Ensured> {
    let request = EnsureInDirRequest {
        session: session.into(),
        cwd: cwd.to_path_buf(),
        host,
    };
    let bound = SLOT_WAIT + login_env::TIMEOUT + START_TIMEOUT + LAUNCH_TIMEOUT;
    ensured(conn, SpawnerRequest::EnsureInDir(request), bound).await
}

async fn ensured(
    mut conn: SpawnerConn,
    request: SpawnerRequest,
    bound: Duration,
) -> Result<Ensured> {
    let reply = tokio::time::timeout(bound, conn.request(request))
        .await
        .context("the spawner never answered")??;
    match reply {
        SpawnerReply::Running { started } => Ok(Ensured {
            started,
            _slot: conn,
        }),
        SpawnerReply::Failed { error } => anyhow::bail!("{error}"),
        other => anyhow::bail!("unexpected spawner reply: {other:?}"),
    }
}

// Frames are JSON, so a variable that isn't UTF-8 can't travel.
fn caller_env() -> Vec<(String, String)> {
    let mut dropped = 0;
    let env = std::env::vars_os()
        .filter_map(|(k, v)| match (k.into_string(), v.into_string()) {
            (Ok(k), Ok(v)) => Some((k, v)),
            _ => {
                dropped += 1;
                None
            }
        })
        .collect();
    if dropped > 0 {
        tracing::warn!(
            dropped,
            "left non-UTF-8 variables out of a session's environment"
        );
    }
    env
}

// Starts the spawner if none answers, and replaces one older than this binary or whose
// binary is gone. A newer one is kept: requests are additive, and a pre-upgrade session
// must not downgrade it. Fails within seconds, never hangs: every wait is bounded.
pub async fn connect() -> Result<SpawnerConn> {
    let dir = coding::run_dir()?;
    let log = dir.join(LOG);
    connect_in(&dir).await.with_context(|| {
        format!(
            "could not reach the nudge spawner (its log: {}):\n{}",
            log.display(),
            logging::log_tail(&log, LOG_TAIL_LINES)
        )
    })
}

async fn connect_in(dir: &Path) -> Result<SpawnerConn> {
    let socket = dir.join(SOCKET);
    if let Ok(mut conn) = handshake(&socket).await {
        if !conn.exe_missing && !is_older((&conn.version, conn.protocol), (VERSION, PROTOCOL)) {
            return Ok(conn);
        }
        let old = format!("{} protocol {}", conn.version, conn.protocol);
        tracing::info!(%old, new = VERSION, protocol = PROTOCOL, exe_missing = conn.exe_missing, "replacing the spawner");
        // A racing client may have stopped it first.
        let _ = conn.request(SpawnerRequest::Stop).await;
        anyhow::ensure!(
            wait_until(LAUNCH_TIMEOUT, || !is_listening(&socket)).await,
            "the old spawner (version {old}) didn't stop"
        );
    }
    launch(dir).await?;
    anyhow::ensure!(
        wait_until(LAUNCH_TIMEOUT, || is_listening(&socket)).await,
        "the spawner didn't start listening within {}s",
        LAUNCH_TIMEOUT.as_secs()
    );
    handshake(&socket).await
}

async fn handshake(socket: &Path) -> Result<SpawnerConn> {
    tokio::time::timeout(LAUNCH_TIMEOUT, SpawnerConn::open(socket, VERSION, PROTOCOL))
        .await
        .context("the spawner accepted but never answered")?
}

// Racing launchers are fine: the loser can't take the lock and exits.
async fn launch(dir: &Path) -> Result<()> {
    let log = logging::open_run_log(&dir.join(LOG), chrono::Local::now())?;
    let home = std::env::var_os("HOME").context("HOME env var not set")?;
    let mut command = tokio::process::Command::new(stable_exe()?);
    command
        .arg("--spawner")
        .env_clear()
        .envs(
            SPAWNER_ENV
                .iter()
                .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(3, 65536) as libc::c_int;
    unsafe {
        command.pre_exec(move || {
            // Its own session, so closing this terminal never signals it.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Fds this process inherited without CLOEXEC (a shell's, a pipe a caller
            // waits on) would otherwise stay open for the spawner's whole life.
            for fd in 3..max_fd {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    let mut first = command.spawn().context("starting the spawner")?;
    // `detach` makes this first process exit at once; reaping it here leaves no zombie,
    // and its forked child, the spawner proper, is re-parented to init.
    match tokio::time::timeout(LAUNCH_TIMEOUT, first.wait()).await {
        Ok(status) => {
            let status = status.context("waiting on the spawner launch")?;
            anyhow::ensure!(status.success(), "the spawner launch exited ({status})");
            Ok(())
        }
        Err(_) => {
            let _ = first.kill().await;
            anyhow::bail!(
                "the spawner launch didn't fork within {}s",
                LAUNCH_TIMEOUT.as_secs()
            )
        }
    }
}

// The top of `nudge --spawner`, before any thread exists: the first process exits and
// the forked child carries on as the spawner, so it never stays a child of whichever
// session happened to launch it.
pub fn detach() -> Result<()> {
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()).context("forking the spawner"),
        0 => Ok(()),
        _ => unsafe { libc::_exit(0) },
    }
}

// `nudge --spawner-stop`.
pub async fn stop() -> Result<()> {
    let socket = coding::run_dir()?.join(SOCKET);
    let Ok(mut conn) = handshake(&socket).await else {
        println!("no spawner is running");
        return Ok(());
    };
    let version = conn.version.clone();
    conn.request(SpawnerRequest::Stop).await?;
    anyhow::ensure!(
        wait_until(LAUNCH_TIMEOUT, || !is_listening(&socket)).await,
        "the spawner didn't stop"
    );
    println!("stopped the spawner (version {version}); running sessions are unaffected");
    Ok(())
}

async fn wait_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// Lexicographic on (version, protocol): a same-version build whose requests changed
// still replaces a spawner that can't serve them.
fn is_older(theirs: (&str, u32), ours: (&str, u32)) -> bool {
    let parse = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    (parse(theirs.0), theirs.1) < (parse(ours.0), ours.1)
}

// The path this binary was started by rather than where it resolves: for Homebrew that's
// the `bin/nudge` symlink, which an upgrade repoints, not a Cellar path cleanup deletes.
pub fn stable_exe() -> Result<PathBuf> {
    let arg0 = std::env::args_os().next().map(PathBuf::from);
    let cwd = std::env::current_dir().context("could not determine cwd")?;
    match resolve_exe(arg0.as_deref(), std::env::var_os("PATH").as_deref(), &cwd) {
        Some(exe) => Ok(exe),
        None => std::env::current_exe().context("locating the nudge binary"),
    }
}

fn resolve_exe(arg0: Option<&Path>, path: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    let arg0 = arg0?;
    if arg0.as_os_str().as_bytes().contains(&b'/') {
        let exe = cwd.join(arg0);
        return exe.is_file().then_some(exe);
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(arg0))
        .find(|exe| exe.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::spawner::ThinkingMode;

    fn temp_path(ext: &str) -> PathBuf {
        // Short: macOS caps socket paths at 104 bytes.
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        std::env::temp_dir().join(format!("sp-{token}.{ext}"))
    }

    fn test_hosting() -> Arc<Hosting> {
        Arc::new(Hosting {
            exe: "/usr/bin/false".into(),
            login: Err("tests never capture a login shell here".into()),
            nudge_home: "/nudge-home".into(),
            run_dir: std::env::temp_dir(),
        })
    }

    fn executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // A host that records where and how it ran, then fails so its log is quoted.
    #[tokio::test]
    async fn ensure_in_dir_starts_the_host_in_its_directory_with_the_login_env() {
        let root = temp_path("d");
        let (cwd, run_dir) = (root.join("proj"), root.join("run"));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        let (cwd, run_dir) = (cwd.canonicalize().unwrap(), run_dir.canonicalize().unwrap());
        let (exe, shell) = (root.join("nudge"), root.join("zsh"));
        executable(
            &exe,
            "pwd -P > where; echo \"$@\" > args; env > env; echo boom; exit 3",
        );
        executable(
            &shell,
            "export FROM_LOGIN=1 NUDGE_HOME=/wrong; exec /bin/sh -c \"$4\"",
        );
        let hosting = Arc::new(Hosting {
            exe,
            login: Ok(LoginShell {
                shell,
                user: "tester".into(),
                home: root.clone().into(),
            }),
            nudge_home: "/the-home".into(),
            run_dir: run_dir.clone(),
        });
        let socket = temp_path("sock");
        let serving = tokio::spawn(accept_loop(
            transport::bind_listener(&socket).unwrap(),
            hosting,
        ));

        let mut conn = SpawnerConn::open(&socket, VERSION, PROTOCOL).await.unwrap();
        let request = SpawnerRequest::EnsureInDir(EnsureInDirRequest {
            session: "s1".into(),
            cwd: cwd.clone(),
            host: HostMode::Owned {
                thinking: Some(ThinkingMode::Omitted),
                connect: Some("worker".into()),
            },
        });
        let reply = conn.request(request).await.unwrap();
        let SpawnerReply::Failed { error } = reply else {
            panic!("expected Failed, got {reply:?}");
        };
        assert!(error.contains("boom"), "{error}");
        let read = |f: &str| std::fs::read_to_string(cwd.join(f)).unwrap();
        assert_eq!(read("where").trim(), cwd.to_str().unwrap());
        assert_eq!(
            read("args").trim(),
            "--owned --resume s1 --thinking omitted --connect=worker"
        );
        let env = read("env");
        assert!(env.lines().any(|l| l == "FROM_LOGIN=1"), "{env}");
        assert!(env.lines().any(|l| l == "NUDGE_HOME=/the-home"), "{env}");
        assert!(
            !env.lines().any(|l| l.starts_with("CARGO_PKG_NAME=")),
            "the spawner's own env leaked: {env}"
        );
        assert!(run_dir.join("s1.log").exists(), "logs beside its socket");

        serving.abort();
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_file(&socket).ok();
    }

    #[tokio::test]
    async fn ensure_in_dir_reports_a_running_session_without_capturing() {
        let run_dir = temp_path("d");
        std::fs::create_dir_all(&run_dir).unwrap();
        let _host = listen_at(&run_dir.join("s2.sock"));
        let hosting = Hosting {
            exe: "/usr/bin/false".into(),
            login: Err("tests never capture a login shell here".into()),
            nudge_home: "/nudge-home".into(),
            run_dir: run_dir.clone(),
        };
        let request = |session: &str, cwd: &str| EnsureInDirRequest {
            session: session.into(),
            cwd: cwd.into(),
            host: HostMode::Owned {
                thinking: None,
                connect: None,
            },
        };

        let (started, _slot) =
            ensure_with_login_env(&Slots::default(), &hosting, request("s2", "/"))
                .await
                .unwrap();
        assert!(!started);
        let err = ensure_with_login_env(&Slots::default(), &hosting, request("s3", "/"))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("never capture"),
            "an ended one needs the capture: {err}"
        );
        for (session, cwd) in [("../s2", "/"), ("", "/"), ("s2", "rel")] {
            assert!(
                ensure_with_login_env(&Slots::default(), &hosting, request(session, cwd))
                    .await
                    .is_err(),
                "{session:?} in {cwd:?}"
            );
        }
        std::fs::remove_dir_all(&run_dir).ok();
    }

    // A protocol-2 spawner can't parse this `HostMode`, so a client stops it to replace it.
    #[tokio::test]
    async fn an_older_protocol_spawner_is_stopped() {
        assert_eq!(PROTOCOL, 4);
        let dir = temp_path("d");
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(SOCKET);
        let listener = transport::bind_listener(&socket).unwrap();
        let old = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, w) = stream.into_split();
                let mut stopped = false;
                serve_spawner_conn(
                    LineReader::new(BufReader::new(r)),
                    LineWriter(w),
                    SpawnerReply::Hello {
                        version: VERSION.into(),
                        protocol: 2,
                        exe_missing: false,
                    },
                    SLOT_HOLD,
                    |request| {
                        stopped = matches!(request, SpawnerRequest::Stop);
                        async { (SpawnerReply::Stopping, None::<()>) }
                    },
                )
                .await
                .ok();
                if stopped {
                    return;
                }
            }
        });

        // The relaunch then fails (the test binary isn't nudge); only the Stop matters.
        let _ = tokio::time::timeout(Duration::from_secs(10), connect_in(&dir)).await;
        tokio::time::timeout(Duration::from_secs(2), old)
            .await
            .expect("the protocol-2 spawner was never stopped")
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    // Its binary went with a removed worktree: it can't start hosts in other directories,
    // so even a same-version client replaces it.
    #[tokio::test]
    async fn a_spawner_whose_binary_is_gone_is_replaced() {
        let dir = temp_path("d");
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(SOCKET);
        let hosting = Arc::new(Hosting {
            exe: dir.join("removed/nudge"),
            login: Err("tests never capture a login shell here".into()),
            nudge_home: "/nudge-home".into(),
            run_dir: dir.clone(),
        });
        let serving = tokio::spawn(accept_loop(
            transport::bind_listener(&socket).unwrap(),
            hosting,
        ));

        let mut conn = SpawnerConn::open(&socket, VERSION, PROTOCOL).await.unwrap();
        assert!(conn.exe_missing);
        let reply = conn
            .request(SpawnerRequest::EnsureInDir(EnsureInDirRequest {
                session: "s1".into(),
                cwd: "/".into(),
                host: HostMode::Owned {
                    thinking: None,
                    connect: None,
                },
            }))
            .await
            .unwrap();
        let SpawnerReply::Failed { error } = reply else {
            panic!("expected Failed, got {reply:?}");
        };
        assert!(
            error.contains("removed/nudge is gone") && error.contains("--spawner-stop"),
            "{error}"
        );
        drop(conn);

        // The relaunch then fails (the test binary isn't nudge); only the Stop matters.
        let _ = tokio::time::timeout(Duration::from_secs(10), connect_in(&dir)).await;
        let reason = tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("the spawner with a missing binary was never stopped")
            .unwrap();
        assert_eq!(reason, "asked to stop");
        std::fs::remove_dir_all(&dir).ok();
    }

    // `theirs` is the running spawner, `ours` the client; older means the client replaces it.
    #[test]
    fn a_spawner_is_older_by_version_then_protocol() {
        assert!(
            is_older(("0.9.0", 1), ("0.9.0", 2)),
            "same version, older protocol"
        );
        assert!(
            !is_older(("0.9.0", 3), ("0.9.0", 2)),
            "same version, newer protocol"
        );
        assert!(!is_older(("0.9.0", 2), ("0.9.0", 2)), "identical");
        assert!(
            is_older(("0.9.0", 9), ("0.10.0", 1)),
            "older version wins over protocol"
        );
        assert!(is_older(("0.9.0", 2), ("0.9.1", 2)));
        assert!(!is_older(("0.10.0", 0), ("0.9.5", 9)), "newer version");
        assert!(!is_older(("1.0.0", 1), ("0.99.0", 1)));
        assert!(
            is_older(("0.9.0", 0), ("0.9.0", PROTOCOL)),
            "a spawner from before the protocol number"
        );
    }

    #[test]
    fn the_exe_is_the_invoked_path_not_its_target() {
        let dir = std::env::temp_dir().join(format!("sp-exe-{}", uuid::Uuid::new_v4().simple()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = dir.join("real-nudge");
        std::fs::write(&real, "").unwrap();
        let link = bin.join("nudge");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = std::env::join_paths([dir.join("missing"), bin.clone()]).unwrap();

        let found = resolve_exe(Some(Path::new("nudge")), Some(&path), Path::new("/"));
        assert_eq!(
            found.as_deref(),
            Some(link.as_path()),
            "PATH lookup keeps the symlink"
        );
        let found = resolve_exe(Some(Path::new("bin/nudge")), None, &dir);
        assert_eq!(
            found.as_deref(),
            Some(link.as_path()),
            "a relative path joins the cwd"
        );
        let found = resolve_exe(Some(&link), None, Path::new("/elsewhere"));
        assert_eq!(
            found.as_deref(),
            Some(link.as_path()),
            "an absolute path is kept"
        );
        assert!(resolve_exe(Some(Path::new("ghost")), Some(&path), &dir).is_none());
        assert!(resolve_exe(None, Some(&path), &dir).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_second_spawner_cannot_take_the_lock() {
        let path = temp_path("lock");
        let held = take_lock(&path, Duration::ZERO).await.unwrap();
        assert!(held.is_some());
        assert!(
            take_lock(&path, Duration::from_millis(100))
                .await
                .unwrap()
                .is_none()
        );
        drop(held);
        // A concurrent test's `launch` fork shares the lock until its child execs.
        assert!(
            take_lock(&path, Duration::from_secs(2))
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn a_host_gets_exactly_the_callers_env_and_cwd_and_a_failure_quotes_its_log() {
        let socket = temp_path("sock");
        let listener = transport::bind_listener(&socket).unwrap();
        let serving = tokio::spawn(accept_loop(listener, test_hosting()));
        let cwd = std::env::temp_dir().join(format!("sp-cwd-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&cwd).unwrap();
        let host_socket = temp_path("sock");
        let request = EnsureRequest {
            exe: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "pwd -P > where; env > env; echo boom; exit 3".into(),
            ],
            cwd: cwd.clone(),
            env: vec![("ONLY_THIS".into(), "from the caller".into())],
            socket: host_socket.clone(),
            log: host_socket.with_extension("log"),
        };

        let mut conn = SpawnerConn::open(&socket, VERSION, PROTOCOL).await.unwrap();
        let reply = conn.request(SpawnerRequest::Ensure(request)).await.unwrap();
        let SpawnerReply::Failed { error } = reply else {
            panic!("expected Failed, got {reply:?}");
        };
        assert!(
            error.contains("exited") && error.contains("boom"),
            "{error}"
        );
        let env = std::fs::read_to_string(cwd.join("env")).unwrap();
        assert!(env.contains("ONLY_THIS=from the caller"), "{env}");
        for inherited in ["HOME=", "PATH=/usr", "NUDGE_LOG="] {
            assert!(
                !env.lines().any(|l| l.starts_with(inherited)),
                "{inherited} leaked: {env}"
            );
        }
        let pwd = std::fs::read_to_string(cwd.join("where")).unwrap();
        assert_eq!(pwd.trim(), cwd.canonicalize().unwrap().to_str().unwrap());

        serving.abort();
        std::fs::remove_dir_all(&cwd).ok();
        for f in [socket, host_socket.with_extension("log")] {
            std::fs::remove_file(f).ok();
        }
    }

    #[tokio::test]
    async fn a_host_counts_as_started_once_its_socket_listens() {
        let host_socket = temp_path("sock");
        let binding = host_socket.clone();
        let binder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::os::unix::net::UnixListener::bind(&binding).unwrap()
        });
        let started = start(Launch {
            exe: "/bin/sleep".into(),
            args: vec!["2".into()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            socket: host_socket.clone(),
            log: host_socket.with_extension("log"),
        })
        .await;
        assert!(started.is_ok(), "{started:?}");
        drop(binder.await.unwrap());
        for f in [host_socket.clone(), host_socket.with_extension("log")] {
            std::fs::remove_file(f).ok();
        }
    }

    #[tokio::test]
    async fn hello_reports_the_version_and_stop_ends_the_accept_loop() {
        let socket = temp_path("sock");
        let listener = transport::bind_listener(&socket).unwrap();
        let serving = tokio::spawn(accept_loop(listener, test_hosting()));

        assert!(is_listening(&socket), "a bare probe must not upset it");
        let mut conn = SpawnerConn::open(&socket, "0.0.1", 0).await.unwrap();
        assert_eq!(conn.version, VERSION);
        assert_eq!(conn.protocol, PROTOCOL);
        assert!(!conn.exe_missing);
        assert!(matches!(
            conn.request(SpawnerRequest::Stop).await.unwrap(),
            SpawnerReply::Stopping
        ));
        let reason = tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("the accept loop kept running after Stop")
            .unwrap();
        assert_eq!(reason, "asked to stop");
        std::fs::remove_file(&socket).ok();
    }

    fn listen_at(socket: &Path) -> std::os::unix::net::UnixListener {
        std::os::unix::net::UnixListener::bind(socket).unwrap()
    }

    #[tokio::test]
    async fn a_running_session_is_reported_and_not_started() {
        let socket = temp_path("sock");
        let _host = listen_at(&socket);
        let (started, _slot) = ensure(&Slots::default(), &socket, || async {
            anyhow::bail!("a running session must not be started")
        })
        .await
        .unwrap();
        assert!(!started);
        std::fs::remove_file(&socket).ok();
    }

    // The slot is what makes the caller that brought a session up dial it before anyone
    // else: a racing caller gets nothing until that slot drops.
    #[tokio::test]
    async fn racing_ensures_start_once_and_the_second_waits_for_the_first_to_let_go() {
        let socket = temp_path("sock");
        let slots = Slots::default();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = Arc::new(std::sync::Mutex::new(None));
        let start = {
            let starts = starts.clone();
            let socket = socket.clone();
            move || {
                let starts = starts.clone();
                let listener = listener.clone();
                let socket = socket.clone();
                async move {
                    starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    *listener.lock().unwrap() = Some(listen_at(&socket));
                    Ok(())
                }
            }
        };

        let (first_started, first_slot) = ensure(&slots, &socket, start.clone()).await.unwrap();
        let second = tokio::spawn({
            let slots = slots.clone();
            let socket = socket.clone();
            async move { ensure(&slots, &socket, start).await.map(|(s, _)| s) }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(first_started);
        assert!(
            !second.is_finished(),
            "the second caller got in while the first held it"
        );

        drop(first_slot);
        let second_started = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("the second caller never got the slot")
            .unwrap()
            .unwrap();
        assert!(!second_started, "the second caller started it again");
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::fs::remove_file(&socket).ok();
    }

    // Over the wire, the slot lasts as long as the first caller's connection.
    #[tokio::test]
    async fn a_callers_slot_lasts_until_it_closes_its_connection() {
        let spawner = temp_path("sock");
        let serving = tokio::spawn(accept_loop(
            transport::bind_listener(&spawner).unwrap(),
            test_hosting(),
        ));
        let host = temp_path("sock");
        let _listening = listen_at(&host);
        let request = || {
            SpawnerRequest::Ensure(EnsureRequest {
                exe: "/usr/bin/false".into(),
                args: Vec::new(),
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                socket: host.clone(),
                log: host.with_extension("log"),
            })
        };

        let mut first = SpawnerConn::open(&spawner, VERSION, PROTOCOL)
            .await
            .unwrap();
        assert!(matches!(
            first.request(request()).await.unwrap(),
            SpawnerReply::Running { started: false }
        ));
        let second = tokio::spawn({
            let spawner = spawner.clone();
            let request = request();
            async move {
                let mut conn = SpawnerConn::open(&spawner, VERSION, PROTOCOL)
                    .await
                    .unwrap();
                conn.request(request).await.unwrap()
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !second.is_finished(),
            "answered while the first caller held the slot"
        );

        drop(first);
        let reply = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("the slot outlived the first connection")
            .unwrap();
        assert!(matches!(reply, SpawnerReply::Running { started: false }));
        serving.abort();
        for f in [spawner, host] {
            std::fs::remove_file(f).ok();
        }
    }
}
