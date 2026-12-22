use std::time::Duration;

use tokio::sync::mpsc;

use crate::core::agent::supervision::{CheckIn, PeerInput};
use crate::core::events::{AgentEvent, ControllerEvent};
use crate::core::peer::{PeerId, PeerRegistration, PeerSet, PeerSignal, PeerStreams, Registered};

// Above the Bash, MCP and model API timeouts, so a child that is merely slow never trips it.
const PEER_SILENCE_LIMIT: Duration = Duration::from_secs(15 * 60);
const WATCHDOG_PERIOD: Duration = Duration::from_secs(60);

// The broker's side of the peer edges: it reads every edge's events and registers the
// edges added at runtime, so narration and disconnects are live mid-turn.
pub(crate) struct BrokerPeers {
    set: PeerSet,
    streams: PeerStreams,
    register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
    // Check-ins and alerts wait for the loop's next idle moment.
    inputs: mpsc::UnboundedSender<PeerInput>,
    // A stopped or wedged child can't report itself, so its silence is watched for here.
    watchdog: tokio::time::Interval,
}

pub(crate) enum PeerUpdate {
    RosterChanged,
    // Notices for clients, and input to hand to the loop once they're recorded.
    Observed {
        notices: Vec<AgentEvent>,
        input: Option<PeerInput>,
    },
}

impl BrokerPeers {
    pub(crate) fn new(
        set: PeerSet,
        register_rx: Option<mpsc::UnboundedReceiver<PeerRegistration>>,
        inputs: mpsc::UnboundedSender<PeerInput>,
    ) -> Self {
        let mut watchdog = tokio::time::interval_at(
            tokio::time::Instant::now() + WATCHDOG_PERIOD,
            WATCHDOG_PERIOD,
        );
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            streams: PeerStreams::new(set.clone()),
            set,
            register_rx,
            inputs,
            watchdog,
        }
    }

    // The next thing any peer edge or the registrar did.
    pub(crate) async fn next(&mut self) -> PeerUpdate {
        tokio::select! {
            signal = self.streams.next() => match signal {
                PeerSignal::RosterChanged => PeerUpdate::RosterChanged,
                PeerSignal::Event(pid, ev) => {
                    let (notices, input) = supervise_peer_event(&self.set, pid, ev);
                    PeerUpdate::Observed { notices, input }
                }
            },
            reg = recv_registration(&mut self.register_rx) => {
                let notices = match reg {
                    Some(reg) => take_registration(reg, &self.set),
                    None => {
                        self.register_rx = None;
                        Vec::new()
                    }
                };
                PeerUpdate::Observed { notices, input: None }
            }
            _ = self.watchdog.tick() => silence_update(&self.set),
        }
    }

    pub(crate) fn forward(&self, input: Option<PeerInput>) {
        if let Some(input) = input {
            let _ = self.inputs.send(input);
        }
    }

    // A child's return edge is queued alongside its task, so registrations are taken
    // before any input is forwarded: the edge must be usable from the first request.
    pub(crate) fn drain_registrations(&mut self) -> Vec<AgentEvent> {
        let mut notices = Vec::new();
        while let Some(reg) = self.register_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
            notices.extend(take_registration(reg, &self.set));
        }
        notices
    }
}

// Several peers silent at one tick share one alert, so the model gets one turn for them.
fn silence_update(peers: &PeerSet) -> PeerUpdate {
    let mut notices = Vec::new();
    let mut lines = Vec::new();
    for (name, session, quiet) in peers.take_silent(PEER_SILENCE_LIMIT) {
        let minutes = quiet.as_secs() / 60;
        tracing::warn!(peer = %name, session = session.as_deref().map(tracing::field::display), minutes, "supervised peer silent mid-turn");
        notices.push(AgentEvent::Notice {
            log: true,
            text: format!("[peer {name}] mid-turn with no activity for {minutes} min"),
        });
        lines.push(format!(
            "[peer {name}]{} has been mid-turn with no activity for {minutes} min; it may be hung. Inspect it with InspectSession `log`, message it, or dismiss it.",
            session.map(|s| format!(" (session {s})")).unwrap_or_default()
        ));
    }
    let input = (!lines.is_empty()).then(|| PeerInput::Alert(lines.join("\n")));
    PeerUpdate::Observed { notices, input }
}

// Pends forever without a registrar, so the select arm stays quiet for a peerless session.
async fn recv_registration(
    rx: &mut Option<mpsc::UnboundedReceiver<PeerRegistration>>,
) -> Option<PeerRegistration> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

// Only a supervised peer's permission requests become check-ins; answering others would
// let e.g. a child rubber-stamp its parent's gated calls via first-responder-wins.
pub(crate) fn supervise_peer_event(
    peers: &PeerSet,
    pid: PeerId,
    ev: Option<ControllerEvent>,
) -> (Vec<AgentEvent>, Option<PeerInput>) {
    let name = peers.display_name(pid);
    if let Some(ev) = &ev {
        peers.observe(pid, ev);
    }
    match ev {
        // `None` from `disconnect`: the edge was dismissed or replaced, not lost.
        None => {
            let supervised = peers.is_supervised(pid);
            let session = peers.session_id(pid);
            match peers.disconnect(pid) {
                Some(name) => {
                    // Notices never reach the model, so a lost child would leave a
                    // headless parent waiting on it forever.
                    let alert = supervised.then(|| {
                        PeerInput::Alert(format!(
                            "[peer {name}]{} disconnected unexpectedly (its process exited or the connection was lost). Revive it with Spawn `revive` or carry on without it.",
                            session.map(|s| format!(" (session {s})")).unwrap_or_default()
                        ))
                    });
                    (
                        vec![AgentEvent::Notice {
                            log: true,
                            text: format!("[peer {name}] disconnected"),
                        }],
                        alert,
                    )
                }
                None => (Vec::new(), None),
            }
        }
        Some(ControllerEvent::PermissionRequest {
            tool_use_id,
            tool_name,
            summary,
        }) => {
            if !peers.is_supervised(pid) {
                return (Vec::new(), None);
            }
            tracing::info!(
                peer = %name,
                session = peers.session_id(pid).map(tracing::field::display),
                tool = %tool_name,
                tool_use_id = %tool_use_id,
                "check-in requested"
            );
            let notice = AgentEvent::PeerActivity {
                text: format!("[peer {name}] checks in — {tool_name}: {summary}"),
                peer: name,
            };
            let checkin = CheckIn {
                pid,
                tool_use_id,
                tool_name,
                summary,
            };
            (vec![notice], Some(PeerInput::CheckIn(checkin)))
        }
        Some(ControllerEvent::SessionInfo { summary, .. }) => {
            peers.set_summary(pid, summary);
            (Vec::new(), None)
        }
        Some(other) => {
            if let Some(line) = activity_line(&other) {
                peers.record_activity(pid, &line);
            }
            // An unsupervised peer's activity belongs to its own session; narrating it
            // would flood this session's clients. Errors are rare and always surfaced.
            let narrate =
                peers.is_supervised(pid) || matches!(other, ControllerEvent::Error { .. });
            let Some(text) = narrate.then(|| peer_notice(&name, &other)).flatten() else {
                return (Vec::new(), None);
            };
            let (kind, tool) = match &other {
                ControllerEvent::AssistantText { .. } => ("text", None),
                ControllerEvent::ToolUseStart { name, .. } => ("tool_use", Some(name)),
                ControllerEvent::PermissionResolved { tool_name, .. } => {
                    ("permission_resolved", Some(tool_name))
                }
                _ => ("error", None),
            };
            tracing::info!(
                peer = %name,
                session = peers.session_id(pid).map(tracing::field::display),
                kind,
                tool = tool.map(tracing::field::display),
                "peer activity"
            );
            let notice = match other {
                ControllerEvent::Error { .. } => AgentEvent::Notice { log: false, text },
                _ => AgentEvent::PeerActivity { peer: name, text },
            };
            (vec![notice], None)
        }
    }
}

// Resolves the "connecting…" line on both sides.
fn take_registration(reg: PeerRegistration, peers: &PeerSet) -> Vec<AgentEvent> {
    let name = reg.who.name.clone();
    let (registered, backfill) = register_edge(reg, peers);
    let text = match registered {
        Registered::Added(_) => format!("connected to peer {name}"),
        Registered::Replaced(id) => format!(
            "replaced the unsupervised edge to {} with a {} one",
            peers.display_name(id),
            peers.role(id)
        ),
        Registered::Rejected(id) => format!(
            "already connected to {} ({})",
            peers.display_name(id),
            peers.role(id)
        ),
    };
    let mut out = vec![AgentEvent::Notice { log: true, text }];
    out.extend(backfill);
    out
}

// Every edge registers here, whether the registrar or the Spawn tool brought it. A newly
// supervised child's panel gets its history back; that panel is empty here, since until
// now the edge was absent (its panel removed with it) or unsupervised (never narrated).
pub(crate) fn register_edge(
    mut reg: PeerRegistration,
    peers: &PeerSet,
) -> (Registered, Vec<AgentEvent>) {
    const BACKFILL_LINES: usize = 300;
    let name = reg.who.name.clone();
    let session = reg.who.session_id.clone();
    let supervised = reg.supervised;
    let history = std::mem::take(&mut reg.history);
    let registered = peers.register(reg);
    tracing::info!(
        peer = %name,
        session = session.as_deref().map(tracing::field::display),
        supervised,
        outcome = match registered {
            Registered::Added(_) => "added",
            Registered::Replaced(_) => "replaced",
            Registered::Rejected(_) => "rejected",
        },
        "peer edge registered"
    );
    if !supervised || matches!(registered, Registered::Rejected(_)) {
        return (registered, Vec::new());
    }
    let lines: Vec<String> = history
        .iter()
        .filter_map(|ev| peer_notice(&name, ev))
        .collect();
    let skip = lines.len().saturating_sub(BACKFILL_LINES);
    let backfill = lines
        .into_iter()
        .skip(skip)
        .map(|text| AgentEvent::PeerActivity {
            peer: name.clone(),
            text,
        })
        .collect();
    (registered, backfill)
}

// Unprefixed: the check-in header already names the peer.
fn activity_line(ev: &ControllerEvent) -> Option<String> {
    match ev {
        ControllerEvent::AssistantText { text } => Some(format!("said: {text}")),
        // "requested", not "ran": ToolUseStart fires before the peer's permission gate,
        // so past tense would claim the very call being judged already executed.
        ControllerEvent::ToolUseStart {
            name: tool,
            summary,
            ..
        } => Some(format!("requested {tool}: {summary}")),
        ControllerEvent::ToolResult {
            content, is_error, ..
        } => {
            if *is_error {
                let first = content.lines().next().unwrap_or("");
                Some(format!("-> error: {first}"))
            } else {
                Some("-> ok".to_string())
            }
        }
        _ => None,
    }
}

// Text is clipped: a notice is a glance, the full report arrives via MessagePeer.
pub(crate) fn peer_notice(name: &str, ev: &ControllerEvent) -> Option<String> {
    const NOTICE_CHARS_CAP: usize = 160;
    match ev {
        ControllerEvent::AssistantText { text } => {
            let mut t: String = text.chars().take(NOTICE_CHARS_CAP).collect();
            if t.chars().count() < text.chars().count() {
                t.push('…');
            }
            Some(format!("[peer {name}] {t}"))
        }
        ControllerEvent::ToolUseStart {
            name: tool,
            summary,
            ..
        } => Some(format!("[peer {name}] uses {tool}: {summary}")),
        ControllerEvent::PermissionResolved { tool_name, allow } => Some(format!(
            "[peer {name}] {} {tool_name}",
            if *allow { "allowed" } else { "denied" }
        )),
        ControllerEvent::Error { message } => Some(format!("[peer {name}] error: {message}")),
        _ => None,
    }
}
