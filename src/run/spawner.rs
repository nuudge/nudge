use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tracing::info;

use crate::coding;
use crate::core::is_listening;
use crate::logging;
use crate::transport;
use crate::transport::spawner::{SpawnerConn, SpawnerReply, SpawnerRequest, serve_spawner_conn};
use crate::transport::wire::{LineReader, LineWriter};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SOCKET: &str = "spawner.sock";
const LOCK: &str = "spawner.lock";
const LOG: &str = "spawner.log";
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(5);
// Covers an old spawner still exiting after a version-mismatch Stop.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOG_TAIL_LINES: usize = 10;
// Everything else stays out, so no API key sits in a process that never uses one.
const SPAWNER_ENV: &[&str] = &["HOME", "NUDGE_LOG"];

// `nudge --spawner`: runs until `Stop` or a signal. Sessions it started outlive it.
pub async fn serve() -> Result<()> {
    let dir = coding::run_dir()?;
    let Some(_lock) = take_lock(&dir.join(LOCK), LOCK_WAIT).await? else {
        return Ok(());
    };
    logging::init(&dir.join(LOG), logging::Mode::Headless)?;
    let socket = dir.join(SOCKET);
    let listener = transport::bind_listener(&socket)?;
    info!(
        version = VERSION,
        pid = std::process::id(),
        "spawner listening"
    );
    let reason = tokio::select! {
        r = accept_loop(listener) => r,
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

async fn accept_loop(listener: UnixListener) -> &'static str {
    let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(handle_conn(stream, stop_tx.clone()));
                }
                // Errors like EMFILE persist; without a pause this would spin a core.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            _ = stop_rx.recv() => return "asked to stop",
        }
    }
}

async fn handle_conn(stream: UnixStream, stop: mpsc::Sender<()>) {
    let (read_half, write_half) = stream.into_split();
    let served = serve_spawner_conn(
        LineReader::new(BufReader::new(read_half)),
        LineWriter(write_half),
        VERSION,
        |request| async move {
            match request {
                SpawnerRequest::Stop => {
                    let _ = stop.try_send(());
                    SpawnerReply::Stopping
                }
                SpawnerRequest::Hello { .. } => SpawnerReply::Hello {
                    version: VERSION.into(),
                },
            }
        },
    )
    .await;
    if let Err(e) = served {
        tracing::warn!(error = %format!("{e:#}"), "spawner request failed");
    }
}

// Starts the spawner if none answers, and replaces one older than this binary. A newer
// one is kept: requests are additive, and a pre-upgrade session must not downgrade it.
// Fails within seconds, never hangs: every wait is bounded.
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
    if let Ok(conn) = handshake(&socket).await {
        if !is_older(&conn.version, VERSION) {
            return Ok(conn);
        }
        let old = conn.version.clone();
        tracing::info!(%old, new = VERSION, "replacing an older spawner");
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
    tokio::time::timeout(LAUNCH_TIMEOUT, SpawnerConn::open(socket, VERSION))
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
    // Its own session, so closing this terminal never signals it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("starting the spawner")?;
    Ok(())
}

// `nudge --spawner-stop`.
pub async fn stop() -> Result<()> {
    let socket = coding::run_dir()?.join(SOCKET);
    let Ok(conn) = handshake(&socket).await else {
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

fn is_older(theirs: &str, ours: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    parse(theirs) < parse(ours)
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

    fn temp_path(ext: &str) -> PathBuf {
        // Short: macOS caps socket paths at 104 bytes.
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        std::env::temp_dir().join(format!("sp-{token}.{ext}"))
    }

    #[test]
    fn only_a_lower_version_is_older() {
        assert!(is_older("0.9.0", "0.10.0"));
        assert!(is_older("0.9.0", "0.9.1"));
        assert!(!is_older("0.9.0", "0.9.0"));
        assert!(!is_older("0.10.0", "0.9.5"));
        assert!(!is_older("1.0.0", "0.99.0"));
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
        assert!(take_lock(&path, Duration::ZERO).await.unwrap().is_some());
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn hello_reports_the_version_and_stop_ends_the_accept_loop() {
        let socket = temp_path("sock");
        let listener = transport::bind_listener(&socket).unwrap();
        let serving = tokio::spawn(accept_loop(listener));

        assert!(is_listening(&socket), "a bare probe must not upset it");
        let conn = SpawnerConn::open(&socket, "0.0.1").await.unwrap();
        assert_eq!(conn.version, VERSION);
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
}
