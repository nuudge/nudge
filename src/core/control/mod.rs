use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{mpsc, watch};

use crate::core::events::{
    AgentEvent, ControllerEvent, McpServerInfo, ModelInfo, PeerInfo, SessionChoice,
};
use crate::core::host::BrokerHandle;
use crate::core::identity::ClientKind;
use crate::core::peer::{PeerDialer, PeerSet, SessionLister};
use crate::core::session::{SessionMode, tilde_path};
use crate::core::store::SessionStore;
use crate::llm::{ContentBlock, Message, Provider, Request, Response};

pub(crate) mod command;
mod naming;
pub(crate) mod peers;
mod summary;

pub use command::command_catalog;
pub(crate) use command::pre_approves_permissions;
use command::{Command, McpCommand};
pub(crate) use naming::short_id;
use naming::{fallback_name, title_from_response, title_prompt};
use summary::{conversation_text, summary_from_response, summary_model, summary_prompt};

// What a session is, apart from its conversation (its lifecycle is `store::SessionState`).
// The control plane owns and persists it; the executor reads snapshots.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMeta {
    pub model: String,
    pub mode: SessionMode,
    pub name: Option<String>,
    pub branch: Option<String>,
    pub summary: Option<String>,
}

pub struct ControlInit {
    // The broker's replay buffer at start.
    pub seed: Vec<ControllerEvent>,
    pub state: SessionMeta,
    // The control plane's own connection; the executor's `Session` keeps another.
    pub store: SessionStore,
    pub mcp: Arc<dyn McpControl>,
    pub models: Vec<ModelInfo>,
}

// The control plane's handle on the MCP registry, which the loop shares for tool calls.
// Supplied by the composition root because `core` doesn't name the registry. Each
// method returns the text the user sees.
pub trait McpControl: Send + Sync {
    fn catalog(&self) -> Vec<McpServerInfo>;
    fn status(&self) -> String;
    fn unload(&self, name: &str) -> String;
    // Connecting can spawn a process or wait on an OAuth browser flow, so it runs off
    // the broker; `notify` carries an authorize URL out meanwhile.
    fn load(
        &self,
        name: String,
        notify: mpsc::Sender<AgentEvent>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>>;
}

// One prompt to the model with the given id, run off the broker.
pub(crate) type Ask = Arc<
    dyn Fn(String, String) -> Pin<Box<dyn Future<Output = anyhow::Result<Response>> + Send>>
        + Send
        + Sync,
>;

pub(crate) fn ask_with<P: Provider + Send + Sync + 'static>(provider: Arc<P>) -> Ask {
    Arc::new(move |model, prompt| {
        let provider = provider.clone();
        Box::pin(async move {
            let probe = [Message {
                role: "user".into(),
                content: vec![ContentBlock::Text { text: prompt }],
            }];
            provider
                .complete(&Request {
                    model: &model,
                    max_tokens: 1024,
                    thinking_display: "omitted",
                    system: Vec::new(),
                    tools: Vec::new(),
                    tool_cache_boundary: None,
                    web_search: false,
                    container: None,
                    messages: &probe,
                })
                .await
        })
    })
}

// Results of slow work the control plane spawned, applied when they re-enter the broker.
pub(crate) enum Outcome {
    // A derived name, tagged with the rename that asked for it.
    Named {
        name: String,
        rename: u64,
    },
    // Raised by the work while it runs, e.g. an OAuth authorize URL.
    Event(AgentEvent),
    McpLoaded(String),
    // `None` when the request failed or the reply had no text.
    Summarized(Option<String>),
    // A bare `/connect-peer`'s session list, for the controller that asked.
    Picker {
        requester: u64,
        sessions: anyhow::Result<Vec<SessionChoice>>,
    },
}

// What an outcome produced: events for every client, and a session picker for the one
// controller that asked for it.
#[derive(Default)]
pub(crate) struct Applied {
    pub events: Vec<AgentEvent>,
    pub picker: Option<(u64, Vec<SessionChoice>)>,
}

pub(crate) struct ControlParts {
    pub state: watch::Sender<SessionMeta>,
    pub store: SessionStore,
    pub mcp: Arc<dyn McpControl>,
    pub models: Vec<ModelInfo>,
    pub peers: PeerSet,
    // None = this session may not dial peers (e.g. a spawned child).
    pub dialer: Option<PeerDialer>,
    // None = no session picker; set alongside `dialer`.
    pub lister: Option<SessionLister>,
    // This session's own broker, so a dialed peer can attach back.
    pub self_handle: BrokerHandle,
    pub session_id: String,
    pub cwd: PathBuf,
    // Auto and yolo mode delegate through Spawn, so a session that can't spawn can't use either.
    pub can_spawn: bool,
    pub ask: Ask,
    // The replay buffer's length at start.
    pub seed_len: usize,
}

pub(crate) struct ControlPlane {
    state: watch::Sender<SessionMeta>,
    store: SessionStore,
    mcp: Arc<dyn McpControl>,
    models: Vec<ModelInfo>,
    peers: PeerSet,
    dialer: Option<PeerDialer>,
    lister: Option<Arc<SessionLister>>,
    self_handle: BrokerHandle,
    session_id: String,
    cwd: PathBuf,
    can_spawn: bool,
    ask: Ask,
    // Counts renames, so a derived name that arrives after a newer rename is dropped.
    renames: AtomicU64,
    // The replay buffer index the last summary request covered up to.
    summarized: usize,
    // At most one summary request is out, so results land in request order.
    summarizing: bool,
    outcomes: mpsc::UnboundedSender<Outcome>,
}

impl ControlPlane {
    pub(crate) fn new(parts: ControlParts) -> (Self, mpsc::UnboundedReceiver<Outcome>) {
        let (outcomes, outcomes_rx) = mpsc::unbounded_channel();
        // A resumed summary already covers the seeded history.
        let summarized = if parts.state.borrow().summary.is_some() {
            parts.seed_len
        } else {
            0
        };
        let plane = Self {
            state: parts.state,
            store: parts.store,
            mcp: parts.mcp,
            models: parts.models,
            peers: parts.peers,
            dialer: parts.dialer,
            lister: parts.lister.map(Arc::new),
            self_handle: parts.self_handle,
            session_id: parts.session_id,
            cwd: parts.cwd,
            can_spawn: parts.can_spawn,
            ask: parts.ask,
            renames: AtomicU64::new(0),
            summarized,
            summarizing: false,
            outcomes,
        };
        plane.save_branch();
        (plane, outcomes_rx)
    }

    // Every command is answered here; `requester` gets a bare `/connect-peer`'s picker.
    pub(crate) fn command(
        &self,
        line: &str,
        history: &[ControllerEvent],
        requester: u64,
    ) -> Vec<AgentEvent> {
        match command::parse(line) {
            Command::Auto => self.toggle(SessionMode::Auto, "auto"),
            Command::Yolo => self.toggle(SessionMode::Yolo, "yolo"),
            Command::SetModel(model) => self.update(|s| s.model = model).into_iter().collect(),
            Command::ModelUsage => vec![notice("usage: /model <id>".into())],
            Command::Rename(requested) => self.rename(requested, history),
            Command::Mcp(McpCommand::List) => vec![notice(self.mcp.status())],
            Command::Mcp(McpCommand::Usage) => {
                vec![notice("usage: /mcp [load|unload <name>]".into())]
            }
            Command::Mcp(McpCommand::Unload(name)) => {
                vec![notice(self.mcp.unload(&name)), self.capabilities()]
            }
            Command::Mcp(McpCommand::Load(name)) => {
                self.load_mcp(name);
                Vec::new()
            }
            // Lists each peer's task, a message body, so it isn't logged.
            Command::Peers => vec![AgentEvent::Notice {
                log: false,
                text: peer_listing(&self.peers.infos()),
            }],
            Command::ConnectPeer(target) if target.is_empty() => self.list_sessions(requester),
            Command::ConnectPeer(target) => self.dial(target),
            Command::Unknown(cmd) => vec![notice(format!("unknown command: {cmd}"))],
        }
    }

    // The lister reads the store and probes each session's socket, so it runs off the broker.
    fn list_sessions(&self, requester: u64) -> Vec<AgentEvent> {
        let Some(lister) = self.lister.clone() else {
            return vec![notice(
                "peer connections are not available in this session".into(),
            )];
        };
        let outcomes = self.outcomes.clone();
        tokio::spawn(async move {
            let sessions = lister().await;
            let _ = outcomes.send(Outcome::Picker {
                requester,
                sessions,
            });
        });
        Vec::new()
    }

    // The edge arrives through the broker's registrar once the dial completes.
    fn dial(&self, target: String) -> Vec<AgentEvent> {
        let Some(dialer) = &self.dialer else {
            return vec![notice(
                "peer connections are not available in this session".into(),
            )];
        };
        let dialing = dialer(target, self.self_handle.clone());
        let outcomes = self.outcomes.clone();
        tokio::spawn(async move {
            if let Err(e) = dialing.await {
                let _ = outcomes.send(Outcome::Event(notice(format!(
                    "could not connect to peer: {e:#}"
                ))));
            }
        });
        vec![notice("connecting to peer…".into())]
    }

    // The sessions to offer, other than this one, marked when already held. An empty list
    // is reported by the notice instead.
    fn picker(
        &self,
        sessions: anyhow::Result<Vec<SessionChoice>>,
    ) -> (Option<AgentEvent>, Vec<SessionChoice>) {
        let mut sessions = match sessions {
            Ok(sessions) => sessions,
            Err(e) => return (Some(notice(format!("{e:#}"))), Vec::new()),
        };
        let held: std::collections::HashSet<String> = self
            .peers
            .infos()
            .into_iter()
            .filter_map(|p| p.session_id)
            .collect();
        sessions.retain(|c| c.id != self.session_id);
        for c in &mut sessions {
            c.connected = held.contains(&c.id);
        }
        let notice = sessions
            .is_empty()
            .then(|| notice("no other sessions in this directory".into()));
        (notice, sessions)
    }

    pub(crate) fn apply(&mut self, outcome: Outcome) -> Applied {
        let events = match outcome {
            Outcome::Named { name, rename } => {
                // A later rename, explicit or derived, has taken its place.
                if rename != self.renames.load(Ordering::Relaxed) {
                    return Applied::default();
                }
                self.finish_rename(name)
            }
            Outcome::Event(ev) => vec![ev],
            Outcome::McpLoaded(text) => vec![notice(text), self.capabilities()],
            Outcome::Summarized(summary) => {
                self.summarizing = false;
                summary
                    .and_then(|summary| self.set_summary(summary))
                    .into_iter()
                    .collect()
            }
            Outcome::Picker {
                requester,
                sessions,
            } => {
                let (notice, sessions) = self.picker(sessions);
                return Applied {
                    events: notice.into_iter().collect(),
                    picker: (!sessions.is_empty()).then_some((requester, sessions)),
                };
            }
        };
        Applied {
            events,
            picker: None,
        }
    }

    pub(crate) fn set_branch(&self, branch: Option<String>) -> Option<AgentEvent> {
        let changed = self.update(|s| s.branch = branch);
        if changed.is_some() {
            self.save_branch();
        }
        changed
    }

    // The row keeps the last branch seen, so listings stay current without a rename. A
    // lost write only costs a listing its freshness.
    fn save_branch(&self) {
        let Some(branch) = self.state.borrow().branch.clone() else {
            return;
        };
        if let Err(e) = self.store.set_branch(&self.session_id, &branch) {
            tracing::warn!(error = %format!("{e:#}"), "could not save the session branch");
        }
    }

    // Called on a timer, so requests are rate-limited by its period. Failures aren't
    // retried until new text arrives, so an idle session never calls the model.
    pub(crate) fn refresh_summary(&mut self, history: &[ControllerEvent]) {
        let fresh = history[self.summarized..]
            .iter()
            .any(|ev| conversation_text(ev).is_some());
        if self.summarizing || !fresh {
            return;
        }
        let Some(prompt) = summary_prompt(history) else {
            return;
        };
        self.summarized = history.len();
        self.summarizing = true;
        let model = summary_model(&self.models, &self.state.borrow().model);
        let ask = self.ask.clone();
        let outcomes = self.outcomes.clone();
        tokio::spawn(async move {
            let summary = match ask(model, prompt).await {
                Ok(resp) => summary_from_response(&resp),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "summary request failed");
                    None
                }
            };
            let _ = outcomes.send(Outcome::Summarized(summary));
        });
    }

    // The next refresh saves it again, so a failed write only costs a resume its summary.
    fn set_summary(&self, summary: String) -> Option<AgentEvent> {
        if let Err(e) = self.store.set_summary(&self.session_id, &summary) {
            tracing::warn!(error = %format!("{e:#}"), "could not save the session summary");
        }
        self.update(|s| s.summary = Some(summary))
    }

    pub(crate) fn capabilities(&self) -> AgentEvent {
        AgentEvent::Capabilities {
            commands: command::command_catalog(),
            models: self.models.clone(),
            mcp: self.mcp.catalog(),
            peers: self.peers.infos(),
        }
    }

    fn load_mcp(&self, name: String) {
        let mcp = self.mcp.clone();
        let outcomes = self.outcomes.clone();
        tokio::spawn(async move {
            let (notify, mut raised) = mpsc::channel(8);
            let load = mcp.load(name, notify);
            tokio::pin!(load);
            let text = loop {
                tokio::select! {
                    text = &mut load => break text,
                    Some(ev) = raised.recv() => {
                        let _ = outcomes.send(Outcome::Event(ev));
                    }
                }
            };
            while let Ok(ev) = raised.try_recv() {
                let _ = outcomes.send(Outcome::Event(ev));
            }
            let _ = outcomes.send(Outcome::McpLoaded(text));
        });
    }

    fn toggle(&self, target: SessionMode, name: &str) -> Vec<AgentEvent> {
        if !self.can_spawn {
            return vec![notice(format!(
                "{name} mode is not available in this session (it cannot spawn subagents)"
            ))];
        }
        let mode = if self.state.borrow().mode == target {
            SessionMode::Normal
        } else {
            target
        };
        let mut out = Vec::new();
        // The toggle takes effect even if saving fails; only a resume won't restore it.
        if let Err(e) = self.store.set_mode(&self.session_id, mode) {
            out.push(AgentEvent::Error {
                message: format!("couldn't save {name} mode for resume: {e:#}"),
            });
        }
        out.push(notice(match mode {
            SessionMode::Auto => "auto mode on — work is delegated to a supervised subagent and nothing waits on you; skipped steps are listed in the report".into(),
            SessionMode::Yolo => "yolo mode on — your agent's tool calls run without asking; it's encouraged to delegate execution to a supervised subagent".into(),
            SessionMode::Normal => format!("{name} mode off"),
        }));
        out.extend(self.update(|s| s.mode = mode));
        out
    }

    fn rename(&self, requested: Option<String>, history: &[ControllerEvent]) -> Vec<AgentEvent> {
        let rename = self.renames.fetch_add(1, Ordering::Relaxed) + 1;
        let state = self.state.borrow().clone();
        let name = match requested {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            // The short id keeps two sessions on the same branch distinct.
            _ => match &state.branch {
                Some(b) => format!("{b}-{}", short_id(&self.session_id)),
                None => {
                    let fallback = fallback_name(&self.cwd, &self.session_id);
                    let Some(prompt) = title_prompt(history) else {
                        return self.finish_rename(fallback);
                    };
                    let ask = self.ask.clone();
                    let outcomes = self.outcomes.clone();
                    tokio::spawn(async move {
                        let name = ask(state.model, prompt)
                            .await
                            .ok()
                            .and_then(|r| title_from_response(&r))
                            .unwrap_or(fallback);
                        let _ = outcomes.send(Outcome::Named { name, rename });
                    });
                    return Vec::new();
                }
            },
        };
        self.finish_rename(name)
    }

    // The Notice matters: the TUI can't know a derived name synchronously. The branch is
    // read now, since a derived name can arrive after a branch update.
    fn finish_rename(&self, name: String) -> Vec<AgentEvent> {
        let branch = self.state.borrow().branch.clone();
        if let Err(e) = self
            .store
            .set_name(&self.session_id, &name, branch.as_deref())
        {
            return vec![AgentEvent::Error {
                message: format!("rename failed: {e:#}"),
            }];
        }
        let mut out = vec![notice(format!("session renamed to '{name}'"))];
        out.extend(self.update(|s| s.name = Some(name)));
        out
    }

    // Emitting only on change keeps identical SessionInfos out of the replay buffer.
    fn update(&self, change: impl FnOnce(&mut SessionMeta)) -> Option<AgentEvent> {
        let changed = self.state.send_if_modified(|s| {
            let before = s.clone();
            change(s);
            *s != before
        });
        changed.then(|| self.session_info())
    }

    pub(crate) fn session_info(&self) -> AgentEvent {
        let s = self.state.borrow();
        AgentEvent::SessionInfo {
            model: s.model.clone(),
            cwd: tilde_path(&self.cwd),
            git_branch: s.branch.clone(),
            session_id: self.session_id.clone(),
            session_name: s.name.clone(),
            auto: s.mode == SessionMode::Auto,
            yolo: s.mode == SessionMode::Yolo,
            summary: s.summary.clone(),
        }
    }
}

fn notice(text: String) -> AgentEvent {
    AgentEvent::Notice { log: true, text }
}

fn peer_listing(infos: &[PeerInfo]) -> String {
    if infos.is_empty() {
        return "no peers held".to_string();
    }
    let mut lines = vec!["peers:".to_string()];
    for p in infos {
        let kind = match p.kind {
            ClientKind::Agent => "agent",
            ClientKind::Human => "human",
        };
        let role = if p.supervised {
            "supervised"
        } else {
            "unsupervised"
        };
        let mut line = format!("- {} ({kind}, {role})", p.name);
        if let Some(id) = &p.session_id {
            line.push_str(&format!(" — session {id}"));
        }
        if let Some(task) = &p.task {
            let t: String = task.chars().take(80).collect();
            let ellipsis = if t.len() < task.len() { "…" } else { "" };
            line.push_str(&format!(" — task: {t}{ellipsis}"));
        }
        lines.push(line);
    }
    lines.join("\n")
}
