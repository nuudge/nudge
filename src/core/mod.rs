pub mod agent;
pub mod control;
pub mod events;
pub mod host;
pub mod identity;
pub mod peer;
pub mod profile;
pub mod reference;
pub mod session;
pub mod store;

pub use agent::{AgentConfig, Backend};
pub use control::{ControlInit, McpControl, SessionMeta};
pub use events::{
    AgentEvent, ControllerEvent, McpServerInfo, ModelInfo, SenderRole, SessionChoice, UiEvent,
};
pub use host::{BrokerHandle, Controller, HandoffStatus, SessionHandle, SessionHost};
pub use identity::{ClientIdentity, ClientKind};
pub use peer::{PeerDialer, PeerFactory, PeerRegistration, PeerWiring, SpawnRequest};
pub use profile::ClientProfile;

// The stored state can't say this: 'ended' is written only on graceful teardown, so a
// crashed session would read 'running' forever.
pub fn is_listening(socket: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

// Where every per-user file lives (spawner, session sockets and logs, the store, config):
// `$NUDGE_HOME` when set, a fully separate instance, else `~/.nudge`.
pub fn nudge_home() -> anyhow::Result<std::path::PathBuf> {
    resolve_nudge_home(std::env::var_os("NUDGE_HOME"), std::env::var_os("HOME"))
}

fn resolve_nudge_home(
    nudge_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    if let Some(dir) = nudge_home.filter(|v| !v.is_empty()) {
        let dir = std::path::PathBuf::from(dir);
        // The spawner and its sessions run in other directories; a relative path would
        // name a different instance in each.
        anyhow::ensure!(
            dir.is_absolute(),
            "NUDGE_HOME must be an absolute path, got {}",
            dir.display()
        );
        return Ok(dir);
    }
    let home = home.context("HOME env var not set")?;
    Ok(std::path::PathBuf::from(home).join(".nudge"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nudge_home_is_the_override_else_dot_nudge_under_home() {
        let some = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            resolve_nudge_home(None, some("/Users/me")).unwrap(),
            std::path::Path::new("/Users/me/.nudge")
        );
        assert_eq!(
            resolve_nudge_home(some(""), some("/Users/me")).unwrap(),
            std::path::Path::new("/Users/me/.nudge"),
            "an empty override reads as unset"
        );
        assert_eq!(
            resolve_nudge_home(some("/srv/nudge-b"), some("/Users/me")).unwrap(),
            std::path::Path::new("/srv/nudge-b")
        );
        assert_eq!(
            resolve_nudge_home(some("/srv/nudge-b"), None).unwrap(),
            std::path::Path::new("/srv/nudge-b"),
            "the override needs no HOME"
        );
        let err = resolve_nudge_home(some("rel/dir"), some("/Users/me")).unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
        assert!(resolve_nudge_home(None, None).is_err());
    }

    #[test]
    fn liveness_is_whether_the_socket_answers() {
        // Short: macOS caps socket paths at 104 bytes.
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let socket = std::env::temp_dir().join(format!("live-{token}.sock"));
        assert!(!is_listening(&socket), "no file");

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(is_listening(&socket), "bound");

        drop(listener);
        // A child forked by a concurrent test holds the listener until its exec closes it.
        let stale = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            !is_listening(&socket)
        });
        assert!(stale, "stale file left by a crash");
        std::fs::remove_file(&socket).ok();
    }
}
