use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::events::{ControllerEvent, SenderRole, UiEvent};
use super::host::{BrokerHandle, Controller};
use super::identity::ClientIdentity;
use super::profile::ClientProfile;
use super::reference::{self, Candidate};

// Peers this agent is a client of. Each is an ordinary `Controller`, so local and
// remote peers are indistinguishable here; the composition root supplies them.

// Unrelated to the broker's `ControllerId`.
pub type PeerId = u64;

#[derive(Debug, PartialEq)]
pub enum SpawnRequest {
    New { task: String },
    // `child` is a session id or name; `task` is sent once the child is reclaimed.
    Revive { child: String, task: Option<String> },
}

// Supplied by the composition root because starting a child needs things `core` must
// not construct. Gets the spawner's own broker so the child can attach back.
pub type PeerFactory = Box<
    dyn Fn(
            SpawnRequest,
            BrokerHandle,
        )
            -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<PeerRegistration>> + Send>>
        + Send
        + Sync,
>;

// The completed edge returns through `peer_register_rx` so the loop never blocks on
// network I/O.
pub type PeerDialer = Box<
    dyn Fn(
            String,
            BrokerHandle,
        ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

// Lists this directory's sessions, newest first, for the bare `/connect-peer` picker.
// Supplied by the composition root, which owns the session store and the sockets.
pub type SessionLister = Box<
    dyn Fn() -> std::pin::Pin<
            Box<dyn Future<Output = anyhow::Result<Vec<super::events::SessionChoice>>> + Send>,
        > + Send
        + Sync,
>;

struct Peer {
    who: ClientIdentity,
    // The edge's sending half. Its event stream is read by the broker (`PeerStreams`);
    // dropping this detaches from the peer.
    ui_tx: mpsc::Sender<UiEvent>,
    // True = this agent spawned the peer. The return edge stays unsupervised so a
    // child can't answer its parent's gated calls ahead of the human.
    supervised: bool,
    // True = this peer spawned this agent; the loop reports stalls up this edge.
    spawner: bool,
    // Capped and drained per check-in, so supervision cost scales with check-ins,
    // not the peer's verbosity.
    recent: VecDeque<String>,
    // From the peer's latest SessionInfo.
    summary: Option<String>,
    // For the silence watchdog. A peer waiting on our verdict isn't silent.
    busy: bool,
    awaiting_verdict: bool,
    last_event: Instant,
    // Already reported for the current silent stretch.
    flagged: bool,
}

const RECENT_LINES_CAP: usize = 10;
const RECENT_LINE_CHARS_CAP: usize = 120;

pub struct PeerRegistration {
    pub controller: Controller,
    pub who: ClientIdentity,
    // Set by local wiring or granted by a same-user socket target, never taken from a
    // relay peer, so a remote side can't claim it.
    pub supervised: bool,
    // Set on a child's return edge, or on a socket target's edge back to its supervisor.
    pub spawner: bool,
    // The child's earlier activity from its own transcript, so a revived child's panel
    // isn't empty.
    pub history: Vec<ControllerEvent>,
}

#[derive(Default)]
pub struct PeerWiring {
    pub factory: Option<PeerFactory>,
    pub initial_peers: PeerSet,
    pub register_rx: Option<tokio::sync::mpsc::UnboundedReceiver<PeerRegistration>>,
    pub dialer: Option<PeerDialer>,
    pub lister: Option<SessionLister>,
}

impl PeerRegistration {
    pub fn new(controller: Controller, who: ClientIdentity) -> Self {
        Self {
            controller,
            who,
            supervised: false,
            spawner: false,
            history: Vec::new(),
        }
    }

    // The two halves of a mutual peer edge between A and B. If A supervises B, A's edge
    // to B is `supervised` and B's edge back to A is its `spawner`, so B reports stalls
    // up it; otherwise both are plain. B attaches back with `back_profile`.
    pub fn forward(controller: Controller, who: ClientIdentity, supervised: bool) -> Self {
        Self {
            supervised,
            ..Self::new(controller, who)
        }
    }

    pub fn back(controller: Controller, who: ClientIdentity, supervised: bool) -> Self {
        Self {
            spawner: supervised,
            ..Self::new(controller, who)
        }
    }

    // A supervised B gets no command scope over its supervisor; a plain peer keeps the
    // `/connect-peer` grant. Neither can answer A's prompts.
    pub fn back_profile(supervised: bool) -> ClientProfile {
        if supervised {
            ClientProfile::agent_peer()
        } else {
            ClientProfile::agent()
        }
    }

    // B's messages to A over the return edge. Only this side knows B is supervised: the
    // profile alone can't tell a child from a plain peer.
    pub fn back_role(supervised: bool) -> SenderRole {
        if supervised {
            SenderRole::Supervised
        } else {
            SenderRole::Peer
        }
    }
}

#[derive(Default)]
struct PeerTable {
    peers: HashMap<PeerId, Peer>,
    next_id: PeerId,
    // Identities of edges that dropped (not ones dismissed or replaced), so a reference
    // to a peer that went away reads as a disconnect rather than a wrong name.
    disconnected: Vec<ClientIdentity>,
    // New edges, until the broker's `PeerStreams` adopts them.
    unclaimed: Vec<(PeerId, Edge)>,
}

struct Shared {
    table: Mutex<PeerTable>,
    // Bumped on every roster change, so the broker adopts new streams and re-emits
    // Capabilities whichever side made the change.
    version: watch::Sender<u64>,
}

// The peers this agent is a client of, shared by the loop (steering, peer tools) and the
// broker (which reads every edge's events). The lock is never held across an await.
#[derive(Clone)]
pub struct PeerSet {
    shared: Arc<Shared>,
}

impl Default for PeerSet {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                table: Mutex::default(),
                version: watch::channel(0).0,
            }),
        }
    }
}

// Each carries the id of the edge that survived.
#[derive(Debug, PartialEq)]
pub enum Registered {
    Added(PeerId),
    Replaced(PeerId),
    Rejected(PeerId),
}

impl PeerSet {
    fn lock(&self) -> MutexGuard<'_, PeerTable> {
        self.shared.table.lock().unwrap()
    }

    fn roster_changed(&self) {
        self.shared.version.send_modify(|v| *v += 1);
    }

    // One edge per peer session: a supervised or spawner edge replaces a plain one, and
    // anything else is dropped, so a reconnect never downgrades an edge.
    pub fn register(&self, reg: PeerRegistration) -> Registered {
        let registered = {
            let mut table = self.lock();
            let existing = reg.who.session_id.as_ref().and_then(|sid| {
                table
                    .peers
                    .iter()
                    .find(|(_, p)| p.who.session_id.as_ref() == Some(sid))
                    .map(|(id, p)| (*id, p.supervised || p.spawner))
            });
            match existing {
                None => Registered::Added(table.insert(reg)),
                Some((old, false)) if reg.supervised || reg.spawner => {
                    table.drop_edge(old);
                    Registered::Replaced(table.insert(reg))
                }
                Some((old, _)) => return Registered::Rejected(old),
            }
        };
        self.roster_changed();
        registered
    }

    pub fn is_supervised(&self, id: PeerId) -> bool {
        self.lock().peers.get(&id).is_some_and(|p| p.supervised)
    }

    pub fn role(&self, id: PeerId) -> &'static str {
        match self.lock().peers.get(&id) {
            Some(p) if p.supervised => "supervised",
            Some(p) if p.spawner => "supervising",
            _ => "unsupervised",
        }
    }

    pub fn spawner_id(&self) -> Option<PeerId> {
        self.lock()
            .peers
            .iter()
            .find(|(_, p)| p.spawner)
            .map(|(id, _)| *id)
    }

    pub fn has_supervised(&self) -> bool {
        self.lock().peers.values().any(|p| p.supervised)
    }

    // Unsupervised peers are never steered, so their activity isn't buffered.
    pub fn record_activity(&self, id: PeerId, line: &str) {
        let mut table = self.lock();
        let Some(p) = table.peers.get_mut(&id) else {
            return;
        };
        if !p.supervised {
            return;
        }
        let clipped = if line.chars().count() > RECENT_LINE_CHARS_CAP {
            let mut c: String = line.chars().take(RECENT_LINE_CHARS_CAP).collect();
            c.push('…');
            c
        } else {
            line.to_string()
        };
        if p.recent.len() == RECENT_LINES_CAP {
            p.recent.pop_front();
        }
        p.recent.push_back(clipped);
    }

    pub fn drain_activity(&self, id: PeerId) -> Vec<String> {
        self.lock()
            .peers
            .get_mut(&id)
            .map(|p| p.recent.drain(..).collect())
            .unwrap_or_default()
    }

    // Any event proves the peer alive; only turn boundaries change whether it's busy. A
    // turn that ends on an API error emits `Error` and no `TurnComplete`.
    pub fn observe(&self, id: PeerId, ev: &ControllerEvent) {
        let mut table = self.lock();
        let Some(p) = table.peers.get_mut(&id) else {
            return;
        };
        p.last_event = Instant::now();
        p.flagged = false;
        match ev {
            ControllerEvent::UserMessage { .. }
            | ControllerEvent::AssistantText { .. }
            | ControllerEvent::AssistantThinking { .. }
            | ControllerEvent::ToolUseStart { .. }
            | ControllerEvent::ToolResult { .. } => p.busy = true,
            ControllerEvent::TurnComplete
            | ControllerEvent::MaxIterations
            | ControllerEvent::Error { .. } => p.busy = false,
            ControllerEvent::PermissionRequest { .. } => p.awaiting_verdict = true,
            ControllerEvent::PermissionResolved { .. } => p.awaiting_verdict = false,
            _ => {}
        }
    }

    // Supervised peers busy but silent for at least `limit`, as (name, session id, silence),
    // each reported once per silent stretch.
    pub fn take_silent(&self, limit: Duration) -> Vec<(String, Option<String>, Duration)> {
        let now = Instant::now();
        let mut table = self.lock();
        let mut silent: Vec<_> = table
            .peers
            .values_mut()
            .filter(|p| p.supervised && p.busy && !p.awaiting_verdict && !p.flagged)
            .filter(|p| now - p.last_event >= limit)
            .map(|p| {
                p.flagged = true;
                (
                    p.who.name.clone(),
                    p.who.session_id.clone(),
                    now - p.last_event,
                )
            })
            .collect();
        silent.sort();
        silent
    }

    // A change counts as a roster change, so Capabilities carries it to clients.
    pub fn set_summary(&self, id: PeerId, summary: Option<String>) {
        let changed = self
            .lock()
            .peers
            .get_mut(&id)
            .is_some_and(|p| std::mem::replace(&mut p.summary, summary.clone()) != summary);
        if changed {
            self.roster_changed();
        }
    }

    pub async fn drive(&self, id: PeerId, ev: UiEvent) -> anyhow::Result<()> {
        let ui_tx = self.lock().peers.get(&id).map(|p| p.ui_tx.clone());
        let sent = match ui_tx {
            Some(tx) => tx.send(ev).await.is_ok(),
            None => false,
        };
        if !sent {
            anyhow::bail!("peer {} has disconnected", self.display_name(id));
        }
        Ok(())
    }

    // For an edge whose far side went away; returns its name, or `None` if the edge was
    // already gone (dismissed, replaced or reaped).
    pub fn disconnect(&self, id: PeerId) -> Option<String> {
        let who = {
            let mut table = self.lock();
            let who = table.drop_edge(id)?.who;
            table.disconnected.push(who.clone());
            who
        };
        tracing::info!(peer = %who.name, session = who.session_id.as_deref().map(tracing::field::display), "peer edge closed");
        self.roster_changed();
        Some(who.name)
    }

    pub fn remove(&self, id: PeerId) {
        if self.lock().drop_edge(id).is_some() {
            self.roster_changed();
        }
    }

    // The name of a dropped edge `reference` matches by the `find` rule, if any.
    pub fn find_disconnected(&self, reference: &str) -> Option<String> {
        let candidates = self
            .lock()
            .disconnected
            .iter()
            .map(|who| Candidate {
                id: who.session_id.clone(),
                name: Some(who.name.clone()),
                item: who.name.clone(),
            })
            .collect();
        reference::resolve(reference, candidates).ok()?.pop()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().peers.is_empty()
    }

    // The rule in `core::reference`, over each edge's session id and announced name. Of
    // several edges sharing a name, the newest wins.
    pub fn find(&self, reference: &str) -> anyhow::Result<Option<PeerId>> {
        let candidates = {
            let table = self.lock();
            let mut ids: Vec<PeerId> = table.peers.keys().copied().collect();
            ids.sort();
            ids.into_iter()
                .map(|id| Candidate {
                    id: table.peers[&id].who.session_id.clone(),
                    name: Some(table.peers[&id].who.name.clone()),
                    item: id,
                })
                .collect()
        };
        Ok(reference::resolve(reference, candidates)?.into_iter().max())
    }

    // Sorted so the wording is deterministic.
    pub fn roster(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .lock()
            .peers
            .values()
            .map(|p| p.who.name.clone())
            .collect();
        names.sort();
        names
    }

    // Sorted so change detection against a prior snapshot is deterministic.
    pub fn infos(&self) -> Vec<super::events::PeerInfo> {
        let mut out: Vec<super::events::PeerInfo> = self
            .lock()
            .peers
            .values()
            .map(|p| super::events::PeerInfo {
                name: p.who.name.clone(),
                kind: p.who.kind.clone(),
                supervised: p.supervised,
                session_id: p.who.session_id.clone(),
                task: p.who.task.clone(),
                summary: p.summary.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn display_name(&self, id: PeerId) -> String {
        self.lock()
            .peers
            .get(&id)
            .map(|p| p.who.name.clone())
            .unwrap_or_else(|| format!("peer {id}"))
    }

    pub fn session_id(&self, id: PeerId) -> Option<String> {
        self.lock().peers.get(&id)?.who.session_id.clone()
    }
}

impl PeerTable {
    // An unadopted edge's `ui_closed` clone must go too, or the far side never sees the
    // edge drop.
    fn drop_edge(&mut self, id: PeerId) -> Option<Peer> {
        self.unclaimed.retain(|(unclaimed, _)| *unclaimed != id);
        self.peers.remove(&id)
    }

    fn insert(&mut self, reg: PeerRegistration) -> PeerId {
        self.disconnected.retain(|gone| {
            gone.name != reg.who.name
                && (gone.session_id.is_none() || gone.session_id != reg.who.session_id)
        });
        let id = self.next_id;
        self.next_id += 1;
        let ui_closed = reg.controller.ui_tx.clone();
        self.peers.insert(
            id,
            Peer {
                who: reg.who,
                ui_tx: reg.controller.ui_tx,
                supervised: reg.supervised,
                spawner: reg.spawner,
                recent: VecDeque::new(),
                summary: None,
                busy: false,
                awaiting_verdict: false,
                last_event: Instant::now(),
                flagged: false,
            },
        );
        self.unclaimed.push((
            id,
            Edge {
                events: reg.controller.events,
                ui_closed,
            },
        ));
        id
    }
}

pub(crate) enum PeerSignal {
    // `None`: that edge closed, either half.
    Event(PeerId, Option<ControllerEvent>),
    RosterChanged,
}

// What the broker watches on one edge. The far side can drop just its ui half, which
// the event stream alone never reports, so the ui sender is watched too.
struct Edge {
    events: mpsc::UnboundedReceiver<ControllerEvent>,
    ui_closed: mpsc::Sender<UiEvent>,
}

// Every edge's event stream, read by the broker whatever the loop is doing. Dropping an
// edge here also drops its `ui_closed` clone, so a removed peer is pruned at once.
pub(crate) struct PeerStreams {
    peers: PeerSet,
    streams: HashMap<PeerId, Edge>,
    version: watch::Receiver<u64>,
}

impl PeerStreams {
    pub(crate) fn new(peers: PeerSet) -> Self {
        let version = peers.shared.version.subscribe();
        let mut streams = Self {
            peers,
            streams: HashMap::new(),
            version,
        };
        streams.adopt();
        streams
    }

    // Takes new edges' streams and drops those of edges no longer held.
    fn adopt(&mut self) {
        let mut table = self.peers.lock();
        self.streams.extend(table.unclaimed.drain(..));
        self.streams.retain(|id, _| table.peers.contains_key(id));
    }

    pub(crate) async fn next(&mut self) -> PeerSignal {
        let Self {
            streams, version, ..
        } = self;
        let signal = tokio::select! {
            _ = version.changed() => PeerSignal::RosterChanged,
            (id, ev) = recv_any(streams) => PeerSignal::Event(id, ev),
        };
        match &signal {
            PeerSignal::RosterChanged => self.adopt(),
            PeerSignal::Event(id, None) => {
                self.streams.remove(id);
            }
            PeerSignal::Event(..) => {}
        }
        signal
    }

    #[cfg(test)]
    pub(crate) async fn next_event(&mut self) -> (PeerId, Option<ControllerEvent>) {
        loop {
            if let PeerSignal::Event(id, ev) = self.next().await {
                return (id, ev);
            }
        }
    }
}

// Pends forever when empty (`select_all` panics on an empty iterator).
async fn recv_any(streams: &mut HashMap<PeerId, Edge>) -> (PeerId, Option<ControllerEvent>) {
    if streams.is_empty() {
        std::future::pending().await
    } else {
        let futures = streams.iter_mut().map(|(id, edge)| {
            let id = *id;
            Box::pin(async move {
                let ev = tokio::select! {
                    ev = edge.events.recv() => ev,
                    () = edge.ui_closed.closed() => None,
                };
                (id, ev)
            })
        });
        let ((id, ev), _idx, _rest) = futures::future::select_all(futures).await;
        (id, ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    // Returns the far ends a test uses to inject events and observe what's driven.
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
    async fn recv_merges_and_tags_by_peer() {
        let peers = PeerSet::default();
        let (a_ctrl, a_ev, _a_ui) = fake_peer();
        let (b_ctrl, b_ev, _b_ui) = fake_peer();
        let Registered::Added(a) = peers.register(PeerRegistration::new(
            a_ctrl,
            ClientIdentity::human("alice"),
        )) else {
            unreachable!()
        };
        let Registered::Added(b) =
            peers.register(PeerRegistration::new(b_ctrl, ClientIdentity::human("bob")))
        else {
            unreachable!()
        };
        let mut streams = PeerStreams::new(peers.clone());

        b_ev.send(ControllerEvent::Notice {
            text: "from-b".into(),
            peer: None,
        })
        .unwrap();
        match streams.next_event().await {
            (id, Some(ControllerEvent::Notice { text, .. })) => {
                assert_eq!(id, b);
                assert_eq!(text, "from-b");
            }
            other => panic!("expected b's Notice, got {other:?}"),
        }

        a_ev.send(ControllerEvent::Notice {
            text: "from-a".into(),
            peer: None,
        })
        .unwrap();
        match streams.next_event().await {
            (id, Some(ControllerEvent::Notice { text, .. })) => {
                assert_eq!(id, a);
                assert_eq!(text, "from-a");
            }
            other => panic!("expected a's Notice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drive_reaches_the_addressed_peer() {
        let peers = PeerSet::default();
        let (ctrl, _ev, mut ui_rx) = fake_peer();
        let Registered::Added(id) =
            peers.register(PeerRegistration::new(ctrl, ClientIdentity::human("child")))
        else {
            unreachable!()
        };

        peers
            .drive(id, UiEvent::UserMessage { text: "go".into() })
            .await
            .unwrap();
        match ui_rx.recv().await {
            Some(UiEvent::UserMessage { text }) => assert_eq!(text, "go"),
            other => panic!("expected driven UserMessage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn closed_peer_reports_none_and_reaps_without_disturbing_others() {
        let peers = PeerSet::default();
        let (a_ctrl, a_ev, _a_ui) = fake_peer();
        let (b_ctrl, b_ev, _b_ui) = fake_peer();
        let Registered::Added(a) = peers.register(PeerRegistration::new(
            a_ctrl,
            ClientIdentity::human("alice"),
        )) else {
            unreachable!()
        };
        let Registered::Added(b) =
            peers.register(PeerRegistration::new(b_ctrl, ClientIdentity::human("bob")))
        else {
            unreachable!()
        };
        let mut streams = PeerStreams::new(peers.clone());

        drop(a_ev);
        match streams.next_event().await {
            (id, None) => {
                assert_eq!(id, a);
                peers.remove(id);
            }
            other => panic!("expected A closed, got {other:?}"),
        }

        b_ev.send(ControllerEvent::Notice {
            text: "still-here".into(),
            peer: None,
        })
        .unwrap();
        match streams.next_event().await {
            (id, Some(ControllerEvent::Notice { text, .. })) => {
                assert_eq!(id, b);
                assert_eq!(text, "still-here");
            }
            other => panic!("expected B's Notice, got {other:?}"),
        }
    }

    fn edge(
        session_id: Option<&str>,
        supervised: bool,
    ) -> (PeerRegistration, mpsc::Receiver<UiEvent>) {
        let (ctrl, _ev, ui_rx) = fake_peer();
        let who = ClientIdentity {
            session_id: session_id.map(String::from),
            ..ClientIdentity::human("x")
        };
        (PeerRegistration::forward(ctrl, who, supervised), ui_rx)
    }

    #[tokio::test]
    async fn a_stronger_edge_to_the_same_session_replaces_the_plain_one() {
        let peers = PeerSet::default();
        let (plain, mut plain_ui) = edge(Some("s"), false);
        let (strong, _strong_ui) = edge(Some("s"), true);
        assert_eq!(peers.register(plain), Registered::Added(0));
        assert_eq!(peers.register(strong), Registered::Replaced(1));
        assert_eq!(peers.infos().len(), 1);
        assert!(peers.is_supervised(1));
        assert!(
            plain_ui.recv().await.is_none(),
            "the old edge's controller must drop"
        );
    }

    #[tokio::test]
    async fn a_weaker_or_equal_edge_to_the_same_session_is_rejected() {
        let peers = PeerSet::default();
        let (strong, _strong_ui) = edge(Some("s"), true);
        let (plain, mut plain_ui) = edge(Some("s"), false);
        let (again, _again_ui) = edge(Some("s"), true);
        assert_eq!(peers.register(strong), Registered::Added(0));
        assert_eq!(peers.register(plain), Registered::Rejected(0));
        assert_eq!(peers.register(again), Registered::Rejected(0));
        assert_eq!(peers.infos().len(), 1);
        assert!(peers.is_supervised(0));
        assert!(
            plain_ui.recv().await.is_none(),
            "the new edge's controller must drop"
        );
    }

    #[test]
    fn edges_without_a_session_id_are_never_deduplicated() {
        let peers = PeerSet::default();
        let (a, _a_ui) = edge(None, false);
        let (b, _b_ui) = edge(None, true);
        assert_eq!(peers.register(a), Registered::Added(0));
        assert_eq!(peers.register(b), Registered::Added(1));
        assert_eq!(peers.infos().len(), 2);
    }

    #[test]
    fn a_peer_is_found_by_session_id_short_id_or_announced_name() {
        let peers = PeerSet::default();
        let add = |peers: &PeerSet, session_id: Option<&str>, name: &str| {
            let (ctrl, _ev, _ui) = fake_peer();
            let who = ClientIdentity {
                session_id: session_id.map(String::from),
                ..ClientIdentity::human(name)
            };
            let Registered::Added(id) = peers.register(PeerRegistration::new(ctrl, who)) else {
                unreachable!()
            };
            id
        };
        let child = add(
            &peers,
            Some("f4b65f05-3333-4000-8000-000000000003"),
            "f4b65f05",
        );
        let remote = add(&peers, None, "worker");
        let newer_remote = add(&peers, None, "worker");

        let find = |r: &str| peers.find(r).unwrap();
        assert_eq!(find("f4b65f05-3333-4000-8000-000000000003"), Some(child));
        assert_eq!(find("f4b65f05"), Some(child));
        assert_eq!(
            find("worker"),
            Some(newer_remote),
            "the newest same-named edge"
        );
        assert_ne!(find("worker"), Some(remote));
        assert_eq!(find("ghost"), None);

        add(&peers, Some("0e1b8a08-1111-4000-8000-000000000001"), "a");
        add(&peers, Some("0e1b8a08-2222-4000-8000-000000000002"), "b");
        let err = peers.find("0e1b8a08").unwrap_err().to_string();
        assert!(err.contains("matches 2 sessions"), "{err}");
    }
}
