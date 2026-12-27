use anyhow::Result;
use serde_json::Value;
use std::path::PathBuf;
use tokio::sync::{mpsc, watch};

use super::{AgentConfig, AgentIo, Backend, LoopInput, run_agent};
use crate::core::control::peers::{peer_notice, register_edge, supervise_peer_event};
use crate::core::control::{ControlInit, McpControl, SessionMeta};
use crate::core::events::{AgentEvent, ControllerEvent, SenderRole, UiEvent};
use crate::core::host::Controller;
use crate::core::identity::{Author, ClientIdentity, ClientKind};
use crate::core::peer::{PeerFactory, PeerRegistration, PeerSet, SpawnRequest};
use crate::core::session::{Session, SessionMode};
use crate::core::store::{SessionState, SessionStore};
use crate::core::{SessionHandle, SessionHost};
use crate::llm::{ContentBlock, Message, Provider, Request, Response, SystemBlock, Usage};

struct FakeProvider;
impl Provider for FakeProvider {
    async fn complete(&self, _req: &Request<'_>) -> Result<Response> {
        Ok(Response {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop_reason: "end_turn".into(),
            usage: Usage::default(),
            container_id: None,
            warning: None,
            context_cleared: None,
        })
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

struct RecordingProvider {
    seen: std::sync::Arc<std::sync::Mutex<Vec<Message>>>,
}
impl Provider for RecordingProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        *self.seen.lock().unwrap() = req.messages.to_vec();
        Ok(Response {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop_reason: "end_turn".into(),
            usage: Usage::default(),
            container_id: None,
            warning: None,
            context_cleared: None,
        })
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

// Panics once its scripted responses run out, so an unexpected extra call fails the test.
struct ScriptedProvider {
    responses: std::sync::Mutex<Vec<Response>>,
    seen_messages: std::sync::Arc<std::sync::Mutex<Vec<Message>>>,
    seen_tools: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}
impl Provider for ScriptedProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        *self.seen_messages.lock().unwrap() = req.messages.to_vec();
        *self.seen_tools.lock().unwrap() = req
            .tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
            .collect();
        Ok(self.responses.lock().unwrap().remove(0))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

struct SystemLogProvider {
    responses: std::sync::Mutex<Vec<Response>>,
    seen_system: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
}
impl Provider for SystemLogProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        self.seen_system
            .lock()
            .unwrap()
            .push(req.system.iter().map(|b| b.text.clone()).collect());
        Ok(self.responses.lock().unwrap().remove(0))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

fn tool_use_response(name: &str, input: Value) -> Response {
    Response {
        content: vec![ContentBlock::ToolUse {
            id: "tu1".into(),
            name: name.into(),
            input,
        }],
        stop_reason: "tool_use".into(),
        usage: Usage::default(),
        container_id: None,
        warning: None,
        context_cleared: None,
    }
}

fn end_turn_response(text: &str) -> Response {
    Response {
        content: vec![ContentBlock::Text { text: text.into() }],
        stop_reason: "end_turn".into(),
        usage: Usage::default(),
        container_id: None,
        warning: None,
        context_cleared: None,
    }
}

// `fail_on` is 1-indexed.
struct FailOnNthProvider {
    calls: std::sync::Mutex<usize>,
    fail_on: usize,
}
impl Provider for FailOnNthProvider {
    async fn complete(&self, _req: &Request<'_>) -> Result<Response> {
        let mut n = self.calls.lock().unwrap();
        *n += 1;
        if *n == self.fail_on {
            anyhow::bail!("simulated provider failure");
        }
        Ok(end_turn_response("ok"))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

// Holds every `complete` until the test releases it, so a test can keep a turn running
// and check what still answers.
struct Parked<P> {
    inner: P,
    entered: mpsc::UnboundedSender<()>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}
impl<P: Provider + Sync> Provider for Parked<P> {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        let _ = self.entered.send(());
        self.permits.acquire().await?.forget();
        self.inner.complete(req).await
    }
    async fn count_tokens(&self, req: &Request<'_>) -> Result<u64> {
        self.inner.count_tokens(req).await
    }
}

struct Gate {
    entered: mpsc::UnboundedReceiver<()>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}
impl Gate {
    async fn parked(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.entered.recv())
            .await
            .expect("the provider was never called")
            .unwrap();
    }
    fn release(&self, calls: usize) {
        self.permits.add_permits(calls);
    }
}

fn parked<P>(inner: P) -> (Parked<P>, Gate) {
    let (entered_tx, entered) = mpsc::unbounded_channel();
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    (
        Parked {
            inner,
            entered: entered_tx,
            permits: permits.clone(),
        },
        Gate { entered, permits },
    )
}

struct FakeBackend;
impl Backend for FakeBackend {
    fn system_blocks(&self) -> Vec<SystemBlock> {
        Vec::new()
    }
    fn tool_schemas(&self) -> (Vec<Value>, Option<usize>) {
        (Vec::new(), None)
    }
    fn tool_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    fn requires_permission(&self, name: &str) -> bool {
        name == "GatedTool"
    }
    fn permission_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    async fn execute(
        &mut self,
        _name: &str,
        _input: &Value,
        _notify: &mpsc::Sender<AgentEvent>,
    ) -> Result<String> {
        Ok(String::new())
    }
}

// One server, `srv`. Each load waits for a permit, so a test can hold one open.
#[derive(Clone)]
struct FakeMcp {
    loaded: std::sync::Arc<std::sync::Mutex<bool>>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}
impl FakeMcp {
    fn with_permits(permits: usize) -> Self {
        Self {
            loaded: Default::default(),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(permits)),
        }
    }
}
impl McpControl for FakeMcp {
    fn catalog(&self) -> Vec<crate::core::McpServerInfo> {
        vec![crate::core::McpServerInfo {
            name: "srv".into(),
            description: Some("fake".into()),
            loaded: *self.loaded.lock().unwrap(),
        }]
    }
    fn status(&self) -> String {
        let state = if *self.loaded.lock().unwrap() {
            "loaded (1 tools)"
        } else {
            "available"
        };
        format!("[mcp] servers:\n  srv — {state}")
    }
    fn unload(&self, name: &str) -> String {
        if std::mem::take(&mut *self.loaded.lock().unwrap()) {
            format!("[mcp] unloaded '{name}'")
        } else {
            format!("[mcp] unload '{name}' failed: server '{name}' is not loaded")
        }
    }
    fn load(
        &self,
        name: String,
        _notify: mpsc::Sender<AgentEvent>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>> {
        let fake = self.clone();
        Box::pin(async move {
            fake.permits.acquire().await.unwrap().forget();
            *fake.loaded.lock().unwrap() = true;
            format!("[mcp] loaded '{name}' (1 tools) — available from the agent's next request")
        })
    }
}

fn mk_cfg() -> AgentConfig {
    AgentConfig {
        max_tokens: 64,
        max_iterations: 4,
        thinking_display: "omitted".into(),
    }
}

fn mk_state(mode: SessionMode) -> SessionMeta {
    SessionMeta {
        model: "fake-model".into(),
        mode,
        name: None,
        branch: None,
        summary: None,
    }
}

// For a loop driven without a broker: the state never changes.
fn fixed_state(mode: SessionMode) -> watch::Receiver<SessionMeta> {
    watch::channel(mk_state(mode)).1
}

// The control plane's own connection to the session's store, as the composition root
// opens it.
fn mk_control(dir: &std::path::Path, mode: SessionMode) -> ControlInit {
    ControlInit {
        seed: Vec::new(),
        state: mk_state(mode),
        store: SessionStore::open(&dir.join("nudge.db")).unwrap(),
        mcp: std::sync::Arc::new(FakeMcp::with_permits(tokio::sync::Semaphore::MAX_PERMITS)),
        models: Vec::new(),
    }
}

fn mk_session() -> (Session, PathBuf) {
    let dir = std::env::temp_dir().join(format!("nudge-agent-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = SessionStore::open(&dir.join("nudge.db")).unwrap();
    let session = Session::create(dir.clone(), store).unwrap();
    (session, dir)
}

// The role the broker would derive for this identity.
fn author(who: ClientIdentity) -> Author {
    let role = match who.kind {
        ClientKind::Human => SenderRole::Supervisor,
        ClientKind::Agent => SenderRole::Peer,
    };
    Author { who, role }
}

fn agent_who(name: &str) -> ClientIdentity {
    ClientIdentity {
        kind: ClientKind::Agent,
        name: name.into(),
        session_id: None,
        task: None,
    }
}

fn mk_io(
    ui_rx: mpsc::UnboundedReceiver<LoopInput>,
    agent_tx: mpsc::Sender<AgentEvent>,
    peers: PeerSet,
    register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
) -> AgentIo {
    let (inputs, peer_rx) = mpsc::unbounded_channel();
    pump_peers(peers.clone(), register_rx, agent_tx.downgrade(), inputs);
    AgentIo {
        ui_rx,
        peer_rx,
        agent_tx,
        peers,
        peer_factory: None,
        self_handle: crate::core::host::spawn_bare_broker(Vec::new()).handle,
        multi_driver: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        state: fixed_state(SessionMode::Normal),
        branch: watch::channel(None).0,
    }
}

// Runs the broker's own peer half for a loop driven without a broker, delivering its
// notices straight to the loop's event channel. Ends with the loop.
fn pump_peers(
    peers: PeerSet,
    register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
    agent_tx: mpsc::WeakSender<AgentEvent>,
    inputs: mpsc::UnboundedSender<super::supervision::PeerInput>,
) {
    use crate::core::control::peers::{BrokerPeers, PeerUpdate};

    let loop_end = inputs.clone();
    let mut half = BrokerPeers::new(peers, register_rx, inputs);
    tokio::spawn(async move {
        loop {
            let update = tokio::select! {
                // The loop dropped its check-in receiver: it ended.
                _ = loop_end.closed() => return,
                update = half.next() => update,
            };
            // A roster change only feeds Capabilities, which the control plane builds.
            let PeerUpdate::Observed { notices, input } = update else {
                continue;
            };
            let Some(tx) = agent_tx.upgrade() else {
                return;
            };
            for ev in notices {
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            half.forward(input);
        }
    });
}

// The loop's Controller, plus far ends to inject peer events and see what the loop sends.
fn fake_peer() -> (
    Controller,
    mpsc::UnboundedSender<ControllerEvent>,
    mpsc::Receiver<UiEvent>,
) {
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (ui_tx, ui_rx) = mpsc::channel(16);
    (
        Controller {
            events: ev_rx,
            ui_tx,
        },
        ev_tx,
        ui_rx,
    )
}

#[tokio::test]
async fn peer_activity_surfaces_as_peer_activity() {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let (reg_tx, reg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), Some(reg_rx)),
    ));

    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    reg_tx
        .send(supervised_reg(peer_ctrl, agent_who("child-1")))
        .unwrap();
    peer_ev
        .send(ControllerEvent::AssistantText {
            text: "peer working".into(),
        })
        .unwrap();

    let mut saw = None;
    while let Some(ev) = agent_rx.recv().await {
        if let AgentEvent::PeerActivity { peer, text } = ev {
            saw = Some((peer, text));
            break;
        }
    }
    let (peer, text) = saw.expect("expected PeerActivity");
    assert_eq!(peer, "child-1");
    assert!(
        text.contains("child-1"),
        "notice should name the peer: {text}"
    );
    assert!(
        text.contains("peer working"),
        "notice should carry the activity: {text}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Uses the real `SessionHost::spawn` wiring (`PeerWiring.register_rx`), not `mk_io`.
#[tokio::test]
async fn runtime_registration_through_spawn_wiring_lands_in_the_loop() {
    use crate::core::PeerWiring;

    let (session, dir) = mk_session();
    let (peer_reg_tx, peer_reg_rx) = mpsc::unbounded_channel();
    let host = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        PeerWiring {
            factory: None,
            initial_peers: PeerSet::default(),
            register_rx: Some(peer_reg_rx),
            dialer: None,
            lister: None,
        },
    );

    let mut ctrl = host
        .attach(ClientIdentity::human("watcher"))
        .await
        .expect("initial attach");

    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peer_reg_tx
        .send(PeerRegistration::new(peer_ctrl, agent_who("remote-1")))
        .unwrap();

    let saw_peer = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut saw_notice = false;
        loop {
            match ctrl.events.recv().await {
                Some(ControllerEvent::Notice { text, .. })
                    if text.contains("connected to peer remote-1") =>
                {
                    saw_notice = true;
                }
                Some(ControllerEvent::Capabilities { peers, .. })
                    if peers.iter().any(|p| p.name == "remote-1") =>
                {
                    break saw_notice;
                }
                Some(_) => continue,
                None => break false,
            }
        }
    })
    .await
    .expect("timed out waiting for the peer to appear in Capabilities");
    assert!(
        saw_peer,
        "the registered peer must appear in the roster and announce a connect Notice"
    );

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A stub dialer stands in for the network: it records the code and registers a peer.
#[tokio::test]
async fn connect_peer_command_invokes_dialer_and_registers_edge() {
    use crate::core::{BrokerHandle, PeerDialer, PeerWiring};

    let (session, dir) = mk_session();
    let (reg_tx, reg_rx) = mpsc::unbounded_channel::<PeerRegistration>();
    let (code_tx, mut code_rx) = mpsc::unbounded_channel::<String>();

    let dialer: PeerDialer = Box::new(move |code: String, _self: BrokerHandle| {
        let reg_tx = reg_tx.clone();
        let code_tx = code_tx.clone();
        Box::pin(async move {
            let _ = code_tx.send(code);
            let (ev_tx, ev_rx) = mpsc::unbounded_channel::<ControllerEvent>();
            let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>(16);
            // Hold the far ends so the registered peer isn't reaped before we observe it.
            tokio::spawn(async move {
                let _keep = (ev_tx, ui_rx);
                std::future::pending::<()>().await;
            });
            reg_tx
                .send(PeerRegistration::new(
                    Controller {
                        events: ev_rx,
                        ui_tx,
                    },
                    agent_who("remote-peer"),
                ))
                .map_err(|_| anyhow::anyhow!("loop gone"))?;
            Ok(())
        })
    });

    let host = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        PeerWiring {
            factory: None,
            initial_peers: PeerSet::default(),
            register_rx: Some(reg_rx),
            dialer: Some(dialer),
            lister: None,
        },
    );
    let mut ctrl = host
        .attach(ClientIdentity::human("watcher"))
        .await
        .expect("attach");

    ctrl.ui_tx
        .send(UiEvent::Command {
            line: "/connect-peer nudge:pastedcode".into(),
        })
        .await
        .unwrap();

    let got = tokio::time::timeout(std::time::Duration::from_secs(5), code_rx.recv())
        .await
        .expect("dialer was not invoked")
        .expect("code");
    assert_eq!(got, "nudge:pastedcode");

    let landed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ctrl.events.recv().await {
                Some(ControllerEvent::Capabilities { peers, .. })
                    if peers.iter().any(|p| p.name == "remote-peer") =>
                {
                    break true;
                }
                Some(_) => continue,
                None => break false,
            }
        }
    })
    .await
    .expect("timed out waiting for the peer in Capabilities");
    assert!(landed, "the dialed peer must appear in the roster");

    // A session reference is routed by the composition root, so it arrives untouched.
    ctrl.ui_tx
        .send(UiEvent::Command {
            line: "/connect-peer  my-session ".into(),
        })
        .await
        .unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), code_rx.recv())
        .await
        .expect("dialer was not invoked")
        .expect("reference");
    assert_eq!(got, "my-session");

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

async fn notice_containing(ctrl: &mut Controller, want: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ctrl.events.recv().await {
                Some(ControllerEvent::Notice { text, .. }) if text.contains(want) => break,
                Some(_) => continue,
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no Notice containing {want:?}"));
}

#[tokio::test]
async fn a_failed_connect_peer_is_a_notice_and_the_session_carries_on() {
    use crate::core::{BrokerHandle, PeerDialer, PeerWiring};

    let (session, dir) = mk_session();
    let dialer: PeerDialer = Box::new(|_target: String, _self: BrokerHandle| {
        Box::pin(async { Err(anyhow::anyhow!("session worker didn't start")) })
    });
    let host = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        PeerWiring {
            factory: None,
            initial_peers: PeerSet::default(),
            register_rx: None,
            dialer: Some(dialer),
            lister: None,
        },
    );
    let mut ctrl = host.attach(ClientIdentity::human("me")).await.unwrap();

    ctrl.ui_tx
        .send(UiEvent::Command {
            line: "/connect-peer worker".into(),
        })
        .await
        .unwrap();
    notice_containing(
        &mut ctrl,
        "could not connect to peer: session worker didn't start",
    )
    .await;

    ctrl.ui_tx
        .send(UiEvent::Command {
            line: "/peers".into(),
        })
        .await
        .unwrap();
    notice_containing(&mut ctrl, "peer").await;

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn supervised_reg(controller: Controller, who: ClientIdentity) -> PeerRegistration {
    PeerRegistration::forward(controller, who, true)
}

#[test]
fn only_a_lost_supervised_edge_alerts_the_model() {
    use super::supervision::PeerInput;

    let peers = PeerSet::default();
    let mut far_ends = Vec::new();
    let mut add = |name: &str, supervised: bool| {
        let (ctrl, ev, ui) = fake_peer();
        far_ends.push((ev, ui));
        peers.register(PeerRegistration::forward(ctrl, agent_who(name), supervised));
        peers.find(name).unwrap().unwrap()
    };
    let child = add("child-1", true);
    let plain = add("plain", false);
    let dismissed = add("dismissed", true);
    peers.remove(dismissed);

    match supervise_peer_event(&peers, child, None) {
        (_, Some(PeerInput::Alert(text))) => assert!(
            text.starts_with("[peer child-1] disconnected unexpectedly"),
            "{text}"
        ),
        _ => panic!("a lost supervised child must alert the model"),
    }
    let (notices, input) = supervise_peer_event(&peers, plain, None);
    assert_eq!(notices.len(), 1, "a plain peer's loss is still a notice");
    assert!(
        input.is_none(),
        "a plain peer's loss is not the model's business"
    );
    let (notices, input) = supervise_peer_event(&peers, dismissed, None);
    assert!(
        notices.is_empty() && input.is_none(),
        "a dismissed edge is not lost"
    );
}

// A supervised child and the broker's peer half watching it, on paused time.
fn watched_child() -> (
    crate::core::control::peers::BrokerPeers,
    mpsc::UnboundedSender<ControllerEvent>,
    mpsc::Receiver<UiEvent>,
) {
    let peers = PeerSet::default();
    let (ctrl, ev, ui) = fake_peer();
    peers.register(supervised_reg(ctrl, agent_who("child-1")));
    let half =
        crate::core::control::peers::BrokerPeers::new(peers, None, mpsc::unbounded_channel().0);
    (half, ev, ui)
}

// `None` if no alert comes within `within`.
async fn next_alert(
    half: &mut crate::core::control::peers::BrokerPeers,
    within: std::time::Duration,
) -> Option<String> {
    use super::supervision::PeerInput;
    use crate::core::control::peers::PeerUpdate;

    tokio::time::timeout(within, async {
        loop {
            if let PeerUpdate::Observed {
                input: Some(PeerInput::Alert(text)),
                ..
            } = half.next().await
            {
                return text;
            }
        }
    })
    .await
    .ok()
}

fn busy_event() -> ControllerEvent {
    ControllerEvent::UserMessage {
        text: "task".into(),
        sender: "parent".into(),
        role: SenderRole::Supervised,
    }
}

const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn a_busy_child_gone_silent_alerts_once_per_silent_stretch() {
    let (mut half, ev, _ui) = watched_child();
    let started = tokio::time::Instant::now();
    ev.send(busy_event()).unwrap();

    let text = next_alert(&mut half, 20 * MINUTE)
        .await
        .expect("a silent busy child must alert");
    assert!(started.elapsed() >= 15 * MINUTE, "{:?}", started.elapsed());
    assert!(
        text.starts_with("[peer child-1] has been mid-turn with no activity for 15 min"),
        "{text}"
    );
    assert!(
        next_alert(&mut half, 60 * MINUTE).await.is_none(),
        "one alert per silent stretch"
    );

    ev.send(ControllerEvent::AssistantText {
        text: "still here".into(),
    })
    .unwrap();
    assert!(
        next_alert(&mut half, 20 * MINUTE).await.is_some(),
        "activity re-arms the watchdog"
    );
}

#[tokio::test(start_paused = true)]
async fn an_idle_child_or_one_awaiting_a_verdict_is_not_silent() {
    let (mut half, ev, _ui) = watched_child();
    ev.send(busy_event()).unwrap();
    ev.send(ControllerEvent::TurnComplete).unwrap();
    assert!(next_alert(&mut half, 60 * MINUTE).await.is_none(), "idle");

    ev.send(busy_event()).unwrap();
    ev.send(ControllerEvent::PermissionRequest {
        tool_use_id: "t1".into(),
        tool_name: "Bash".into(),
        summary: "ls".into(),
    })
    .unwrap();
    assert!(
        next_alert(&mut half, 60 * MINUTE).await.is_none(),
        "waiting on our verdict"
    );

    ev.send(ControllerEvent::PermissionResolved {
        tool_name: "Bash".into(),
        allow: true,
    })
    .unwrap();
    assert!(
        next_alert(&mut half, 20 * MINUTE).await.is_some(),
        "silent again once the verdict is in"
    );
}

// The alert waits out the running turn, then becomes a turn of its own.
#[tokio::test]
async fn a_lost_child_wakes_the_parent_after_the_turn() {
    let (session, dir) = mk_session();
    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (provider, mut gate) = parked(RecordingProvider { seen: seen.clone() });
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    gate.parked().await;

    drop((peer_ev, peer_ui));
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::Notice { text, .. }) if text == "[peer child-1] disconnected" => {
                break;
            }
            Some(AgentEvent::TurnComplete) => panic!("the turn ended before the release"),
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    gate.release(2);
    let mut turns = 0;
    while turns < 2 {
        match agent_rx.recv().await {
            Some(AgentEvent::TurnComplete) => turns += 1,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    let transcript = seen.lock().unwrap().clone();
    let texts: Vec<(String, String)> = transcript
        .iter()
        .map(|m| match &m.content[..] {
            [ContentBlock::Text { text }] => (m.role.clone(), text.clone()),
            other => panic!("unexpected content {other:?}"),
        })
        .collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert_eq!(texts[0], ("user".into(), "go".into()));
    assert_eq!(texts[1], ("assistant".into(), "ok".into()));
    assert!(
        texts[2].0 == "user"
            && texts[2]
                .1
                .starts_with("[peer child-1] disconnected unexpectedly"),
        "{texts:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn supervised_check_in_is_steered_to_approval() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            steering_verdict(serde_json::json!({"verdict": "approve"})),
            end_turn_response("ok"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    // Some activity first, so the check-in has a digest to carry.
    peer_ev
        .send(ControllerEvent::ToolUseStart {
            id: "c1".into(),
            name: "Bash".into(),
            summary: "listing files".into(),
        })
        .unwrap();
    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();

    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
            assert_eq!(tool_use_id, "t1");
            assert!(allow);
        }
        other => panic!("expected the approve routed to the peer, got {other:?}"),
    }
    assert_eq!(
        closing_activity(&mut agent_rx, "Approved").await,
        ("Approved child-1's Bash call.".to_string(), Some(4_321))
    );

    let transcript = seen_messages.lock().unwrap().clone();
    let checkin = match &transcript[0].content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected the check-in turn, got {other:?}"),
    };
    assert!(
        checkin.contains("[check-in from peer child-1]"),
        "{checkin}"
    );
    assert!(checkin.contains("run ls"), "{checkin}");
    assert!(
        checkin.contains("requested Bash: listing files"),
        "{checkin}"
    );
    // The verdict tool is asked for in the prompt, since newer models reject a forced
    // tool_choice.
    assert!(checkin.contains("by calling RespondToPeer"), "{checkin}");

    // The real call must be recorded: a check-in answered by plain text would teach the
    // model to answer the next one with text instead of the tool.
    ui_tx
        .send((None, UiEvent::UserMessage { text: "hi".into() }))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }
    let transcript = seen_messages.lock().unwrap().clone();
    assert_eq!(transcript.len(), 5, "{transcript:?}");
    let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
    match &transcript[1].content[..] {
        [ContentBlock::ToolUse { id, name, input }] => {
            assert_eq!(id, "tu1");
            assert_eq!(name, "RespondToPeer");
            assert_eq!(input, &serde_json::json!({"verdict": "approve"}));
        }
        other => panic!("expected the recorded RespondToPeer call, got {other:?}"),
    }
    match &transcript[2].content[..] {
        [
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            },
        ] => {
            assert_eq!(tool_use_id, "tu1");
            assert!(
                content.contains("Approved child-1's Bash call"),
                "{content}"
            );
            assert!(!is_error);
        }
        other => panic!("expected the call's tool_result, got {other:?}"),
    }
    match &transcript[3].content[..] {
        [ContentBlock::Text { text }] => {
            assert!(text.contains("Approved child-1's Bash call"), "{text}")
        }
        other => panic!("expected the assistant close, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The peer pauses on denial, so the redirect arrives as its fresh instruction.
#[tokio::test]
async fn steering_deny_redirects_the_peer() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![steering_verdict(
            serde_json::json!({"verdict": "deny", "message": "use Grep instead"}),
        )]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "rm -rf".into(),
        })
        .unwrap();

    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
            assert_eq!(tool_use_id, "t1");
            assert!(!allow);
        }
        other => panic!("expected the deny routed to the peer, got {other:?}"),
    }
    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => assert_eq!(text, "use Grep instead"),
        other => panic!("expected the redirect message, got {other:?}"),
    }
    assert_eq!(
        closing_activity(&mut agent_rx, "Denied").await,
        (
            "Denied child-1's Bash call and redirected it: use Grep instead".to_string(),
            Some(4_321)
        )
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The verdict's closing line goes to the peer's panel, never the main log; the steering
// turn's usage only updates the context size. Returns the closing and that size.
async fn closing_activity(
    agent_rx: &mut mpsc::Receiver<AgentEvent>,
    verb: &str,
) -> (String, Option<u64>) {
    let mut context_tokens = None;
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PeerActivity { peer, text }) if text.starts_with(verb) => {
                assert_eq!(peer, "child-1");
                return (text, context_tokens);
            }
            Some(AgentEvent::Notice { text, .. }) => {
                assert!(!text.starts_with(verb), "closing in the main log: {text}")
            }
            Some(AgentEvent::ContextTokens { tokens }) => context_tokens = Some(tokens),
            Some(ev @ AgentEvent::Usage { .. }) => panic!("usage line in the main log: {ev:?}"),
            Some(_) => {}
            None => panic!("loop ended before the closing line"),
        }
    }
}

fn steering_verdict(input: Value) -> Response {
    Response {
        usage: Usage {
            input_tokens: 1,
            output_tokens: 20,
            cache_creation_input_tokens: 300,
            cache_read_input_tokens: 4_000,
        },
        ..tool_use_response("RespondToPeer", input)
    }
}

#[tokio::test]
async fn steering_escalates_to_the_human() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![tool_use_response(
            "RespondToPeer",
            serde_json::json!({"verdict": "escalate"}),
        )]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "push to main".into(),
        })
        .unwrap();

    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                tool_use_id,
                summary,
                respond,
                ..
            }) => {
                assert_eq!(tool_use_id, "t1");
                assert!(summary.contains("peer child-1"), "{summary}");
                respond.send(true).unwrap();
                break;
            }
            Some(_) => {}
            None => panic!("loop ended before escalation"),
        }
    }
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(allow),
        other => panic!("expected the human's answer routed to the peer, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_human_deny_after_escalation_tells_the_child_to_skip_and_report() {
    let (session, dir) = mk_session();
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![tool_use_response(
            "RespondToPeer",
            serde_json::json!({"verdict": "escalate"}),
        )]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    };
    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "push to main".into(),
        })
        .unwrap();
    answer_escalation(&mut agent_rx, false).await;
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(!allow),
        other => panic!("expected the human's deny routed to the peer, got {other:?}"),
    }
    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => assert!(text.contains("Needs you"), "{text}"),
        other => panic!("expected the skip-and-report message, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Returns the escalation's summary and the Notices emitted before it.
async fn answer_escalation(
    agent_rx: &mut mpsc::Receiver<AgentEvent>,
    allow: bool,
) -> (String, Vec<String>) {
    let mut notices = Vec::new();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                summary, respond, ..
            }) => {
                respond.send(allow).unwrap();
                return (summary, notices);
            }
            Some(AgentEvent::Notice { text, .. }) => notices.push(text),
            Some(_) => {}
            None => panic!("loop ended before escalation"),
        }
    }
}

// No verdict is not a silent deny: it escalates to the human, and the dangling check-in
// is rolled back so the next human turn starts clean.
#[tokio::test]
async fn steering_without_verdict_retries_then_escalates() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            end_turn_response("hmm, tricky"),
            end_turn_response("still thinking"),
            end_turn_response("ok"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();

    let (summary, notices) = answer_escalation(&mut agent_rx, false).await;
    assert!(summary.contains("peer child-1"), "{summary}");
    assert!(
        notices
            .iter()
            .any(|n| n.contains("steering returned no valid verdict")),
        "{notices:?}"
    );
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
            assert_eq!(tool_use_id, "t1");
            assert!(!allow);
        }
        other => panic!("expected the human's deny routed to the peer, got {other:?}"),
    }
    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => {
            assert!(text.contains("could not judge"), "{text}")
        }
        other => panic!("expected the skip-and-report message, got {other:?}"),
    }

    ui_tx
        .send((None, UiEvent::UserMessage { text: "hi".into() }))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }
    let transcript = seen_messages.lock().unwrap().clone();
    assert_eq!(transcript.len(), 1, "{transcript:?}");

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn steering_retries_a_missing_verdict() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            end_turn_response("hmm, tricky"),
            tool_use_response("RespondToPeer", serde_json::json!({"verdict": "approve"})),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();

    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(allow),
        other => panic!("expected the retried approve, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    while let Ok(ev) = agent_rx.try_recv() {
        assert!(
            !matches!(ev, AgentEvent::PermissionRequest { .. }),
            "a recovered verdict must not escalate"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

// Stops a child rubber-stamping its parent's gated calls. Peer events are FIFO, so the
// peer's Error Notice is a sentinel proving the prompt was processed (silently).
#[tokio::test]
async fn unsupervised_check_in_is_not_answered() {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(PeerRegistration::new(peer_ctrl, agent_who("parent-1")));

    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();
    peer_ev
        .send(ControllerEvent::Error {
            message: "sentinel".into(),
        })
        .unwrap();

    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::Notice { text, .. }) if text.contains("sentinel") => break,
            Some(AgentEvent::Notice { text, .. }) => {
                assert!(
                    !text.contains("asks to use"),
                    "unsupervised prompt must not narrate: {text}"
                );
            }
            Some(_) => {}
            None => panic!("expected the sentinel Notice"),
        }
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    assert!(peer_ui.recv().await.is_none(), "peer must not be answered");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn only_a_childs_activity_is_tagged_for_its_panel() {
    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let pid = peers.find("child-1").unwrap().unwrap();

    for ev in [
        ControllerEvent::AssistantText {
            text: "working".into(),
        },
        ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "ls".into(),
        },
    ] {
        let (notices, _) = supervise_peer_event(&peers, pid, Some(ev));
        assert!(
            matches!(notices.as_slice(), [AgentEvent::PeerActivity { peer, .. }] if peer == "child-1")
        );
    }
    let error = ControllerEvent::Error {
        message: "boom".into(),
    };
    let (notices, _) = supervise_peer_event(&peers, pid, Some(error));
    assert!(matches!(notices.as_slice(), [AgentEvent::Notice { .. }]));
    let (notices, _) = supervise_peer_event(&peers, pid, None);
    assert!(matches!(notices.as_slice(), [AgentEvent::Notice { .. }]));
}

fn child_history() -> Vec<ControllerEvent> {
    vec![
        ControllerEvent::AssistantText {
            text: "earlier".into(),
        },
        ControllerEvent::ToolUseStart {
            id: "t1".into(),
            name: "Bash".into(),
            summary: "ls".into(),
        },
    ]
}

fn backfilled(notices: &[AgentEvent]) -> Vec<&str> {
    notices
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::PeerActivity { peer, text } if peer == "child-1" => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn child_reg(supervised: bool) -> PeerRegistration {
    let (ctrl, _ev, _ui) = fake_peer();
    let who = ClientIdentity {
        session_id: Some("child-session".into()),
        ..agent_who("child-1")
    };
    let mut reg = PeerRegistration::forward(ctrl, who, supervised);
    reg.history = child_history();
    reg
}

#[tokio::test]
async fn register_edge_backfills_a_newly_supervised_child_but_not_a_duplicate_edge() {
    let peers = PeerSet::default();
    let want = ["[peer child-1] earlier", "[peer child-1] uses Bash: ls"];

    assert_eq!(backfilled(&register_edge(child_reg(true), &peers).1), want);

    peers.remove(peers.find("child-1").unwrap().unwrap());
    assert_eq!(
        backfilled(&register_edge(child_reg(true), &peers).1),
        want,
        "a dismissed then revived child is refilled"
    );

    assert!(
        backfilled(&register_edge(child_reg(true), &peers).1).is_empty(),
        "a rejected duplicate edge doesn't backfill its live panel again"
    );
}

#[tokio::test]
async fn register_edge_caps_the_backfill_and_skips_plain_peers() {
    let mut reg = child_reg(true);
    reg.history = (0..350)
        .map(|i| ControllerEvent::AssistantText {
            text: format!("step {i}"),
        })
        .collect();
    let (_, notices) = register_edge(reg, &PeerSet::default());
    let lines = backfilled(&notices);
    assert_eq!(lines.len(), 300);
    assert_eq!(lines[0], "[peer child-1] step 50");
    assert_eq!(lines[299], "[peer child-1] step 349");

    let (_, notices) = register_edge(child_reg(false), &PeerSet::default());
    assert!(backfilled(&notices).is_empty());
}

#[tokio::test]
async fn relayed_peer_content_is_kept_out_of_the_log() {
    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(PeerRegistration::forward(
        peer_ctrl,
        agent_who("child-1"),
        true,
    ));
    let pid = peers.find("child-1").unwrap().unwrap();

    for ev in [
        ControllerEvent::AssistantText {
            text: "the plan".into(),
        },
        ControllerEvent::ToolUseStart {
            id: "t1".into(),
            name: "Bash".into(),
            summary: "rm -rf build".into(),
        },
        ControllerEvent::PermissionRequest {
            tool_use_id: "t2".into(),
            tool_name: "Bash".into(),
            summary: "rm -rf build".into(),
        },
    ] {
        let (notices, _) = supervise_peer_event(&peers, pid, Some(ev));
        match notices.as_slice() {
            [AgentEvent::Notice { log, .. }] => assert!(!log),
            [AgentEvent::PeerActivity { .. }] => {}
            other => panic!("expected a Notice or PeerActivity, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn dismiss_peer_drops_the_supervised_edge() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("DismissPeer", serde_json::json!({"peer": "child-1"})),
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "dismiss the child".into(),
            },
        ))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                tool_name, respond, ..
            }) => {
                assert_eq!(tool_name, "DismissPeer");
                respond.send(true).unwrap();
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    assert!(
        peer_ev
            .send(ControllerEvent::Notice {
                text: "?".into(),
                peer: None
            })
            .is_err(),
        "the dismissed peer's channel must be closed"
    );
    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: false, .. }
                if content.contains("dismissed child-1")
        ))),
        "expected the dismissal record: {transcript:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A crash writes nothing, so only the graceful-teardown transition is testable.
#[tokio::test]
async fn session_state_ends_on_teardown_and_runs_again_on_open() {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let state = |dir: &std::path::Path| {
        SessionStore::open(&dir.join("nudge.db"))
            .unwrap()
            .session(&id)
            .unwrap()
            .unwrap()
            .state
    };

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, _agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    assert_eq!(state(&dir), SessionState::Running);

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(state(&dir), SessionState::Ended);

    let resumed = Session::open(
        &id,
        dir.clone(),
        SessionStore::open(&dir.join("nudge.db")).unwrap(),
    )
    .unwrap();
    assert_eq!(state(&dir), SessionState::Running);
    drop(resumed);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn dismiss_refuses_an_unsupervised_peer() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("DismissPeer", serde_json::json!({"peer": "parent-1"})),
            end_turn_response("ok"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (parent_ctrl, parent_ev, _parent_ui) = fake_peer();
    peers.register(PeerRegistration::new(parent_ctrl, agent_who("parent-1")));
    // A supervised peer must exist for the DismissPeer schema to be offered at all.
    let (child_ctrl, _child_ev, _child_ui) = fake_peer();
    peers.register(supervised_reg(child_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { respond, .. }) => {
                respond.send(true).unwrap();
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("not a subagent you spawned")
        ))),
        "expected the refusal: {transcript:?}"
    );
    assert!(
        parent_ev
            .send(ControllerEvent::Notice {
                text: "?".into(),
                peer: None
            })
            .is_ok(),
        "the unsupervised peer must remain held"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn childless_session_still_drives_a_turn() {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "hi".into() }))
        .unwrap();

    let mut saw_text = false;
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::AssistantText { text } => {
                assert_eq!(text, "ok");
                saw_text = true;
            }
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    assert!(saw_text, "expected the assistant reply for the driven turn");

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn return_edge_peer_drives_the_agent_it_holds() {
    let (session, dir) = mk_session();
    let parent = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::peer::PeerWiring::default(),
    );

    let mut child_ctrl = parent.attach(agent_who("child-1")).await.unwrap();

    child_ctrl
        .ui_tx
        .send(UiEvent::UserMessage {
            text: "from child".into(),
        })
        .await
        .unwrap();

    let mut saw_reply = false;
    while let Some(ev) = child_ctrl.events.recv().await {
        if let ControllerEvent::AssistantText { text } = ev {
            assert_eq!(text, "ok");
            saw_reply = true;
            break;
        }
    }
    assert!(
        saw_reply,
        "the agent should take a turn driven over the return edge"
    );

    parent.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Every re-narration is itself a Notice, so re-narrating a peer's Notice would loop
// unboundedly under mutual attach.
#[test]
fn peer_notice_does_not_renarrate_a_peer_notice() {
    assert_eq!(
        peer_notice(
            "child-1",
            &ControllerEvent::Notice {
                text: "[peer parent] anything".into(),
                peer: None
            }
        ),
        None,
    );
    assert_eq!(
        peer_notice(
            "child-1",
            &ControllerEvent::AssistantText {
                text: "hello".into()
            }
        ),
        Some("[peer child-1] hello".to_string()),
    );
}

#[tokio::test]
async fn peer_message_is_attributed_in_the_transcript() {
    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        RecordingProvider { seen: seen.clone() },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((
            Some(author(agent_who("child-1"))),
            UiEvent::UserMessage {
                text: "task done".into(),
            },
        ))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    let transcript = seen.lock().unwrap().clone();
    match &transcript[0].content[0] {
        ContentBlock::Text { text } => {
            assert_eq!(text, "[message from peer child-1]\ntask done")
        }
        other => panic!("expected the attributed user turn, got {other:?}"),
    }

    // The log keeps clean text + the sender, so resume re-derives the attributed form.
    let rows = logged_rows(&dir);
    let first: Value = serde_json::from_str(&rows[0].content).unwrap();
    assert_eq!(first["content"][0]["text"], "task done");
    assert_eq!(
        rows[0].sender.as_ref().expect("sender persisted").name,
        "child-1"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn human_message_stays_bare_in_the_transcript() {
    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        RecordingProvider { seen: seen.clone() },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((
            Some(author(ClientIdentity::human("alice"))),
            UiEvent::UserMessage { text: "hi".into() },
        ))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    let transcript = seen.lock().unwrap().clone();
    match &transcript[0].content[0] {
        ContentBlock::Text { text } => assert_eq!(text, "hi"),
        other => panic!("expected the bare user turn, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn message_peer_tool_drives_the_named_peer() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response(
                "MessagePeer",
                serde_json::json!({"peer": "child-1", "message": "do X"}),
            ),
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, mut peer_ui) = fake_peer();
    peers.register(PeerRegistration::new(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => assert_eq!(text, "do X"),
        other => panic!("peer expected the driven message, got {other:?}"),
    }
    // The schema is only offered because a peer is held.
    assert!(seen_tools.lock().unwrap().contains(&"MessagePeer".into()));
    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: false, .. }
                if content.contains("message sent to child-1")
        ))),
        "expected the ok tool_result in the transcript: {transcript:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn message_peer_unknown_name_lists_roster() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response(
                "MessagePeer",
                serde_json::json!({"peer": "nobody", "message": "hello"}),
            ),
            end_turn_response("ok"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(PeerRegistration::new(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("no peer named 'nobody'") && content.contains("child-1")
        ))),
        "expected the roster-bearing error tool_result: {transcript:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Running the factory empties the slot, so a test can tell whether it ran.
fn stub_factory(slot: std::sync::Arc<std::sync::Mutex<Option<Controller>>>) -> PeerFactory {
    Box::new(move |_request, _self_handle| {
        let slot = slot.clone();
        Box::pin(async move {
            let controller = slot
                .lock()
                .unwrap()
                .take()
                .expect("factory called more than once");
            let mut who = agent_who("child-test");
            who.session_id = Some("sess-1".into());
            Ok(PeerRegistration::forward(controller, who, true))
        })
    })
}

#[tokio::test]
async fn spawn_maps_task_and_revive_to_factory_requests() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("Spawn", serde_json::json!({"task": "count files"})),
            tool_use_response(
                "Spawn",
                serde_json::json!({"revive": "child-old", "task": "carry on"}),
            ),
            tool_use_response("Spawn", serde_json::json!({})),
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: Default::default(),
    };
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    // Held so the children stay connected; a lost child would wake the model.
    let far_ends = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory: PeerFactory = Box::new(move |request, _self_handle| {
        recorded.lock().unwrap().push(request);
        let (controller, ev, ui) = fake_peer();
        far_ends.lock().unwrap().push((ev, ui));
        Box::pin(async {
            Ok(PeerRegistration::forward(
                controller,
                session_who("child-sess"),
                true,
            ))
        })
    });

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(factory),
            ..mk_io(ui_rx, agent_tx, PeerSet::default(), None)
        },
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { respond, .. }) => respond.send(true).unwrap(),
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    assert_eq!(
        *requests.lock().unwrap(),
        [
            SpawnRequest::New {
                task: "count files".into()
            },
            SpawnRequest::Revive {
                child: "child-old".into(),
                task: Some("carry on".into())
            },
        ]
    );
    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("requires a 'task' or a 'revive'")
        ))),
        "neither argument is an error: {transcript:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn reviving_a_held_child_reuses_its_edge_without_the_factory() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response(
                "Spawn",
                serde_json::json!({"revive": "child-sess", "task": "one more thing"}),
            ),
            tool_use_response("Spawn", serde_json::json!({"revive": "x"})),
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: Default::default(),
    };
    let peers = PeerSet::default();
    let (held, _held_ev, mut held_ui) = fake_peer();
    peers.register(supervised_reg(held, session_who("child-sess")));
    let (unused, _unused_ev, _unused_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(unused)));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(stub_factory(slot.clone())),
            ..mk_io(ui_rx, agent_tx, peers, None)
        },
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { respond, .. }) => respond.send(true).unwrap(),
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    assert!(slot.lock().unwrap().is_some(), "the factory must not run");
    match held_ui.try_recv() {
        Ok(UiEvent::UserMessage { text }) => assert_eq!(text, "one more thing"),
        other => panic!("expected the task over the held edge, got {other:?}"),
    }
    let results: Vec<String> = seen_messages
        .lock()
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert!(
        results.contains(&"already supervising x; it is now working on: one more thing".into())
            && results.contains(&"already supervising x".into()),
        "revive by session id and by name: {results:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn spawn_tool_gates_then_registers_the_child() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("Spawn", serde_json::json!({"task": "count files"})),
            end_turn_response("spawned"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(peer_ctrl)));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(stub_factory(slot)),
            ..mk_io(ui_rx, agent_tx, PeerSet::default(), None)
        },
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();

    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                tool_name,
                summary,
                respond,
                ..
            }) => {
                assert_eq!(tool_name, "Spawn");
                assert!(summary.contains("spawn a subagent"), "summary: {summary}");
                respond.send(true).unwrap();
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    // Both peer tools are offered because a factory exists, even with no peer held.
    let tools = seen_tools.lock().unwrap().clone();
    assert!(tools.contains(&"Spawn".into()) && tools.contains(&"MessagePeer".into()));
    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: false, .. }
                if content.contains("spawned peer child-test (session sess-1)")
                    && content.contains("count files")
        ))),
        "expected the spawn record in the transcript: {transcript:?}"
    );

    peer_ev
        .send(ControllerEvent::AssistantText {
            text: "child working".into(),
        })
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PeerActivity { peer, .. }) if peer == "child-test" => break,
            Some(_) => {}
            None => panic!("expected the registered child's Notice"),
        }
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn spawn_denial_does_not_run_the_factory() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("Spawn", serde_json::json!({"task": "count files"})),
            end_turn_response("ok"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: seen_tools.clone(),
    };

    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(peer_ctrl)));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(stub_factory(slot.clone())),
            ..mk_io(ui_rx, agent_tx, PeerSet::default(), None)
        },
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { respond, .. }) => {
                respond.send(false).unwrap();
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    // A denial pauses for fresh guidance; supply it so the turn closes.
    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "never mind".into(),
            },
        ))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    assert!(
        slot.lock().unwrap().is_some(),
        "denial must not run the factory"
    );
    let transcript = seen_messages.lock().unwrap().clone();
    assert!(
        transcript.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("denied")
        ))),
        "expected the denial tool_result: {transcript:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// An agent sender is always prefixed, a human only in a multi-party transcript, and a
// sender-less entry (its text may carry a baked-in prefix) passes through untouched.
#[test]
fn resume_messages_applies_attribution_from_persisted_sender() {
    use crate::core::session::LoggedMessage;

    let user = |text: &str| Message {
        role: "user".into(),
        content: vec![ContentBlock::Text { text: text.into() }],
    };
    let entries = vec![
        LoggedMessage {
            message: user("do it"),
            sender_role: None,
            sender: Some(ClientIdentity {
                kind: ClientKind::Agent,
                name: "child-x".into(),
                session_id: None,
                task: None,
            }),
            checkin: false,
        },
        LoggedMessage {
            message: user("hello"),
            sender_role: None,
            sender: Some(ClientIdentity::human("alice")),
            checkin: false,
        },
        LoggedMessage {
            message: user("[message from peer old]\nlegacy"),
            sender_role: None,
            sender: None,
            checkin: false,
        },
    ];

    let msgs = super::resume_messages(&entries);
    let texts: Vec<&str> = msgs
        .iter()
        .flat_map(|m| &m.content)
        .map(|b| match b {
            ContentBlock::Text { text } => text.as_str(),
            other => panic!("expected text block, got {other:?}"),
        })
        .collect();
    assert_eq!(texts[0], "[message from peer child-x]\ndo it");
    assert_eq!(texts[1], "[message from alice]\nhello");
    assert_eq!(texts[2], "[message from peer old]\nlegacy");

    let solo = vec![
        LoggedMessage {
            message: user("just me"),
            sender_role: None,
            sender: Some(ClientIdentity::human("alice")),
            checkin: false,
        },
        LoggedMessage {
            message: user("still me"),
            sender_role: None,
            sender: Some(ClientIdentity::human("alice")),
            checkin: false,
        },
    ];
    let msgs = super::resume_messages(&solo);
    match &msgs[0].content[0] {
        ContentBlock::Text { text } => assert_eq!(text, "just me"),
        other => panic!("expected text block, got {other:?}"),
    }
}

fn logged_roles(dir: &std::path::Path) -> Vec<String> {
    logged_lines(dir)
        .iter()
        .map(|content| {
            let msg: Value = serde_json::from_str(content).unwrap();
            msg["role"].as_str().unwrap().to_string()
        })
        .collect()
}

fn logged_lines(dir: &std::path::Path) -> Vec<String> {
    logged_rows(dir).into_iter().map(|r| r.content).collect()
}

fn logged_rows(dir: &std::path::Path) -> Vec<crate::core::store::MessageRow> {
    let store = SessionStore::open(&dir.join("nudge.db")).unwrap();
    let page =
        crate::coding::catalog::recent(&store, Some(&dir.display().to_string()), 1, |_| false)
            .unwrap();
    match page.items.first() {
        Some(card) => store.load_transcript(&card.id).unwrap(),
        None => Vec::new(),
    }
}

async fn drain_until(rx: &mut mpsc::Receiver<AgentEvent>, pred: impl Fn(&AgentEvent) -> bool) {
    while let Some(ev) = rx.recv().await {
        if pred(&ev) {
            return;
        }
    }
    panic!("event stream ended before the awaited event");
}

// A prompt whose request failed stays committed; the next prompt joins it, so neither the
// live loop nor a resume sees consecutive user roles.
#[tokio::test]
async fn a_failed_prompt_is_kept_and_joins_the_next_one() {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FailOnNthProvider {
            calls: std::sync::Mutex::new(0),
            fail_on: 2,
        },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "hi".into() }))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::TurnComplete)).await;

    // Provider call 2 fails.
    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "again".into(),
            },
        ))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::Error { .. })).await;

    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "retry".into(),
            },
        ))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::TurnComplete)).await;

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();

    let lines = logged_lines(&dir);
    assert!(
        lines.iter().any(|l| l.contains("again")),
        "the failed prompt is logged: {lines:?}"
    );
    assert_eq!(
        logged_roles(&dir),
        vec!["user", "assistant", "user", "user", "assistant"],
        "each prompt is its own log entry"
    );

    let resumed = Session::open(
        &id,
        dir.clone(),
        SessionStore::open(&dir.join("nudge.db")).unwrap(),
    )
    .unwrap();
    let msgs = super::resume_messages(&resumed.entries);
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
    assert!(
        matches!(msgs[2].content.as_slice(),
            [ContentBlock::Text { text: a }, ContentBlock::Text { text: b }] if a == "again" && b == "retry"),
        "{msgs:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

// A failed steering inference is not retried: it escalates to the human at once.
#[tokio::test]
async fn steering_failure_leaves_no_checkin_in_the_log() {
    let (session, dir) = mk_session();
    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FailOnNthProvider {
            calls: std::sync::Mutex::new(0),
            fail_on: 1,
        },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();

    let (_, notices) = answer_escalation(&mut agent_rx, true).await;
    assert!(
        notices
            .iter()
            .any(|n| n.contains("simulated provider failure")),
        "{notices:?}"
    );
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(allow),
        other => panic!("expected the human's allow routed to the peer, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();

    let lines = logged_lines(&dir);
    assert!(
        !lines.iter().any(|l| l.contains("check-in from peer")),
        "rolled-back check-in must not be logged: {lines:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn successful_multi_iteration_turn_persists_all_entries() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("Bash", serde_json::json!({})),
            end_turn_response("done"),
        ]),
        seen_messages,
        seen_tools,
    };

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::TurnComplete)).await;

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();

    assert_eq!(
        logged_roles(&dir),
        vec!["user", "assistant", "user", "assistant"],
        "every mid-turn entry is committed when the turn completes"
    );

    std::fs::remove_dir_all(&dir).ok();
}

// The earlier complete call runs; the trailing call truncated by max_tokens is answered
// with an error instead, and the turn continues to a normal end.
#[tokio::test]
async fn tool_call_cut_off_by_max_tokens_gets_an_error_result_and_the_turn_continues() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cut_off = Response {
        content: vec![
            ContentBlock::ToolUse {
                id: "tu0".into(),
                name: "Bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
            ContentBlock::ToolUse {
                id: "tu1".into(),
                name: "Bash".into(),
                input: serde_json::json!({}),
            },
        ],
        stop_reason: "max_tokens".into(),
        usage: Usage::default(),
        container_id: None,
        warning: None,
        context_cleared: None,
    };
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![cut_off, end_turn_response("split it")]),
        seen_messages: seen_messages.clone(),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut noticed = false;
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::Notice { log: true, text } if text.contains("output token limit") => {
                noticed = true
            }
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    assert!(noticed, "the cut-off call is surfaced as a logged notice");

    let sent = seen_messages.lock().unwrap().clone();
    let results: Vec<(String, bool, String)> = sent
        .last()
        .unwrap()
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((tool_use_id.clone(), *is_error, content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "every tool_use is answered: {results:?}");
    assert_eq!((results[0].0.as_str(), results[0].1), ("tu0", false));
    assert_eq!((results[1].0.as_str(), results[1].1), ("tu1", true));
    assert!(results[1].2.contains("output token limit"));
    assert_eq!(
        logged_roles(&dir),
        vec!["user", "assistant", "user", "assistant"]
    );

    std::fs::remove_dir_all(&dir).ok();
}

fn end_turn_with(content: Vec<ContentBlock>) -> Response {
    Response {
        content,
        ..end_turn_response("")
    }
}

struct EndedTurn {
    notices: Vec<String>,
    replies: Vec<String>,
    sent: Vec<Message>,
    roles: Vec<String>,
    resumed_roles: Vec<String>,
}

// Runs one turn on a scripted provider (which panics on an unexpected extra call).
async fn run_one_turn(cfg: AgentConfig, responses: Vec<Response>) -> EndedTurn {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let provider = scripted(responses);
    let seen = provider.seen_messages.clone();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        cfg,
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let (mut notices, mut replies) = (Vec::new(), Vec::new());
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::Notice { text, .. } => notices.push(text),
            AgentEvent::AssistantText { text } => replies.push(text),
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();

    let resumed = Session::open(
        &id,
        dir.clone(),
        SessionStore::open(&dir.join("nudge.db")).unwrap(),
    )
    .unwrap();
    let turn = EndedTurn {
        notices,
        replies,
        sent: seen.lock().unwrap().clone(),
        roles: logged_roles(&dir),
        resumed_roles: super::resume_messages(&resumed.entries)
            .into_iter()
            .map(|m| m.role)
            .collect(),
    };
    std::fs::remove_dir_all(&dir).ok();
    turn
}

fn asked_for_reply(notices: &[String]) -> usize {
    notices
        .iter()
        .filter(|n| n.contains("without a reply"))
        .count()
}

const ALTERNATING_SIX: [&str; 6] = [
    "user",
    "assistant",
    "user",
    "assistant",
    "user",
    "assistant",
];

#[tokio::test]
async fn an_empty_end_turn_after_tools_asks_once_for_a_reply() {
    let turn = run_one_turn(
        mk_cfg(),
        vec![
            tool_use_response("Bash", serde_json::json!({})),
            end_turn_with(Vec::new()),
            end_turn_response("done"),
        ],
    )
    .await;

    assert_eq!(asked_for_reply(&turn.notices), 1, "{:?}", turn.notices);
    assert_eq!(turn.replies, vec!["done"]);
    let n = turn.sent.len();
    assert!(
        turn.sent[n - 2].role == "assistant" && turn.sent[n - 2].content.is_empty(),
        "the empty reply is kept as returned: {:?}",
        turn.sent[n - 2]
    );
    assert!(
        matches!(turn.sent[n - 1].content.as_slice(),
            [ContentBlock::Text { text }] if text == super::ASK_FOR_REPLY),
        "the ask is its own user message: {:?}",
        turn.sent[n - 1]
    );
    assert_eq!(turn.roles, ALTERNATING_SIX);
    assert_eq!(turn.resumed_roles, ALTERNATING_SIX);
}

#[tokio::test]
async fn a_second_empty_reply_ends_the_turn() {
    let thinking_only = end_turn_with(vec![ContentBlock::Thinking {
        thinking: "nothing to add".into(),
        signature: "sig".into(),
    }]);
    let turn = run_one_turn(
        mk_cfg(),
        vec![
            tool_use_response("Bash", serde_json::json!({})),
            thinking_only,
            end_turn_with(vec![ContentBlock::Text { text: " \n".into() }]),
        ],
    )
    .await;

    assert_eq!(asked_for_reply(&turn.notices), 1, "{:?}", turn.notices);
    assert_eq!(turn.roles, ALTERNATING_SIX);
    assert_eq!(turn.resumed_roles, ALTERNATING_SIX);
}

#[tokio::test]
async fn an_empty_end_turn_without_tools_is_left_alone() {
    let turn = run_one_turn(mk_cfg(), vec![end_turn_with(Vec::new())]).await;

    assert_eq!(asked_for_reply(&turn.notices), 0, "{:?}", turn.notices);
    assert_eq!(turn.roles, vec!["user", "assistant"]);
}

#[tokio::test]
async fn an_empty_end_turn_on_the_last_iteration_is_not_retried() {
    let mut cfg = mk_cfg();
    cfg.max_iterations = 2;
    let turn = run_one_turn(
        cfg,
        vec![
            tool_use_response("Bash", serde_json::json!({})),
            end_turn_with(Vec::new()),
        ],
    )
    .await;

    assert_eq!(asked_for_reply(&turn.notices), 0, "{:?}", turn.notices);
    assert_eq!(turn.roles, vec!["user", "assistant", "user", "assistant"]);
}

#[tokio::test]
async fn peers_command_reports_the_roster() {
    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let (host, mut ctrl, dir) = live_peers(FakeProvider, peers, |_| None).await;

    command(&ctrl, "/peers").await;
    match next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::Notice { .. })).await {
        ControllerEvent::Notice { text, .. } => {
            assert!(text.contains("child-1"), "roster names the peer: {text}");
            assert!(text.contains("agent"), "roster shows the kind: {text}");
            assert!(
                text.contains("supervised"),
                "roster shows supervision: {text}"
            );
        }
        _ => unreachable!(),
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn peers_command_with_no_peers_says_so() {
    let (host, mut ctrl, dir) = live_peers(FakeProvider, PeerSet::default(), |_| None).await;
    command(&ctrl, "/peers").await;
    match next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::Notice { .. })).await {
        ControllerEvent::Notice { text, .. } => assert_eq!(text, "no peers held"),
        _ => unreachable!(),
    }
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The broker reads the edges live, so the roster in Capabilities follows a registration
// and a disconnect without the loop doing anything.
#[tokio::test]
async fn peer_change_reemits_capabilities_roster() {
    let (reg_tx, reg_rx) = mpsc::unbounded_channel();
    let mcp = FakeMcp::with_permits(0);
    let (host, mut ctrl, dir) = live_mcp(FakeProvider, mcp, Some(reg_rx)).await;

    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    reg_tx
        .send(PeerRegistration::new(peer_ctrl, agent_who("child-1")))
        .unwrap();
    next_event(&mut ctrl, notice_with("connected to peer child-1")).await;
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::Capabilities { .. })
    })
    .await
    {
        ControllerEvent::Capabilities { peers, .. } => {
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].name, "child-1");
            assert!(!peers[0].supervised);
        }
        _ => unreachable!(),
    }

    drop(peer_ev);
    next_event(&mut ctrl, notice_with("[peer child-1] disconnected")).await;
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::Capabilities { .. })
    })
    .await
    {
        ControllerEvent::Capabilities { peers, .. } => {
            assert!(peers.is_empty(), "roster empties after the disconnect")
        }
        _ => unreachable!(),
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn roster_system_text_lists_held_peers() {
    use super::peer_tools::roster_system_text;

    let peers = PeerSet::default();
    assert!(roster_system_text(&peers).is_none(), "peerless → no block");

    let (a_ctrl, _a_ev, _a_ui) = fake_peer();
    peers.register(supervised_reg(a_ctrl, agent_who("child-1")));
    let (b_ctrl, _b_ev, _b_ui) = fake_peer();
    peers.register(PeerRegistration::new(b_ctrl, agent_who("mate")));

    let text = roster_system_text(&peers).expect("held peers → a block");
    assert!(text.contains("MessagePeer"), "names the tool: {text}");
    assert!(
        text.contains("child-1 (subagent you spawned)"),
        "supervised peer labelled: {text}"
    );
    assert!(
        text.contains("mate (peer)"),
        "unsupervised peer labelled: {text}"
    );

    let (p_ctrl, _p_ev, _p_ui) = fake_peer();
    peers.register(PeerRegistration::back(p_ctrl, agent_who("3014903e"), true));
    let text = roster_system_text(&peers).unwrap();
    assert!(
        text.contains("3014903e (your parent)"),
        "spawner edge labelled: {text}"
    );
    assert!(
        text.contains("mate (peer)"),
        "only the spawner is the parent: {text}"
    );
}

// Both messages are queued before the loop spawns, so the coalescing drain is deterministic.
#[tokio::test]
async fn consecutive_same_sender_messages_coalesce_into_one_turn() {
    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);

    let who = agent_who("child-1");
    ui_tx
        .send((
            Some(author(who.clone())),
            UiEvent::UserMessage { text: "one".into() },
        ))
        .unwrap();
    ui_tx
        .send((
            Some(author(who)),
            UiEvent::UserMessage { text: "two".into() },
        ))
        .unwrap();

    let task = tokio::spawn(run_agent(
        mk_cfg(),
        RecordingProvider { seen: seen.clone() },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    let transcript = seen.lock().unwrap().clone();
    assert_eq!(
        transcript.len(),
        1,
        "coalesced into one turn (a single user message), not two: {transcript:?}"
    );
    match &transcript[0].content[0] {
        ContentBlock::Text { text } => {
            assert!(
                text.contains("one") && text.contains("two"),
                "both messages reach the model in one turn: {text}"
            );
            assert!(
                text.starts_with("[message from peer child-1]"),
                "attributed once, to the shared sender: {text}"
            );
        }
        other => panic!("expected a coalesced user turn, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn different_sender_messages_are_not_coalesced() {
    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);

    ui_tx
        .send((
            Some(author(agent_who("alice"))),
            UiEvent::UserMessage {
                text: "from-a".into(),
            },
        ))
        .unwrap();
    ui_tx
        .send((
            Some(author(agent_who("bob"))),
            UiEvent::UserMessage {
                text: "from-b".into(),
            },
        ))
        .unwrap();

    let task = tokio::spawn(run_agent(
        mk_cfg(),
        RecordingProvider { seen: seen.clone() },
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));

    let mut completed = 0;
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            completed += 1;
            if completed == 2 {
                break;
            }
        }
    }

    let transcript = seen.lock().unwrap().clone();
    let user_texts: Vec<&str> = transcript
        .iter()
        .filter(|m| m.role == "user")
        .filter_map(|m| match &m.content[0] {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        user_texts.iter().any(|t| t.contains("from-a"))
            && user_texts.iter().any(|t| t.contains("from-b")),
        "each sender is its own turn: {user_texts:?}"
    );
    assert!(
        user_texts
            .iter()
            .all(|t| !(t.contains("from-a") && t.contains("from-b"))),
        "the two senders' messages are never merged into one turn: {user_texts:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The peer's Error is always narrated and events are processed in order, so it is a
// sentinel: had the AssistantText narrated, its Notice would arrive first.
#[tokio::test]
async fn unsupervised_peer_activity_is_not_narrated() {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let (reg_tx, reg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), Some(reg_rx)),
    ));

    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    reg_tx
        .send(PeerRegistration::new(peer_ctrl, agent_who("mate")))
        .unwrap();
    peer_ev
        .send(ControllerEvent::AssistantText {
            text: "chatty peer output".into(),
        })
        .unwrap();
    peer_ev
        .send(ControllerEvent::Error {
            message: "sentinel".into(),
        })
        .unwrap();

    let mut first_activity_notice = None;
    while let Some(ev) = agent_rx.recv().await {
        if let AgentEvent::Notice { text, .. } = ev {
            if text.contains("connected to peer") {
                continue;
            }
            first_activity_notice = Some(text);
            break;
        }
    }
    let text = first_activity_notice.expect("expected the sentinel error Notice");
    assert!(
        text.contains("sentinel"),
        "the first narrated notice must be the error sentinel, not the suppressed \
         activity: {text}"
    );
    assert!(
        !text.contains("chatty peer output"),
        "unsupervised activity must not narrate: {text}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn second_connected_human_makes_messages_attributed() {
    use crate::core::PeerWiring;

    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let host = SessionHost::spawn(
        mk_cfg(),
        RecordingProvider { seen: seen.clone() },
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        PeerWiring::default(),
    );

    let alice = host
        .attach(ClientIdentity::human("alice"))
        .await
        .expect("alice attaches");
    let mut bob = host
        .attach(ClientIdentity::human("bob"))
        .await
        .expect("bob attaches");

    bob.ui_tx
        .send(UiEvent::UserMessage { text: "hi".into() })
        .await
        .unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match bob.events.recv().await {
                Some(ControllerEvent::TurnComplete) => break true,
                Some(_) => continue,
                None => break false,
            }
        }
    })
    .await
    .expect("timed out waiting for the turn");
    assert!(done);

    let transcript = seen.lock().unwrap().clone();
    match &transcript[0].content[0] {
        ContentBlock::Text { text } => assert_eq!(text, "[message from bob]\nhi"),
        other => panic!("expected bob's attributed turn, got {other:?}"),
    }

    drop(alice);
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A child whose spawner edge is to session "parent-s"; keep the event sender alive or
// the edge is reaped.
fn child_of_spawner() -> (
    PeerSet,
    mpsc::UnboundedSender<ControllerEvent>,
    mpsc::Receiver<UiEvent>,
) {
    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, peer_ui) = fake_peer();
    peers.register(PeerRegistration::back(
        peer_ctrl,
        session_who("parent-s"),
        true,
    ));
    (peers, peer_ev, peer_ui)
}

// Runs one turn sent by `from` to completion, then shuts the loop down.
async fn run_child_turn<P: Provider + Send + Sync + 'static>(
    cfg: AgentConfig,
    provider: P,
    peers: PeerSet,
    from: Option<Author>,
    done: fn(&AgentEvent) -> bool,
) {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        cfg,
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));
    ui_tx
        .send((from, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    drain_until(&mut agent_rx, done).await;
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn from_spawner() -> Option<Author> {
    Some(author(session_who("parent-s")))
}

fn scripted(responses: Vec<Response>) -> ScriptedProvider {
    ScriptedProvider {
        responses: std::sync::Mutex::new(responses),
        seen_messages: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    }
}

fn woken_with(peer_ui: &mut mpsc::Receiver<UiEvent>) -> String {
    match peer_ui.try_recv() {
        Ok(UiEvent::UserMessage { text }) => text,
        other => panic!("expected a wake up the spawner edge, got {other:?}"),
    }
}

#[tokio::test]
async fn maxed_out_turn_reports_up_the_spawner_edge() {
    let mut cfg = mk_cfg();
    cfg.max_iterations = 2;
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    // tool_use on every call, so the turn never ends before the budget does.
    let provider = scripted(vec![
        tool_use_response("FakeTool", serde_json::json!({})),
        tool_use_response("FakeTool", serde_json::json!({})),
    ]);
    run_child_turn(cfg, provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::MaxIterations)
    })
    .await;

    let text = woken_with(&mut peer_ui);
    assert!(text.contains("iteration limit (2)"), "{text}");
}

// `None` fails that call.
struct FlakyProvider {
    responses: std::sync::Mutex<Vec<Option<Response>>>,
    seen_messages: std::sync::Arc<std::sync::Mutex<Vec<Message>>>,
}
impl Provider for FlakyProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        *self.seen_messages.lock().unwrap() = req.messages.to_vec();
        match self.responses.lock().unwrap().remove(0) {
            Some(r) => Ok(r),
            None => anyhow::bail!("simulated provider failure"),
        }
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

fn is_tool_results_then(msg: &Message, prompt: &str) -> bool {
    msg.role == "user"
        && matches!(
            msg.content.as_slice(),
            [ContentBlock::ToolResult { .. }, ContentBlock::Text { text }] if text == prompt
        )
}

// The limit is a notice for humans, never model speech: the next prompt joins the
// turn's tool_results, and a failed request keeps it there.
#[tokio::test]
async fn a_prompt_after_the_iteration_limit_joins_the_tool_results() {
    let (session, dir) = mk_session();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = FlakyProvider {
        responses: std::sync::Mutex::new(vec![
            Some(tool_use_response("FakeTool", serde_json::json!({}))),
            Some(tool_use_response("FakeTool", serde_json::json!({}))),
            None,
            Some(end_turn_response("resumed")),
        ]),
        seen_messages: seen.clone(),
    };
    let mut cfg = mk_cfg();
    cfg.max_iterations = 2;
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        cfg,
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    let send = |text: &str| {
        let ui_tx = ui_tx.clone();
        let text = text.to_string();
        async move { ui_tx.send((None, UiEvent::UserMessage { text })).unwrap() }
    };

    send("go").await;
    let mut saw_notice = false;
    loop {
        match agent_rx.recv().await.expect("loop ended early") {
            AgentEvent::Notice { text, .. } if text.contains("iteration limit (2)") => {
                saw_notice = true
            }
            AgentEvent::AssistantText { text } => panic!("unexpected assistant text: {text}"),
            AgentEvent::MaxIterations => break,
            _ => {}
        }
    }
    assert!(saw_notice, "the limit is shown as a notice");

    send("continue").await;
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::Error { .. })).await;
    let failed = seen.lock().unwrap().clone();
    assert!(
        is_tool_results_then(failed.last().unwrap(), "continue"),
        "{failed:?}"
    );

    send("again").await;
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::TurnComplete)).await;
    let msgs = seen.lock().unwrap().clone();
    assert!(
        matches!(msgs.last().unwrap().content.as_slice(),
            [ContentBlock::ToolResult { .. }, ContentBlock::Text { text: a }, ContentBlock::Text { text: b }]
                if a == "continue" && b == "again"),
        "{msgs:?}"
    );
    assert!(
        msgs.windows(2).all(|w| w[0].role != w[1].role),
        "roles alternate: {msgs:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(
        logged_roles(&dir),
        [
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "user",
            "user",
            "assistant"
        ],
        "each prompt is its own log entry"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn an_api_error_after_tool_iterations_keeps_them_and_resumes() {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let provider = FlakyProvider {
        responses: std::sync::Mutex::new(vec![
            Some(tool_use_response("FakeTool", serde_json::json!({}))),
            Some(tool_use_response("FakeTool", serde_json::json!({}))),
            None,
        ]),
        seen_messages: Default::default(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::Error { .. })).await;
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(
        logged_roles(&dir),
        ["user", "assistant", "user", "assistant", "user"],
        "both tool iterations are kept"
    );

    let resumed = Session::open(
        &id,
        dir.clone(),
        SessionStore::open(&dir.join("nudge.db")).unwrap(),
    )
    .unwrap();
    assert_eq!((resumed.dropped, resumed.added), (0, 0));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = FlakyProvider {
        responses: std::sync::Mutex::new(vec![Some(end_turn_response("done"))]),
        seen_messages: seen.clone(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        resumed.session,
        super::resume_messages(&resumed.entries),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "continue".into(),
            },
        ))
        .unwrap();
    drain_until(&mut agent_rx, |e| matches!(e, AgentEvent::TurnComplete)).await;
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();

    let msgs = seen.lock().unwrap().clone();
    assert_eq!(msgs.len(), 5, "{msgs:?}");
    assert!(
        is_tool_results_then(msgs.last().unwrap(), "continue"),
        "{msgs:?}"
    );
    assert!(msgs.windows(2).all(|w| w[0].role != w[1].role), "{msgs:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn resuming_a_prompt_after_tool_results_merges_them() {
    use crate::core::session::LoggedMessage;

    let entry = |message: Message| LoggedMessage {
        message,
        sender: None,
        sender_role: None,
        checkin: false,
    };
    let entries = vec![
        entry(Message {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: "go".into() }],
        }),
        entry(Message {
            role: "assistant".into(),
            content: tool_use_response("FakeTool", serde_json::json!({})).content,
        }),
        entry(Message {
            role: "user".into(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "tu1".into(),
                content: String::new(),
                is_error: false,
            }],
        }),
        entry(Message {
            role: "user".into(),
            content: vec![ContentBlock::Text {
                text: "continue".into(),
            }],
        }),
    ];

    let msgs = super::resume_messages(&entries);
    assert_eq!(msgs.len(), 3);
    assert!(is_tool_results_then(&msgs[2], "continue"), "{msgs:?}");
}

#[tokio::test]
async fn a_silent_end_turn_wakes_the_spawner_with_the_final_text() {
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = scripted(vec![end_turn_response("all done, tests pass")]);
    run_child_turn(mk_cfg(), provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::TurnComplete)
    })
    .await;

    let text = woken_with(&mut peer_ui);
    assert!(text.contains("I ended the turn"), "{text}");
    assert!(text.contains("all done, tests pass"), "{text}");
}

#[tokio::test]
async fn a_turn_that_reported_to_the_spawner_sends_no_wake() {
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = scripted(vec![
        tool_use_response(
            "MessagePeer",
            serde_json::json!({"peer": "x", "message": "report"}),
        ),
        end_turn_response("done"),
    ]);
    run_child_turn(mk_cfg(), provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::TurnComplete)
    })
    .await;

    assert_eq!(woken_with(&mut peer_ui), "report");
    assert!(peer_ui.try_recv().is_err(), "no wake after a report");
}

#[tokio::test]
async fn an_api_error_wakes_the_spawner() {
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = FailOnNthProvider {
        calls: std::sync::Mutex::new(0),
        fail_on: 1,
    };
    run_child_turn(mk_cfg(), provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::Error { .. })
    })
    .await;

    let text = woken_with(&mut peer_ui);
    assert!(text.contains("simulated provider failure"), "{text}");
}

fn progress_report() -> Response {
    tool_use_response(
        "MessagePeer",
        serde_json::json!({"peer": "x", "message": "on it"}),
    )
}

// An early progress message doesn't report the failure that follows it.
#[tokio::test]
async fn an_api_error_after_a_progress_message_still_wakes_the_spawner() {
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = FlakyProvider {
        responses: std::sync::Mutex::new(vec![Some(progress_report()), None]),
        seen_messages: Default::default(),
    };
    run_child_turn(mk_cfg(), provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::Error { .. })
    })
    .await;

    assert_eq!(woken_with(&mut peer_ui), "on it");
    let text = woken_with(&mut peer_ui);
    assert!(text.starts_with("My turn stopped early"), "{text}");
    assert!(text.contains("simulated provider failure"), "{text}");
}

#[tokio::test]
async fn the_iteration_limit_after_a_progress_message_still_wakes_the_spawner() {
    let mut cfg = mk_cfg();
    cfg.max_iterations = 2;
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = scripted(vec![
        progress_report(),
        tool_use_response("FakeTool", serde_json::json!({})),
    ]);
    run_child_turn(cfg, provider, peers, from_spawner(), |e| {
        matches!(e, AgentEvent::MaxIterations)
    })
    .await;

    assert_eq!(woken_with(&mut peer_ui), "on it");
    let text = woken_with(&mut peer_ui);
    assert!(text.contains("iteration limit (2)"), "{text}");
}

#[tokio::test]
async fn a_human_started_turn_does_not_wake_the_spawner() {
    let (peers, _peer_ev, mut peer_ui) = child_of_spawner();
    let provider = scripted(vec![end_turn_response("hi human")]);
    run_child_turn(mk_cfg(), provider, peers, None, |e| {
        matches!(e, AgentEvent::TurnComplete)
    })
    .await;

    assert!(
        peer_ui.try_recv().is_err(),
        "a human's turn is not reported"
    );
}

async fn expect_notice(agent_rx: &mut mpsc::Receiver<AgentEvent>, needle: &str) {
    match agent_rx.recv().await {
        Some(AgentEvent::Notice { text, .. }) => assert!(text.contains(needle), "{text}"),
        other => panic!("expected a Notice containing {needle:?}, got {other:?}"),
    }
}

// The steering turn must carry the auto block too: that is where the check-in policy
// is applied.
#[tokio::test]
async fn auto_mode_spawns_unprompted_and_steers_under_the_policy() {
    let (session, dir) = mk_session();
    let seen_system = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = SystemLogProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("Spawn", serde_json::json!({"task": "fix the bug"})),
            end_turn_response("delegated"),
            tool_use_response("RespondToPeer", serde_json::json!({"verdict": "approve"})),
            end_turn_response("ok"),
        ]),
        seen_system: seen_system.clone(),
    };

    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(peer_ctrl)));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let (state_tx, state) = watch::channel(mk_state(SessionMode::Auto));
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(stub_factory(slot.clone())),
            state,
            ..mk_io(ui_rx, agent_tx, PeerSet::default(), None)
        },
    ));

    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "fix the bug".into(),
            },
        ))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { tool_name, .. }) => {
                panic!("auto mode must not prompt for {tool_name}")
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    assert!(slot.lock().unwrap().is_none(), "the factory ran");

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "cargo test".into(),
        })
        .unwrap();
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(allow),
        other => panic!("expected the approve routed to the child, got {other:?}"),
    }

    let requests = seen_system.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        3,
        "spawn turn, its close, the steering turn"
    );
    for system in &requests {
        assert!(
            system.iter().any(|t| t.contains("Auto mode is on")),
            "every request carries the auto block: {system:?}"
        );
    }

    state_tx.send_modify(|s| s.mode = SessionMode::Normal);
    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "thanks".into(),
            },
        ))
        .unwrap();
    drain_until(&mut agent_rx, |ev| matches!(ev, AgentEvent::TurnComplete)).await;
    let last = seen_system.lock().unwrap().last().unwrap().clone();
    assert!(
        !last.iter().any(|t| t.contains("Auto mode is on")),
        "toggling off drops the block: {last:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A whole session, broker and loop, driven through one human controller.
async fn live<P: Provider + Send + Sync + 'static>(
    provider: P,
    can_spawn: bool,
    seed: Vec<ControllerEvent>,
) -> (SessionHost, Controller, String, PathBuf) {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let factory = can_spawn.then(|| stub_factory(std::sync::Arc::new(std::sync::Mutex::new(None))));
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        ControlInit {
            seed,
            ..mk_control(&dir, SessionMode::Normal)
        },
        crate::core::PeerWiring {
            factory,
            ..Default::default()
        },
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    (host, ctrl, id, dir)
}

fn peer_lines(events: &[ControllerEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ControllerEvent::Notice {
                text,
                peer: Some(peer),
            } if peer == "child-test" => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn reviving_through_the_spawn_tool_refills_the_childs_panel_for_every_client() {
    let (session, dir) = mk_session();
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response(
                "Spawn",
                serde_json::json!({"revive": "child-test", "task": "carry on"}),
            ),
            end_turn_response("revived"),
        ]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    };
    // Held for the whole test: dropping the child's end reads as a lost child.
    let (child_ctrl, _child_ev, _child_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child_ctrl)));
    let factory: PeerFactory = Box::new(move |request, _self_handle| {
        let slot = slot.clone();
        Box::pin(async move {
            assert!(matches!(request, SpawnRequest::Revive { .. }));
            let controller = slot.lock().unwrap().take().unwrap();
            let who = ClientIdentity {
                session_id: Some("sess-1".into()),
                ..agent_who("child-test")
            };
            let mut reg = PeerRegistration::forward(controller, who, true);
            reg.history = child_history();
            Ok(reg)
        })
    });
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::PeerWiring {
            factory: Some(factory),
            ..Default::default()
        },
    );
    let mut ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    ctrl.ui_tx
        .send(UiEvent::UserMessage {
            text: "bring it back".into(),
        })
        .await
        .unwrap();

    let mut seen = Vec::new();
    loop {
        let ev = next_event(&mut ctrl, |_| true).await;
        if let ControllerEvent::PermissionRequest { tool_use_id, .. } = &ev {
            ctrl.ui_tx
                .send(UiEvent::PermissionResponse {
                    tool_use_id: tool_use_id.clone(),
                    allow: true,
                })
                .await
                .unwrap();
        }
        let done = matches!(ev, ControllerEvent::TurnComplete);
        seen.push(ev);
        if done {
            break;
        }
    }
    let want = [
        "[peer child-test] earlier",
        "[peer child-test] uses Bash: ls",
    ];
    assert_eq!(peer_lines(&seen), want);

    let mut late = host.attach(ClientIdentity::human("late")).await.unwrap();
    let mut replay = Vec::new();
    while let Ok(Some(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), late.events.recv()).await
    {
        replay.push(ev);
    }
    assert_eq!(peer_lines(&replay), want, "the replay buffer has them too");

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

async fn command(ctrl: &Controller, line: &str) {
    ctrl.ui_tx
        .send(UiEvent::Command { line: line.into() })
        .await
        .unwrap();
}

async fn next_event(
    ctrl: &mut Controller,
    pred: impl Fn(&ControllerEvent) -> bool,
) -> ControllerEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let ev = ctrl.events.recv().await.expect("the session ended");
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("the event never arrived")
}

fn notice_with(needle: &str) -> impl Fn(&ControllerEvent) -> bool + '_ {
    move |ev| matches!(ev, ControllerEvent::Notice { text, .. } if text.contains(needle))
}

#[tokio::test]
async fn auto_and_yolo_are_unavailable_without_a_spawn_factory() {
    let (host, mut ctrl, _, dir) = live(FakeProvider, false, Vec::new()).await;

    command(&ctrl, "/auto").await;
    next_event(&mut ctrl, notice_with("auto mode is not available")).await;
    command(&ctrl, "/yolo").await;
    next_event(&mut ctrl, notice_with("yolo mode is not available")).await;

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// /auto needs a spawn factory; this one's slot is empty, so calling it would panic.
fn auto_io(
    ui_rx: mpsc::UnboundedReceiver<LoopInput>,
    agent_tx: mpsc::Sender<AgentEvent>,
    peers: PeerSet,
    mode: SessionMode,
) -> AgentIo {
    AgentIo {
        peer_factory: Some(stub_factory(std::sync::Arc::new(std::sync::Mutex::new(
            None,
        )))),
        state: fixed_state(mode),
        ..mk_io(ui_rx, agent_tx, peers, None)
    }
}

// Headers flip their badge without waiting for the next turn boundary.
#[tokio::test]
async fn auto_toggle_emits_session_info() {
    let (host, mut ctrl, _, dir) = live(FakeProvider, true, Vec::new()).await;

    command(&ctrl, "/auto").await;
    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionInfo { auto: true, .. })
    })
    .await;
    command(&ctrl, "/auto").await;
    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionInfo { auto: false, .. })
    })
    .await;

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The gated tool comes back as an error (not a denial), so the loop carries on instead
// of parking for guidance.
#[tokio::test]
async fn auto_mode_never_prompts_the_human() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("GatedTool", serde_json::json!({})),
            tool_use_response("DismissPeer", serde_json::json!({"peer": "child-1"})),
            end_turn_response("delegating instead"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools,
    };

    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, peers, SessionMode::Auto),
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { tool_name, .. }) => {
                panic!("auto mode must not prompt for {tool_name}")
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    let results: Vec<(String, bool)> = seen_messages
        .lock()
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content, is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results[0].1 && results[0].0.contains("Auto mode is on"),
        "the gated tool is refused with a delegate reminder: {results:?}"
    );
    assert!(
        !results[1].1 && results[1].0.contains("dismissed child-1"),
        "DismissPeer ran ungated: {results:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A denied child otherwise waits for guidance forever.
#[tokio::test]
async fn a_deny_without_message_tells_the_child_to_skip_and_report() {
    for mode in [SessionMode::Normal, SessionMode::Auto] {
        deny_without_message_in(mode).await;
    }
}

async fn deny_without_message_in(mode: SessionMode) {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![tool_use_response(
            "RespondToPeer",
            serde_json::json!({"verdict": "deny"}),
        )]),
        seen_messages,
        seen_tools,
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, _agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, peers, mode),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "$ git push --force".into(),
        })
        .unwrap();

    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(!allow, "{mode:?}"),
        other => panic!("expected the deny routed to the child, got {other:?}"),
    }
    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => {
            assert!(text.contains("Needs you"), "{mode:?}: {text}")
        }
        other => panic!("{mode:?}: expected the skip-and-report message, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// In auto mode escalate is not a verdict, so two escalates leave the check-in unjudged.
#[tokio::test]
async fn auto_mode_unjudged_check_in_is_skipped_not_escalated() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let escalate =
        || tool_use_response("RespondToPeer", serde_json::json!({"verdict": "escalate"}));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![escalate(), escalate()]),
        seen_messages,
        seen_tools,
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, peers, SessionMode::Auto),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "$ rm -rf build".into(),
        })
        .unwrap();

    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
            assert_eq!(tool_use_id, "t1");
            assert!(!allow);
        }
        other => panic!("expected the deny routed to the child, got {other:?}"),
    }
    match peer_ui.recv().await {
        Some(UiEvent::UserMessage { text }) => {
            assert!(
                text.contains("could not judge") && text.contains("Needs you"),
                "{text}"
            )
        }
        other => panic!("expected the skip-and-report message, got {other:?}"),
    }
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { .. }) => panic!("auto mode must not escalate"),
            Some(AgentEvent::Notice { text, .. }) if text.contains("told it to skip") => break,
            Some(_) => {}
            None => panic!("expected the skip Notice"),
        }
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn auto_mode_respond_to_peer_offers_no_escalate() {
    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let verdicts = |auto| {
        super::peer_tools::schemas(&peers, &None, auto)
            .into_iter()
            .find(|s| s["name"] == "RespondToPeer")
            .unwrap()["input_schema"]["properties"]["verdict"]["enum"]
            .clone()
    };
    assert_eq!(verdicts(true), serde_json::json!(["approve", "deny"]));
    assert_eq!(
        verdicts(false),
        serde_json::json!(["approve", "deny", "escalate"])
    );
}

#[tokio::test]
async fn auto_mode_survives_resume() {
    let (host, mut ctrl, id, dir) = live(FakeProvider, true, Vec::new()).await;
    command(&ctrl, "/auto").await;
    next_event(&mut ctrl, notice_with("auto mode on")).await;
    host.shutdown().await.unwrap();

    let store = SessionStore::open(&dir.join("nudge.db")).unwrap();
    assert_eq!(
        store.mode(&id).unwrap(),
        SessionMode::Auto,
        "the toggle is saved"
    );
    let resumed = Session::open(&id, dir.clone(), store).unwrap();

    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("GatedTool", serde_json::json!({})),
            end_turn_response("delegating"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        resumed.session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, PeerSet::default(), resumed.mode),
    ));
    expect_notice(&mut agent_rx, "restored").await;
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { tool_name, .. }) => {
                panic!("a resumed auto session must not prompt for {tool_name}")
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    let refused = seen_messages.lock().unwrap().iter().any(|m| {
        m.content.iter().any(|b| {
            matches!(b, ContentBlock::ToolResult { content, is_error: true, .. }
                if content.starts_with("Auto mode is on"))
        })
    });
    assert!(refused, "the restored mode is in effect");

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Each toggle replaces the other mode; toggling the active one returns to normal.
#[tokio::test]
async fn yolo_and_auto_toggle_and_are_exclusive() {
    let (host, mut ctrl, _, dir) = live(FakeProvider, true, Vec::new()).await;

    for (line, notice, auto, yolo) in [
        ("/yolo", "yolo mode on", false, true),
        ("/auto", "auto mode on", true, false),
        ("/yolo", "yolo mode on", false, true),
        ("/yolo", "yolo mode off", false, false),
    ] {
        command(&ctrl, line).await;
        next_event(&mut ctrl, notice_with(notice)).await;
        match ctrl.events.recv().await {
            Some(ControllerEvent::SessionInfo {
                auto: a, yolo: y, ..
            }) => assert_eq!((a, y), (auto, yolo), "after {line}"),
            other => panic!("expected SessionInfo after {line}, got {other:?}"),
        }
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn yolo_mode_runs_gated_calls_and_spawn_without_asking() {
    let (session, dir) = mk_session();
    let seen_system = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = SystemLogProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("GatedTool", serde_json::json!({})),
            tool_use_response("Spawn", serde_json::json!({"task": "fix the bug"})),
            end_turn_response("done"),
            tool_use_response("GatedTool", serde_json::json!({})),
            end_turn_response("done"),
        ]),
        seen_system: seen_system.clone(),
    };
    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(peer_ctrl)));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let (state_tx, state) = watch::channel(mk_state(SessionMode::Yolo));
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        AgentIo {
            peer_factory: Some(stub_factory(slot.clone())),
            state,
            ..mk_io(ui_rx, agent_tx, PeerSet::default(), None)
        },
    ));

    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { tool_name, .. }) => {
                panic!("yolo mode must not prompt for {tool_name}")
            }
            Some(AgentEvent::ToolResult { is_error, .. }) => assert!(!is_error),
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    assert!(slot.lock().unwrap().is_none(), "Spawn ran");
    for system in seen_system.lock().unwrap().iter() {
        assert!(
            system.iter().any(|t| t.contains("Yolo mode is on")),
            "every request carries the yolo block: {system:?}"
        );
    }

    state_tx.send_modify(|s| s.mode = SessionMode::Normal);
    ui_tx
        .send((
            None,
            UiEvent::UserMessage {
                text: "again".into(),
            },
        ))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                tool_name, respond, ..
            }) => {
                assert_eq!(tool_name, "GatedTool");
                respond.send(true).unwrap();
                break;
            }
            Some(AgentEvent::TurnComplete) => panic!("normal mode must prompt for GatedTool"),
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    drain_until(&mut agent_rx, |ev| matches!(ev, AgentEvent::TurnComplete)).await;
    let last = seen_system.lock().unwrap().last().unwrap().clone();
    assert!(
        !last.iter().any(|t| t.contains("Yolo mode is on")),
        "toggling off drops the block: {last:?}"
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn yolo_mode_check_in_carries_the_yolo_block_and_can_escalate() {
    let (session, dir) = mk_session();
    let seen_system = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = SystemLogProvider {
        responses: std::sync::Mutex::new(vec![tool_use_response(
            "RespondToPeer",
            serde_json::json!({"verdict": "escalate"}),
        )]),
        seen_system: seen_system.clone(),
    };

    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, mut peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, peers, SessionMode::Yolo),
    ));

    peer_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "push to main".into(),
        })
        .unwrap();

    let (summary, _) = answer_escalation(&mut agent_rx, true).await;
    assert!(summary.contains("peer child-1"), "{summary}");
    match peer_ui.recv().await {
        Some(UiEvent::PermissionResponse { allow, .. }) => assert!(allow),
        other => panic!("expected the human's answer routed to the peer, got {other:?}"),
    }
    let requests = seen_system.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "only the check-in turn");
    assert!(
        requests[0].iter().any(|t| t.contains("Yolo mode is on")),
        "the check-in turn carries the yolo block: {:?}",
        requests[0]
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn yolo_mode_survives_resume() {
    let (host, mut ctrl, id, dir) = live(FakeProvider, true, Vec::new()).await;
    command(&ctrl, "/yolo").await;
    next_event(&mut ctrl, notice_with("yolo mode on")).await;
    host.shutdown().await.unwrap();

    let store = SessionStore::open(&dir.join("nudge.db")).unwrap();
    assert_eq!(store.mode(&id).unwrap(), SessionMode::Yolo);
    let resumed = Session::open(&id, dir.clone(), store).unwrap();

    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("GatedTool", serde_json::json!({})),
            end_turn_response("done"),
        ]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        resumed.session,
        Vec::new(),
        auto_io(ui_rx, agent_tx, PeerSet::default(), resumed.mode),
    ));
    expect_notice(
        &mut agent_rx,
        "yolo mode is on (restored from the last run) — /yolo turns it off",
    )
    .await;
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::PermissionRequest { tool_name, .. }) => {
                panic!("a resumed yolo session must not prompt for {tool_name}")
            }
            Some(AgentEvent::ToolResult { is_error, .. }) => assert!(!is_error),
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn web_search_blocks(id: &str, content: Value) -> Vec<ContentBlock> {
    vec![
        ContentBlock::ServerToolUse {
            id: id.into(),
            name: "web_search".into(),
            input: serde_json::json!({"query": "latest tokio"}),
            extra: Default::default(),
        },
        ContentBlock::WebSearchToolResult {
            tool_use_id: id.into(),
            content,
            extra: Default::default(),
        },
    ]
}

fn web_search_hits() -> Value {
    serde_json::json!([{"type": "web_search_result", "url": "https://tokio.rs",
                        "title": "Tokio", "encrypted_content": "x"}])
}

// pause_turn means a server-side tool hit the API's own loop limit; the partial turn is
// sent straight back with no user message in between.
#[tokio::test]
async fn pause_turn_resumes_without_a_new_user_message() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            Response {
                content: web_search_blocks("srv1", web_search_hits()),
                stop_reason: "pause_turn".into(),
                usage: Usage::default(),
                container_id: None,
                warning: None,
                context_cleared: None,
            },
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    while let Some(ev) = agent_rx.recv().await {
        if matches!(ev, AgentEvent::TurnComplete) {
            break;
        }
    }

    let transcript = seen_messages.lock().unwrap().clone();
    let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant"], "{transcript:?}");
    assert!(
        matches!(
            &transcript[1].content[..],
            [
                ContentBlock::ServerToolUse { .. },
                ContentBlock::WebSearchToolResult { .. }
            ]
        ),
        "{transcript:?}"
    );

    // A third model call would panic the scripted provider and fail the join below.
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    let mut extra_completes = 0;
    while let Ok(ev) = agent_rx.try_recv() {
        if matches!(ev, AgentEvent::TurnComplete) {
            extra_completes += 1;
        }
    }
    assert_eq!(extra_completes, 0, "the paused turn completes exactly once");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn server_tool_blocks_render_as_tool_events_without_dispatch() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut content = web_search_blocks("srv1", web_search_hits());
    content.extend(web_search_blocks(
        "srv2",
        serde_json::json!({"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}),
    ));
    content.push(ContentBlock::ToolUse {
        id: "tu1".into(),
        name: "Read".into(),
        input: serde_json::json!({}),
    });
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            Response {
                content,
                stop_reason: "tool_use".into(),
                usage: Usage::default(),
                container_id: None,
                warning: None,
                context_cleared: None,
            },
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut tool_events = Vec::new();
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::ToolUseStart { id, name, summary } => {
                tool_events.push(format!("start {id} {name} {summary}"))
            }
            AgentEvent::ToolResult {
                id,
                content,
                is_error,
            } => tool_events.push(format!("result {id} {is_error} {content}")),
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    assert_eq!(
        tool_events,
        [
            "start srv1 WebSearch latest tokio",
            "result srv1 false Tokio — https://tokio.rs",
            "start srv2 WebSearch latest tokio",
            "result srv2 true web search error: max_uses_exceeded",
            "start tu1 Read ",
            "result tu1 false ",
        ]
    );

    let transcript = seen_messages.lock().unwrap().clone();
    match &transcript[2].content[..] {
        [ContentBlock::ToolResult { tool_use_id, .. }] => assert_eq!(tool_use_id, "tu1"),
        other => panic!("expected only the client tool's result, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn web_fetch_blocks(id: &str, url: &str, content: Value) -> Vec<ContentBlock> {
    vec![
        ContentBlock::ServerToolUse {
            id: id.into(),
            name: "web_fetch".into(),
            input: serde_json::json!({"url": url}),
            extra: Default::default(),
        },
        ContentBlock::WebFetchToolResult {
            tool_use_id: id.into(),
            content,
            extra: Default::default(),
        },
    ]
}

// A fetch card shows a summary, never the page body.
#[tokio::test]
async fn web_fetch_blocks_render_as_tool_events_without_dispatch() {
    let (session, dir) = mk_session();
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut content = vec![ContentBlock::Text {
        text: "Reading it.".into(),
    }];
    content.extend(web_fetch_blocks(
        "srvf1",
        "https://tokio.rs/blog",
        serde_json::json!({"type": "web_fetch_result", "url": "https://tokio.rs/blog",
                           "content": {"type": "document",
                                       "source": {"type": "text", "media_type": "text/plain",
                                                  "data": "a".repeat(12_400)}}}),
    ));
    content.push(ContentBlock::Text {
        text: "And the file link:".into(),
    });
    content.extend(web_fetch_blocks(
        "srvf2",
        "https://evil.example/?k=secret",
        serde_json::json!({"type": "web_fetch_tool_result_error", "error_code": "url_not_in_prior_context"}),
    ));
    content.push(ContentBlock::ToolUse {
        id: "tu1".into(),
        name: "Read".into(),
        input: serde_json::json!({}),
    });
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            Response {
                content,
                stop_reason: "tool_use".into(),
                usage: Usage::default(),
                container_id: None,
                warning: None,
                context_cleared: None,
            },
            end_turn_response("done"),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::AssistantText { text } => events.push(format!("text {text}")),
            AgentEvent::ToolUseStart { id, name, summary } => {
                events.push(format!("start {id} {name} {summary}"))
            }
            AgentEvent::ToolResult {
                id,
                content,
                is_error,
            } => events.push(format!("result {id} {is_error} {content}")),
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    assert_eq!(
        events,
        [
            "text Reading it.",
            "start srvf1 WebFetch https://tokio.rs/blog",
            "result srvf1 false fetched https://tokio.rs/blog (text, 12.4k chars)",
            "text And the file link:",
            "start srvf2 WebFetch https://evil.example/?k=secret",
            "result srvf2 true web fetch error: url_not_in_prior_context",
            "start tu1 Read ",
            "result tu1 false ",
            "text done",
        ]
    );

    let transcript = seen_messages.lock().unwrap().clone();
    match &transcript[2].content[..] {
        [ContentBlock::ToolResult { tool_use_id, .. }] => assert_eq!(tool_use_id, "tu1"),
        other => panic!("expected only the client tool's result, got {other:?}"),
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The API reports the same clearing on every request while the old results stay in
// history, so only a changed notice is shown again.
#[tokio::test]
async fn context_cleared_notice_shows_only_when_it_changes() {
    let (session, dir) = mk_session();
    let cleared = |text: &str, warning: Option<&str>| Response {
        warning: warning.map(String::from),
        context_cleared: Some(text.into()),
        ..end_turn_response("ok")
    };
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            cleared("cleared 1", None),
            cleared("cleared 1", Some("caps unknown")),
            cleared("cleared 2", None),
        ]),
        seen_messages: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        seen_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    let mut notices = Vec::new();
    for _ in 0..3 {
        ui_tx
            .send((None, UiEvent::UserMessage { text: "go".into() }))
            .unwrap();
        while let Some(ev) = agent_rx.recv().await {
            match ev {
                AgentEvent::Notice { text, .. } => notices.push(text),
                AgentEvent::TurnComplete => break,
                _ => {}
            }
        }
    }
    assert_eq!(notices, ["cleared 1", "caps unknown", "cleared 2"]);

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

struct ContainerLogProvider {
    responses: std::sync::Mutex<Vec<Response>>,
    seen_containers: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
}
impl Provider for ContainerLogProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        self.seen_containers
            .lock()
            .unwrap()
            .push(req.container.map(String::from));
        Ok(self.responses.lock().unwrap().remove(0))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

fn code_execution_blocks() -> Vec<ContentBlock> {
    vec![
        ContentBlock::ServerToolUse {
            id: "srvexec".into(),
            name: "code_execution".into(),
            input: serde_json::json!({"code": "print(await web_search({'query': 'q'}))"}),
            extra: Default::default(),
        },
        ContentBlock::Other(serde_json::json!({
            "type": "code_execution_tool_result", "tool_use_id": "srvexec",
            "content": {"type": "code_execution_result", "stdout": "", "stderr": "",
                        "return_code": 0, "content": []}
        })),
    ]
}

fn paused(content: Vec<ContentBlock>, container_id: Option<&str>) -> Response {
    Response {
        content,
        stop_reason: "pause_turn".into(),
        usage: Usage::default(),
        container_id: container_id.map(String::from),
        warning: None,
        context_cleared: None,
    }
}

// The container rides only on same-turn pause_turn continuations; the latest id
// survives a pause whose response omits it.
#[tokio::test]
async fn pause_turn_continuations_carry_the_turns_container() {
    let (session, dir) = mk_session();
    let seen_containers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ContainerLogProvider {
        responses: std::sync::Mutex::new(vec![
            paused(code_execution_blocks(), Some("container_1")),
            paused(Vec::new(), None),
            end_turn_response("done"),
            end_turn_response("second turn"),
            paused(web_search_blocks("srv1", web_search_hits()), None),
            end_turn_response("third turn"),
        ]),
        seen_containers: seen_containers.clone(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    for _ in 0..3 {
        ui_tx
            .send((None, UiEvent::UserMessage { text: "go".into() }))
            .unwrap();
        while let Some(ev) = agent_rx.recv().await {
            if matches!(ev, AgentEvent::TurnComplete) {
                break;
            }
        }
    }

    let container_1 = Some("container_1".to_string());
    assert_eq!(
        *seen_containers.lock().unwrap(),
        [None, container_1.clone(), container_1, None, None, None]
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// No tool card, so none is ever left running without a result.
#[tokio::test]
async fn code_execution_blocks_render_as_one_notice_without_cards() {
    let (session, dir) = mk_session();
    let mut content = code_execution_blocks();
    content.extend(code_execution_blocks());
    content.extend(web_search_blocks("srv1", web_search_hits()));
    let provider = ContainerLogProvider {
        responses: std::sync::Mutex::new(vec![Response {
            content,
            stop_reason: "end_turn".into(),
            usage: Usage::default(),
            container_id: Some("container_1".into()),
            warning: Some("caps unknown".into()),
            context_cleared: None,
        }]),
        seen_containers: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::ToolUseStart { id, name, .. } => events.push(format!("start {id} {name}")),
            AgentEvent::ToolResult { id, .. } => events.push(format!("result {id}")),
            AgentEvent::Notice { text, .. } => events.push(format!("notice {text}")),
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    assert_eq!(
        events,
        [
            "notice caps unknown".to_string(),
            "start srv1 WebSearch".to_string(),
            "result srv1".to_string(),
            format!("notice {}", crate::llm::CODE_EXECUTION_NOTICE),
        ]
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A cited answer arrives as many text fragments, some empty.
#[tokio::test]
async fn consecutive_text_blocks_emit_one_assistant_text_per_run() {
    let (session, dir) = mk_session();
    let text = |t: &str| ContentBlock::Text { text: t.into() };
    let mut content = vec![text("| a |\n"), text(""), text("| b |")];
    content.extend(web_search_blocks("srv1", web_search_hits()));
    content.extend([text("x"), text("y")]);
    let provider = ContainerLogProvider {
        responses: std::sync::Mutex::new(vec![Response {
            content,
            stop_reason: "end_turn".into(),
            usage: Usage::default(),
            container_id: None,
            warning: None,
            context_cleared: None,
        }]),
        seen_containers: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = agent_rx.recv().await {
        match ev {
            AgentEvent::AssistantText { text } => events.push(format!("text {text:?}")),
            AgentEvent::ToolUseStart { id, .. } => events.push(format!("start {id}")),
            AgentEvent::ToolResult { id, .. } => events.push(format!("result {id}")),
            AgentEvent::TurnComplete => break,
            _ => {}
        }
    }
    assert_eq!(
        events,
        [
            r#"text "| a |\n| b |""#,
            "start srv1",
            "result srv1",
            r#"text "xy""#,
        ]
    );

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn session_who(session_id: &str) -> ClientIdentity {
    ClientIdentity {
        session_id: Some(session_id.into()),
        ..agent_who("x")
    }
}

#[tokio::test]
async fn duplicate_edges_to_one_session_report_replace_and_reject() {
    let (session, dir) = mk_session();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let (reg_tx, reg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        FakeProvider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, PeerSet::default(), Some(reg_rx)),
    ));

    let mut far_ends = Vec::new();
    for (supervised, want) in [
        (false, "connected to peer x"),
        (
            true,
            "replaced the unsupervised edge to x with a supervised one",
        ),
        (false, "already connected to x (supervised)"),
    ] {
        let (ctrl, ev, ui) = fake_peer();
        far_ends.push((ev, ui));
        reg_tx
            .send(PeerRegistration::forward(
                ctrl,
                session_who("s"),
                supervised,
            ))
            .unwrap();
        loop {
            match agent_rx.recv().await {
                Some(AgentEvent::Notice { text, .. }) => {
                    assert_eq!(text, want);
                    break;
                }
                Some(_) => {}
                None => panic!("loop ended early"),
            }
        }
    }

    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn stub_lister(ids: Vec<String>) -> crate::core::peer::SessionLister {
    Box::new(move || {
        let sessions = ids
            .iter()
            .map(|id| crate::core::SessionChoice {
                id: id.clone(),
                name: None,
                live: false,
                turns: 0,
                last_activity: 0,
                connected: false,
            })
            .collect();
        Box::pin(async move { Ok(sessions) })
    })
}

// A whole session holding `peers`, whose bare `/connect-peer` lists via `lister`.
async fn live_peers<P: Provider + Send + Sync + 'static>(
    provider: P,
    peers: PeerSet,
    lister: impl FnOnce(&str) -> Option<crate::core::peer::SessionLister>,
) -> (SessionHost, Controller, PathBuf) {
    let (session, dir) = mk_session();
    let lister = lister(&session.id);
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::PeerWiring {
            initial_peers: peers,
            lister,
            ..Default::default()
        },
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    (host, ctrl, dir)
}

// Runs one bare /connect-peer; returns its Notice or the picker it sent.
async fn bare_connect_peer(
    peers: PeerSet,
    lister: impl FnOnce(&str) -> Option<crate::core::peer::SessionLister>,
) -> (Vec<String>, Vec<crate::core::SessionChoice>) {
    let (host, mut ctrl, dir) = live_peers(FakeProvider, peers, lister).await;
    command(&ctrl, "/connect-peer").await;
    let reply = next_event(&mut ctrl, |ev| {
        matches!(
            ev,
            ControllerEvent::Notice { .. } | ControllerEvent::SessionPicker { .. }
        )
    })
    .await;
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
    match reply {
        ControllerEvent::Notice { text, .. } => (vec![text], Vec::new()),
        ControllerEvent::SessionPicker { sessions } => (Vec::new(), sessions),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn bare_connect_peer_lists_other_sessions_and_marks_connected_ones() {
    let peers = PeerSet::default();
    let (ctrl, _ev, _ui) = fake_peer();
    peers.register(PeerRegistration::new(
        ctrl,
        ClientIdentity {
            session_id: Some("held".into()),
            ..agent_who("held-peer")
        },
    ));

    let (notices, sessions) = bare_connect_peer(peers, |self_id| {
        Some(stub_lister(vec![
            "held".into(),
            self_id.into(),
            "free".into(),
        ]))
    })
    .await;

    assert!(notices.is_empty(), "{notices:?}");
    let rows: Vec<(&str, bool)> = sessions
        .iter()
        .map(|c| (c.id.as_str(), c.connected))
        .collect();
    assert_eq!(rows, [("held", true), ("free", false)]);
}

// An empty list is reported by a Notice instead of a picker.
#[tokio::test]
async fn bare_connect_peer_with_nothing_to_list_sends_a_notice() {
    let (notices, sessions) = bare_connect_peer(PeerSet::default(), |self_id| {
        Some(stub_lister(vec![self_id.into()]))
    })
    .await;
    assert_eq!(notices, ["no other sessions in this directory"]);
    assert!(sessions.is_empty());

    let (notices, sessions) = bare_connect_peer(PeerSet::default(), |_| None).await;
    assert_eq!(
        notices,
        ["peer connections are not available in this session"]
    );
    assert!(sessions.is_empty());
}

// /peers, a bare /connect-peer and an unknown command all answer while the turn runs.
// The picker goes only to the controller that asked, and is never replayed.
#[tokio::test]
async fn peer_commands_answer_while_a_turn_runs() {
    let (provider, mut gate) = parked(FakeProvider);
    let (host, mut ctrl, dir) = live_peers(provider, PeerSet::default(), |_| {
        Some(stub_lister(vec!["other".into()]))
    })
    .await;
    let mut bystander = host.attach(ClientIdentity::human("b")).await.unwrap();
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    command(&ctrl, "/peers").await;
    next_event(&mut ctrl, notice_with("no peers held")).await;
    command(&ctrl, "/connect-peer").await;
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionPicker { .. })
    })
    .await
    {
        ControllerEvent::SessionPicker { sessions } => assert_eq!(sessions[0].id, "other"),
        _ => unreachable!(),
    }
    command(&ctrl, "/frobnicate").await;
    next_event(&mut ctrl, notice_with("unknown command: /frobnicate")).await;

    // The bystander saw the same broadcast notices but not the picker.
    let mut seen = Vec::new();
    loop {
        let ev = next_event(&mut bystander, |_| true).await;
        let done =
            matches!(&ev, ControllerEvent::Notice { text, .. } if text.contains("unknown command"));
        seen.push(ev);
        if done {
            break;
        }
    }
    assert!(
        !seen
            .iter()
            .any(|ev| matches!(ev, ControllerEvent::SessionPicker { .. })),
        "{seen:?}"
    );
    let mut later = host.attach(ClientIdentity::human("l")).await.unwrap();
    let mut replayed = Vec::new();
    while let Ok(ev) = later.events.try_recv() {
        replayed.push(ev);
    }
    assert!(
        !replayed
            .iter()
            .any(|ev| matches!(ev, ControllerEvent::SessionPicker { .. })),
        "{replayed:?}"
    );

    gate.release(1);
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Tool names and joined system text.
type FirstRequest = (Vec<String>, String);

// Records the first request only.
struct FirstRequestProvider {
    seen: std::sync::Arc<std::sync::Mutex<Option<FirstRequest>>>,
}
impl Provider for FirstRequestProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        self.seen.lock().unwrap().get_or_insert_with(|| {
            let tools = req
                .tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
                .collect();
            let system = req.system.iter().map(|b| b.text.as_str()).collect();
            (tools, system)
        });
        Ok(end_turn_response("ok"))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

// A child's return edge and its task are both queued when its session starts, and the
// broker's select! may take either first; it registers queued edges before forwarding a
// message. Repeated until both orders have surely occurred.
#[tokio::test]
async fn an_edge_queued_with_the_task_is_usable_from_the_first_request() {
    for _ in 0..16 {
        let (reg_tx, reg_rx) = mpsc::unbounded_channel();
        let (parent_ctrl, _ev_tx, _ui_rx) = fake_peer();
        reg_tx
            .send(PeerRegistration::back(
                parent_ctrl,
                agent_who("parent"),
                true,
            ))
            .unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let provider = FirstRequestProvider { seen: seen.clone() };
        let (host, mut ctrl, dir) =
            live_mcp(provider, FakeMcp::with_permits(0), Some(reg_rx)).await;
        ctrl.ui_tx
            .send(UiEvent::UserMessage {
                text: "task".into(),
            })
            .await
            .unwrap();
        next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;

        let (tools, system) = seen.lock().unwrap().take().unwrap();
        assert!(tools.iter().any(|t| t == "MessagePeer"), "tools: {tools:?}");
        assert!(system.contains("parent (your parent)"), "system: {system}");

        host.shutdown().await.unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}

// Each request's system text and messages.
type SeenRequests = Vec<(String, Vec<Message>)>;

// Drops the peer's far end during the first request, so the edge closes mid-turn, and
// returns once the broker has noticed, as it does during a real request's latency.
struct DisconnectingProvider {
    far_end: std::sync::Mutex<Option<mpsc::Receiver<UiEvent>>>,
    peers: PeerSet,
    responses: std::sync::Mutex<Vec<Response>>,
    seen: std::sync::Arc<std::sync::Mutex<SeenRequests>>,
}
impl Provider for DisconnectingProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        let dropped = self.far_end.lock().unwrap().take().is_some();
        if dropped {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !self.peers.is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the broker never noticed the dropped edge");
        }
        let system = req.system.iter().map(|b| b.text.as_str()).collect();
        self.seen
            .lock()
            .unwrap()
            .push((system, req.messages.to_vec()));
        Ok(self.responses.lock().unwrap().remove(0))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

#[tokio::test]
async fn message_to_a_peer_gone_mid_turn_fails_and_the_peer_is_reaped() {
    let (session, dir) = mk_session();
    let peers = PeerSet::default();
    let (peer_ctrl, _peer_ev, peer_ui) = fake_peer();
    peers.register(supervised_reg(peer_ctrl, agent_who("child-1")));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = DisconnectingProvider {
        far_end: std::sync::Mutex::new(Some(peer_ui)),
        peers: peers.clone(),
        responses: std::sync::Mutex::new(vec![
            tool_use_response(
                "MessagePeer",
                serde_json::json!({"peer": "child-1", "message": "hi"}),
            ),
            end_turn_response("ok"),
            end_turn_response("noted"),
        ]),
        seen: seen.clone(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(64);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_io(ui_rx, agent_tx, peers, None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut reaped = false;
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::Notice { text, .. }) if text == "[peer child-1] disconnected" => {
                reaped = true
            }
            Some(AgentEvent::TurnComplete) => break,
            Some(_) => {}
            None => panic!("loop ended early"),
        }
    }
    assert!(reaped, "the reap is announced");

    let requests = seen.lock().unwrap().clone();
    assert!(requests[0].0.contains("child-1"), "{}", requests[0].0);
    let result = requests[1]
        .1
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        });
    assert_eq!(
        result,
        Some((
            "Tool execution error: peer child-1 has disconnected".into(),
            true
        )),
        "MessagePeer reports the lost send"
    );
    assert!(
        !requests[1].0.contains("child-1"),
        "the next request's roster drops it: {}",
        requests[1].0
    );

    // The lost child then gets a turn of its own.
    while !matches!(agent_rx.recv().await, Some(AgentEvent::TurnComplete)) {}
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_reference_to_a_dropped_peer_says_it_disconnected() {
    let self_handle = crate::core::host::spawn_bare_broker(Vec::new()).handle;
    let peers = PeerSet::default();
    for name in ["gone", "dismissed"] {
        let (ctrl, _ev, _ui) = fake_peer();
        peers.register(supervised_reg(ctrl, agent_who(name)));
    }
    let gone = peers.find("gone").unwrap().unwrap();
    peers.disconnect(gone);
    let dismissed = serde_json::json!({"peer": "dismissed"});
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    super::peer_tools::execute(
        "DismissPeer",
        &dismissed,
        &peers,
        &None,
        &self_handle,
        &agent_tx,
    )
    .await
    .unwrap();

    for tool in ["MessagePeer", "DismissPeer"] {
        let error = async |peer: &str| {
            let input = serde_json::json!({"peer": peer, "message": "hi"});
            super::peer_tools::execute(tool, &input, &peers, &None, &self_handle, &agent_tx)
                .await
                .unwrap_err()
                .to_string()
        };
        assert_eq!(error("gone").await, "peer gone has disconnected", "{tool}");
        for unknown in ["dismissed", "never-seen"] {
            let err = error(unknown).await;
            assert!(err.starts_with("no peer named"), "{tool} {unknown}: {err}");
        }
    }

    let (ctrl, _ev, _ui) = fake_peer();
    peers.register(supervised_reg(ctrl, agent_who("gone")));
    let back = peers.find("gone").unwrap().unwrap();
    peers.remove(back);
    assert_eq!(
        peers.find_disconnected("gone"),
        None,
        "a peer that came back and was then dismissed is forgotten"
    );
}

// `count: None` fails every count.
struct CountingProvider {
    count: Option<u64>,
    counted: std::sync::Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
}
impl Provider for CountingProvider {
    async fn complete(&self, _req: &Request<'_>) -> Result<Response> {
        Ok(end_turn_response("ok"))
    }
    async fn count_tokens(&self, req: &Request<'_>) -> Result<u64> {
        self.counted.lock().unwrap().push(req.messages.to_vec());
        self.count
            .ok_or_else(|| anyhow::anyhow!("simulated count failure"))
    }
}

fn prior_turn() -> Vec<Message> {
    let text = |role: &str, text: &str| Message {
        role: role.into(),
        content: vec![ContentBlock::Text { text: text.into() }],
    };
    vec![text("user", "hi"), text("assistant", "hello")]
}

// Runs one turn and returns every event up to its TurnComplete.
async fn run_counted_turn(
    count: Option<u64>,
    initial: Vec<Message>,
) -> (Vec<AgentEvent>, Vec<Vec<Message>>) {
    let (session, dir) = mk_session();
    let counted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = CountingProvider {
        count,
        counted: counted.clone(),
    };
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, mut agent_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_agent(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        initial,
        mk_io(ui_rx, agent_tx, PeerSet::default(), None),
    ));
    ui_tx
        .send((None, UiEvent::UserMessage { text: "go".into() }))
        .unwrap();
    let mut events = Vec::new();
    loop {
        match agent_rx.recv().await {
            Some(AgentEvent::TurnComplete) => break,
            Some(ev) => events.push(ev),
            None => panic!("loop ended early"),
        }
    }
    ui_tx.send((None, UiEvent::Quit)).unwrap();
    task.await.unwrap().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    let counted = counted.lock().unwrap().clone();
    (events, counted)
}

#[tokio::test]
async fn a_resumed_session_reports_its_counted_context_before_any_turn() {
    let (events, counted) = run_counted_turn(Some(1_234), prior_turn()).await;
    assert!(
        matches!(
            events.first(),
            Some(AgentEvent::ContextTokens { tokens: 1_234 })
        ),
        "{events:?}"
    );
    let [msgs] = counted.as_slice() else {
        panic!("expected one count, got {counted:?}")
    };
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        ["user", "assistant", "user"],
        "a trailing assistant turn is closed by a user probe"
    );
}

#[tokio::test]
async fn a_fresh_session_counts_nothing() {
    let (events, counted) = run_counted_turn(Some(1_234), Vec::new()).await;
    assert!(counted.is_empty());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextTokens { .. }))
    );
}

#[tokio::test]
async fn a_failed_resume_count_is_skipped_and_the_turn_still_runs() {
    let (events, counted) = run_counted_turn(None, prior_turn()).await;
    assert_eq!(counted.len(), 1);
    assert!(!events.iter().any(|e| matches!(
        e,
        AgentEvent::ContextTokens { .. } | AgentEvent::Error { .. }
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::AssistantText { text } if text == "ok"))
    );
}

// The loop reads its queue only between turns, so however much input queues behind a
// running turn, the broker must still answer an attach.
#[tokio::test]
async fn a_backlog_behind_a_running_turn_never_stalls_the_broker() {
    let (session, dir) = mk_session();
    let (provider, mut gate) = parked(FakeProvider);
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::PeerWiring::default(),
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    let late = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for i in 0..200 {
            ctrl.ui_tx
                .send(UiEvent::UserMessage {
                    text: i.to_string(),
                })
                .await
                .unwrap();
        }
        host.attach(ClientIdentity::human("late")).await
    })
    .await
    .expect("the broker stalled behind the running turn");
    assert!(late.is_some());

    // The first turn, then one turn for the coalesced backlog.
    gate.release(2);
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The commands the control plane answers never wait for the running turn.
#[tokio::test]
async fn control_plane_commands_answer_while_a_turn_runs() {
    let (provider, mut gate) = parked(FakeProvider);
    let (host, mut ctrl, id, dir) = live(provider, true, Vec::new()).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    command(&ctrl, "/model next-model").await;
    next_event(
        &mut ctrl,
        |ev| matches!(ev, ControllerEvent::SessionInfo { model, .. } if model == "next-model"),
    )
    .await;
    command(&ctrl, "/model").await;
    next_event(&mut ctrl, notice_with("usage: /model <id>")).await;
    command(&ctrl, "/yolo").await;
    next_event(&mut ctrl, notice_with("yolo mode on")).await;
    command(&ctrl, "/session-rename auth-fix").await;
    next_event(&mut ctrl, notice_with("session renamed to 'auth-fix'")).await;
    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionInfo { session_name: Some(n), .. } if n == "auth-fix")
    })
    .await;
    let row = SessionStore::open(&dir.join("nudge.db"))
        .unwrap()
        .session(&id)
        .unwrap()
        .unwrap();
    assert_eq!(row.name.as_deref(), Some("auth-fix"));

    gate.release(1);
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

struct BranchBackend(std::sync::Arc<std::sync::Mutex<Option<String>>>);
impl Backend for BranchBackend {
    fn system_blocks(&self) -> Vec<SystemBlock> {
        Vec::new()
    }
    fn tool_schemas(&self) -> (Vec<Value>, Option<usize>) {
        (Vec::new(), None)
    }
    fn tool_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    fn requires_permission(&self, _name: &str) -> bool {
        false
    }
    fn permission_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    async fn execute(
        &mut self,
        _name: &str,
        _input: &Value,
        _notify: &mpsc::Sender<AgentEvent>,
    ) -> Result<String> {
        Ok(String::new())
    }
    fn git_branch(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn the_store_keeps_the_last_branch_seen() {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let branch = std::sync::Arc::new(std::sync::Mutex::new(Some("main".to_string())));
    let stored = || {
        SessionStore::open(&dir.join("nudge.db"))
            .unwrap()
            .session(&id)
            .unwrap()
            .unwrap()
            .branch
    };
    let mut init = mk_control(&dir, SessionMode::Normal);
    init.state.branch = Some("main".into());
    let host = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        BranchBackend(branch.clone()),
        session,
        Vec::new(),
        init,
        Default::default(),
    );
    let mut ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    assert_eq!(stored().as_deref(), Some("main"), "the starting branch");

    *branch.lock().unwrap() = Some("feature-x".into());
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionInfo { git_branch: Some(b), .. } if b == "feature-x")
    })
    .await;
    assert_eq!(stored().as_deref(), Some("feature-x"));

    *branch.lock().unwrap() = None;
    ctrl.ui_tx
        .send(UiEvent::UserMessage {
            text: "again".into(),
        })
        .await
        .unwrap();
    next_event(&mut ctrl, |ev| {
        matches!(
            ev,
            ControllerEvent::SessionInfo {
                git_branch: None,
                ..
            }
        )
    })
    .await;
    assert_eq!(
        stored().as_deref(),
        Some("feature-x"),
        "kept when git has none"
    );

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn two_gated_calls() -> Response {
    let call = |id: &str| ContentBlock::ToolUse {
        id: id.into(),
        name: "GatedTool".into(),
        input: serde_json::json!({}),
    };
    Response {
        content: vec![call("first"), call("second")],
        stop_reason: "tool_use".into(),
        usage: Usage::default(),
        container_id: None,
        warning: None,
        context_cleared: None,
    }
}

// The mode is read per tool call, so /yolo sent while one call's prompt is open ungates
// the next call in the same response.
#[tokio::test]
async fn yolo_mid_turn_skips_the_next_prompt_in_the_same_turn() {
    let provider = ScriptedProvider {
        responses: std::sync::Mutex::new(vec![two_gated_calls(), end_turn_response("done")]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    };
    let (host, mut ctrl, _, dir) = live(provider, true, Vec::new()).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::PermissionRequest { .. })
    })
    .await
    {
        ControllerEvent::PermissionRequest { tool_use_id, .. } => assert_eq!(tool_use_id, "first"),
        _ => unreachable!(),
    }

    command(&ctrl, "/yolo").await;
    next_event(&mut ctrl, notice_with("yolo mode on")).await;
    ctrl.ui_tx
        .send(UiEvent::PermissionResponse {
            tool_use_id: "first".into(),
            allow: true,
        })
        .await
        .unwrap();
    match next_event(&mut ctrl, |ev| {
        matches!(
            ev,
            ControllerEvent::PermissionRequest { .. } | ControllerEvent::TurnComplete
        )
    })
    .await
    {
        ControllerEvent::TurnComplete => {}
        other => panic!("the second call must run without a prompt, got {other:?}"),
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

struct ModelLogProvider {
    responses: std::sync::Mutex<Vec<Response>>,
    models: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}
impl Provider for ModelLogProvider {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        self.models.lock().unwrap().push(req.model.to_string());
        Ok(self.responses.lock().unwrap().remove(0))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

// Thinking blocks are signed per model, so a switch mid-turn waits for the next turn.
#[tokio::test]
async fn model_switched_mid_turn_applies_from_the_next_turn() {
    let models = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (provider, mut gate) = parked(ModelLogProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("FreeTool", serde_json::json!({})),
            end_turn_response("one"),
            end_turn_response("two"),
        ]),
        models: models.clone(),
    });
    let (host, mut ctrl, _, dir) = live(provider, true, Vec::new()).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;
    command(&ctrl, "/model next-model").await;
    next_event(
        &mut ctrl,
        |ev| matches!(ev, ControllerEvent::SessionInfo { model, .. } if model == "next-model"),
    )
    .await;

    gate.release(3);
    next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage {
            text: "again".into(),
        })
        .await
        .unwrap();
    next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;
    assert_eq!(
        *models.lock().unwrap(),
        ["fake-model", "fake-model", "next-model"]
    );

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The title request runs in a spawned task; the broker keeps answering while it's out.
#[tokio::test]
async fn a_derived_rename_never_blocks_the_broker() {
    let (provider, mut gate) = parked(ScriptedProvider {
        responses: std::sync::Mutex::new(vec![end_turn_response("Fix the Login Bug")]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    });
    let seed = vec![ControllerEvent::UserMessage {
        text: "please fix the login bug".into(),
        sender: "h".into(),
        role: SenderRole::Supervisor,
    }];
    let (host, mut ctrl, id, dir) = live(provider, false, seed).await;

    command(&ctrl, "/session-rename").await;
    gate.parked().await;
    command(&ctrl, "/model").await;
    next_event(&mut ctrl, notice_with("usage: /model <id>")).await;

    gate.release(1);
    next_event(
        &mut ctrl,
        notice_with("session renamed to 'fix-the-login-bug'"),
    )
    .await;
    let row = SessionStore::open(&dir.join("nudge.db"))
        .unwrap()
        .session(&id)
        .unwrap()
        .unwrap();
    assert_eq!(row.name.as_deref(), Some("fix-the-login-bug"));

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A whole session whose MCP control and runtime peer registrations the test supplies.
async fn live_mcp<P: Provider + Send + Sync + 'static>(
    provider: P,
    mcp: FakeMcp,
    register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
) -> (SessionHost, Controller, PathBuf) {
    let (session, dir) = mk_session();
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        ControlInit {
            mcp: std::sync::Arc::new(mcp),
            ..mk_control(&dir, SessionMode::Normal)
        },
        crate::core::PeerWiring {
            register_rx,
            ..Default::default()
        },
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    (host, ctrl, dir)
}

fn mcp_capabilities(loaded: bool) -> impl Fn(&ControllerEvent) -> bool {
    move |ev| {
        matches!(ev, ControllerEvent::Capabilities { mcp, .. }
            if mcp.len() == 1 && mcp[0].name == "srv" && mcp[0].loaded == loaded)
    }
}

// Load and unload each re-emit Capabilities.
#[tokio::test]
async fn mcp_commands_answer_while_a_turn_runs() {
    let (provider, mut gate) = parked(FakeProvider);
    let mcp = FakeMcp::with_permits(tokio::sync::Semaphore::MAX_PERMITS);
    let (host, mut ctrl, dir) = live_mcp(provider, mcp, None).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    command(&ctrl, "/mcp").await;
    next_event(&mut ctrl, notice_with("srv — available")).await;
    command(&ctrl, "/mcp load srv").await;
    next_event(&mut ctrl, notice_with("[mcp] loaded 'srv'")).await;
    next_event(&mut ctrl, mcp_capabilities(true)).await;
    command(&ctrl, "/mcp unload srv").await;
    next_event(&mut ctrl, notice_with("[mcp] unloaded 'srv'")).await;
    next_event(&mut ctrl, mcp_capabilities(false)).await;
    command(&ctrl, "/mcp reload").await;
    next_event(&mut ctrl, notice_with("usage: /mcp")).await;

    gate.release(1);
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A load can wait minutes on OAuth; it runs off the broker, which keeps answering.
#[tokio::test]
async fn an_mcp_load_never_blocks_the_broker() {
    let mcp = FakeMcp::with_permits(0);
    let permits = mcp.permits.clone();
    let (host, mut ctrl, dir) = live_mcp(FakeProvider, mcp, None).await;

    command(&ctrl, "/mcp load srv").await;
    command(&ctrl, "/mcp").await;
    next_event(&mut ctrl, notice_with("srv — available")).await;

    permits.add_permits(1);
    next_event(&mut ctrl, notice_with("[mcp] loaded 'srv'")).await;
    next_event(&mut ctrl, mcp_capabilities(true)).await;

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// The broker joins the loop's roster with the catalog it controls, so neither half
// goes stale when the other changes.
#[tokio::test]
async fn capabilities_join_the_loops_roster_and_the_mcp_catalog() {
    let (reg_tx, reg_rx) = mpsc::unbounded_channel();
    let mcp = FakeMcp::with_permits(tokio::sync::Semaphore::MAX_PERMITS);
    let (host, mut ctrl, dir) = live_mcp(FakeProvider, mcp, Some(reg_rx)).await;

    command(&ctrl, "/mcp load srv").await;
    next_event(&mut ctrl, mcp_capabilities(true)).await;

    let (peer_ctrl, _peer_ev, _peer_ui) = fake_peer();
    reg_tx
        .send(PeerRegistration::new(peer_ctrl, agent_who("child-1")))
        .unwrap();
    match next_event(
        &mut ctrl,
        |ev| matches!(ev, ControllerEvent::Capabilities { peers, .. } if !peers.is_empty()),
    )
    .await
    {
        ControllerEvent::Capabilities { peers, mcp, .. } => {
            assert_eq!(peers[0].name, "child-1");
            assert!(mcp[0].loaded, "the roster update keeps the loaded server");
        }
        _ => unreachable!(),
    }

    command(&ctrl, "/mcp unload srv").await;
    match next_event(&mut ctrl, mcp_capabilities(false)).await {
        ControllerEvent::Capabilities { peers, .. } => {
            assert_eq!(peers.len(), 1, "the MCP update keeps the roster")
        }
        _ => unreachable!(),
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A whole session that already supervises `child-1`, with the child's far ends.
async fn live_with_child<P: Provider + Send + Sync + 'static>(
    provider: P,
) -> (
    SessionHost,
    Controller,
    PathBuf,
    mpsc::UnboundedSender<ControllerEvent>,
    mpsc::Receiver<UiEvent>,
) {
    let (session, dir) = mk_session();
    let peers = PeerSet::default();
    let (child_ctrl, child_ev, child_ui) = fake_peer();
    peers.register(supervised_reg(child_ctrl, agent_who("child-1")));
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::PeerWiring {
            initial_peers: peers,
            ..Default::default()
        },
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    (host, ctrl, dir, child_ev, child_ui)
}

// Narration and a disconnect reach clients while the turn is still running.
#[tokio::test]
async fn peer_narration_and_disconnects_arrive_while_a_turn_runs() {
    let (provider, mut gate) = parked(FakeProvider);
    let (host, mut ctrl, dir, child_ev, _child_ui) = live_with_child(provider).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    child_ev
        .send(ControllerEvent::AssistantText {
            text: "halfway there".into(),
        })
        .unwrap();
    next_event(&mut ctrl, notice_with("[peer child-1] halfway there")).await;
    drop(child_ev);
    next_event(&mut ctrl, notice_with("[peer child-1] disconnected")).await;

    // The lost child then gets a turn of its own.
    gate.release(2);
    next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;
    next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A check-in raised mid-turn is announced at once but decided after the turn: steering
// adds to the conversation, which mid-turn would split a tool_use from its tool_result.
#[tokio::test]
async fn a_check_in_raised_mid_turn_is_decided_after_the_turn() {
    let seen_messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (provider, mut gate) = parked(ScriptedProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("FreeTool", serde_json::json!({})),
            end_turn_response("turn done"),
            tool_use_response("RespondToPeer", serde_json::json!({"verdict": "approve"})),
        ]),
        seen_messages: seen_messages.clone(),
        seen_tools: Default::default(),
    });
    let (host, mut ctrl, dir, child_ev, mut child_ui) = live_with_child(provider).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    child_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();
    next_event(&mut ctrl, notice_with("[peer child-1] checks in")).await;

    gate.release(3);
    match child_ui.recv().await {
        Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
            assert_eq!(tool_use_id, "t1");
            assert!(allow);
        }
        other => panic!("expected the verdict routed to the child, got {other:?}"),
    }
    // The steering request's transcript: the whole turn, then the check-in.
    let transcript = seen_messages.lock().unwrap().clone();
    let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
    assert!(matches!(
        &transcript[3].content[..],
        [ContentBlock::Text { text }] if text == "turn done"
    ));
    assert!(matches!(
        &transcript[4].content[..],
        [ContentBlock::Text { text }] if text.contains("[check-in from peer child-1]")
    ));

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Builds its system prompt slowly, as the real backend's synchronous git calls can.
struct SlowPromptBackend {
    building: mpsc::UnboundedSender<()>,
}
impl Backend for SlowPromptBackend {
    fn system_blocks(&self) -> Vec<SystemBlock> {
        let _ = self.building.send(());
        std::thread::sleep(std::time::Duration::from_millis(1500));
        Vec::new()
    }
    fn tool_schemas(&self) -> (Vec<Value>, Option<usize>) {
        (Vec::new(), None)
    }
    fn tool_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    fn requires_permission(&self, _name: &str) -> bool {
        false
    }
    fn permission_summary(&self, _name: &str, _input: &Value) -> String {
        String::new()
    }
    async fn execute(
        &mut self,
        _name: &str,
        _input: &Value,
        _notify: &mpsc::Sender<AgentEvent>,
    ) -> Result<String> {
        Ok(String::new())
    }
}

// The loop must not hold its read of session state while it builds a request, or the
// broker's write for `/model` waits behind the whole build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn building_a_request_never_blocks_a_state_change() {
    let (session, dir) = mk_session();
    let (building_tx, mut building) = mpsc::unbounded_channel();
    let host = SessionHost::spawn(
        mk_cfg(),
        FakeProvider,
        SlowPromptBackend {
            building: building_tx,
        },
        session,
        Vec::new(),
        mk_control(&dir, SessionMode::Normal),
        crate::core::PeerWiring::default(),
    );
    let mut ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    building.recv().await.unwrap();

    // Wall-clock time: a blocked broker can also hold up the runtime's timers.
    let sent = std::time::Instant::now();
    command(&ctrl, "/model next-model").await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match ctrl.events.recv().await {
                Some(ControllerEvent::SessionInfo { model, .. }) if model == "next-model" => break,
                Some(_) => {}
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .expect("/model was never answered");
    assert!(
        sent.elapsed() < std::time::Duration::from_millis(500),
        "/model waited {:?} for the request build",
        sent.elapsed()
    );

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A check-in waits out the turn; if the parent dismissed that child meanwhile, nobody is
// left to answer, so it must not be steered or escalated.
#[tokio::test]
async fn a_check_in_from_a_child_dismissed_mid_turn_is_dropped() {
    let models = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (provider, mut gate) = parked(ModelLogProvider {
        responses: std::sync::Mutex::new(vec![
            tool_use_response("DismissPeer", serde_json::json!({"peer": "child-1"})),
            end_turn_response("done"),
            tool_use_response("RespondToPeer", serde_json::json!({"verdict": "escalate"})),
        ]),
        models: models.clone(),
    });
    let (host, mut ctrl, dir, child_ev, _child_ui) = live_with_child(provider).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;
    child_ev
        .send(ControllerEvent::PermissionRequest {
            tool_use_id: "t1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
        })
        .unwrap();
    next_event(&mut ctrl, notice_with("[peer child-1] checks in")).await;

    gate.release(3);
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::PermissionRequest { .. })
    })
    .await
    {
        ControllerEvent::PermissionRequest {
            tool_use_id,
            tool_name,
            ..
        } => {
            assert_eq!(tool_name, "DismissPeer");
            ctrl.ui_tx
                .send(UiEvent::PermissionResponse {
                    tool_use_id,
                    allow: true,
                })
                .await
                .unwrap();
        }
        _ => unreachable!(),
    }
    next_event(&mut ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;

    // Give a wrongly kept check-in time to reach the model or the human.
    let extra =
        tokio::time::timeout(std::time::Duration::from_millis(300), ctrl.events.recv()).await;
    assert!(
        !matches!(extra, Ok(Some(ControllerEvent::PermissionRequest { .. }))),
        "the dropped check-in was escalated: {extra:?}"
    );
    assert_eq!(models.lock().unwrap().len(), 2, "no steering request");

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A derived name that arrives after an explicit rename must not replace it.
#[tokio::test]
async fn a_late_derived_name_never_overwrites_a_later_rename() {
    let (provider, mut gate) = parked(ScriptedProvider {
        responses: std::sync::Mutex::new(vec![end_turn_response("Fix the Login Bug")]),
        seen_messages: Default::default(),
        seen_tools: Default::default(),
    });
    let seed = vec![ControllerEvent::UserMessage {
        text: "please fix the login bug".into(),
        sender: "h".into(),
        role: SenderRole::Supervisor,
    }];
    let (host, mut ctrl, id, dir) = live(provider, false, seed).await;

    command(&ctrl, "/session-rename").await;
    gate.parked().await;
    command(&ctrl, "/session-rename foo").await;
    next_event(&mut ctrl, notice_with("session renamed to 'foo'")).await;

    gate.release(1);
    // Give the late title time to come back through the broker.
    let mut late = Vec::new();
    while let Ok(Some(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(300), ctrl.events.recv()).await
    {
        late.push(ev);
    }
    assert!(
        !late.iter().any(
            |ev| matches!(ev, ControllerEvent::Notice { text, .. } if text.contains("renamed"))
        ),
        "{late:?}"
    );
    let row = SessionStore::open(&dir.join("nudge.db"))
        .unwrap()
        .session(&id)
        .unwrap()
        .unwrap();
    assert_eq!(row.name.as_deref(), Some("foo"));

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A flood queued behind a long turn is split across turns at the coalescing cap, with
// nothing lost or reordered.
#[tokio::test]
async fn a_backlog_is_coalesced_in_capped_batches() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (provider, mut gate) = parked(RecordingProvider { seen: seen.clone() });
    let (host, mut ctrl, _, dir) = live(provider, false, Vec::new()).await;
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: "go".into() })
        .await
        .unwrap();
    gate.parked().await;

    let sent: Vec<String> = (0..100)
        .map(|i| format!("m{i:03} {}", "x".repeat(1000)))
        .collect();
    for text in &sent {
        ctrl.ui_tx
            .send(UiEvent::UserMessage { text: text.clone() })
            .await
            .unwrap();
    }
    gate.release(100);

    let last = sent.last().unwrap().clone();
    let transcript = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(ControllerEvent::TurnComplete) = ctrl.events.recv().await {
                let transcript = seen.lock().unwrap().clone();
                let has_last = transcript.iter().any(|m| {
                    matches!(&m.content[..], [ContentBlock::Text { text }] if text.ends_with(&last))
                });
                if has_last {
                    return transcript;
                }
            }
        }
    })
    .await
    .expect("the backlog was never fully taken");

    let prompts: Vec<&str> = transcript
        .iter()
        .filter(|m| m.role == "user")
        .skip(1)
        .map(|m| match &m.content[..] {
            [ContentBlock::Text { text }] => text.as_str(),
            other => panic!("expected a text prompt, got {other:?}"),
        })
        .collect();
    assert!(prompts.len() >= 3, "{} batches", prompts.len());
    for prompt in &prompts {
        assert!(prompt.len() <= 32 * 1024, "a {}-byte prompt", prompt.len());
    }
    let received: Vec<&str> = prompts.iter().flat_map(|p| p.split("\n\n")).collect();
    assert_eq!(received, sent);

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

type ListReply = tokio::sync::oneshot::Sender<Vec<crate::core::SessionChoice>>;

// A lister whose calls each report in on `called` and wait for the reply the test sends,
// so a test controls when, and in which order, listings finish.
fn held_lister() -> (
    crate::core::peer::SessionLister,
    mpsc::UnboundedReceiver<ListReply>,
) {
    let (called, calls) = mpsc::unbounded_channel();
    let lister: crate::core::peer::SessionLister = Box::new(move || {
        let (reply, listed) = tokio::sync::oneshot::channel();
        let _ = called.send(reply);
        Box::pin(async move { Ok(listed.await.unwrap_or_default()) })
    });
    (lister, calls)
}

fn listing(id: &str) -> Vec<crate::core::SessionChoice> {
    vec![crate::core::SessionChoice {
        id: id.into(),
        name: None,
        live: true,
        turns: 0,
        last_activity: 0,
        connected: false,
    }]
}

async fn next_picker(ctrl: &mut Controller) -> Vec<String> {
    match next_event(ctrl, |ev| {
        matches!(ev, ControllerEvent::SessionPicker { .. })
    })
    .await
    {
        ControllerEvent::SessionPicker { sessions } => sessions.into_iter().map(|c| c.id).collect(),
        _ => unreachable!(),
    }
}

// Two listings finishing in the opposite order still each reach the controller that
// asked for them.
#[tokio::test]
async fn pickers_finishing_out_of_order_reach_their_requesters() {
    let (lister, mut calls) = held_lister();
    let (host, mut a, dir) = live_peers(FakeProvider, PeerSet::default(), |_| Some(lister)).await;
    let mut b = host.attach(ClientIdentity::human("b")).await.unwrap();

    command(&a, "/connect-peer").await;
    let for_a = calls.recv().await.unwrap();
    command(&b, "/connect-peer").await;
    let for_b = calls.recv().await.unwrap();

    for_b.send(listing("for-b")).unwrap();
    assert_eq!(next_picker(&mut b).await, ["for-b"]);
    for_a.send(listing("for-a")).unwrap();
    assert_eq!(next_picker(&mut a).await, ["for-a"]);

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A requester that detaches before its listing finishes gets nothing, and the picker is
// neither sent to anyone else nor left to break the broker.
#[tokio::test]
async fn a_picker_for_a_detached_requester_is_dropped() {
    let (lister, mut calls) = held_lister();
    let (host, gone, dir) = live_peers(FakeProvider, PeerSet::default(), |_| Some(lister)).await;
    let mut stays = host.attach(ClientIdentity::human("b")).await.unwrap();

    command(&gone, "/connect-peer").await;
    let reply = calls.recv().await.unwrap();
    drop(gone);
    reply.send(listing("other")).unwrap();
    // Let the listing reach the broker before checking it still answers.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    command(&stays, "/peers").await;
    let mut seen = Vec::new();
    loop {
        let ev = next_event(&mut stays, |_| true).await;
        let done = matches!(&ev, ControllerEvent::Notice { text, .. } if text == "no peers held");
        seen.push(ev);
        if done {
            break;
        }
    }
    assert!(
        !seen
            .iter()
            .any(|ev| matches!(ev, ControllerEvent::SessionPicker { .. })),
        "{seen:?}"
    );

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A far side that drops only its ui half is noticed by the broker with no turn running.
#[tokio::test]
async fn an_idle_session_notices_a_peer_dropping_only_its_ui_half() {
    let (host, mut ctrl, dir, _child_ev, child_ui) = live_with_child(FakeProvider).await;
    drop(child_ui);

    next_event(&mut ctrl, notice_with("[peer child-1] disconnected")).await;
    match next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::Capabilities { .. })
    })
    .await
    {
        ControllerEvent::Capabilities { peers, .. } => assert!(peers.is_empty(), "{peers:?}"),
        _ => unreachable!(),
    }

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Answers the agent at once; each summary request records its model, then waits for a
// permit and replies "Summary <n>.".
struct Summarizer {
    models: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    entered: mpsc::UnboundedSender<()>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}
impl Provider for Summarizer {
    async fn complete(&self, req: &Request<'_>) -> Result<Response> {
        let is_summary = matches!(
            req.messages[0].content.first(),
            Some(ContentBlock::Text { text }) if text.contains("Summarize the session")
        );
        if !is_summary {
            return Ok(end_turn_response("ok"));
        }
        let n = {
            let mut models = self.models.lock().unwrap();
            models.push(req.model.to_string());
            models.len()
        };
        let _ = self.entered.send(());
        self.permits.acquire().await?.forget();
        Ok(end_turn_response(&format!("Summary {n}.")))
    }
    async fn count_tokens(&self, _req: &Request<'_>) -> Result<u64> {
        Ok(0)
    }
}

type SummaryModels = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

fn summarizer() -> (Summarizer, Gate, SummaryModels) {
    let (entered_tx, entered) = mpsc::unbounded_channel();
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let models = SummaryModels::default();
    (
        Summarizer {
            models: models.clone(),
            entered: entered_tx,
            permits: permits.clone(),
        },
        Gate { entered, permits },
        models,
    )
}

// A whole session that knows a Haiku model, resumed with `summary` over `seed`.
async fn live_summaries(
    provider: Summarizer,
    summary: Option<&str>,
    seed: Vec<ControllerEvent>,
) -> (SessionHost, Controller, String, PathBuf) {
    let (session, dir) = mk_session();
    let id = session.id.clone();
    let model = |id: &str| crate::core::events::ModelInfo {
        id: id.into(),
        label: id.into(),
        context_window: None,
    };
    let host = SessionHost::spawn(
        mk_cfg(),
        provider,
        FakeBackend,
        session,
        Vec::new(),
        ControlInit {
            seed,
            state: SessionMeta {
                summary: summary.map(Into::into),
                ..mk_state(SessionMode::Normal)
            },
            models: vec![model("claude-opus-4-6"), model("claude-haiku-4-5")],
            ..mk_control(&dir, SessionMode::Normal)
        },
        Default::default(),
    );
    let ctrl = host.attach(ClientIdentity::human("h")).await.unwrap();
    (host, ctrl, id, dir)
}

async fn say(ctrl: &mut Controller, text: &str) {
    ctrl.ui_tx
        .send(UiEvent::UserMessage { text: text.into() })
        .await
        .unwrap();
    next_event(ctrl, |ev| matches!(ev, ControllerEvent::TurnComplete)).await;
}

async fn wait_secs(secs: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
}

fn summary_info(want: &str) -> impl Fn(&ControllerEvent) -> bool + '_ {
    move |ev| matches!(ev, ControllerEvent::SessionInfo { summary: Some(s), .. } if s == want)
}

// Neither a fresh idle session nor a resumed one whose summary covers its history asks.
#[tokio::test(start_paused = true)]
async fn no_summary_is_requested_without_new_text() {
    let (provider, _gate, models) = summarizer();
    let (host, _ctrl, _, dir) = live_summaries(provider, None, Vec::new()).await;
    wait_secs(300).await;
    assert!(models.lock().unwrap().is_empty());
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();

    let (provider, _gate, models) = summarizer();
    let seed = vec![ControllerEvent::UserMessage {
        text: "fix the login bug".into(),
        sender: "h".into(),
        role: SenderRole::Supervisor,
    }];
    let (host, _ctrl, _, dir) = live_summaries(provider, Some("Fixing it."), seed).await;
    wait_secs(300).await;
    assert!(models.lock().unwrap().is_empty());
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// Ticks fall at 60 s, 120 s, … after the broker starts; waits are offset by 1 s from them.
#[tokio::test(start_paused = true)]
async fn the_summary_refreshes_at_most_once_a_minute_with_one_request_out() {
    let (provider, mut gate, models) = summarizer();
    let (host, mut ctrl, id, dir) = live_summaries(provider, None, Vec::new()).await;

    say(&mut ctrl, "fix the login bug").await;
    wait_secs(61).await;
    gate.parked().await;
    assert_eq!(*models.lock().unwrap(), ["claude-haiku-4-5"]);

    say(&mut ctrl, "now the signup page").await;
    wait_secs(120).await;
    assert_eq!(models.lock().unwrap().len(), 1, "one request out at a time");

    gate.release(1);
    next_event(&mut ctrl, summary_info("Summary 1.")).await;
    let store = SessionStore::open(&dir.join("nudge.db")).unwrap();
    assert_eq!(store.summary(&id).unwrap().as_deref(), Some("Summary 1."));

    // The text sent while the first request was out earns a second one at the next tick.
    wait_secs(60).await;
    gate.parked().await;
    gate.release(1);
    next_event(&mut ctrl, summary_info("Summary 2.")).await;

    say(&mut ctrl, "and the logout button").await;
    wait_secs(58).await;
    assert_eq!(models.lock().unwrap().len(), 2, "rate-limited");
    wait_secs(2).await;
    gate.parked().await;
    gate.release(1);
    next_event(&mut ctrl, summary_info("Summary 3.")).await;

    wait_secs(300).await;
    assert_eq!(models.lock().unwrap().len(), 3, "nothing new to summarize");
    assert_eq!(store.summary(&id).unwrap().as_deref(), Some("Summary 3."));

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_peers_summary_reaches_capabilities() {
    let peers = PeerSet::default();
    let (peer_ctrl, peer_ev, _peer_ui) = fake_peer();
    peers.register(PeerRegistration::new(peer_ctrl, agent_who("worker")));
    let (host, mut ctrl, dir) = live_peers(FakeProvider, peers, |_| None).await;

    peer_ev
        .send(ControllerEvent::SessionInfo {
            model: "m".into(),
            cwd: "/w".into(),
            git_branch: None,
            session_id: "w".into(),
            session_name: None,
            auto: false,
            yolo: false,
            summary: Some("Fixing flaky tests.".into()),
        })
        .unwrap();
    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::Capabilities { peers, .. }
            if peers.len() == 1 && peers[0].summary.as_deref() == Some("Fixing flaky tests."))
    })
    .await;

    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

// A peer edge gets no replay, so it opens with the current state, summary included.
#[tokio::test]
async fn an_unreplayed_attach_starts_from_the_current_session_info() {
    let (provider, _gate, _) = summarizer();
    let (host, _ctrl, _, dir) =
        live_summaries(provider, Some("Fixing the login bug."), Vec::new()).await;
    let mut peer = host
        .broker_handle()
        .attach_live(
            agent_who("p"),
            crate::core::ClientProfile::agent(),
            SenderRole::Peer,
        )
        .await
        .unwrap();
    match peer.events.try_recv() {
        Ok(ControllerEvent::SessionInfo { summary, .. }) => {
            assert_eq!(summary.as_deref(), Some("Fixing the login bug."))
        }
        other => panic!("expected the current SessionInfo, got {other:?}"),
    }
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_connected_peers_stored_summary_shows_without_it_emitting_anything() {
    let (provider, _gate, _) = summarizer();
    let (child, _child_ctrl, _, child_dir) =
        live_summaries(provider, Some("Fixing flaky tests."), Vec::new()).await;
    let edge = child
        .broker_handle()
        .attach_live(
            agent_who("parent"),
            crate::core::ClientProfile::agent(),
            SenderRole::Peer,
        )
        .await
        .unwrap();
    let peers = PeerSet::default();
    peers.register(PeerRegistration::new(edge, agent_who("child")));
    let (host, mut ctrl, dir) = live_peers(FakeProvider, peers, |_| None).await;

    next_event(&mut ctrl, |ev| {
        matches!(ev, ControllerEvent::Capabilities { peers, .. }
            if peers.len() == 1 && peers[0].summary.as_deref() == Some("Fixing flaky tests."))
    })
    .await;

    host.shutdown().await.unwrap();
    child.shutdown().await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&child_dir).ok();
}
