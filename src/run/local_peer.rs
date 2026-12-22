use anyhow::{Context, Result};
use std::future::Future;
use std::path::Path;

use crate::coding;
use crate::core::store::SessionRow;
use crate::core::{BrokerHandle, ClientIdentity, PeerRegistration, SpawnRequest, UiEvent};
use crate::transport::SocketClient;

use super::spawner;

// Makes a session on this machine a peer of this one over its socket, starting it
// headless first if it has ended.
pub(super) async fn connect_local(
    reference: &str,
    target: SessionRow,
    self_id: &str,
    self_broker: BrokerHandle,
    who: ClientIdentity,
) -> Result<PeerRegistration> {
    check_target(&target, reference, self_id)?;
    let socket = coding::session_socket_path(&target.id)?;
    let client = SocketClient::new(socket.clone());
    ensure_then(
        ensure_host(&target, &socket),
        client.dial_peer(self_broker, who),
    )
    .await
}

// A child is a normal session in its own process, supervised by whoever claims it; it
// outlives this session and is revived by starting or reconnecting to it the same way.
pub(super) async fn spawn_child(
    request: SpawnRequest,
    parent_id: String,
    self_broker: BrokerHandle,
    who: ClientIdentity,
) -> Result<PeerRegistration> {
    let (row, task) = match request {
        SpawnRequest::New { task } => (coding::new_child(&parent_id, &task)?, Some(task)),
        SpawnRequest::Revive { child, task } => (coding::find_child(&parent_id, &child)?, task),
    };
    let socket = coding::session_socket_path(&row.id)?;
    let client = SocketClient::new(socket.clone());
    let mut reg = claim(
        &row,
        ensure_host(&row, &socket),
        client.dial_peer(self_broker, who),
        task,
    )
    .await?;
    reg.history = coding::child_activity(&row.id).unwrap_or_else(|err| {
        tracing::warn!(session = %row.id, error = %err, "could not load the child's activity");
        Vec::new()
    });
    tracing::info!(session = %row.id, name = row.name.as_deref().map(tracing::field::display), "spawned child");
    Ok(reg)
}

// The target grants supervision only when nothing else answers its prompts, so a refused
// grant means the child is taken; the dropped edge closes its connection.
async fn claim<S>(
    row: &SessionRow,
    ensure: impl Future<Output = Result<S>>,
    dial: impl Future<Output = Result<PeerRegistration>>,
    task: Option<String>,
) -> Result<PeerRegistration> {
    let mut reg = ensure_then(ensure, dial).await?;
    anyhow::ensure!(
        reg.supervised,
        "{} is already taken: someone else answers its prompts; use /connect-peer to reach it",
        label(row)
    );
    reg.who.task = row.spawn_task.clone();
    if let Some(text) = task {
        reg.controller
            .ui_tx
            .send(UiEvent::UserMessage { text })
            .await
            .context("the child's connection closed")?;
    }
    Ok(reg)
}

fn check_target(target: &SessionRow, reference: &str, self_id: &str) -> Result<()> {
    anyhow::ensure!(target.id != self_id, "{reference} is this session itself");
    Ok(())
}

// The spawner keeps the session's slot until `_slot` drops, after the dial: so the caller
// that brought the session up dials first and its broker grants it supervision, while a
// racing caller waits in the spawner and then gets a plain peer edge.
async fn ensure_then<S, T>(
    ensure: impl Future<Output = Result<S>>,
    dial: impl Future<Output = Result<T>>,
) -> Result<T> {
    let _slot = ensure.await?;
    dial.await
}

async fn ensure_host(target: &SessionRow, socket: &Path) -> Result<spawner::Ensured> {
    let args = [
        "--daemon",
        "--local",
        "--needs-answerer",
        "--resume",
        &target.id,
    ];
    let ensured = async {
        let conn = spawner::connect().await?;
        spawner::ensure_session(
            conn,
            args.map(String::from).to_vec(),
            Path::new(&target.cwd),
            socket,
        )
        .await
    }
    .await
    .with_context(|| format!("starting session {} in {}", label(target), target.cwd))?;
    if ensured.started {
        tracing::info!(session = %target.id, cwd = %target.cwd, "started a background host");
    }
    Ok(ensured)
}

// The full id, not a prefix, so the label also works as a `--resume` argument.
pub(super) fn label(target: &SessionRow) -> String {
    target.name.clone().unwrap_or_else(|| target.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ClientKind;
    use crate::core::host::spawn_bare_broker;
    use crate::core::store::SessionStore;
    use crate::transport::{PeerAccept, bind_listener, serve_socket};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    fn agent(name: &str) -> ClientIdentity {
        ClientIdentity {
            kind: ClientKind::Agent,
            name: name.into(),
            session_id: None,
            task: None,
        }
    }

    // Short: macOS caps socket paths at 104 bytes.
    fn temp_socket() -> PathBuf {
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        std::env::temp_dir().join(format!("lp-{token}.sock"))
    }

    #[test]
    fn refuses_its_own_session() {
        let store = SessionStore::open_in_memory().unwrap();
        store
            .insert_session("self-id", "/proj", None, None)
            .unwrap();
        let own = store.session("self-id").unwrap().unwrap();
        let err = check_target(&own, "self-id", "self-id").unwrap_err();
        assert!(err.to_string().contains("this session"), "{err}");
    }

    fn child_row() -> SessionRow {
        let store = SessionStore::open_in_memory().unwrap();
        store.insert_session("parent", "/proj", None, None).unwrap();
        store
            .insert_session("child", "/proj", Some("parent"), Some("count files"))
            .unwrap();
        store.session("child").unwrap().unwrap()
    }

    // The receiver holds the child's back edge; dropping it would close the connection.
    fn serve_child(
        socket: &Path,
        broker: BrokerHandle,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedReceiver<PeerRegistration>,
    ) {
        let (registrar, back) = mpsc::unbounded_channel();
        let serve = tokio::spawn(serve_socket(
            bind_listener(socket).unwrap(),
            broker,
            PeerAccept {
                identity: agent("child-x"),
                registrar,
            },
            None,
        ));
        (serve, back)
    }

    #[tokio::test]
    async fn an_ended_child_is_started_then_claimed_and_given_its_task() {
        let socket = temp_socket();
        let mut child = spawn_bare_broker(Vec::new());
        let bb_self = spawn_bare_broker(Vec::new());
        let served = std::sync::Mutex::new(None);

        let reg = claim(
            &child_row(),
            async {
                *served.lock().unwrap() = Some(serve_child(&socket, child.handle.clone()));
                Ok(())
            },
            SocketClient::new(socket.clone()).dial_peer(bb_self.handle.clone(), agent("parent")),
            Some("count files".into()),
        )
        .await
        .expect("claim the started child");
        assert!(reg.supervised);
        assert_eq!(reg.who.name, "child-x");
        assert_eq!(reg.who.task.as_deref(), Some("count files"));
        match timeout(Duration::from_secs(5), child.loop_ui_rx.recv()).await {
            Ok(Some((_, UiEvent::UserMessage { text }))) => assert_eq!(text, "count files"),
            other => panic!("expected the task as the child's first message, got {other:?}"),
        }

        let (serve, _back) = served.lock().unwrap().take().unwrap();
        serve.abort();
        child.task.abort();
        bb_self.task.abort();
        let _ = std::fs::remove_file(&socket);
    }

    // The revive of a child lingering with no answerer: the spawner reports it running,
    // and the dial reclaims supervision without a start.
    #[tokio::test]
    async fn a_live_child_with_no_answerer_is_reclaimed_without_starting_it() {
        let socket = temp_socket();
        let mut child = spawn_bare_broker(Vec::new());
        let (serve, _back) = serve_child(&socket, child.handle.clone());
        let bb_self = spawn_bare_broker(Vec::new());

        let reg = claim(
            &child_row(),
            async { Ok(()) },
            SocketClient::new(socket.clone()).dial_peer(bb_self.handle.clone(), agent("parent")),
            None,
        )
        .await
        .expect("reclaim the live child");
        assert!(reg.supervised);
        assert!(
            timeout(Duration::from_millis(200), child.loop_ui_rx.recv())
                .await
                .is_err(),
            "a revive with no task sends nothing"
        );

        serve.abort();
        child.task.abort();
        bb_self.task.abort();
        let _ = std::fs::remove_file(&socket);
    }

    #[tokio::test]
    async fn a_child_someone_else_answers_is_taken_and_the_edge_dropped() {
        let socket = temp_socket();
        let child = spawn_bare_broker(Vec::new());
        let _human = child
            .handle
            .attach_as(
                ClientIdentity::human("h"),
                crate::core::ClientProfile::human(),
            )
            .await
            .unwrap();
        let (serve, mut back) = serve_child(&socket, child.handle.clone());
        let bb_self = spawn_bare_broker(Vec::new());

        let err = claim(
            &child_row(),
            async { Ok(()) },
            SocketClient::new(socket.clone()).dial_peer(bb_self.handle.clone(), agent("parent")),
            Some("ignored".into()),
        )
        .await
        .err()
        .expect("a refused grant must fail the claim");
        assert!(err.to_string().contains("already taken"), "{err}");
        assert!(err.to_string().contains("/connect-peer"), "{err}");

        let mut edge = timeout(Duration::from_secs(5), back.recv())
            .await
            .expect("the child registered its back edge")
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while edge.controller.events.recv().await.is_some() {}
        })
        .await
        .expect("the dropped edge must close the connection");

        serve.abort();
        child.task.abort();
        bb_self.task.abort();
        let _ = std::fs::remove_file(&socket);
    }

    // Two callers race for an ended child. The one that brings it up holds the slot
    // (standing in for the spawner's) through its dial, so it is the supervisor and the
    // other, let in only afterwards, is refused.
    #[tokio::test]
    async fn the_caller_that_brings_a_child_up_supervises_it_and_a_racer_is_refused() {
        let socket = temp_socket();
        let child = spawn_bare_broker(Vec::new());
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        let ensure = || {
            let slot = slot.clone();
            let socket = socket.clone();
            let broker = child.handle.clone();
            async move {
                let mut held = slot.lock_owned().await;
                if held.is_none() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    *held = Some(serve_child(&socket, broker));
                }
                Ok::<_, anyhow::Error>(held)
            }
        };
        let (bb_a, bb_b) = (spawn_bare_broker(Vec::new()), spawn_bare_broker(Vec::new()));
        let row = child_row();
        let client = SocketClient::new(socket.clone());

        let (a, b) = tokio::join!(
            claim(
                &row,
                ensure(),
                client.dial_peer(bb_a.handle.clone(), agent("a")),
                None,
            ),
            claim(
                &row,
                ensure(),
                client.dial_peer(bb_b.handle.clone(), agent("b")),
                None,
            ),
        );
        let (won, lost) = match (a, b) {
            (Ok(reg), Err(e)) | (Err(e), Ok(reg)) => (reg, e),
            (a, b) => panic!(
                "exactly one claim must win, got {:?} and {:?}",
                a.map(|r| r.supervised),
                b.map(|r| r.supervised)
            ),
        };
        assert!(won.supervised);
        assert!(lost.to_string().contains("already taken"), "{lost}");

        if let Some((serve, _)) = slot.lock().await.take() {
            serve.abort();
        }
        for t in [child.task, bb_a.task, bb_b.task] {
            t.abort();
        }
        let _ = std::fs::remove_file(&socket);
    }

    // The target has no human attached, so the step-2 grant makes the dialer its supervisor.
    #[tokio::test]
    async fn a_live_unattended_session_is_dialed_and_supervised() {
        let path = temp_socket();
        let bb_target = spawn_bare_broker(Vec::new());
        let (target_reg_tx, _target_reg_rx) = mpsc::unbounded_channel();
        let serve = tokio::spawn(serve_socket(
            bind_listener(&path).unwrap(),
            bb_target.handle.clone(),
            PeerAccept {
                identity: agent("target"),
                registrar: target_reg_tx,
            },
            None,
        ));

        let bb_self = spawn_bare_broker(Vec::new());
        let client = SocketClient::new(path.clone());
        let edge = ensure_then(
            async { Ok(()) },
            client.dial_peer(bb_self.handle.clone(), agent("self")),
        )
        .await
        .expect("dial a live session");
        assert_eq!(edge.who.name, "target");
        assert!(edge.supervised);

        serve.abort();
        bb_target.task.abort();
        bb_self.task.abort();
        let _ = std::fs::remove_file(&path);
    }
}
