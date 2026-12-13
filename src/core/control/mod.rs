use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use crate::core::events::{AgentEvent, ControllerEvent, McpServerInfo, ModelInfo, PeerInfo};
use crate::core::session::{SessionMode, tilde_path};
use crate::core::store::SessionStore;
use crate::llm::{ContentBlock, Message, Provider, Request, Response};

pub(crate) mod command;
mod naming;

pub use command::command_catalog;
use command::{Command, McpCommand};
pub(crate) use command::{pre_approves_permissions, requests_session_picker};
use naming::{fallback_name, short_id, title_from_response, title_prompt};

// What a session is, apart from its conversation (its lifecycle is `store::SessionState`).
// The control plane owns and persists it; the executor reads snapshots.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMeta {
    pub model: String,
    pub mode: SessionMode,
    pub name: Option<String>,
    pub branch: Option<String>,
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
    Named {
        name: String,
        branch: Option<String>,
    },
    // Raised by the work while it runs, e.g. an OAuth authorize URL.
    Event(AgentEvent),
    McpLoaded(String),
}

pub(crate) struct ControlPlane {
    state: watch::Sender<SessionMeta>,
    store: SessionStore,
    mcp: Arc<dyn McpControl>,
    models: Vec<ModelInfo>,
    // The loop's roster as of its last report; peers live in the loop until they move here.
    peers: Vec<PeerInfo>,
    session_id: String,
    cwd: PathBuf,
    // Auto and yolo mode delegate through Spawn, so a session that can't spawn can't use either.
    can_spawn: bool,
    ask: Ask,
    outcomes: mpsc::UnboundedSender<Outcome>,
}

impl ControlPlane {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        state: watch::Sender<SessionMeta>,
        store: SessionStore,
        mcp: Arc<dyn McpControl>,
        models: Vec<ModelInfo>,
        peers: Vec<PeerInfo>,
        session_id: String,
        cwd: PathBuf,
        can_spawn: bool,
        ask: Ask,
    ) -> (Self, mpsc::UnboundedReceiver<Outcome>) {
        let (outcomes, outcomes_rx) = mpsc::unbounded_channel();
        let plane = Self {
            state,
            store,
            mcp,
            models,
            peers,
            session_id,
            cwd,
            can_spawn,
            ask,
            outcomes,
        };
        (plane, outcomes_rx)
    }

    // `None`: not a control-plane command, so it goes to the loop.
    pub(crate) fn command(
        &self,
        line: &str,
        history: &[ControllerEvent],
    ) -> Option<Vec<AgentEvent>> {
        Some(match command::parse(line) {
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
            _ => return None,
        })
    }

    pub(crate) fn apply(&self, outcome: Outcome) -> Vec<AgentEvent> {
        match outcome {
            Outcome::Named { name, branch } => self.finish_rename(name, branch),
            Outcome::Event(ev) => vec![ev],
            Outcome::McpLoaded(text) => vec![notice(text), self.capabilities()],
        }
    }

    pub(crate) fn set_branch(&self, branch: Option<String>) -> Option<AgentEvent> {
        self.update(|s| s.branch = branch)
    }

    // The loop reports its roster wherever it used to emit Capabilities itself.
    pub(crate) fn set_peers(&mut self, peers: Vec<PeerInfo>) -> AgentEvent {
        self.peers = peers;
        self.capabilities()
    }

    fn capabilities(&self) -> AgentEvent {
        AgentEvent::Capabilities {
            commands: command::command_catalog(),
            models: self.models.clone(),
            mcp: self.mcp.catalog(),
            peers: self.peers.clone(),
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
        let state = self.state.borrow().clone();
        let name = match requested {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            // The short id keeps two sessions on the same branch distinct.
            _ => match &state.branch {
                Some(b) => format!("{b}-{}", short_id(&self.session_id)),
                None => {
                    let fallback = fallback_name(&self.cwd, &self.session_id);
                    let Some(prompt) = title_prompt(history) else {
                        return self.finish_rename(fallback, None);
                    };
                    let ask = self.ask.clone();
                    let outcomes = self.outcomes.clone();
                    tokio::spawn(async move {
                        let name = ask(state.model, prompt)
                            .await
                            .ok()
                            .and_then(|r| title_from_response(&r))
                            .unwrap_or(fallback);
                        let _ = outcomes.send(Outcome::Named { name, branch: None });
                    });
                    return Vec::new();
                }
            },
        };
        self.finish_rename(name, state.branch)
    }

    // The Notice matters: the TUI can't know a derived name synchronously.
    fn finish_rename(&self, name: String, branch: Option<String>) -> Vec<AgentEvent> {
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
        changed.then(|| {
            let s = self.state.borrow();
            AgentEvent::SessionInfo {
                model: s.model.clone(),
                cwd: tilde_path(&self.cwd),
                git_branch: s.branch.clone(),
                session_id: self.session_id.clone(),
                session_name: s.name.clone(),
                auto: s.mode == SessionMode::Auto,
                yolo: s.mode == SessionMode::Yolo,
            }
        })
    }
}

fn notice(text: String) -> AgentEvent {
    AgentEvent::Notice { log: true, text }
}
