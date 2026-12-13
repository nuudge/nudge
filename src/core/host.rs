use anyhow::Result;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::agent::supervision::{
    CheckIn, recv_registration, supervise_peer_event, take_registration,
};
use super::agent::{AgentConfig, AgentIo, Backend, LoopInput, run_agent};
use super::control::{
    ControlInit, ControlPlane, Outcome, ask_with, pre_approves_permissions, requests_session_picker,
};
use super::events::{AgentEvent, ControllerEvent, SenderRole, UiEvent};
use super::identity::{Author, ClientIdentity, ClientKind};
use super::peer::{PeerRegistration, PeerSet, PeerSignal, PeerStreams, PeerWiring};
use super::profile::{ClientProfile, CommandScope};
use super::session::Session;
use crate::llm::{Message, Provider};

const CHANNEL_CAPACITY: usize = 64;

// Never exposed on `Controller`: detach is drop-based.
type ControllerId = u64;

// `events` is unbounded so fan-out never blocks on one slow consumer.
pub struct Controller {
    pub events: mpsc::UnboundedReceiver<ControllerEvent>,
    pub ui_tx: mpsc::Sender<UiEvent>,
}

#[derive(Clone, Debug)]
pub enum HandoffStatus {
    Connecting,
    // On the relay; the QR is now scannable.
    Connected,
    Failed(String),
}

pub trait SessionHandle {
    // Every attach is admitted; the stream starts with a full replay. `None` means the
    // transport or broker is gone.
    fn attach(&self, who: ClientIdentity) -> impl Future<Output = Option<Controller>> + Send;
    // Inert seam for a future local-TUI reclaim policy; `tui::run` calls it on foreground.
    fn attach_force(&self, who: ClientIdentity) -> impl Future<Output = Option<Controller>> + Send {
        self.attach(who)
    }
    // Pause-in-place: the loop keeps running headless and buffering.
    fn detach(&self);
}

struct ControllerChannels {
    ui_rx: mpsc::Receiver<UiEvent>,
    event_tx: mpsc::UnboundedSender<ControllerEvent>,
    // Attribution only — never rights.
    who: ClientIdentity,
    // Assigned by provenance at attach, never claimed by the client.
    profile: ClientProfile,
    role: SenderRole,
}

impl ControllerChannels {
    fn author(&self) -> Author {
        Author {
            who: self.who.clone(),
            role: self.role,
        }
    }
}

enum HostCommand {
    // `ack` fires after the replay is queued, so the caller only gets its `Controller`
    // once history is in flight. It carries the granted profile.
    Attach {
        ui_rx: mpsc::Receiver<UiEvent>,
        event_tx: mpsc::UnboundedSender<ControllerEvent>,
        who: ClientIdentity,
        profile: ClientProfile,
        // `None` derives it from `who` and `profile`; only a return edge knows better.
        role: Option<SenderRole>,
        replay: bool,
        ack: oneshot::Sender<ClientProfile>,
    },
    // A dialing peer: `supervisor` unless an attached controller already answers
    // permissions, else `agent_peer`. Resolved in the broker so racing dialers can't
    // both win. Never replayed.
    AttachPeer {
        ui_rx: mpsc::Receiver<UiEvent>,
        event_tx: mpsc::UnboundedSender<ControllerEvent>,
        who: ClientIdentity,
        ack: oneshot::Sender<ClientProfile>,
    },
    // Replies with a live count of attached controllers that can answer permissions.
    Answerers {
        reply: oneshot::Sender<watch::Receiver<usize>>,
    },
    Quit,
}

// The loop's channels terminate at the broker, which lives for the whole session, so
// front-ends coming and going never close them; only an explicit Quit ends the loop.
pub struct SessionHost {
    agent_task: JoinHandle<Result<()>>,
    broker_task: JoinHandle<()>,
    ctl_tx: mpsc::UnboundedSender<HostCommand>,
    // Injected so `core` never names the transport. The hook dedupes its own dials.
    handoff_hook: Option<Box<dyn Fn() + Send + Sync>>,
}

impl SessionHost {
    // `initial_peers` is seeded before the first poll so a spawned child holds its
    // return edge from its very first turn, with no select! race.
    pub fn spawn<P, B>(
        cfg: AgentConfig,
        provider: P,
        backend: B,
        session: Session,
        initial_messages: Vec<Message>,
        control: ControlInit,
        peers: PeerWiring,
    ) -> Self
    where
        // Sync because the loop lends `&provider` / `&backend` to the steering turn,
        // which holds them across its own awaits (session logging, escalation).
        P: Provider + Send + Sync + 'static,
        B: Backend + Send + Sync + 'static,
    {
        let (loop_agent_tx, loop_agent_rx) = mpsc::channel(CHANNEL_CAPACITY);
        // Unbounded: the loop reads it only between turns, and the broker must never wait
        // on the loop.
        let (loop_ui_tx, loop_ui_rx) = mpsc::unbounded_channel();
        // Created before the loop so the factory can wire a child's return edge to it.
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let self_handle = BrokerHandle {
            ctl_tx: ctl_tx.clone(),
        };
        // Set stickily by the broker on the second distinct driving sender.
        let multi_driver = Arc::new(AtomicBool::new(false));
        let provider = Arc::new(provider);
        let (state_tx, state_rx) = watch::channel(control.state);
        let (plane, outcomes) = ControlPlane::new(
            state_tx,
            control.store,
            control.mcp,
            control.models,
            peers.initial_peers.clone(),
            session.id.clone(),
            session.cwd.clone(),
            peers.factory.is_some(),
            ask_with(provider.clone()),
        );
        let (checkins, checkin_rx) = mpsc::unbounded_channel();
        let broker_peers = BrokerPeers {
            set: peers.initial_peers.clone(),
            streams: PeerStreams::new(peers.initial_peers.clone()),
            register_rx: peers.register_rx,
            checkins,
        };

        let agent_task = tokio::spawn(run_agent(
            cfg,
            provider,
            backend,
            session,
            initial_messages,
            AgentIo {
                ui_rx: loop_ui_rx,
                checkin_rx,
                agent_tx: loop_agent_tx,
                peers: peers.initial_peers,
                peer_factory: peers.factory,
                peer_dialer: peers.dialer,
                session_lister: peers.lister,
                self_handle,
                multi_driver: multi_driver.clone(),
                state: state_rx,
            },
        ));

        // The resumed transcript as controller events, so a remote client rebuilds
        // history from the stream alone.
        let broker_task = tokio::spawn(broker(
            loop_ui_tx,
            loop_agent_rx,
            ctl_rx,
            control.seed,
            multi_driver,
            plane,
            outcomes,
            broker_peers,
        ));

        Self {
            agent_task,
            broker_task,
            ctl_tx,
            handoff_hook: None,
        }
    }

    pub fn broker_handle(&self) -> BrokerHandle {
        BrokerHandle {
            ctl_tx: self.ctl_tx.clone(),
        }
    }

    pub fn set_handoff_hook(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        self.handoff_hook = Some(Box::new(hook));
    }

    // Idempotent: if the loop already ended, the send no-ops and the tasks return.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.ctl_tx.send(HostCommand::Quit);
        let loop_result = self.agent_task.await?;
        let _ = self.broker_task.await;
        loop_result
    }
}

impl SessionHandle for SessionHost {
    async fn attach(&self, who: ClientIdentity) -> Option<Controller> {
        self.broker_handle().attach(who).await
    }

    // The real detach is the TUI dropping its `Controller`; this only arms handoff.
    fn detach(&self) {
        if let Some(hook) = &self.handoff_hook {
            hook();
        }
    }
}

#[derive(Clone)]
pub struct BrokerHandle {
    ctl_tx: mpsc::UnboundedSender<HostCommand>,
}

impl BrokerHandle {
    pub fn is_alive(&self) -> bool {
        !self.ctl_tx.is_closed()
    }

    pub async fn closed(&self) {
        self.ctl_tx.closed().await
    }

    // The ui channel stays bounded: backpressure on one flooding sender is wanted.
    async fn request_attach(
        &self,
        command: impl FnOnce(
            mpsc::Receiver<UiEvent>,
            mpsc::UnboundedSender<ControllerEvent>,
            oneshot::Sender<ClientProfile>,
        ) -> HostCommand,
    ) -> Option<(Controller, ClientProfile)> {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.ctl_tx.send(command(ui_rx, event_tx, ack_tx)).is_err() {
            return None;
        }
        let granted = ack_rx.await.ok()?;
        Some((
            Controller {
                events: event_rx,
                ui_tx,
            },
            granted,
        ))
    }

    async fn attach_inner(
        &self,
        who: ClientIdentity,
        profile: ClientProfile,
        role: Option<SenderRole>,
        replay: bool,
    ) -> Option<Controller> {
        self.request_attach(|ui_rx, event_tx, ack| HostCommand::Attach {
            ui_rx,
            event_tx,
            who,
            profile,
            role,
            replay,
            ack,
        })
        .await
        .map(|(controller, _)| controller)
    }

    pub async fn attach_as(
        &self,
        who: ClientIdentity,
        profile: ClientProfile,
    ) -> Option<Controller> {
        self.attach_inner(who, profile, None, true).await
    }

    // For an agent peer: history is useless to its model and floods its clients, so it
    // gets live events only.
    pub async fn attach_live(
        &self,
        who: ClientIdentity,
        profile: ClientProfile,
        role: SenderRole,
    ) -> Option<Controller> {
        self.attach_inner(who, profile, Some(role), false).await
    }

    // `true` = granted `supervisor`; otherwise `agent_peer`. The broker decides.
    pub async fn attach_peer(&self, who: ClientIdentity) -> Option<(Controller, bool)> {
        let (controller, granted) = self
            .request_attach(|ui_rx, event_tx, ack| HostCommand::AttachPeer {
                ui_rx,
                event_tx,
                who,
                ack,
            })
            .await?;
        Some((controller, granted.is_supervisor()))
    }

    pub async fn answerers(&self) -> Option<watch::Receiver<usize>> {
        let (reply, rx) = oneshot::channel();
        self.ctl_tx.send(HostCommand::Answerers { reply }).ok()?;
        rx.await.ok()
    }
}

// Derived from the *claimed* kind, so no security decision may depend on it; real
// provenance is assigned via `attach_as`.
fn derived_role(who: &ClientIdentity, profile: &ClientProfile) -> SenderRole {
    if who.kind == ClientKind::Human || profile.is_supervisor() {
        SenderRole::Supervisor
    } else {
        SenderRole::Peer
    }
}

fn default_profile(who: &ClientIdentity) -> ClientProfile {
    match who.kind {
        ClientKind::Human => ClientProfile::human(),
        ClientKind::Agent => ClientProfile::agent_peer(),
    }
}

impl SessionHandle for BrokerHandle {
    async fn attach(&self, who: ClientIdentity) -> Option<Controller> {
        let profile = default_profile(&who);
        self.attach_inner(who, profile, None, true).await
    }

    // Detach is drop-based: the broker reaps a dropped `Controller` on its next poll.
    fn detach(&self) {}
}

// Terminates the permission `oneshot`: the broker keeps the Sender until the matching
// PermissionResponse arrives.
struct PendingPrompt {
    respond: oneshot::Sender<bool>,
    tool_name: String,
    asked: Instant,
}

fn translate(ev: AgentEvent, pending: &mut HashMap<String, PendingPrompt>) -> ControllerEvent {
    match ev {
        AgentEvent::SessionInfo {
            model,
            cwd,
            git_branch,
            session_id,
            session_name,
            auto,
            yolo,
        } => ControllerEvent::SessionInfo {
            model,
            cwd,
            git_branch,
            session_id,
            session_name,
            auto,
            yolo,
        },
        AgentEvent::Capabilities {
            commands,
            models,
            mcp,
            peers,
        } => ControllerEvent::Capabilities {
            commands,
            models,
            mcp,
            peers,
        },
        AgentEvent::Usage {
            in_tokens,
            out_tokens,
            cache_write,
            cache_read,
        } => ControllerEvent::Usage {
            in_tokens,
            out_tokens,
            cache_write,
            cache_read,
        },
        AgentEvent::ContextTokens { tokens } => ControllerEvent::ContextTokens { tokens },
        AgentEvent::AssistantText { text } => ControllerEvent::AssistantText { text },
        AgentEvent::AssistantThinking { text } => ControllerEvent::AssistantThinking { text },
        AgentEvent::ToolUseStart { id, name, summary } => {
            ControllerEvent::ToolUseStart { id, name, summary }
        }
        AgentEvent::PermissionRequest {
            tool_use_id,
            tool_name,
            summary,
            respond,
        } => {
            info!(tool = %tool_name, tool_use_id = %tool_use_id, "permission requested");
            pending.insert(
                tool_use_id.clone(),
                PendingPrompt {
                    respond,
                    tool_name: tool_name.clone(),
                    asked: Instant::now(),
                },
            );
            ControllerEvent::PermissionRequest {
                tool_use_id,
                tool_name,
                summary,
            }
        }
        AgentEvent::ToolResult {
            id,
            content,
            is_error,
        } => ControllerEvent::ToolResult {
            id,
            content,
            is_error,
        },
        AgentEvent::TurnComplete => ControllerEvent::TurnComplete,
        AgentEvent::MaxIterations => ControllerEvent::MaxIterations,
        AgentEvent::Notice { log, text } => {
            if log {
                info!(text = %text, "notice");
            }
            ControllerEvent::Notice { text }
        }
        AgentEvent::Error { message } => {
            warn!(message = %message, "error sent to controllers");
            ControllerEvent::Error { message }
        }
        AgentEvent::SessionPicker { sessions } => ControllerEvent::SessionPicker { sessions },
        AgentEvent::GitBranch { .. } => {
            unreachable!("the broker applies it to session state")
        }
    }
}

fn record(
    ev: ControllerEvent,
    buffer: &mut Vec<ControllerEvent>,
    attached: &mut HashMap<ControllerId, ControllerChannels>,
) {
    fan_out(attached, &ev);
    buffer.push(ev);
}

// Dropping Notices for peer agents breaks the mutual-attach amplification cascade.
// Emptying `commands` keeps the advertised menu in sync with what `verb_allowed` accepts.
fn project(profile: &ClientProfile, ev: &ControllerEvent) -> Option<ControllerEvent> {
    match ev {
        ControllerEvent::Notice { .. } if !profile.receives_supervision => None,
        ControllerEvent::Capabilities {
            models, mcp, peers, ..
        } if profile.commands == CommandScope::None => Some(ControllerEvent::Capabilities {
            commands: Vec::new(),
            models: models.clone(),
            mcp: mcp.clone(),
            peers: peers.clone(),
        }),
        _ => Some(ev.clone()),
    }
}

// A pre-approving command (/auto, /yolo) also needs the right to answer permissions.
fn verb_allowed(profile: &ClientProfile, ev: &UiEvent) -> bool {
    match ev {
        UiEvent::Quit => profile.may_quit,
        UiEvent::UserMessage { .. } => profile.may_drive,
        UiEvent::Command { line } => {
            matches!(profile.commands, CommandScope::All)
                && (profile.may_answer_permissions || !pre_approves_permissions(line))
        }
        _ => true,
    }
}

fn fan_out(attached: &mut HashMap<ControllerId, ControllerChannels>, ev: &ControllerEvent) {
    let mut dead: Vec<ControllerId> = Vec::new();
    for (id, c) in attached.iter() {
        let Some(projected) = project(&c.profile, ev) else {
            continue;
        };
        if c.event_tx.send(projected).is_err() {
            dead.push(*id);
        }
    }
    for id in dead {
        detach(attached, id);
    }
}

fn detach(attached: &mut HashMap<ControllerId, ControllerChannels>, id: ControllerId) {
    if let Some(c) = attached.remove(&id) {
        info!(
            client = %c.who.name,
            kind = ?c.who.kind,
            session = c.who.session_id.as_deref().map(tracing::field::display),
            grant = c.profile.grant_name(),
            "controller detached"
        );
    }
}

// `None` means that controller dropped its `ui_tx`; the caller reaps it.
async fn recv_any_ui(
    attached: &mut HashMap<ControllerId, ControllerChannels>,
) -> (ControllerId, Option<UiEvent>) {
    if attached.is_empty() {
        // select_all panics on an empty iterator; an attach wakes the ctl_rx arm.
        std::future::pending().await
    } else {
        let futures = attached.iter_mut().map(|(id, c)| {
            let id = *id;
            Box::pin(async move { (id, c.ui_rx.recv().await) })
        });
        let ((id, ev), _idx, _rest) = futures::future::select_all(futures).await;
        (id, ev)
    }
}

// The broker's side of the peer edges: it reads every edge's events and registers the
// edges added at runtime, so narration and disconnects are live mid-turn.
struct BrokerPeers {
    set: PeerSet,
    streams: PeerStreams,
    register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
    // Check-ins wait for the loop's next idle moment.
    checkins: mpsc::UnboundedSender<CheckIn>,
}

impl BrokerPeers {
    // A child's return edge is queued alongside its task, so registrations are taken
    // before any input is forwarded: the edge must be usable from the first request.
    fn drain_registrations(&mut self) -> Vec<AgentEvent> {
        let mut notices = Vec::new();
        while let Some(reg) = self.register_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
            notices.push(take_registration(reg, &self.set));
        }
        notices
    }
}

#[allow(clippy::too_many_arguments)]
async fn broker(
    loop_ui_tx: mpsc::UnboundedSender<LoopInput>,
    mut loop_agent_rx: mpsc::Receiver<AgentEvent>,
    mut ctl_rx: mpsc::UnboundedReceiver<HostCommand>,
    seed: Vec<ControllerEvent>,
    multi_driver: Arc<AtomicBool>,
    control: ControlPlane,
    mut outcomes: mpsc::UnboundedReceiver<Outcome>,
    mut peers: BrokerPeers,
) {
    let mut attached: HashMap<ControllerId, ControllerChannels> = HashMap::new();
    let mut next_id: ControllerId = 0;
    // Seeded from resumed senders so a past multi-party session stays attributed; the
    // flag is sticky so attribution never flaps when a driver leaves.
    let mut driver_names: std::collections::HashSet<String> = seed
        .iter()
        .filter_map(|ev| match ev {
            ControllerEvent::UserMessage { sender, .. } if !sender.is_empty() => {
                Some(sender.clone())
            }
            _ => None,
        })
        .collect();
    if driver_names.len() >= 2 {
        multi_driver.store(true, Ordering::Relaxed);
    }
    let mut buffer: Vec<ControllerEvent> = seed;
    let mut pending: HashMap<String, PendingPrompt> = HashMap::new();
    // The loop takes commands in the order they're forwarded and answers each bare
    // `/connect-peer` with exactly one SessionPicker, so replies pop in order.
    let mut picker_requesters: std::collections::VecDeque<ControllerId> = Default::default();
    let (answerers, _) = watch::channel(0usize);

    loop {
        tokio::select! {
            cmd = ctl_rx.recv() => {
                let (ui_rx, event_tx, who, profile, role, replay, ack) = match cmd {
                    Some(HostCommand::Attach { ui_rx, event_tx, who, profile, role, replay, ack }) => {
                        (ui_rx, event_tx, who, profile, role, replay, ack)
                    }
                    Some(HostCommand::Answerers { reply }) => {
                        let _ = reply.send(answerers.subscribe());
                        continue;
                    }
                    Some(HostCommand::AttachPeer { ui_rx, event_tx, who, ack }) => {
                        let profile = if attached.values().any(answers) {
                            ClientProfile::agent_peer()
                        } else {
                            ClientProfile::supervisor()
                        };
                        (ui_rx, event_tx, who, profile, None, false, ack)
                    }
                    Some(HostCommand::Quit) | None => {
                        info!("session shutting down");
                        let _ = loop_ui_tx.send((None, UiEvent::Quit));
                        return;
                    }
                };
                if profile.may_drive && !who.name.is_empty() {
                    driver_names.insert(who.name.clone());
                    if driver_names.len() >= 2 {
                        multi_driver.store(true, Ordering::Relaxed);
                    }
                }
                // No await in this handler, so replay strictly precedes live
                // events for this controller. A prompt still awaiting an answer is live
                // state, so even an unreplayed attach gets it, or a newly attached
                // supervisor could never answer it.
                for ev in &buffer {
                    let open_prompt = matches!(ev, ControllerEvent::PermissionRequest { tool_use_id, .. }
                        if pending.contains_key(tool_use_id));
                    if (replay || open_prompt) && let Some(projected) = project(&profile, ev) {
                        let _ = event_tx.send(projected);
                    }
                }
                let id = next_id;
                next_id += 1;
                let role = role.unwrap_or_else(|| derived_role(&who, &profile));
                info!(
                    client = %who.name,
                    kind = ?who.kind,
                    session = who.session_id.as_deref().map(tracing::field::display),
                    grant = profile.grant_name(),
                    ?role,
                    replay,
                    "controller attached"
                );
                attached.insert(id, ControllerChannels { ui_rx, event_tx, who, profile: profile.clone(), role });
                let _ = ack.send(profile);
            }
            ev = loop_agent_rx.recv() => {
                match ev {
                    Some(AgentEvent::GitBranch { branch }) => {
                        if let Some(ev) = control.set_branch(branch) {
                            record(translate(ev, &mut pending), &mut buffer, &mut attached);
                        }
                    }
                    Some(ev) => match translate(ev, &mut pending) {
                        // An empty list is reported by the loop's Notice instead.
                        ControllerEvent::SessionPicker { sessions } => {
                            let requester = picker_requesters.pop_front();
                            if let Some(c) = requester.and_then(|id| attached.get(&id))
                                && !sessions.is_empty()
                            {
                                let _ = c.event_tx.send(ControllerEvent::SessionPicker { sessions });
                            }
                        }
                        cev => record(cev, &mut buffer, &mut attached),
                    },
                    None => return,
                }
            }
            Some(outcome) = outcomes.recv() => {
                for ev in control.apply(outcome) {
                    record(translate(ev, &mut pending), &mut buffer, &mut attached);
                }
            }
            signal = peers.streams.next() => match signal {
                PeerSignal::RosterChanged => {
                    record(translate(control.capabilities(), &mut pending), &mut buffer, &mut attached);
                }
                PeerSignal::Event(pid, ev) => {
                    let (notices, checkin) = supervise_peer_event(&peers.set, pid, ev);
                    for ev in notices {
                        record(translate(ev, &mut pending), &mut buffer, &mut attached);
                    }
                    if let Some(checkin) = checkin {
                        let _ = peers.checkins.send(checkin);
                    }
                }
            },
            reg = recv_registration(&mut peers.register_rx) => match reg {
                Some(reg) => {
                    let ev = take_registration(reg, &peers.set);
                    record(translate(ev, &mut pending), &mut buffer, &mut attached);
                }
                None => peers.register_rx = None,
            },
            (id, ui) = recv_any_ui(&mut attached) => {
                match ui {
                    // First responder wins; a later answer finds nothing pending. The
                    // profile gate stops a child rubber-stamping its parent's gate.
                    Some(UiEvent::PermissionResponse { tool_use_id, allow }) => {
                        let may_answer = attached
                            .get(&id)
                            .map(|c| c.profile.may_answer_permissions)
                            .unwrap_or(false);
                        if !may_answer {
                            if let Some(c) = attached.get(&id) {
                                refuse(c, "answering permission prompts is not permitted for this client");
                            }
                        } else if let Some(prompt) = pending.remove(&tool_use_id) {
                            let _ = prompt.respond.send(allow);
                            if let Some(c) = attached.get(&id) {
                                info!(
                                    tool = %prompt.tool_name,
                                    tool_use_id = %tool_use_id,
                                    allow,
                                    by = %c.who.name,
                                    by_session = c.who.session_id.as_deref().map(tracing::field::display),
                                    wait_ms = prompt.asked.elapsed().as_millis() as u64,
                                    "permission resolved"
                                );
                            }
                            let resolved = ControllerEvent::PermissionResolved {
                                tool_name: prompt.tool_name,
                                allow,
                            };
                            buffer.push(resolved.clone());
                            fan_out(&mut attached, &resolved);
                        }
                    }
                    // The sender identity is stamped here from the registry, never
                    // claimed by the client.
                    Some(UiEvent::UserMessage { text }) => {
                        let allowed = attached
                            .get(&id)
                            .map(|c| verb_allowed(&c.profile, &UiEvent::UserMessage { text: text.clone() }))
                            .unwrap_or(false);
                        if !allowed {
                            if let Some(c) = attached.get(&id) {
                                refuse(c, "this client is watch-only and cannot send messages");
                            }
                        } else {
                            for ev in peers.drain_registrations() {
                                record(translate(ev, &mut pending), &mut buffer, &mut attached);
                            }
                            let author = attached.get(&id).map(ControllerChannels::author);
                            let (sender, role) = author
                                .as_ref()
                                .map(|a| (a.who.name.clone(), a.role))
                                .unwrap_or_default();
                            let _ = loop_ui_tx
                                .send((author, UiEvent::UserMessage { text: text.clone() }));
                            let echo = ControllerEvent::UserMessage { text, sender, role };
                            buffer.push(echo.clone());
                            fan_out(&mut attached, &echo);
                        }
                    }
                    // Refusals are sent directly, bypassing `project`, which would
                    // withhold a Notice from an agent.
                    Some(UiEvent::Quit) => {
                        let allowed = attached
                            .get(&id)
                            .map(|c| verb_allowed(&c.profile, &UiEvent::Quit))
                            .unwrap_or(false);
                        if allowed {
                            let author = attached.get(&id).map(ControllerChannels::author);
                            info!(by = author.as_ref().map(|a| tracing::field::display(&a.who.name)), "quit requested");
                            let _ = loop_ui_tx.send((author, UiEvent::Quit));
                        } else if let Some(c) = attached.get(&id) {
                            refuse(c, "quit is not permitted for agent clients");
                        }
                    }
                    Some(UiEvent::Command { line }) => {
                        let allowed = attached
                            .get(&id)
                            .map(|c| verb_allowed(&c.profile, &UiEvent::Command { line: line.clone() }))
                            .unwrap_or(false);
                        if !allowed {
                            if let Some(c) = attached.get(&id) {
                                refuse(c, "commands are not permitted for this client");
                            }
                        } else if let Some(events) = control.command(&line, &buffer) {
                            for ev in events {
                                record(translate(ev, &mut pending), &mut buffer, &mut attached);
                            }
                        } else {
                            let author = attached.get(&id).map(ControllerChannels::author);
                            let picker = requests_session_picker(&line);
                            if loop_ui_tx.send((author, UiEvent::Command { line })).is_ok()
                                && picker
                            {
                                picker_requesters.push_back(id);
                            }
                        }
                    }
                    None => detach(&mut attached, id),
                }
            }
        }
        let count = attached.values().filter(|c| answers(c)).count();
        if answerers.send_if_modified(|n| std::mem::replace(n, count) != count) {
            info!(count, "answerers changed");
        }
    }
}

fn refuse(c: &ControllerChannels, text: &str) {
    info!(client = %c.who.name, session = c.who.session_id.as_deref().map(tracing::field::display), text, "refused");
    let _ = c
        .event_tx
        .send(ControllerEvent::Notice { text: text.into() });
}

// A dropped front-end lingers until reaped; it answers nothing.
fn answers(c: &ControllerChannels) -> bool {
    c.profile.may_answer_permissions && !c.event_tx.is_closed()
}

// A real broker with no agent loop, so other modules' tests can inject `AgentEvent`s
// without a fake Provider/Backend. Module scope so it can reach private items.
#[cfg(test)]
#[allow(dead_code)] // a general fixture: not every consumer touches every field
pub(crate) struct BareBroker {
    pub handle: BrokerHandle,
    pub agent_tx: mpsc::Sender<AgentEvent>,
    pub loop_ui_rx: mpsc::UnboundedReceiver<LoopInput>,
    pub task: JoinHandle<()>,
    pub multi_driver: Arc<AtomicBool>,
}

// A session that can't spawn, has no MCP servers and whose model calls fail, so a
// derived rename falls back.
#[cfg(test)]
pub(crate) fn spawn_bare_broker(seed: Vec<ControllerEvent>) -> BareBroker {
    use super::control::{McpControl, SessionMeta};
    use super::events::McpServerInfo;
    use super::session::SessionMode;
    use super::store::SessionStore;

    struct NoMcp;
    impl McpControl for NoMcp {
        fn catalog(&self) -> Vec<McpServerInfo> {
            Vec::new()
        }
        fn status(&self) -> String {
            "[mcp] servers:\n  (no MCP servers)".into()
        }
        fn unload(&self, name: &str) -> String {
            format!("[mcp] unload '{name}' failed: server '{name}' is not loaded")
        }
        fn load(
            &self,
            name: String,
            _notify: mpsc::Sender<AgentEvent>,
        ) -> std::pin::Pin<Box<dyn Future<Output = String> + Send>> {
            Box::pin(
                async move { format!("[mcp] load '{name}' failed: no MCP server named '{name}'") },
            )
        }
    }

    let (loop_ui_tx, loop_ui_rx) = mpsc::unbounded_channel();
    let (agent_tx, loop_agent_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let multi_driver = Arc::new(AtomicBool::new(false));
    let store = SessionStore::open_in_memory().unwrap();
    store.insert_session("bare", "/bare", None, None).unwrap();
    let (state, _) = watch::channel(SessionMeta {
        model: "bare-model".into(),
        mode: SessionMode::Normal,
        name: None,
        branch: None,
    });
    let peers = PeerSet::default();
    let (control, outcomes) = ControlPlane::new(
        state,
        store,
        Arc::new(NoMcp),
        Vec::new(),
        peers.clone(),
        "bare".into(),
        "/bare".into(),
        false,
        Arc::new(|_, _| Box::pin(async { anyhow::bail!("a bare broker has no model") })),
    );
    let task = tokio::spawn(broker(
        loop_ui_tx,
        loop_agent_rx,
        ctl_rx,
        seed,
        multi_driver.clone(),
        control,
        outcomes,
        BrokerPeers {
            set: peers.clone(),
            streams: PeerStreams::new(peers),
            register_rx: None,
            checkins: mpsc::unbounded_channel().0,
        },
    ));
    BareBroker {
        handle: BrokerHandle { ctl_tx },
        agent_tx,
        loop_ui_rx,
        task,
        multi_driver,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker_of(id: &str) -> AgentEvent {
        AgentEvent::SessionPicker {
            sessions: vec![crate::core::events::SessionChoice {
                id: id.into(),
                name: None,
                live: true,
                turns: 0,
                last_activity: 0,
                connected: false,
            }],
        }
    }

    // A command is forwarded before the next one is sent, fixing the request order.
    async fn request_picker(bb: &mut BareBroker, ctrl: &Controller) {
        ctrl.ui_tx
            .send(UiEvent::Command {
                line: "/connect-peer".into(),
            })
            .await
            .unwrap();
        let (_, ev) = bb.loop_ui_rx.recv().await.unwrap();
        assert!(matches!(ev, UiEvent::Command { .. }));
    }

    // The marker is broadcast after the replies, so everything before it is what each
    // controller was sent.
    async fn events_until_marker(ctrl: &mut Controller) -> Vec<ControllerEvent> {
        let mut seen = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.events.recv())
                .await
                .expect("marker never arrived")
                .unwrap()
            {
                ControllerEvent::AssistantText { text } if text == "marker" => return seen,
                ev => seen.push(ev),
            }
        }
    }

    fn picked(events: &[ControllerEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|ev| match ev {
                ControllerEvent::SessionPicker { sessions } => Some(sessions[0].id.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn session_picker_replies_reach_only_their_requester_and_are_never_replayed() {
        let mut bb = spawn_bare_broker(Vec::new());
        let human = |n: &str| ClientIdentity::human(n);
        let mut a = bb
            .handle
            .attach_as(human("a"), ClientProfile::human())
            .await
            .unwrap();
        let mut b = bb
            .handle
            .attach_as(human("b"), ClientProfile::human())
            .await
            .unwrap();
        let mut watcher = bb
            .handle
            .attach_as(human("w"), ClientProfile::watch_only())
            .await
            .unwrap();
        let gone = bb
            .handle
            .attach_as(human("g"), ClientProfile::human())
            .await
            .unwrap();

        request_picker(&mut bb, &a).await;
        request_picker(&mut bb, &gone).await;
        request_picker(&mut bb, &b).await;
        drop(gone);
        for ev in [
            picker_of("for-a"),
            picker_of("for-gone"),
            picker_of("for-b"),
        ] {
            bb.agent_tx.send(ev).await.unwrap();
        }
        bb.agent_tx
            .send(AgentEvent::AssistantText {
                text: "marker".into(),
            })
            .await
            .unwrap();

        assert_eq!(picked(&events_until_marker(&mut a).await), ["for-a"]);
        assert_eq!(picked(&events_until_marker(&mut b).await), ["for-b"]);
        assert!(picked(&events_until_marker(&mut watcher).await).is_empty());

        let mut later = bb
            .handle
            .attach_as(human("later"), ClientProfile::human())
            .await
            .unwrap();
        assert!(picked(&events_until_marker(&mut later).await).is_empty());
        bb.task.abort();
    }

    #[tokio::test]
    async fn a_refused_command_queues_no_picker_request() {
        let mut bb = spawn_bare_broker(Vec::new());
        let mut watcher = bb
            .handle
            .attach_as(ClientIdentity::human("w"), ClientProfile::watch_only())
            .await
            .unwrap();
        let mut a = bb
            .handle
            .attach_as(ClientIdentity::human("a"), ClientProfile::human())
            .await
            .unwrap();
        watcher
            .ui_tx
            .send(UiEvent::Command {
                line: "/connect-peer".into(),
            })
            .await
            .unwrap();
        match watcher.events.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
            other => panic!("expected the refusal, got {other:?}"),
        }
        request_picker(&mut bb, &a).await;
        bb.agent_tx.send(picker_of("for-a")).await.unwrap();
        bb.agent_tx
            .send(AgentEvent::AssistantText {
                text: "marker".into(),
            })
            .await
            .unwrap();
        assert_eq!(picked(&events_until_marker(&mut a).await), ["for-a"]);
        bb.task.abort();
    }

    async fn try_attach(
        ctl_tx: &mpsc::UnboundedSender<HostCommand>,
    ) -> (
        mpsc::UnboundedReceiver<ControllerEvent>,
        mpsc::Sender<UiEvent>,
    ) {
        try_attach_as(ctl_tx, "test").await
    }

    async fn try_attach_as(
        ctl_tx: &mpsc::UnboundedSender<HostCommand>,
        name: &str,
    ) -> (
        mpsc::UnboundedReceiver<ControllerEvent>,
        mpsc::Sender<UiEvent>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(16);
        let (ack_tx, ack_rx) = oneshot::channel();
        let who = ClientIdentity::human(name);
        let profile = default_profile(&who);
        ctl_tx
            .send(HostCommand::Attach {
                ui_rx,
                event_tx,
                who,
                profile,
                role: None,
                replay: true,
                ack: ack_tx,
            })
            .unwrap();
        assert!(ack_rx.await.is_ok(), "attach must be admitted");
        (event_rx, ui_tx)
    }

    async fn expect_text(events: &mut mpsc::UnboundedReceiver<ControllerEvent>, want: &str) {
        match events.recv().await {
            Some(ControllerEvent::AssistantText { text }) if text == want => {}
            other => panic!("expected AssistantText({want:?}), got {other:?}"),
        }
    }

    async fn try_attach_agent(
        ctl_tx: &mpsc::UnboundedSender<HostCommand>,
    ) -> (
        mpsc::UnboundedReceiver<ControllerEvent>,
        mpsc::Sender<UiEvent>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(16);
        let (ack_tx, ack_rx) = oneshot::channel();
        let who = ClientIdentity {
            kind: ClientKind::Agent,
            name: "peer".into(),
            session_id: None,
            task: None,
        };
        let profile = default_profile(&who);
        ctl_tx
            .send(HostCommand::Attach {
                ui_rx,
                event_tx,
                who,
                profile,
                role: None,
                replay: true,
                ack: ack_tx,
            })
            .unwrap();
        assert!(ack_rx.await.is_ok(), "attach must be admitted");
        (event_rx, ui_tx)
    }

    // Same kind, different rights — the distinction ClientKind can't make.
    async fn try_attach_with(
        ctl_tx: &mpsc::UnboundedSender<HostCommand>,
        profile: ClientProfile,
    ) -> (
        mpsc::UnboundedReceiver<ControllerEvent>,
        mpsc::Sender<UiEvent>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = mpsc::channel(16);
        let (ack_tx, ack_rx) = oneshot::channel();
        let who = ClientIdentity {
            kind: ClientKind::Agent,
            name: "peer".into(),
            session_id: None,
            task: None,
        };
        ctl_tx
            .send(HostCommand::Attach {
                ui_rx,
                event_tx,
                who,
                profile,
                role: None,
                replay: true,
                ack: ack_tx,
            })
            .unwrap();
        assert!(ack_rx.await.is_ok(), "attach must be admitted");
        (event_rx, ui_tx)
    }

    // The trailing AssistantText proves the agent's stream skipped the Notice, not stalled.
    #[tokio::test]
    async fn notices_are_withheld_from_agent_controllers() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut human, _h_ui) = try_attach(&ctl_tx).await;
        let (mut agent, _a_ui) = try_attach_agent(&ctl_tx).await;

        loop_agent_tx
            .send(AgentEvent::Notice {
                log: true,
                text: "peer did a thing".into(),
            })
            .await
            .unwrap();
        loop_agent_tx
            .send(AgentEvent::AssistantText {
                text: "next".into(),
            })
            .await
            .unwrap();

        match human.recv().await {
            Some(ControllerEvent::Notice { text }) => assert_eq!(text, "peer did a thing"),
            other => panic!("human expected Notice, got {other:?}"),
        }
        expect_text(&mut human, "next").await;
        expect_text(&mut agent, "next").await;

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn quit_is_gated_to_human_clients() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut agent, a_ui) = try_attach_agent(&ctl_tx).await;
        let (_human, h_ui) = try_attach(&ctl_tx).await;

        a_ui.send(UiEvent::Quit).await.unwrap();
        match agent.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
            other => panic!("agent expected refusal Notice, got {other:?}"),
        }

        h_ui.send(UiEvent::Quit).await.unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::Quit)) => {}
            other => panic!("loop expected human Quit, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    // Otherwise a child could rubber-stamp its parent's gate under first-responder-wins.
    #[tokio::test]
    async fn agent_peer_cannot_answer_permissions_but_human_can() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut agent, a_ui) = try_attach_with(&ctl_tx, ClientProfile::agent_peer()).await;
        let (mut human, h_ui) = try_attach(&ctl_tx).await;

        let (resp_tx, resp_rx) = oneshot::channel::<bool>();
        loop_agent_tx
            .send(AgentEvent::PermissionRequest {
                tool_use_id: "t1".into(),
                tool_name: "Bash".into(),
                summary: "run ls".into(),
                respond: resp_tx,
            })
            .await
            .unwrap();
        match human.recv().await {
            Some(ControllerEvent::PermissionRequest { tool_use_id, .. }) => {
                assert_eq!(tool_use_id, "t1")
            }
            other => panic!("human expected PermissionRequest, got {other:?}"),
        }
        let _ = agent.recv().await;

        a_ui.send(UiEvent::PermissionResponse {
            tool_use_id: "t1".into(),
            allow: true,
        })
        .await
        .unwrap();
        match agent.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
            other => panic!("agent expected refusal Notice, got {other:?}"),
        }

        h_ui.send(UiEvent::PermissionResponse {
            tool_use_id: "t1".into(),
            allow: true,
        })
        .await
        .unwrap();
        assert!(
            resp_rx.await.unwrap(),
            "human's answer must fulfil the oneshot"
        );

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn supervisor_can_answer_permissions() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut supervisor, s_ui) = try_attach_with(&ctl_tx, ClientProfile::supervisor()).await;

        let (resp_tx, resp_rx) = oneshot::channel::<bool>();
        loop_agent_tx
            .send(AgentEvent::PermissionRequest {
                tool_use_id: "t1".into(),
                tool_name: "Bash".into(),
                summary: "run ls".into(),
                respond: resp_tx,
            })
            .await
            .unwrap();
        match supervisor.recv().await {
            Some(ControllerEvent::PermissionRequest { .. }) => {}
            other => panic!("supervisor expected PermissionRequest, got {other:?}"),
        }

        s_ui.send(UiEvent::PermissionResponse {
            tool_use_id: "t1".into(),
            allow: true,
        })
        .await
        .unwrap();
        assert!(
            resp_rx.await.unwrap(),
            "supervisor's answer must fulfil the oneshot"
        );

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    // Proven on replay from the seed buffer.
    #[tokio::test]
    async fn capabilities_command_list_is_filtered_by_profile() {
        use crate::core::events::{CommandInfo, ModelInfo};

        let seed = vec![ControllerEvent::Capabilities {
            commands: vec![CommandInfo {
                name: "/model".into(),
                usage: "u".into(),
            }],
            models: vec![ModelInfo {
                id: "id1".into(),
                label: "L1".into(),
                context_window: None,
            }],
            mcp: Vec::new(),
            peers: Vec::new(),
        }];
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(seed);
        let ctl_tx = handle.ctl_tx;

        let (mut human, _h_ui) = try_attach(&ctl_tx).await;
        let (mut agent, _a_ui) = try_attach_agent(&ctl_tx).await;

        match human.recv().await {
            Some(ControllerEvent::Capabilities {
                commands, models, ..
            }) => {
                assert_eq!(commands.len(), 1, "human keeps the full command list");
                assert_eq!(models.len(), 1);
            }
            other => panic!("human expected Capabilities, got {other:?}"),
        }
        match agent.recv().await {
            Some(ControllerEvent::Capabilities {
                commands, models, ..
            }) => {
                assert!(commands.is_empty(), "agent's command list is emptied");
                assert_eq!(models.len(), 1, "render info (models) is kept");
            }
            other => panic!("agent expected Capabilities, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn commands_are_gated_by_profile() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut agent, a_ui) = try_attach_agent(&ctl_tx).await;
        let (_human, h_ui) = try_attach(&ctl_tx).await;

        a_ui.send(UiEvent::Command {
            line: "/model x".into(),
        })
        .await
        .unwrap();
        match agent.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
            other => panic!("agent expected refusal Notice, got {other:?}"),
        }

        h_ui.send(UiEvent::Command {
            line: "/peers".into(),
        })
        .await
        .unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::Command { line })) => assert_eq!(line, "/peers"),
            other => panic!("loop expected human Command, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    // /auto pre-approves Spawn prompts, so it needs more than command rights.
    #[tokio::test]
    async fn auto_needs_the_right_to_answer_permissions() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut peer, p_ui) = try_attach_with(&ctl_tx, ClientProfile::agent()).await;
        let (mut human, h_ui) = try_attach(&ctl_tx).await;

        p_ui.send(UiEvent::Command {
            line: "/auto".into(),
        })
        .await
        .unwrap();
        match peer.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
            other => panic!("peer expected refusal Notice, got {other:?}"),
        }
        p_ui.send(UiEvent::Command {
            line: "/peers".into(),
        })
        .await
        .unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::Command { line })) => assert_eq!(line, "/peers"),
            other => panic!("loop expected the peer's /peers, got {other:?}"),
        }

        // The control plane answers; a bare broker can't spawn, which still proves the
        // command passed the gate.
        h_ui.send(UiEvent::Command {
            line: "/auto".into(),
        })
        .await
        .unwrap();
        match human.recv().await {
            Some(ControllerEvent::Notice { text }) => {
                assert!(text.contains("auto mode is not available"), "{text}")
            }
            other => panic!("human expected the control plane's answer, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    // /yolo ungates the session's own calls: neither a `/connect-peer` agent nor a
    // supervising parent may switch it on.
    #[tokio::test]
    async fn yolo_is_refused_from_peers_and_supervisors() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        for profile in [ClientProfile::agent(), ClientProfile::supervisor()] {
            let (mut client, ui) = try_attach_with(&ctl_tx, profile).await;
            ui.send(UiEvent::Command {
                line: "/yolo".into(),
            })
            .await
            .unwrap();
            match client.recv().await {
                Some(ControllerEvent::Notice { text }) => assert!(text.contains("not permitted")),
                other => panic!("expected a refusal Notice, got {other:?}"),
            }
        }

        let (mut human, h_ui) = try_attach(&ctl_tx).await;
        h_ui.send(UiEvent::Command {
            line: "/yolo".into(),
        })
        .await
        .unwrap();
        match human.recv().await {
            Some(ControllerEvent::Notice { text }) => {
                assert!(text.contains("yolo mode is not available"), "{text}")
            }
            other => panic!("human expected the control plane's answer, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn watch_only_cannot_send_messages_but_still_observes() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut watcher, w_ui) = try_attach_with(&ctl_tx, ClientProfile::watch_only()).await;
        let (_driver, d_ui) = try_attach(&ctl_tx).await;

        w_ui.send(UiEvent::UserMessage {
            text: "let me steer".into(),
        })
        .await
        .unwrap();
        match watcher.recv().await {
            Some(ControllerEvent::Notice { text }) => assert!(text.contains("watch-only")),
            other => panic!("watcher expected refusal Notice, got {other:?}"),
        }

        d_ui.send(UiEvent::UserMessage { text: "go".into() })
            .await
            .unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::UserMessage { text })) => assert_eq!(text, "go"),
            other => panic!("loop expected the driver's message, got {other:?}"),
        }
        // The refused message was never echoed: the next event is the driver's turn.
        match watcher.recv().await {
            Some(ControllerEvent::UserMessage { text, .. }) => assert_eq!(text, "go"),
            other => panic!("watcher expected to observe the driver's turn, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn forwards_echoes_and_correlates_permission() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a_events, a_ui_tx) = try_attach(&ctl_tx).await;

        a_ui_tx
            .send(UiEvent::UserMessage { text: "hi".into() })
            .await
            .unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::UserMessage { text })) => assert_eq!(text, "hi"),
            other => panic!("expected UserMessage forwarded to loop, got {other:?}"),
        }
        match a_events.recv().await {
            Some(ControllerEvent::UserMessage { text, .. }) => assert_eq!(text, "hi"),
            other => panic!("expected UserMessage echo, got {other:?}"),
        }

        let (resp_tx, resp_rx) = oneshot::channel::<bool>();
        loop_agent_tx
            .send(AgentEvent::PermissionRequest {
                tool_use_id: "t1".into(),
                tool_name: "Bash".into(),
                summary: "run ls".into(),
                respond: resp_tx,
            })
            .await
            .unwrap();
        match a_events.recv().await {
            Some(ControllerEvent::PermissionRequest {
                tool_use_id,
                tool_name,
                summary,
            }) => {
                assert_eq!(tool_use_id, "t1");
                assert_eq!(tool_name, "Bash");
                assert_eq!(summary, "run ls");
            }
            other => panic!("expected translated PermissionRequest, got {other:?}"),
        }

        a_ui_tx
            .send(UiEvent::PermissionResponse {
                tool_use_id: "t1".into(),
                allow: true,
            })
            .await
            .unwrap();
        assert!(resp_rx.await.unwrap());
        match a_events.recv().await {
            Some(ControllerEvent::PermissionResolved { tool_name, allow }) => {
                assert_eq!(tool_name, "Bash");
                assert!(allow);
            }
            other => panic!("expected PermissionResolved, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn fan_out_reaches_all_controllers() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a, _a_ui) = try_attach(&ctl_tx).await;
        let (mut b, _b_ui) = try_attach(&ctl_tx).await;

        loop_agent_tx
            .send(AgentEvent::AssistantText { text: "hi".into() })
            .await
            .unwrap();
        expect_text(&mut a, "hi").await;
        expect_text(&mut b, "hi").await;

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn either_controller_drives_all_see_echo() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a, a_ui) = try_attach(&ctl_tx).await;
        let (mut b, _b_ui) = try_attach(&ctl_tx).await;

        a_ui.send(UiEvent::UserMessage { text: "go".into() })
            .await
            .unwrap();

        match loop_ui_rx.recv().await {
            Some((_, UiEvent::UserMessage { text })) => assert_eq!(text, "go"),
            other => panic!("expected UserMessage forwarded to loop, got {other:?}"),
        }
        for (who, ev) in [("A", a.recv().await), ("B", b.recv().await)] {
            match ev {
                Some(ControllerEvent::UserMessage { text, .. }) => assert_eq!(text, "go"),
                other => panic!("{who} expected UserMessage echo, got {other:?}"),
            }
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn user_message_echo_is_attributed_to_sender() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a, a_ui) = try_attach_as(&ctl_tx, "alice").await;
        let (mut b, _b_ui) = try_attach_as(&ctl_tx, "bob").await;

        a_ui.send(UiEvent::UserMessage { text: "hi".into() })
            .await
            .unwrap();
        match loop_ui_rx.recv().await {
            Some((author, UiEvent::UserMessage { text })) => {
                assert_eq!(text, "hi");
                let author = author.expect("loop forward carries the sender");
                assert_eq!(author.who.name, "alice");
                assert_eq!(author.role, SenderRole::Supervisor);
            }
            other => panic!("expected UserMessage forwarded to loop, got {other:?}"),
        }
        for (who, ev) in [("A", a.recv().await), ("B", b.recv().await)] {
            match ev {
                Some(ControllerEvent::UserMessage { text, sender, role }) => {
                    assert_eq!(text, "hi");
                    assert_eq!(sender, "alice");
                    assert_eq!(role, SenderRole::Supervisor);
                }
                other => panic!("{who} expected attributed echo, got {other:?}"),
            }
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn permission_first_responder_wins() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a, a_ui) = try_attach(&ctl_tx).await;
        let (mut b, b_ui) = try_attach(&ctl_tx).await;

        let (resp_tx, resp_rx) = oneshot::channel::<bool>();
        loop_agent_tx
            .send(AgentEvent::PermissionRequest {
                tool_use_id: "t1".into(),
                tool_name: "Bash".into(),
                summary: "run ls".into(),
                respond: resp_tx,
            })
            .await
            .unwrap();
        for (who, ev) in [("A", a.recv().await), ("B", b.recv().await)] {
            match ev {
                Some(ControllerEvent::PermissionRequest { tool_use_id, .. }) => {
                    assert_eq!(tool_use_id, "t1")
                }
                other => panic!("{who} expected PermissionRequest, got {other:?}"),
            }
        }

        a_ui.send(UiEvent::PermissionResponse {
            tool_use_id: "t1".into(),
            allow: true,
        })
        .await
        .unwrap();
        assert!(resp_rx.await.unwrap());
        for (who, ev) in [("A", a.recv().await), ("B", b.recv().await)] {
            match ev {
                Some(ControllerEvent::PermissionResolved { allow, .. }) => assert!(allow),
                other => panic!("{who} expected PermissionResolved, got {other:?}"),
            }
        }

        // B's late answer must no-op: the next event each sees is fresh, not a
        // duplicate PermissionResolved.
        b_ui.send(UiEvent::PermissionResponse {
            tool_use_id: "t1".into(),
            allow: false,
        })
        .await
        .unwrap();
        loop_agent_tx
            .send(AgentEvent::AssistantText {
                text: "next".into(),
            })
            .await
            .unwrap();
        expect_text(&mut a, "next").await;
        expect_text(&mut b, "next").await;

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn dropping_one_controller_keeps_the_rest() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (a, a_ui) = try_attach(&ctl_tx).await;
        let (mut b, _b_ui) = try_attach(&ctl_tx).await;

        drop(a);
        drop(a_ui);

        loop_agent_tx
            .send(AgentEvent::Notice {
                log: true,
                text: "still here".into(),
            })
            .await
            .unwrap();
        match b.recv().await {
            Some(ControllerEvent::Notice { text }) => assert_eq!(text, "still here"),
            other => panic!("B expected live Notice after A dropped, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn slow_controller_does_not_block_others_or_the_loop() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            mut loop_ui_rx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        // Bound but never drained.
        let (_a_slow, _a_ui) = try_attach(&ctl_tx).await;
        let (mut b, b_ui) = try_attach(&ctl_tx).await;

        for i in 0..100 {
            loop_agent_tx
                .send(AgentEvent::AssistantText {
                    text: i.to_string(),
                })
                .await
                .unwrap();
        }
        for i in 0..100 {
            expect_text(&mut b, &i.to_string()).await;
        }

        b_ui.send(UiEvent::UserMessage {
            text: "drive".into(),
        })
        .await
        .unwrap();
        match loop_ui_rx.recv().await {
            Some((_, UiEvent::UserMessage { text })) => assert_eq!(text, "drive"),
            other => panic!("loop expected driven UserMessage, got {other:?}"),
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn late_attach_replays_with_others_present() {
        let BareBroker {
            handle,
            agent_tx: loop_agent_tx,
            task: broker_task,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (mut a, _a_ui) = try_attach(&ctl_tx).await;
        loop_agent_tx
            .send(AgentEvent::AssistantText { text: "one".into() })
            .await
            .unwrap();
        loop_agent_tx
            .send(AgentEvent::AssistantText { text: "two".into() })
            .await
            .unwrap();
        expect_text(&mut a, "one").await;
        expect_text(&mut a, "two").await;

        let (mut b, _b_ui) = try_attach(&ctl_tx).await;
        expect_text(&mut b, "one").await;
        expect_text(&mut b, "two").await;

        loop_agent_tx
            .send(AgentEvent::Notice {
                log: true,
                text: "live".into(),
            })
            .await
            .unwrap();
        for (who, ev) in [("A", a.recv().await), ("B", b.recv().await)] {
            match ev {
                Some(ControllerEvent::Notice { text }) => assert_eq!(text, "live"),
                other => panic!("{who} expected live Notice, got {other:?}"),
            }
        }

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn multi_driver_flips_on_second_distinct_driving_attach() {
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            task: broker_task,
            multi_driver: multi,
            ..
        } = spawn_bare_broker(Vec::new());
        let ctl_tx = handle.ctl_tx;

        let (_a, _a_ui) = try_attach_as(&ctl_tx, "alice").await;
        assert!(!multi.load(Ordering::Relaxed), "one driver → solo");

        let (_w, _w_ui) = try_attach_with(&ctl_tx, ClientProfile::watch_only()).await;
        let (_a2, _a2_ui) = try_attach_as(&ctl_tx, "alice").await;
        assert!(
            !multi.load(Ordering::Relaxed),
            "watch-only and same-name attaches don't make a session multi-driver"
        );

        let (_b, _b_ui) = try_attach_as(&ctl_tx, "bob").await;
        assert!(
            multi.load(Ordering::Relaxed),
            "a second distinct driving sender flips the flag"
        );

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    #[tokio::test]
    async fn multi_driver_seeds_from_replay_senders() {
        let seed = vec![
            ControllerEvent::UserMessage {
                text: "hi".into(),
                sender: "alice".into(),
                role: SenderRole::Supervisor,
            },
            ControllerEvent::UserMessage {
                text: "yo".into(),
                sender: "bob".into(),
                role: SenderRole::Supervisor,
            },
        ];
        let BareBroker {
            handle,
            agent_tx: _agent_tx,
            task: broker_task,
            multi_driver: multi,
            ..
        } = spawn_bare_broker(seed);
        let ctl_tx = handle.ctl_tx;

        // The flag is set before the select loop; one attach round-trip proves it ran.
        let (_a, _a_ui) = try_attach(&ctl_tx).await;
        assert!(
            multi.load(Ordering::Relaxed),
            "two distinct persisted senders → multi from the start"
        );

        ctl_tx.send(HostCommand::Quit).unwrap();
        broker_task.await.unwrap();
    }

    fn agent(name: &str) -> ClientIdentity {
        ClientIdentity {
            kind: ClientKind::Agent,
            name: name.into(),
            session_id: None,
            task: None,
        }
    }

    #[tokio::test]
    async fn a_peer_with_a_human_attached_is_not_its_supervisor() {
        let bb = spawn_bare_broker(Vec::new());
        let _human = bb.handle.attach(ClientIdentity::human("h")).await.unwrap();
        let (_peer, supervised) = bb.handle.attach_peer(agent("a")).await.unwrap();
        assert!(!supervised);
        bb.task.abort();
    }

    #[tokio::test]
    async fn only_the_first_peer_of_an_unanswered_session_supervises() {
        let bb = spawn_bare_broker(Vec::new());
        let (_first, first) = bb.handle.attach_peer(agent("a")).await.unwrap();
        let (_second, second) = bb.handle.attach_peer(agent("b")).await.unwrap();
        assert!(first && !second);
        bb.task.abort();
    }

    #[tokio::test]
    async fn a_departed_answerer_leaves_supervision_open() {
        let bb = spawn_bare_broker(Vec::new());
        drop(bb.handle.attach(ClientIdentity::human("h")).await.unwrap());
        let (_peer, supervised) = bb.handle.attach_peer(agent("a")).await.unwrap();
        assert!(supervised);
        bb.task.abort();
    }

    #[tokio::test]
    async fn racing_peers_yield_exactly_one_supervisor() {
        let bb = spawn_bare_broker(Vec::new());
        let attaches = (0..8).map(|i| {
            let handle = bb.handle.clone();
            tokio::spawn(async move { handle.attach_peer(agent(&format!("p{i}"))).await })
        });
        let mut controllers = Vec::new();
        for task in attaches.collect::<Vec<_>>() {
            controllers.push(task.await.unwrap().unwrap());
        }
        assert_eq!(controllers.iter().filter(|(_, s)| *s).count(), 1);
        bb.task.abort();
    }

    #[tokio::test]
    async fn the_answerer_count_follows_attach_and_detach() {
        let bb = spawn_bare_broker(Vec::new());
        let count = bb.handle.answerers().await.unwrap();
        let wait = |count: &watch::Receiver<usize>, want: usize| {
            let mut count = count.clone();
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    count.wait_for(|n| *n == want),
                )
                .await
                .expect("count never reached the expected value")
                .unwrap();
            }
        };

        let (supervisor, granted) = bb.handle.attach_peer(agent("a")).await.unwrap();
        assert!(granted);
        wait(&count, 1).await;
        let (peer, granted) = bb.handle.attach_peer(agent("b")).await.unwrap();
        assert!(!granted);
        let watcher = bb
            .handle
            .attach_as(ClientIdentity::human("w"), ClientProfile::watch_only())
            .await
            .unwrap();
        drop(peer);
        drop(watcher);
        assert_eq!(*count.borrow(), 1, "plain peers and watchers don't answer");

        let human = bb
            .handle
            .attach_as(ClientIdentity::human("h"), ClientProfile::human())
            .await
            .unwrap();
        wait(&count, 2).await;
        drop(supervisor);
        wait(&count, 1).await;
        drop(human);
        wait(&count, 0).await;
        bb.task.abort();
    }

    fn text(ev: Option<ControllerEvent>) -> String {
        match ev {
            Some(ControllerEvent::AssistantText { text }) => text,
            other => panic!("expected AssistantText, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_broker_assigns_each_sender_its_role() {
        use crate::core::peer::PeerRegistration;

        let mut bb = spawn_bare_broker(Vec::new());
        // First, while nothing answers prompts, so it is granted supervision.
        let (supervisor, granted) = bb.handle.attach_peer(agent("parent")).await.unwrap();
        assert!(granted);
        let (dialer, granted) = bb.handle.attach_peer(agent("dialer")).await.unwrap();
        assert!(!granted);
        let human = bb.handle.attach(ClientIdentity::human("h")).await.unwrap();
        let child = bb
            .handle
            .attach_live(
                agent("child"),
                PeerRegistration::back_profile(true),
                PeerRegistration::back_role(true),
            )
            .await
            .unwrap();
        let plain = bb.handle.attach(agent("plain")).await.unwrap();
        let mut observer = bb
            .handle
            .attach_as(ClientIdentity::human("w"), ClientProfile::watch_only())
            .await
            .unwrap();

        for (ctrl, name, want) in [
            (&supervisor, "parent", SenderRole::Supervisor),
            (&dialer, "dialer", SenderRole::Peer),
            (&human, "h", SenderRole::Supervisor),
            (&child, "child", SenderRole::Supervised),
            (&plain, "plain", SenderRole::Peer),
        ] {
            ctrl.ui_tx
                .send(UiEvent::UserMessage { text: name.into() })
                .await
                .unwrap();
            match bb.loop_ui_rx.recv().await {
                Some((Some(author), UiEvent::UserMessage { .. })) => {
                    assert_eq!(author.who.name, name);
                    assert_eq!(author.role, want, "{name} to the loop");
                }
                other => panic!("expected {name}'s message, got {other:?}"),
            }
            match observer.events.recv().await {
                Some(ControllerEvent::UserMessage { sender, role, .. }) => {
                    assert_eq!(sender, name);
                    assert_eq!(role, want, "{name} in the echo");
                }
                other => panic!("expected {name}'s echo, got {other:?}"),
            }
        }
        bb.task.abort();
    }

    #[test]
    fn a_user_message_without_a_role_reads_as_supervisor() {
        let ev: ControllerEvent =
            serde_json::from_str(r#"{"UserMessage":{"text":"hi","sender":"alice"}}"#).unwrap();
        match ev {
            ControllerEvent::UserMessage { role, .. } => assert_eq!(role, SenderRole::Supervisor),
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_peer_attach_gets_live_events_only_and_a_human_the_replay() {
        let bb = spawn_bare_broker(vec![ControllerEvent::AssistantText { text: "old".into() }]);
        let (mut dialer, _) = bb.handle.attach_peer(agent("a")).await.unwrap();
        let mut back = bb
            .handle
            .attach_live(agent("b"), ClientProfile::agent(), SenderRole::Peer)
            .await
            .unwrap();
        let mut human = bb.handle.attach(ClientIdentity::human("h")).await.unwrap();

        bb.agent_tx
            .send(AgentEvent::AssistantText { text: "new".into() })
            .await
            .unwrap();
        assert_eq!(text(human.events.recv().await), "old");
        for ctrl in [&mut human, &mut dialer, &mut back] {
            assert_eq!(text(ctrl.events.recv().await), "new");
        }
        bb.task.abort();
    }

    #[tokio::test]
    async fn a_peer_attach_still_gets_a_prompt_awaiting_an_answer() {
        let bb = spawn_bare_broker(Vec::new());
        let ask = |id: &str| {
            let (respond, _) = oneshot::channel();
            AgentEvent::PermissionRequest {
                tool_use_id: id.into(),
                tool_name: "Bash".into(),
                summary: id.into(),
                respond,
            }
        };
        let human = bb.handle.attach(ClientIdentity::human("h")).await.unwrap();
        let mut watcher = bb
            .handle
            .attach_as(ClientIdentity::human("w"), ClientProfile::watch_only())
            .await
            .unwrap();
        let mut next = async || {
            tokio::time::timeout(std::time::Duration::from_secs(5), watcher.events.recv())
                .await
                .expect("watcher timeout")
                .unwrap()
        };
        bb.agent_tx.send(ask("answered")).await.unwrap();
        assert!(matches!(
            next().await,
            ControllerEvent::PermissionRequest { .. }
        ));
        human
            .ui_tx
            .send(UiEvent::PermissionResponse {
                tool_use_id: "answered".into(),
                allow: true,
            })
            .await
            .unwrap();
        assert!(matches!(
            next().await,
            ControllerEvent::PermissionResolved { .. }
        ));
        drop(human);
        bb.agent_tx.send(ask("open")).await.unwrap();
        assert!(matches!(
            next().await,
            ControllerEvent::PermissionRequest { .. }
        ));

        let (mut peer, _) = bb.handle.attach_peer(agent("a")).await.unwrap();
        match peer.events.recv().await {
            Some(ControllerEvent::PermissionRequest { tool_use_id, .. }) => {
                assert_eq!(tool_use_id, "open")
            }
            other => panic!("expected the open prompt, got {other:?}"),
        }
        assert!(peer.events.try_recv().is_err(), "nothing else is replayed");
        bb.task.abort();
    }
}
