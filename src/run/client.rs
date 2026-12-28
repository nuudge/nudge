use anyhow::{Context, Result};
use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

use super::greeting::Greeter;
use super::{local_identity, peer_name, spawner};
use crate::cli::{Cli, Thinking};
use crate::coding;
use crate::coding::catalog;
use crate::core::store::{SessionRow, SessionStore};
use crate::core::{ClientIdentity, Controller, SessionHandle, is_listening};
use crate::llm::AnthropicProvider;
use crate::transport::client::{Lease, OwnerHandle};
use crate::transport::spawner::{HostMode, ThinkingMode};
use crate::transport::{Pairing, PairingCodes, RelayClient, SocketClient};
use crate::tui::{self, Listing, OpenTarget, Opened, Opener, Reply};

// Covers the host's shutdown after the lease closes, so a prompt `--resume` finds it gone.
const EXIT_WAIT: Duration = Duration::from_secs(10);
const GREETING_ROWS: usize = 50;
const GREETING_LOG: &str = "greeting.log";
const NO_KEY: &str = "Set ANTHROPIC_API_KEY (shell env, project .env, or ~/.nudge/config.env) to describe a session.";

// Plain `nudge` opens the greeting; a flag that names what to open skips it. Each session
// this TUI starts it owns: the spawner runs its host, and holding the lease keeps it up. A
// session that is already running is joined as a guest instead. A session from another
// directory is started there, with the environment the user's login shell gives it.
pub async fn run(cli: Cli) -> Result<()> {
    let opener = ClientOpener::new()?;
    let first = match direct_target(&cli) {
        // Before the TUI owns the screen, so a failure prints its cause.
        Some(target) => Some(opener.open_with(target, &StartOptions::from(&cli)).await?),
        None => {
            // Warm the spawner while the user picks, so Fresh costs what it does without
            // the greeting. A failure resurfaces from the open, which reports it.
            tokio::spawn(async {
                let _ = spawner::connect().await;
            });
            None
        }
    };
    let cwd = opener.cwd.display().to_string();
    let result = tui::run(
        &opener,
        opener.who.clone(),
        first,
        cwd,
        opener.theme.clone(),
    )
    .await;
    opener.leave().await;
    result
}

// A flag that names the session to open skips the greeting. `--thinking` and `--connect`
// configure the session they start, so they start a fresh one, as they always have.
fn direct_target(cli: &Cli) -> Option<OpenTarget> {
    match (&cli.attach, &cli.resume) {
        (Some(code), _) => Some(OpenTarget::Pairing(code.clone())),
        (None, Some(reference)) => Some(OpenTarget::Resume {
            id: reference.clone(),
        }),
        (None, None) if cli.thinking.is_some() || cli.connect.is_some() => Some(OpenTarget::Fresh),
        (None, None) => None,
    }
}

// What a CLI flag asks of the session it starts; the greeting starts sessions plainly.
#[derive(Default)]
struct StartOptions {
    thinking: Option<Thinking>,
    connect: Option<String>,
}

impl From<&Cli> for StartOptions {
    fn from(cli: &Cli) -> Self {
        Self {
            thinking: cli.thinking.clone(),
            connect: cli.connect.clone(),
        }
    }
}

// How a page reaches its session.
pub enum Link {
    // Dropping it closes the lease, which ends the session.
    Owner(OwnerHandle),
    // Holds no lease: leaving detaches, and the session keeps running under whoever owns
    // or supervises it.
    Guest(SocketClient),
    Relay(RelayClient),
}

impl SessionHandle for Link {
    async fn attach(&self, who: ClientIdentity) -> Option<Controller> {
        match self {
            Link::Owner(h) => h.attach(who).await,
            Link::Guest(c) => c.attach(who).await,
            Link::Relay(c) => c.attach(who).await,
        }
    }

    fn detach(&self) {
        match self {
            Link::Owner(h) => h.detach(),
            Link::Guest(c) => c.detach(),
            Link::Relay(c) => c.detach(),
        }
    }
}

struct Visit {
    id: String,
    socket: PathBuf,
    owner: bool,
    elsewhere: bool,
}

pub struct ClientOpener {
    cwd: PathBuf,
    who: ClientIdentity,
    // Loaded once, before the TUI owns the terminal: loading queries the terminal.
    theme: tui::Theme,
    // For the exit hints, in open order.
    visits: RefCell<Vec<Visit>>,
    // None without an API key.
    greeter: Option<Greeter<AnthropicProvider>>,
}

impl ClientOpener {
    fn new() -> Result<Self> {
        let cwd = std::env::current_dir().context("could not determine cwd")?;
        let greeter = std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
            .map(|key| {
                Greeter::new(
                    AnthropicProvider::new(key),
                    crate::config::greeting_model(),
                    cwd.display().to_string(),
                    Arc::new(coding::open_store),
                    coding::is_live,
                    open_greeting_log,
                )
            });
        Ok(Self {
            cwd,
            who: local_identity(),
            theme: tui::Theme::load(crate::config::theme_mode()?)?,
            visits: RefCell::new(Vec::new()),
            greeter,
        })
    }

    async fn open_with(&self, target: OpenTarget, options: &StartOptions) -> Result<Opened<Link>> {
        match target {
            OpenTarget::Pairing(code) => self.open_relay(&code, options).await,
            OpenTarget::Fresh => self.open_local(None, options).await,
            OpenTarget::Resume { id } => {
                let row = coding::resume_target(&id)?;
                self.open_local(Some(row), options).await
            }
        }
    }

    async fn open_local(
        &self,
        resumed: Option<SessionRow>,
        options: &StartOptions,
    ) -> Result<Opened<Link>> {
        let cwd = &self.cwd;
        let elsewhere = resumed.as_ref().and_then(|row| other_dir(row, cwd));
        if elsewhere.is_none() {
            // The host reads this same environment. Everything that can fail runs before a
            // new session's row exists, so a failed start leaves none behind.
            crate::config::Config::from_env()?;
        }
        let spawner = spawner::connect().await?;
        let fresh = resumed.is_none();
        let row = match resumed {
            Some(row) => row,
            None => coding::create_session()?,
        };
        let socket = coding::session_socket_path(&row.id)?;
        let mut args = vec!["--owned".to_string(), "--resume".into(), row.id.clone()];
        if let Some(thinking) = &options.thinking {
            args.extend(["--thinking".into(), thinking.as_display()]);
        }
        if let Some(target) = &options.connect {
            args.extend(["--connect".into(), target.clone()]);
        }
        let host = HostMode::Owned {
            thinking: options.thinking.as_ref().map(|t| match t {
                Thinking::Summarized => ThinkingMode::Summarized,
                Thinking::Omitted => ThinkingMode::Omitted,
            }),
            connect: options.connect.clone(),
        };
        let start_options: Vec<&str> = [
            options.thinking.is_some().then_some("--thinking"),
            options.connect.is_some().then_some("--connect"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let label = super::local_peer::label(&row);
        let client = SocketClient::new(socket.clone());
        let mut first_conn = Some(spawner);
        let (lease, controller) = take_seat(&client, &self.who, &label, &start_options, || {
            let conn = first_conn.take();
            let (args, host) = (args.clone(), host.clone());
            let (socket, label, elsewhere) = (&socket, &label, &elsewhere);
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
        let (link, codes, handoff) = match lease {
            Some(Lease {
                codes,
                status,
                handle,
            }) => (Link::Owner(handle), codes, Some(status)),
            None => (Link::Guest(client), None, None),
        };
        self.visits.borrow_mut().push(Visit {
            id: row.id.clone(),
            socket,
            owner: matches!(link, Link::Owner(_)),
            elsewhere: elsewhere.is_some(),
        });
        let mut cfg = self.ui_config(row.id.clone(), options, codes)?;
        cfg.session_name = row.name.clone();
        cfg.is_owner = matches!(link, Link::Owner(_));
        cfg.splash = fresh;
        Ok(Opened {
            cfg,
            link,
            controller,
            handoff,
        })
    }

    // A guest TUI on a remote session, by the pairing code from its host's QR. A session on
    // this machine opens with `--resume`, which also starts an ended one.
    async fn open_relay(&self, code: &str, options: &StartOptions) -> Result<Opened<Link>> {
        anyhow::ensure!(
            Pairing::is_code(code),
            "--attach takes a pairing code; open a session on this machine with nudge --resume {code}"
        );
        let pairing = Pairing::decode(code)?;
        let client = RelayClient::new(pairing.client_dial_url(), pairing.cipher);
        // `connect` rather than the silent `SessionHandle::attach`, so a connection failure
        // surfaces its cause.
        let controller = client
            .connect(None, self.who.clone())
            .await?
            .context("could not attach: the relay session has ended")?;
        // The host's SessionInfo, replayed first on attach, fills in the real session id.
        let cfg = self.ui_config("(connecting…)".into(), options, None)?;
        Ok(Opened {
            cfg,
            link: Link::Relay(client),
            controller,
            handoff: None,
        })
    }

    // Placeholders: the host's SessionInfo and Capabilities, replayed first on attach, fill
    // in the model, modes and model list.
    fn ui_config(
        &self,
        session_id: String,
        options: &StartOptions,
        codes: Option<PairingCodes>,
    ) -> Result<tui::UiConfig> {
        Ok(tui::UiConfig {
            session_id,
            session_name: None,
            auto: false,
            yolo: false,
            model: crate::config::default_model(),
            thinking_display: crate::config::resolve_thinking(options.thinking.as_ref())?,
            pairing_qr: codes.as_ref().map(|c| c.qr.clone()),
            pairing_code: codes.as_ref().map(|c| c.code.clone()),
            pairing_qr_watch: codes.as_ref().map(|c| c.qr_watch.clone()),
            pairing_code_watch: codes.as_ref().map(|c| c.code_watch.clone()),
            pairing_qr_agent: codes.as_ref().map(|c| c.qr_agent.clone()),
            pairing_code_agent: codes.as_ref().map(|c| c.code_agent.clone()),
            is_owner: false,
            user_name: self.who.name.clone(),
            models: Vec::new(),
            input_mode: coding::input_mode()?,
            save_input_mode: coding::set_input_mode,
            splash: false,
            theme: self.theme.clone(),
        })
    }

    // After the TUI has dropped every page: owned sessions are ending, so wait for them
    // before saying how to resume each.
    async fn leave(&self) {
        let mut visits = self.visits.take();
        let mut seen = std::collections::HashSet::new();
        visits.reverse();
        visits.retain(|v| seen.insert(v.id.clone()));
        visits.reverse();
        let deadline = tokio::time::Instant::now() + EXIT_WAIT;
        for v in visits.iter().filter(|v| v.owner) {
            while is_listening(&v.socket) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        for v in &visits {
            print_resume_hint(&v.id, is_listening(&v.socket), v.elsewhere);
        }
    }
}

impl Opener for ClientOpener {
    type Link = Link;

    fn open(&self, target: OpenTarget) -> impl Future<Output = Result<Opened<Link>>> {
        let options = StartOptions::default();
        async move { self.open_with(target, &options).await }
    }

    async fn ask(
        &self,
        message: String,
        activity: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Result<Reply> {
        match &self.greeter {
            Some(greeter) => greeter.ask(message, &activity).await,
            None => Ok(Reply {
                message: NO_KEY.into(),
                ..Reply::default()
            }),
        }
    }

    fn reset_ask(&self) {
        if let Some(greeter) = &self.greeter {
            greeter.reset();
        }
    }

    // Off the UI thread: a transcript search over a large store takes a noticeable while.
    fn find(&self, query: &str) -> impl Future<Output = Result<(Vec<Listing>, usize)>> + 'static {
        let query = query.to_string();
        async move {
            tokio::task::spawn_blocking(move || {
                listings(&coding::open_store()?, &query, coding::is_live)
            })
            .await?
        }
    }
}

fn open_greeting_log() -> Result<Box<dyn std::io::Write>> {
    let path = coding::run_dir()?.join(GREETING_LOG);
    Ok(Box::new(crate::logging::open_run_log(
        &path,
        chrono::Local::now(),
    )?))
}

// Global, top-level sessions: recent ones for an empty query, else catalog matches.
fn listings(
    store: &SessionStore,
    query: &str,
    live: impl Fn(&str) -> bool,
) -> Result<(Vec<Listing>, usize)> {
    if query.trim().is_empty() {
        let page = catalog::recent(store, None, GREETING_ROWS, live)?;
        let rows = page
            .items
            .into_iter()
            .map(|card| Listing { card, note: None })
            .collect();
        return Ok((rows, page.total));
    }
    let page = catalog::search(store, query, None, GREETING_ROWS, live)?;
    let rows = page
        .items
        .into_iter()
        .map(|hit| {
            let via = hit
                .via
                .map(|c| format!("via child {}: ", peer_name(c.name.as_deref(), &c.id)));
            let note = match (via, hit.excerpt) {
                (via, Some(e)) => Some(format!("{}{}", via.unwrap_or_default(), e.text)),
                (Some(via), None) => Some(via.trim_end_matches(": ").to_string()),
                (None, None) => None,
            };
            Listing {
                card: hit.card,
                note,
            }
        })
        .collect();
    Ok((rows, page.total))
}

// The session's own directory when it isn't `cwd`: this process's environment describes
// `cwd`, so the session must get one captured there instead.
fn other_dir(row: &SessionRow, cwd: &Path) -> Option<PathBuf> {
    (Path::new(&row.cwd) != cwd).then(|| PathBuf::from(&row.cwd))
}

const SEAT_TRIES: usize = 3;
const SEAT_RETRY_DELAY: Duration = Duration::from_millis(200);

// `ensure` has the session running and reports whether this call started it; its guard
// holds the spawner slot until the seat is taken: the lease when this call started the
// session, none as a guest. A session that ends between the answer
// and the guest attach (a lingering subagent exiting) goes back through `ensure`, which
// starts it again with this caller as owner. `start_options` configure a host as it
// starts, so a running session given any is refused rather than joined.
async fn take_seat<G, F, Fut>(
    client: &SocketClient,
    who: &ClientIdentity,
    label: &str,
    start_options: &[&str],
    mut ensure: F,
) -> Result<(Option<Lease>, Controller)>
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
            return Ok((Some(lease), controller));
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
            Ok(Some(controller)) => return Ok((None, controller)),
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
        assert!(seat.is_none(), "joined as a guest");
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
        assert!(seat.is_some(), "owned");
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
        assert!(seat.is_some(), "owned");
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

    // Closing an owner page drops its link: the lease closes and the host ends the
    // session. A guest page's link holds no lease.
    #[tokio::test]
    async fn dropping_an_owner_link_closes_the_lease_and_a_guest_link_does_not() {
        let path = temp_socket();
        let mut host = host_at(&path);
        let client = SocketClient::new(path.clone());
        let who = ClientIdentity::human("me");

        let (guest, _ctrl) = take_seat(&client, &who, "s", &[], || ready(false))
            .await
            .unwrap();
        assert!(guest.is_none());
        drop(Link::Guest(client.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(host.claimed.try_recv().is_err(), "a guest took the lease");

        let (lease, _ctrl) = take_seat(&client, &who, "s", &[], || ready(true))
            .await
            .unwrap();
        let link = Link::Owner(lease.unwrap().handle);
        tokio::time::timeout(Duration::from_secs(5), &mut host.claimed)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                host.handoff.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "the lease is open while the page is"
        );
        drop(link);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(
                host.handoff.try_recv(),
                Err(mpsc::error::TryRecvError::Disconnected)
            ),
            "closing the owner page closed the lease"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_greeting_lists_every_project_and_filters_through_catalog_search() {
        let store = crate::core::store::SessionStore::open_in_memory().unwrap();
        store.insert_session("a", "/one", None, None).unwrap();
        store.insert_session("b", "/two", None, None).unwrap();
        store.insert_session("c", "/two", Some("b"), None).unwrap();
        store.set_name("a", "auth-fix", None).unwrap();
        store.set_name("c", "relay-worker", None).unwrap();

        let (rows, total) = listings(&store, "  ", |id| id == "b").unwrap();
        assert_eq!(total, 2, "top-level sessions from both directories");
        let b = rows.iter().find(|r| r.card.id == "b").unwrap();
        assert!(b.card.live && b.card.children == 1 && b.note.is_none());

        let (rows, total) = listings(&store, "RELAY", |_| false).unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].card.id, "b", "a child's match surfaces its root");
        assert_eq!(rows[0].note.as_deref(), Some("via child relay-worker"));

        let (rows, _) = listings(&store, "auth", |_| false).unwrap();
        assert_eq!(rows[0].card.id, "a");
        assert!(
            listings(&store, "nothing-like-it", |_| false)
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn only_plain_nudge_opens_the_greeting() {
        use clap::Parser;
        let target = |args: &[&str]| {
            direct_target(&Cli::parse_from(
                std::iter::once("nudge").chain(args.iter().copied()),
            ))
        };
        assert_eq!(target(&[]), None);
        assert_eq!(
            target(&["--resume", "x"]),
            Some(OpenTarget::Resume { id: "x".into() })
        );
        assert_eq!(
            target(&["--attach", "nudge:c"]),
            Some(OpenTarget::Pairing("nudge:c".into()))
        );
        assert_eq!(target(&["--thinking", "omitted"]), Some(OpenTarget::Fresh));
        assert_eq!(target(&["--connect", "w"]), Some(OpenTarget::Fresh));
    }

    // `--attach` opens through the same opener as every other page.
    #[tokio::test]
    async fn a_pairing_code_routes_to_the_relay_and_a_local_reference_is_refused() {
        let opener = ClientOpener::new().unwrap();
        let open = |code: &str| opener.open(OpenTarget::Pairing(code.into()));
        let Err(err) = open("nudge:not*base64").await else {
            panic!("decoded a bad code")
        };
        assert!(err.to_string().contains("base64"), "{err}");
        let Err(err) = open("0e1b8a08").await else {
            panic!("took a session id for a pairing code")
        };
        assert_eq!(
            err.to_string(),
            "--attach takes a pairing code; open a session on this machine with nudge --resume 0e1b8a08"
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
