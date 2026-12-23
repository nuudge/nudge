use anyhow::{Context, Result};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;

use super::{local_identity, peer_name, spawner};
use crate::cli::{Cli, Thinking};
use crate::coding;
use crate::core::store::SessionRow;
use crate::core::{ClientIdentity, Controller, is_listening};
use crate::transport::SocketClient;
use crate::transport::client::Lease;
use crate::transport::spawner::{HostMode, ThinkingMode};
use crate::tui;

// Covers the host's shutdown after the lease closes, so a prompt `--resume` finds it gone.
const EXIT_WAIT: Duration = Duration::from_secs(10);

// Plain `nudge`: the spawner starts the session's host in this cwd with this env, and
// this process is its owner. Holding the lease is what keeps the session up. A session
// that is already running is joined as a guest instead. A resumed session from another
// directory is started there, with the environment the user's login shell gives it.
pub async fn run(cli: Cli) -> Result<()> {
    let cwd = std::env::current_dir().context("could not determine cwd")?;
    let resumed = cli
        .resume
        .as_deref()
        .map(coding::resume_target)
        .transpose()?;
    let elsewhere = resumed.as_ref().and_then(|row| other_dir(row, &cwd));
    if elsewhere.is_none() {
        // The host reads this same environment. Everything that can fail runs before a
        // new session's row exists, so a failed start leaves none behind.
        crate::config::Config::from_env()?;
    }
    let spawner = spawner::connect().await?;
    let row = match resumed {
        Some(row) => row,
        None => coding::create_session()?,
    };
    let socket = coding::session_socket_path(&row.id)?;
    let mut args = vec!["--owned".to_string(), "--resume".into(), row.id.clone()];
    if let Some(thinking) = &cli.thinking {
        args.extend(["--thinking".into(), thinking.as_display()]);
    }
    if let Some(target) = &cli.connect {
        args.extend(["--connect".into(), target.clone()]);
    }
    let host = HostMode::Owned {
        thinking: cli.thinking.as_ref().map(|t| match t {
            Thinking::Summarized => ThinkingMode::Summarized,
            Thinking::Omitted => ThinkingMode::Omitted,
        }),
        connect: cli.connect.clone(),
    };
    let start_options: Vec<&str> = [
        cli.thinking.is_some().then_some("--thinking"),
        cli.connect.is_some().then_some("--connect"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let label = super::local_peer::label(&row);
    let client = SocketClient::new(socket.clone());
    let who = local_identity();
    let mut first_conn = Some(spawner);
    let (seat, controller) = take_seat(&client, &who, &label, &start_options, || {
        let conn = first_conn.take();
        let (args, host) = (args.clone(), host.clone());
        let (cwd, socket, label, elsewhere) = (&cwd, &socket, &label, &elsewhere);
        let id = &row.id;
        async move {
            let conn = match conn {
                Some(conn) => conn,
                None => spawner::connect().await?,
            };
            let ensured = match elsewhere {
                None => spawner::ensure_session(conn, args, cwd, socket).await,
                Some(dir) => spawner::ensure_in_dir(conn, id, dir, host).await,
            }
            .with_context(|| format!("starting session {label}"))?;
            Ok((ensured.started, ensured))
        }
    })
    .await?;
    let codes = match &seat {
        Seat::Owner(lease) => lease.codes.clone(),
        Seat::Guest => None,
    };
    // Placeholders: the host's SessionInfo and Capabilities, replayed first on attach,
    // fill in the model, modes and model list.
    let ui_cfg = tui::UiConfig {
        session_id: row.id.clone(),
        session_name: row.name.clone(),
        auto: false,
        yolo: false,
        model: crate::config::default_model(),
        thinking_display: crate::config::resolve_thinking(cli.thinking.as_ref())?,
        pairing_qr: codes.as_ref().map(|c| c.qr.clone()),
        pairing_code: codes.as_ref().map(|c| c.code.clone()),
        pairing_qr_watch: codes.as_ref().map(|c| c.qr_watch.clone()),
        pairing_code_watch: codes.as_ref().map(|c| c.code_watch.clone()),
        pairing_qr_agent: codes.as_ref().map(|c| c.qr_agent.clone()),
        pairing_code_agent: codes.as_ref().map(|c| c.code_agent.clone()),
        is_owner: matches!(seat, Seat::Owner(_)),
        user_name: who.name.clone(),
        models: Vec::new(),
        input_mode: coding::input_mode()?,
        save_input_mode: coding::set_input_mode,
        splash: cli.resume.is_none(),
        theme: tui::Theme::load(crate::config::theme_mode()?)?,
    };
    let result = match seat {
        Seat::Owner(lease) => {
            let result = tui::run(&lease.handle, ui_cfg, who, controller, Some(lease.status)).await;
            drop(lease.handle);
            let deadline = tokio::time::Instant::now() + EXIT_WAIT;
            while is_listening(&socket) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result
        }
        Seat::Guest => tui::run(&client, ui_cfg, who, controller, None).await,
    };
    print_resume_hint(&row.id, is_listening(&socket), elsewhere.is_some());
    result
}

// The session's own directory when it isn't `cwd`: this process's environment describes
// `cwd`, so the session must get one captured there instead.
fn other_dir(row: &SessionRow, cwd: &Path) -> Option<PathBuf> {
    (Path::new(&row.cwd) != cwd).then(|| PathBuf::from(&row.cwd))
}

const SEAT_TRIES: usize = 3;
const SEAT_RETRY_DELAY: Duration = Duration::from_millis(200);

enum Seat {
    Owner(Lease),
    // Holds no lease: leaving detaches, and the session keeps running under whoever
    // owns or supervises it.
    Guest,
}

// `ensure` has the session running and reports whether this call started it; its guard
// holds the spawner slot until the seat is taken. A session that ends between the answer
// and the guest attach (a lingering subagent exiting) goes back through `ensure`, which
// starts it again with this caller as owner. `start_options` configure a host as it
// starts, so a running session given any is refused rather than joined.
async fn take_seat<G, F, Fut>(
    client: &SocketClient,
    who: &ClientIdentity,
    label: &str,
    start_options: &[&str],
    mut ensure: F,
) -> Result<(Seat, Controller)>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(bool, G)>>,
{
    let mut last_error = None;
    for _ in 0..SEAT_TRIES {
        let (started, slot) = ensure().await?;
        if started {
            let lease = client
                .own()
                .await?
                .with_context(|| format!("session {label} already has an owner"))?;
            drop(slot);
            let controller = client
                .connect(None, who.clone())
                .await?
                .with_context(|| format!("session {label} ended while starting"))?;
            return Ok((Seat::Owner(lease), controller));
        }
        if !start_options.is_empty() {
            let verb = if start_options.len() == 1 {
                "applies"
            } else {
                "apply"
            };
            anyhow::bail!(
                "session {label} is already running; {} only {verb} when starting it",
                start_options.join(" and ")
            );
        }
        match client.connect(None, who.clone()).await {
            Ok(Some(controller)) => return Ok((Seat::Guest, controller)),
            Ok(None) => last_error = Some(anyhow::anyhow!("it refused the attach")),
            Err(e) => last_error = Some(e),
        }
        drop(slot);
        tokio::time::sleep(SEAT_RETRY_DELAY).await;
    }
    let cause = last_error.expect("every failed try records its error");
    Err(cause.context(format!("session {label} ended while attaching")))
}

// Read back from the store, not the startup copy, so a mid-session /rename is honoured.
// Several sessions may share a name; --resume picks the most recently active, which is
// the one just closed. A name resolves only in its own directory, so from elsewhere the
// hint uses the short id.
fn print_resume_hint(session_id: &str, running: bool, elsewhere: bool) {
    match coding::find_session(session_id) {
        Ok(row) => {
            let name = if elsewhere { None } else { row.name.as_deref() };
            let reference = shell_quote(&peer_name(name, &row.id));
            if running {
                println!(
                    "Left session {reference} running. Rejoin it with: nudge --resume {reference}"
                );
            } else {
                println!("Resume this session with: nudge --resume {reference}");
            }
        }
        Err(e) => warn!("no resume hint: {e:#}"),
    }
}

// /rename accepts any text, so the printed command must survive a paste into a shell.
fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::host::{BareBroker, spawn_bare_broker};
    use crate::transport::{OwnerSeat, PeerAccept, bind_listener, serve_socket};
    use std::path::{Path, PathBuf};
    use tokio::sync::{mpsc, oneshot};

    struct Host {
        broker: BareBroker,
        serve: tokio::task::JoinHandle<()>,
        claimed: oneshot::Receiver<()>,
        handoff: mpsc::UnboundedReceiver<()>,
        _status: mpsc::Sender<crate::core::HandoffStatus>,
    }

    impl Drop for Host {
        fn drop(&mut self) {
            self.serve.abort();
            self.broker.task.abort();
        }
    }

    // An `--owned` host's socket side, with its lease observable.
    fn host_at(path: &Path) -> Host {
        let broker = spawn_bare_broker(Vec::new());
        let (claimed_tx, claimed) = oneshot::channel();
        let (handoff_tx, handoff) = mpsc::unbounded_channel();
        let (status, status_rx) = mpsc::channel(8);
        let seat = OwnerSeat {
            codes: None,
            claimed: claimed_tx,
            handoff: handoff_tx,
            status: status_rx,
        };
        let (registrar, _) = mpsc::unbounded_channel();
        let serve = tokio::spawn(serve_socket(
            bind_listener(path).unwrap(),
            broker.handle.clone(),
            PeerAccept {
                identity: ClientIdentity::human("host"),
                registrar,
            },
            Some(seat),
        ));
        Host {
            broker,
            serve,
            claimed,
            handoff,
            _status: status,
        }
    }

    fn temp_socket() -> PathBuf {
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        std::env::temp_dir().join(format!("seat-{token}.sock"))
    }

    fn ready(started: bool) -> std::future::Ready<Result<(bool, ())>> {
        std::future::ready(Ok((started, ())))
    }

    #[tokio::test]
    async fn a_running_session_is_joined_as_a_guest_without_its_lease() {
        let path = temp_socket();
        let mut host = host_at(&path);
        let client = SocketClient::new(path.clone());
        let who = ClientIdentity::human("me");

        let (seat, guest) = take_seat(&client, &who, "s", &[], || ready(false))
            .await
            .unwrap();
        assert!(matches!(seat, Seat::Guest));
        assert!(
            host.claimed.try_recv().is_err(),
            "the guest claimed the lease"
        );
        let lease = client.own().await.unwrap();
        assert!(lease.is_some(), "the lease is still free for an owner");

        drop(guest);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(
                host.handoff.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "the guest leaving closed the owner's lease"
        );
        assert!(
            client.connect(None, who).await.unwrap().is_some(),
            "the session ended with the guest"
        );
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn a_started_session_is_owned() {
        let path = temp_socket();
        let mut host = host_at(&path);
        let client = SocketClient::new(path.clone());

        let (seat, _ctrl) = take_seat(&client, &ClientIdentity::human("me"), "s", &[], || {
            ready(true)
        })
        .await
        .unwrap();
        assert!(matches!(seat, Seat::Owner(_)));
        tokio::time::timeout(Duration::from_secs(5), &mut host.claimed)
            .await
            .expect("the host never learned it was claimed")
            .unwrap();
        assert!(client.own().await.unwrap().is_none(), "a second lease");
        std::fs::remove_file(&path).ok();
    }

    // The session ends between the spawner's "already running" and the attach; the
    // retry finds it gone, so the spawner starts it again and this caller owns it.
    #[tokio::test]
    async fn a_session_that_ends_before_the_guest_attach_is_started_and_owned() {
        let path = temp_socket();
        let client = SocketClient::new(path.clone());
        let mut calls = 0;
        let mut host = None;
        let (seat, _ctrl) = take_seat(&client, &ClientIdentity::human("me"), "s", &[], || {
            calls += 1;
            let started = calls > 1;
            if started {
                host = Some(host_at(&path));
            }
            ready(started)
        })
        .await
        .unwrap();
        assert!(matches!(seat, Seat::Owner(_)));
        assert_eq!(calls, 2, "one retry through ensure");
        drop(host);
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn a_session_that_keeps_vanishing_fails_instead_of_hanging() {
        let path = temp_socket();
        let client = SocketClient::new(path);
        let mut tries = 0;
        let Err(err) = take_seat(&client, &ClientIdentity::human("me"), "worker", &[], || {
            tries += 1;
            ready(false)
        })
        .await
        else {
            panic!("attached to a session that isn't there");
        };
        assert_eq!(tries, SEAT_TRIES);
        assert!(
            err.to_string()
                .starts_with("session worker ended while attaching"),
            "{err:#}"
        );
    }

    // Same and other directory alike: the check sits after either ensure answers.
    #[tokio::test]
    async fn a_running_session_given_start_options_is_refused_not_joined() {
        let path = temp_socket();
        let mut host = host_at(&path);
        let client = SocketClient::new(path.clone());
        let who = ClientIdentity::human("me");
        for (options, want) in [
            (
                &["--thinking"][..],
                "session s is already running; --thinking only applies when starting it",
            ),
            (
                &["--thinking", "--connect"][..],
                "session s is already running; --thinking and --connect only apply when starting it",
            ),
        ] {
            let mut tries = 0;
            let Err(err) = take_seat(&client, &who, "s", options, || {
                tries += 1;
                ready(false)
            })
            .await
            else {
                panic!("joined a running session despite {options:?}");
            };
            assert_eq!(err.to_string(), want);
            assert_eq!(tries, 1, "no retry");
        }
        assert!(host.claimed.try_recv().is_err(), "the lease was claimed");
        assert!(
            client.own().await.unwrap().is_some(),
            "the session is untouched, its lease still free"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn only_a_session_from_another_directory_is_started_in_its_own() {
        let store = crate::core::store::SessionStore::open_in_memory().unwrap();
        store.insert_session("abc", "/proj", None, None).unwrap();
        let row = store.session("abc").unwrap().unwrap();
        assert_eq!(other_dir(&row, Path::new("/proj")), None);
        assert_eq!(
            other_dir(&row, Path::new("/elsewhere")),
            Some(PathBuf::from("/proj"))
        );
    }

    #[test]
    fn resume_label_is_the_name_or_short_id_quoted_for_the_shell() {
        let id = "0e1b8a08-1111-2222-3333-444444444444";
        assert_eq!(shell_quote(&peer_name(None, id)), "0e1b8a08");
        assert_eq!(shell_quote(&peer_name(Some("auth-fix"), id)), "auth-fix");
        assert_eq!(shell_quote(&peer_name(Some("my fix"), id)), "'my fix'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}
