use crate::core::ControllerEvent;

use super::app::{App, LogEntry, PeerPanel, PendingPermission, ToolOutcome};

const PANEL_LOG_CAP: usize = 2000;

impl App {
    pub(super) fn handle_agent_event(&mut self, event: ControllerEvent) {
        match event {
            ControllerEvent::Usage {
                in_tokens,
                out_tokens,
                cache_write,
                cache_read,
            } => {
                self.context_tokens = in_tokens + cache_read + cache_write + out_tokens;
                self.push(LogEntry::Usage {
                    in_tokens,
                    out_tokens,
                    cache_write,
                    cache_read,
                });
            }
            ControllerEvent::ContextTokens { tokens } => self.context_tokens = tokens,
            ControllerEvent::AssistantText { text } => {
                self.push(LogEntry::Assistant(text));
                self.push(LogEntry::Blank);
            }
            ControllerEvent::AssistantThinking { text } => {
                self.push(LogEntry::Thinking(text));
                self.push(LogEntry::Blank);
            }
            ControllerEvent::ToolUseStart { id, name, summary } => {
                self.status = format!("running {name}");
                self.push(LogEntry::ToolCall {
                    id,
                    name,
                    summary,
                    result: None,
                });
            }
            ControllerEvent::PermissionRequest {
                tool_use_id,
                tool_name,
                summary,
            } => {
                self.pending = Some(PendingPermission {
                    tool_use_id,
                    tool_name,
                    summary,
                    scroll: 0,
                });
            }
            ControllerEvent::PermissionResolved { tool_name, allow } => {
                // Clear here too: on replay there was no keypress to take `pending`.
                self.pending = None;
                self.push(if allow {
                    LogEntry::Allow(tool_name)
                } else {
                    LogEntry::Deny(tool_name)
                });
            }
            ControllerEvent::UserMessage { text, sender, role } => {
                // Rendered from the broker's echo, so live input and replay share one path;
                // history takes messages from the same path, so each lands exactly once.
                if sender == self.self_name {
                    if self.replay_skip > 0 {
                        self.replay_skip -= 1;
                    } else {
                        self.push_history(text.clone());
                    }
                }
                self.push(LogEntry::User { text, sender, role });
                self.push(LogEntry::Blank);
            }
            ControllerEvent::ToolResult {
                id,
                content,
                is_error,
            } => {
                let outcome = ToolOutcome { content, is_error };
                let idx = self.log.iter().rposition(
                    |e| matches!(e, LogEntry::ToolCall { id: eid, result: None, .. } if *eid == id),
                );
                match idx {
                    Some(i) => {
                        if let LogEntry::ToolCall { result, .. } = &mut self.log[i] {
                            *result = Some(outcome);
                        }
                    }
                    None => {
                        // No pending ToolCall (shouldn't happen) — show it anyway.
                        self.push(LogEntry::ToolCall {
                            id,
                            name: "(unknown tool)".into(),
                            summary: String::new(),
                            result: Some(outcome),
                        });
                    }
                }
                self.push(LogEntry::Blank);
                self.status = "thinking".into();
            }
            ControllerEvent::TurnComplete => {
                self.status.clear();
                if !matches!(self.log.last(), None | Some(LogEntry::Blank)) {
                    self.push(LogEntry::Blank);
                }
            }
            ControllerEvent::MaxIterations => {
                self.push(LogEntry::Warn("hit MAX_ITERATIONS".into()));
                self.status.clear();
            }
            ControllerEvent::Notice {
                text,
                peer: Some(peer),
            } => {
                let prefix = format!("[peer {peer}] ");
                let text = text.strip_prefix(&prefix).unwrap_or(&text).to_string();
                let panel = match self.peer_panels.iter().position(|p| p.name == peer) {
                    Some(i) => &mut self.peer_panels[i],
                    None => {
                        self.peer_panels.push(PeerPanel {
                            name: peer,
                            log: Vec::new(),
                            cache: Default::default(),
                            scroll: 0,
                            follow: true,
                        });
                        self.peer_panels.last_mut().unwrap()
                    }
                };
                // A check-in waits on the parent, so it stands out from the narration.
                let mut lines = text.lines();
                panel.log.extend(lines.next().map(|first| {
                    if first.starts_with("checks in") {
                        LogEntry::Warn(first.to_string())
                    } else {
                        LogEntry::Info(first.to_string())
                    }
                }));
                panel
                    .log
                    .extend(lines.map(|l| LogEntry::Info(l.to_string())));
                let excess = panel.log.len().saturating_sub(PANEL_LOG_CAP);
                panel.log.drain(..excess);
                panel.cache.drain_front(excess);
            }
            ControllerEvent::Notice { text, peer: None } => {
                // One Info row per line — Info flattens newlines, so split to stay readable.
                for line in text.lines() {
                    self.push(LogEntry::Info(line.to_string()));
                }
                self.push(LogEntry::Blank);
            }
            ControllerEvent::Warn { text } => {
                self.push(LogEntry::Warn(text));
                self.push(LogEntry::Blank);
            }
            ControllerEvent::Error { message } => {
                self.push(LogEntry::Error(message));
                self.status.clear();
            }
            ControllerEvent::SessionInfo {
                model,
                cwd,
                git_branch,
                session_id,
                session_name,
                auto,
                yolo,
                summary,
            } => {
                self.model = model;
                self.cwd_display = cwd;
                self.git_branch = git_branch;
                self.session_id = session_id;
                self.session_name = session_name;
                self.summary = summary;
                self.auto = auto;
                self.yolo = yolo;
            }
            ControllerEvent::SessionPicker { sessions } => {
                self.session_picker = Some((sessions, 0));
            }
            // The /model picker renders from the daemon's models, not a compiled-in list.
            ControllerEvent::Capabilities {
                models,
                commands,
                mcp,
                peers,
            } => {
                self.models = models;
                self.commands = commands;
                self.mcp = mcp;
                let focused = self
                    .peer_panels
                    .get(self.panel_focus)
                    .map(|p| p.name.clone());
                self.peer_panels
                    .retain(|p| peers.iter().any(|i| i.supervised && i.name == p.name));
                self.panel_focus = focused
                    .and_then(|name| self.peer_panels.iter().position(|p| p.name == name))
                    .unwrap_or(0);
                self.peers = peers;
            }
        }
    }
}
