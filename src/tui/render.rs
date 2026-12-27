use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::coding::tools;
use crate::core::{HandoffStatus, ModelInfo, SenderRole};

use super::app::{App, LogEntry, Mode, PairScope};
use super::input::wrap_input;
use super::markdown;
use super::text::{
    centered_rect, emit_collapsed_result, emit_expanded_result, emit_expanded_thinking,
    first_content_line, sanitize_span_text, truncate_chars,
};
use super::theme::TRUECOLOR;
use super::{MAX_INPUT_LINES, SPINNER_FRAMES};

const PANEL_SPLIT_MIN_WIDTH: u16 = 100;
const MAX_PEER_STATUS_ROWS: usize = 3;
const GUEST_PILL: &str = " guest: leaving keeps the session running ";

// Follows the tail until the reader scrolls up, and resumes once they scroll back down.
fn settle_scroll(scroll: &mut usize, follow: &mut bool, max: usize) {
    if *follow || *scroll >= max {
        *scroll = max;
        *follow = true;
    }
}

// Each log entry's rendered lines and wrapped row count at one width, so a frame wraps
// only what changed rather than the whole log.
#[derive(Default)]
pub(super) struct RowCache {
    width: u16,
    expanded: bool,
    entries: Vec<CachedEntry>,
}

struct CachedEntry {
    lines: Vec<Line<'static>>,
    rows: usize,
    // A pending tool call's spinner moves every frame, so it is re-rendered until its
    // result lands.
    animated: bool,
}

impl RowCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn drain_front(&mut self, n: usize) {
        self.entries.drain(..n.min(self.entries.len()));
    }

    fn rows(&self) -> usize {
        self.entries.iter().map(|e| e.rows).sum()
    }
}

fn wrapped_rows(lines: &[Line<'static>], width: u16) -> usize {
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width)
}

// The lines of the entries overlapping rows `top..top + height`, and where `top` falls
// within the first of them. Wrapping is per line, so this renders exactly as the full log
// would scrolled to `top`.
fn visible_slice<'a>(
    entries: impl Iterator<Item = (&'a [Line<'static>], usize)>,
    top: usize,
    height: usize,
) -> (Vec<Line<'static>>, u16) {
    let mut out = Vec::new();
    let mut offset = None;
    let mut start = 0;
    for (lines, rows) in entries {
        if start >= top + height {
            break;
        }
        let end = start + rows;
        if end > top {
            offset.get_or_insert(top.saturating_sub(start));
            out.extend_from_slice(lines);
        }
        start = end;
    }
    let offset = u16::try_from(offset.unwrap_or(0)).unwrap_or(u16::MAX);
    (out, offset)
}

impl App {
    // `width` is the log viewport's inner width — collapsed lines truncate to it.
    #[cfg(test)]
    fn render_log(&self, width: usize) -> Vec<Line<'static>> {
        let mut out = if self.splash {
            self.splash_lines(width)
        } else {
            Vec::new()
        };
        out.extend(self.render_entries(&self.log, width, self.theme.notice));
        out
    }

    // Brings `cache` in line with `entries`; the caller has cleared it if entries were
    // replaced rather than appended to.
    fn refresh_cache(&self, cache: &mut RowCache, entries: &[LogEntry], width: u16, info: Style) {
        if cache.width != width || cache.expanded != self.expanded {
            cache.clear();
            cache.width = width;
            cache.expanded = self.expanded;
        }
        cache.entries.truncate(entries.len());
        let render = |entry: &LogEntry| {
            let lines = self.render_entries(std::slice::from_ref(entry), width as usize, info);
            CachedEntry {
                rows: wrapped_rows(&lines, width),
                lines,
                animated: matches!(entry, LogEntry::ToolCall { result: None, .. }),
            }
        };
        for (entry, cached) in entries.iter().zip(cache.entries.iter_mut()) {
            if cached.animated {
                *cached = render(entry);
            }
        }
        let have = cache.entries.len();
        cache.entries.extend(entries[have..].iter().map(render));
    }

    // `info` styles Info lines: notices in the main log, muted in the denser peer panels.
    fn render_entries(
        &self,
        entries: &[LogEntry],
        width: usize,
        info: Style,
    ) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for entry in entries {
            match entry {
                LogEntry::Blank => out.push(Line::from("")),
                LogEntry::User { text, sender, role } => {
                    let style = match role {
                        SenderRole::Supervisor => self.theme.sender_supervisor,
                        SenderRole::Supervised => self.theme.sender_supervised,
                        SenderRole::Peer => self.theme.sender_peer,
                    };
                    // An empty sender (an unattributed replayed entry) renders as an own
                    // turn rather than a stray " > ".
                    let prefix = if sender.is_empty() || *sender == self.self_name {
                        "> ".to_string()
                    } else {
                        format!("{sender} > ")
                    };
                    let mut lines = text.lines();
                    out.push(Line::from(vec![
                        Span::styled(prefix, style),
                        Span::raw(sanitize_span_text(lines.next().unwrap_or(""))),
                    ]));
                    for line in lines {
                        out.push(Line::from(format!("  {}", sanitize_span_text(line))));
                    }
                }
                LogEntry::Assistant(text) => out.extend(markdown::render(text, &self.theme, width)),
                LogEntry::Thinking(text) => {
                    let style = self.theme.thinking;
                    if self.expanded {
                        emit_expanded_thinking(&mut out, text, &self.theme);
                    } else {
                        let marker = "✻ Thinking… ";
                        let first = sanitize_span_text(first_content_line(text));
                        let preview =
                            truncate_chars(&first, width.saturating_sub(marker.chars().count()));
                        out.push(Line::from(vec![
                            Span::styled(marker, style),
                            Span::styled(preview, style),
                        ]));
                    }
                }
                LogEntry::ToolCall {
                    id: _,
                    name,
                    summary,
                    result,
                } => {
                    let (bullet, bullet_style) = match result {
                        None => (
                            SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()],
                            self.theme.pending,
                        ),
                        Some(o) if o.is_error => ('⏺', self.theme.error),
                        Some(_) => ('⏺', self.theme.success),
                    };
                    // Sanitize before measuring so a tab/newline in the summary can't garble the row.
                    let summary_flat = sanitize_span_text(summary);
                    let header_summary = if self.expanded {
                        summary_flat
                    } else {
                        // bullet+space (2) + name + parens (2)
                        truncate_chars(
                            &summary_flat,
                            width.saturating_sub(name.chars().count() + 4),
                        )
                    };
                    out.push(Line::from(vec![
                        Span::styled(format!("{bullet} "), bullet_style),
                        Span::styled(name.clone(), Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(format!("({header_summary})")),
                    ]));
                    match result {
                        None => out.push(Line::from(Span::styled("  ⎿ running…", self.theme.hint))),
                        Some(outcome) => {
                            let elbow_style = if outcome.is_error {
                                self.theme.error
                            } else {
                                self.theme.muted
                            };
                            if self.expanded || tools::always_expand(name) {
                                emit_expanded_result(
                                    &mut out,
                                    &outcome.content,
                                    elbow_style,
                                    &self.theme,
                                );
                            } else {
                                // Errors always preview, even for count-only tools.
                                let preview = outcome.is_error || tools::preview_output(name);
                                emit_collapsed_result(
                                    &mut out,
                                    &outcome.content,
                                    elbow_style,
                                    width,
                                    preview,
                                    &self.theme,
                                );
                            }
                        }
                    }
                }
                LogEntry::Usage {
                    in_tokens,
                    out_tokens,
                    cache_write,
                    cache_read,
                } => {
                    out.push(Line::from(Span::styled(
                        usage_line(*in_tokens, *out_tokens, *cache_write, *cache_read),
                        self.theme.muted,
                    )));
                }
                LogEntry::Allow(name) => {
                    out.push(Line::from(Span::styled(
                        format!("✓ {name}"),
                        self.theme.success,
                    )));
                }
                LogEntry::Deny(name) => {
                    out.push(Line::from(Span::styled(
                        format!("✗ {name}"),
                        self.theme.error,
                    )));
                }
                LogEntry::Info(text) => {
                    out.push(Line::from(Span::styled(
                        format!("ℹ {}", sanitize_span_text(text)),
                        info,
                    )));
                }
                LogEntry::Warn(text) => {
                    out.push(Line::from(Span::styled(
                        format!("⚠ {}", sanitize_span_text(text)),
                        self.theme.warn,
                    )));
                }
                LogEntry::Error(text) => {
                    out.push(Line::from(Span::styled(
                        format!("✗ {}", sanitize_span_text(text)),
                        self.theme.error,
                    )));
                }
            }
        }
        out
    }

    fn splash_lines(&self, width: usize) -> Vec<Line<'static>> {
        let muted = self.theme.muted;
        let accent = self.theme.accent;
        let info: Vec<(&str, Style, bool)> = [
            (concat!("v", env!("CARGO_PKG_VERSION")), accent, false),
            (self.model.as_str(), muted, false),
            (self.cwd_display.as_str(), muted, true),
            (self.git_branch.as_deref().unwrap_or(""), muted, false),
        ]
        .into_iter()
        .filter(|(s, ..)| !s.is_empty())
        .collect();
        let fit = |max: usize| -> Vec<Span<'static>> {
            info.iter()
                .map(|&(s, style, keep_tail)| {
                    let s = if keep_tail {
                        truncate_chars_left(s, max)
                    } else {
                        truncate_chars(s, max)
                    };
                    Span::styled(s, style)
                })
                .collect()
        };
        let indent = || Span::raw(" ".repeat(INDENT));
        let below = |out: &mut Vec<Line<'static>>| {
            let items = fit(width.saturating_sub(INDENT));
            out.extend(items.into_iter().map(|s| Line::from(vec![indent(), s])));
        };

        let logo_width = LOGO[0].chars().count();
        let mut out = Vec::new();
        if width < INDENT + logo_width {
            out.push(Line::from(vec![indent(), Span::styled("nudge", accent)]));
            below(&mut out);
        } else {
            let logo = self.logo_lines().into_iter().map(|row| {
                let mut spans = vec![indent()];
                spans.extend(row);
                spans
            });
            let side_room = width - INDENT - logo_width;
            if side_room >= INFO_GAP + 12 {
                let longest = info.iter().map(|(s, ..)| s.chars().count()).max();
                let items = fit(longest.unwrap_or(0).min(side_room - INFO_GAP));
                for (i, mut spans) in logo.enumerate() {
                    if let Some(item) = i.checked_sub(1).and_then(|i| items.get(i)) {
                        spans.push(Span::raw(" ".repeat(INFO_GAP)));
                        spans.push(item.clone());
                    }
                    out.push(Line::from(spans));
                }
            } else {
                out.extend(logo.map(Line::from));
                below(&mut out);
            }
        }

        let key_width = TIPS
            .iter()
            .map(|(k, _)| k.chars().count())
            .max()
            .unwrap_or(0)
            + 2;
        let tips: Vec<String> = TIPS
            .iter()
            .map(|(key, what)| format!("{key:<key_width$}{what}"))
            .collect();
        let tips_width = tips.iter().map(|t| t.chars().count()).max().unwrap_or(0);
        if INDENT + tips_width <= width {
            out.push(Line::from(""));
            for tip in tips {
                out.push(Line::from(vec![indent(), Span::styled(tip, muted)]));
            }
        }
        out.push(Line::from(""));
        out
    }

    fn logo_lines(&self) -> Vec<Vec<Span<'static>>> {
        logo_lines(&self.theme)
    }

    fn context_window(&self) -> Option<u64> {
        self.models
            .iter()
            .find(|m| m.id == self.model)
            .and_then(|m| m.context_window)
    }

    fn card_lines(&self, width: usize) -> Vec<Line<'static>> {
        let row = |out: &mut Vec<Line<'static>>, label: &str, value: &str, style: Style| {
            let spans = vec![
                Span::styled(format!("{label:<LABEL_WIDTH$}"), self.theme.keys),
                Span::styled(sanitize_span_text(value), style),
            ];
            out.extend(wrap_spans(spans, width, LABEL_WIDTH));
        };
        let heading = |out: &mut Vec<Line<'static>>, title: &'static str| {
            out.push(Line::from(""));
            out.push(Line::from(Span::styled(title, self.theme.accent)));
        };
        let none = || Line::from(Span::styled("none", self.theme.hint));
        let hint = self.theme.hint;

        let mut out = Vec::new();
        if width >= LOGO[0].chars().count() {
            out.extend(self.logo_lines().into_iter().map(Line::from));
        }
        out.push(Line::from(vec![
            Span::styled("nudge", self.theme.accent),
            Span::styled(concat!(" v", env!("CARGO_PKG_VERSION")), self.theme.muted),
        ]));
        if let Some(summary) = &self.summary {
            row(&mut out, "summary", summary, hint);
        }

        heading(&mut out, "Session");
        let name = self.session_name.as_deref().unwrap_or("unnamed");
        row(&mut out, "name", name, hint);
        row(&mut out, "id", &self.session_id, hint);
        let role = if self.is_owner { "owner" } else { "guest" };
        row(
            &mut out,
            "you",
            &format!("{role} · {}", self.self_name),
            hint,
        );
        let modes: Vec<&str> = [("auto", self.auto), ("yolo", self.yolo)]
            .into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect();
        let mode = if modes.is_empty() {
            "normal".to_string()
        } else {
            modes.join(" + ")
        };
        row(&mut out, "mode", &mode, hint);

        heading(&mut out, "Model");
        let model = match self.models.iter().find(|m| m.id == self.model) {
            Some(m) => format!("{} ({})", m.label, m.id),
            None => self.model.clone(),
        };
        row(&mut out, "model", &model, self.theme.header_model);
        row(&mut out, "thinking", &self.thinking_display, hint);
        let used = tokens(self.context_tokens);
        let context = match self.context_window().filter(|w| *w > 0) {
            Some(w) => format!(
                "{used} / {} ({}%)",
                tokens(w),
                (self.context_tokens * 100 + w / 2) / w
            ),
            None => used,
        };
        row(&mut out, "context", &context, hint);

        heading(&mut out, "Workspace");
        row(&mut out, "dir", &self.cwd_display, hint);
        match &self.git_branch {
            Some(branch) => row(&mut out, "git", branch, self.theme.header_branch),
            None => row(&mut out, "git", "not a repo", self.theme.muted),
        }
        row(&mut out, "platform", &self.platform, hint);

        heading(&mut out, "Peers");
        if self.peers.is_empty() {
            out.push(none());
        }
        for peer in &self.peers {
            let (label, style) = if peer.supervised {
                ("supervised", self.theme.sender_supervised)
            } else {
                ("unsupervised", self.theme.sender_peer)
            };
            out.extend(wrap_spans(
                vec![
                    Span::styled(sanitize_span_text(&peer.name), self.theme.keys),
                    Span::raw("  "),
                    Span::styled(label, style),
                ],
                width,
                2,
            ));
            if let Some(id) = &peer.session_id {
                row(&mut out, "session", id, hint);
            }
            if let Some(summary) = &peer.summary {
                row(&mut out, "summary", summary, hint);
            } else if let Some(task) = &peer.task {
                let task = task.split_whitespace().collect::<Vec<_>>().join(" ");
                let spans = |task: &str| {
                    vec![
                        Span::styled(format!("{:<LABEL_WIDTH$}", "task"), self.theme.keys),
                        Span::styled(sanitize_span_text(task), hint),
                    ]
                };
                let mut lines = wrap_spans(spans(&task), width, LABEL_WIDTH);
                // A spawn task can be pages long; the summary replaces it once known.
                if lines.len() > 2 {
                    lines = wrap_spans(spans(&task), width.saturating_sub(1), LABEL_WIDTH);
                    lines.truncate(2);
                    lines[1].push_span(Span::styled("…", hint));
                }
                out.extend(lines);
            }
        }

        heading(&mut out, "MCP servers");
        if self.mcp.is_empty() {
            out.push(none());
        }
        for server in &self.mcp {
            let (state, style) = if server.loaded {
                ("loaded", self.theme.success)
            } else {
                ("not loaded", self.theme.muted)
            };
            out.extend(wrap_spans(
                vec![
                    Span::styled(sanitize_span_text(&server.name), self.theme.keys),
                    Span::raw("  "),
                    Span::styled(state, style),
                ],
                width,
                2,
            ));
        }
        out
    }

    // QR forced black-on-white: the Dense1x2 half-blocks only scan when drawn
    // dark-on-light, so a light-on-dark terminal would otherwise invert it.
    fn pair_panel_body(&self, inner_width: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let (label, scan_hint) = match self.pair_scope {
            PairScope::Full => (
                "full-access — full control",
                "Scan to control from your phone",
            ),
            PairScope::Watch => (
                "watch-only — observe, cannot drive",
                "Scan to watch from another phone",
            ),
            PairScope::Agent => (
                "agent-peer — connect a peer agent",
                "Give this code to a peer's human for /connect-peer",
            ),
        };
        out.push(Line::from(Span::styled(
            label.to_string(),
            self.theme.pair_label,
        )));
        let qr_style = Style::default().fg(Color::Black).bg(Color::White);
        if let Some(qr) = self.visible_pairing_qr() {
            for line in qr.lines() {
                out.push(Line::from(Span::styled(line.to_string(), qr_style)));
            }
        }
        out.push(Line::from(""));
        if let Some(code) = self.visible_pairing_code() {
            // Hand-wrap so the Paragraph needs no `Wrap` (which would mangle the QR rows).
            let w = inner_width.max(1);
            let chars: Vec<char> = code.chars().collect();
            for chunk in chars.chunks(w) {
                let s: String = chunk.iter().collect();
                out.push(Line::from(Span::styled(s, self.theme.muted)));
            }
        }
        out.push(Line::from(""));
        let footer = if let Some(next) = self.next_pairing_scope() {
            format!(
                "{scan_hint} · w = {} · Enter = foreground · Ctrl-C = quit",
                next.label()
            )
        } else {
            format!("{scan_hint} · Enter = foreground · Ctrl-C = quit")
        };
        out.push(Line::from(Span::styled(footer, self.theme.keys)));
        out
    }

    // Background panel when there's no scannable QR (dialing/failed/no relay/guest).
    fn background_banner_body(&self) -> Vec<Line<'static>> {
        let hint = Line::from(Span::styled(
            "Enter = foreground · Ctrl-C = quit",
            self.theme.keys,
        ));
        if self.pairing_qr.is_some() {
            let msg = match &self.handoff_status {
                Some(HandoffStatus::Failed(e)) => Line::from(Span::styled(
                    format!("relay unreachable — phone handoff unavailable ({e})"),
                    self.theme.error,
                )),
                _ => Line::from(Span::styled("connecting to relay…", self.theme.muted)),
            };
            vec![msg, hint]
        } else if self.is_owner {
            vec![
                Line::from(Span::styled(
                    "backgrounded — phone handoff off (set NUDGE_RELAY to enable it)",
                    self.theme.muted,
                )),
                hint,
            ]
        } else {
            vec![Line::from(Span::styled(
                "⏸  backgrounded — Enter to foreground · Ctrl-C to quit",
                self.theme.muted,
            ))]
        }
    }

    fn help_lines(&self) -> Vec<Line<'static>> {
        let catalog = self
            .commands
            .iter()
            .filter(|c| !LOCAL_COMMANDS.iter().any(|(name, _)| *name == c.name))
            .map(|c| {
                let what = c
                    .usage
                    .split_once(" — ")
                    .map_or(&*c.usage, |(_, what)| what);
                (c.name.clone(), what.to_string())
            });
        let commands: Vec<(String, String)> = LOCAL_COMMANDS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .chain(catalog)
            .collect();
        let editing = if self.vim.is_some() {
            &VIM_KEYS[..]
        } else {
            &EDITING_KEYS[..]
        };
        let keys: Vec<(String, String)> = editing
            .iter()
            .chain(&KEYS)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let width = commands
            .iter()
            .chain(&keys)
            .map(|(k, _)| k.chars().count())
            .max()
            .unwrap_or(0)
            + 2;
        let mut out = Vec::new();
        for (heading, rows) in [("Commands", commands), ("Keys", keys)] {
            if !out.is_empty() {
                out.push(Line::from(""));
            }
            out.push(Line::from(Span::styled(heading, self.theme.accent)));
            for (key, what) in rows {
                out.push(Line::from(vec![
                    Span::styled(format!("{key:<width$}"), self.theme.keys),
                    Span::styled(what, self.theme.hint),
                ]));
            }
        }
        out.push(Line::from(""));
        out.push(Line::from(Span::styled("Esc close", self.theme.muted)));
        out
    }

    fn panel<'a>(&self, title: impl Into<Line<'a>>) -> Block<'a> {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(self.theme.border)
            .title(title)
    }

    // One row per connected subagent: its latest activity.
    fn peer_status_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut rows: Vec<Line<'static>> = self
            .peer_panels
            .iter()
            .filter(|p| self.peers.iter().any(|i| i.supervised && i.name == p.name))
            .filter_map(|p| {
                let (last, style) = match p.log.last()? {
                    LogEntry::Info(t) => (t, self.theme.muted),
                    LogEntry::Warn(t) => (t, self.theme.warn),
                    _ => return None,
                };
                let name = format!("▸ {}", p.name);
                let row = format!("{name}: {}", sanitize_span_text(last));
                let row = truncate_chars(&row, width);
                let split = row
                    .char_indices()
                    .nth(name.chars().count())
                    .map_or(row.len(), |(i, _)| i);
                let (name, activity) = row.split_at(split);
                Some(Line::from(vec![
                    Span::styled(name.to_string(), self.theme.sender_supervised),
                    Span::styled(activity.to_string(), style),
                ]))
            })
            .collect();
        if rows.len() > MAX_PEER_STATUS_ROWS {
            let more = rows.len() - MAX_PEER_STATUS_ROWS;
            rows.truncate(MAX_PEER_STATUS_ROWS);
            rows.push(Line::styled(format!("  +{more} more"), self.theme.muted));
        }
        rows
    }

    fn render_peer_panel(&mut self, f: &mut ratatui::Frame, i: usize, area: Rect) {
        let mut block = self
            .panel(format!(" {} ", self.peer_panels[i].name))
            .border_style(self.theme.accent)
            .title_bottom(
                Line::styled("Tab next · PgUp/PgDn scroll · Esc close", self.theme.muted)
                    .right_aligned(),
            );
        if self.peer_panels.len() > 1 {
            block = block.title(
                Line::styled(
                    format!(" {}/{} ", i + 1, self.peer_panels.len()),
                    self.theme.muted,
                )
                .right_aligned(),
            );
        }
        let inner = block.inner(area);
        let mut cache = std::mem::take(&mut self.peer_panels[i].cache);
        self.refresh_cache(
            &mut cache,
            &self.peer_panels[i].log,
            inner.width,
            self.theme.muted,
        );
        let height = inner.height as usize;
        let panel = &mut self.peer_panels[i];
        settle_scroll(
            &mut panel.scroll,
            &mut panel.follow,
            cache.rows().saturating_sub(height),
        );
        let entries = cache.entries.iter().map(|e| (e.lines.as_slice(), e.rows));
        let (lines, offset) = visible_slice(entries, panel.scroll, height);
        panel.cache = cache;
        self.panel_area = area;
        let para = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((offset, 0));
        f.render_widget(Clear, area);
        f.render_widget(para.block(block), area);
    }

    // Leaves the panel's scroll alone, so refocusing restores the reader's place.
    fn render_collapsed_panel(&self, f: &mut ratatui::Frame, i: usize, area: Rect) {
        let panel = &self.peer_panels[i];
        let block = self.panel(format!(" {} ", panel.name));
        let last = panel
            .log
            .last()
            .map(std::slice::from_ref)
            .unwrap_or_default();
        let lines = self.render_entries(last, block.inner(area).width as usize, self.theme.muted);
        f.render_widget(Clear, area);
        f.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn header(&self) -> Line<'static> {
        // Leading badge so the role survives title clipping on narrow terminals.
        let (badge, badge_style) = if self.is_owner {
            (" owner ", self.theme.badge_owner)
        } else {
            (" guest ", self.theme.badge_guest)
        };
        let mut spans = vec![Span::styled(badge, badge_style)];
        if self.auto {
            spans.push(Span::styled(" AUTO ", self.theme.badge_auto));
        }
        if self.yolo {
            spans.push(Span::styled(" YOLO ", self.theme.badge_yolo));
        }
        let session_label = self.session_name.as_deref().unwrap_or(&self.session_id);
        spans.extend([
            Span::raw(" "),
            Span::styled("nudge", self.theme.accent),
            Span::raw(format!(" · {session_label} · ")),
            Span::styled(self.model.clone(), self.theme.header_model),
        ]);
        Line::from(spans)
    }

    pub(super) fn render(&mut self, f: &mut ratatui::Frame) {
        // Grow the input box up to MAX_INPUT_LINES post-wrap rows, then scroll inside it.
        let input_inner_width = f.area().width.saturating_sub(2).max(1) as usize;
        let (input_rows, cursor_row, cursor_col) =
            wrap_input(&self.input, self.cursor, input_inner_width);
        let total_input_lines = match &self.vim {
            Some(vim) => vim.wrapped_rows(input_inner_width),
            None => input_rows.len(),
        };
        let visible_input_lines = total_input_lines.clamp(1, MAX_INPUT_LINES);
        let input_height = (visible_input_lines as u16) + 2;
        // Scroll keeps the cursor on the last visible row when below the window.
        let max_scroll = total_input_lines.saturating_sub(MAX_INPUT_LINES);
        let input_scroll = cursor_row
            .saturating_sub(MAX_INPUT_LINES - 1)
            .min(max_scroll) as u16;
        self.input_view_width = input_inner_width;

        let prompt = match &self.pending {
            Some(p) if self.mode == Mode::Foreground => {
                let mut body = vec![
                    Line::from(vec![
                        Span::styled("Tool: ", Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(p.tool_name.clone()),
                    ]),
                    Line::from(""),
                ];
                for line in p.summary.lines() {
                    body.push(Line::from(sanitize_span_text(line)));
                }
                body.push(Line::from(""));
                let para = Paragraph::new(body).wrap(Wrap { trim: false });
                let rows = para.line_count(input_inner_width as u16) as u16;
                Some((para, rows))
            }
            _ => None,
        };

        // The QR panel replaces the input box; the log shrinks (Min(0)) rather than
        // being taken over.
        let show_qr = self.mode == Mode::Background
            && self.visible_pairing_qr().is_some()
            && matches!(self.handoff_status, Some(HandoffStatus::Connected));
        let (log_constraint, bottom_height) = if show_qr {
            let qr_rows = self
                .visible_pairing_qr()
                .map(|q| q.lines().count())
                .unwrap_or(0);
            let code_rows = self
                .visible_pairing_code()
                .map(|c| c.chars().count().div_ceil(input_inner_width))
                .unwrap_or(0);
            // borders(2) + label(1) + qr + blank(1) + code + blank(1) + hint(1); QR near
            // the top so it survives clipping on a short terminal.
            (Constraint::Min(0), (qr_rows + code_rows + 6) as u16)
        } else if self.mode == Mode::Background {
            (Constraint::Min(3), 4)
        } else if let Some((_, rows)) = &prompt {
            // borders(2) + body + the fixed Allow row, capped at 40% of the frame.
            let cap = (f.area().height * 2 / 5).max(5);
            (Constraint::Min(3), (rows + 3).min(cap))
        } else {
            (Constraint::Min(3), input_height)
        };

        let peer_status = self.peer_status_lines(f.area().width as usize);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                log_constraint,
                Constraint::Length(peer_status.len() as u16),
                Constraint::Length(1),
                Constraint::Length(bottom_height),
            ])
            .split(f.area());

        let mut log_area = chunks[0];
        let status_area = chunks[2];
        let input_area = chunks[3];
        f.render_widget(Paragraph::new(peer_status), chunks[1]);

        // Wide frames split off a column of panels; narrow ones overlay the focused panel.
        let show_panels = self.panels_shown();
        let split_panels = show_panels && f.area().width >= PANEL_SPLIT_MIN_WIDTH;
        let mut panels_area = Rect::default();
        if split_panels {
            let width = (log_area.width * 2 / 5).max(40);
            [log_area, panels_area] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).areas(log_area);
        }

        // The log has only a top border, so terminal selection doesn't pick up `│`.
        let inner_width = log_area.width;
        let visible = log_area.height.saturating_sub(1) as usize;
        let splash = if self.splash {
            self.splash_lines(inner_width as usize)
        } else {
            Vec::new()
        };
        let splash_rows = wrapped_rows(&splash, inner_width);
        let mut cache = std::mem::take(&mut self.log_cache);
        self.refresh_cache(&mut cache, &self.log, inner_width, self.theme.notice);

        // Count post-wrap rows, not source lines: with Wrap a long line spans several
        // rows, and using lines.len() would strand auto-scroll above the true bottom.
        let max_scroll = (splash_rows + cache.rows()).saturating_sub(visible);
        settle_scroll(&mut self.scroll, &mut self.auto_scroll, max_scroll);
        let entries = std::iter::once((splash.as_slice(), splash_rows))
            .chain(cache.entries.iter().map(|e| (e.lines.as_slice(), e.rows)));
        let (lines, offset) = visible_slice(entries, self.scroll, visible);
        self.log_cache = cache;

        let log = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(self.theme.border)
                    .title(self.header()),
            )
            .scroll((offset, 0));
        f.render_widget(log, log_area);

        self.panel_area = Rect::default();
        if split_panels {
            // The focused panel takes what the collapsed ones leave.
            let constraints = (0..self.peer_panels.len()).map(|i| {
                if i == self.panel_focus {
                    Constraint::Min(5)
                } else {
                    Constraint::Length(3)
                }
            });
            let areas = Layout::vertical(constraints).split(panels_area);
            for (i, area) in areas.iter().enumerate() {
                if i == self.panel_focus {
                    self.render_peer_panel(f, i, *area);
                } else {
                    self.render_collapsed_panel(f, i, *area);
                }
            }
        } else if show_panels {
            self.render_peer_panel(f, self.panel_focus, log_area);
        }

        if self.card_open {
            let width = (f.area().width * 35 / 100).max(44).min(f.area().width);
            let area = Rect {
                x: log_area.right() - width,
                width,
                ..log_area
            };
            let panel = self.panel("Session").padding(Padding::horizontal(1));
            let inner = panel.inner(area);
            let body = self.card_lines(inner.width as usize);
            let max_scroll = (body.len() as u16).saturating_sub(inner.height);
            self.card_scroll = self.card_scroll.min(max_scroll);
            self.card_area = area;
            let mut block = panel
                .title_bottom(Line::styled("Ctrl-S / Esc close", self.theme.muted).right_aligned());
            if self.card_scroll > 0 {
                block = block.title(Line::styled("↑ more", self.theme.muted).right_aligned());
            }
            if self.card_scroll < max_scroll {
                block = block.title_bottom(Line::styled("↓ more", self.theme.muted));
            }
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(body)
                    .scroll((self.card_scroll, 0))
                    .block(block),
                area,
            );
        }

        let mut status = ctx_pill(self.context_tokens, self.context_window(), &self.theme);
        status.push(Span::raw(" "));
        if !self.status.is_empty() {
            let frame = SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()];
            status.push(Span::raw(" "));
            status.push(Span::styled(frame.to_string(), self.theme.accent));
            status.push(Span::raw(format!(" {}…", self.status)));
        }
        if !self.auto_scroll && max_scroll > 0 {
            status.push(Span::raw("  "));
            // In vim mode End belongs to the editor; paging to the bottom resumes following.
            status.push(Span::raw(if self.vim.is_some() {
                "(scrolled — PgDn to follow)"
            } else {
                "(scrolled — End to follow)"
            }));
        }
        // Mode tags right-aligned on the status row; when the left side needs the room
        // they drop from the left, thinking first.
        let mut pills = vec![Span::styled(
            format!(" thinking: {} ", self.thinking_display),
            self.theme.pill,
        )];
        if self.expanded {
            pills.push(Span::styled(" expanded ", self.theme.pill));
        }
        // Last, so it is the pill dropped last.
        if !self.is_owner {
            pills.push(Span::styled(GUEST_PILL, self.theme.badge_guest));
        }
        let left_width: usize = status.iter().map(Span::width).sum();
        let status_width = status_area.width as usize;
        let pills_width = |pills: &[Span]| pills.iter().map(|p| p.width() + 1).sum::<usize>() - 1;
        while !pills.is_empty() && left_width + pills_width(&pills) + 2 > status_width {
            pills.remove(0);
        }
        if !pills.is_empty() {
            status.push(Span::raw(
                " ".repeat(status_width - left_width - pills_width(&pills)),
            ));
            for (i, pill) in pills.into_iter().enumerate() {
                if i > 0 {
                    status.push(Span::raw(" "));
                }
                status.push(pill);
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(status)).style(self.theme.muted),
            status_area,
        );

        if show_qr {
            let body = self.pair_panel_body(input_area.width.saturating_sub(2) as usize);
            let panel = Paragraph::new(body).block(self.panel("pair a device"));
            f.render_widget(panel, input_area);
        } else if self.mode == Mode::Background {
            let banner = Paragraph::new(self.background_banner_body())
                .wrap(Wrap { trim: true })
                .block(self.panel("paused"));
            f.render_widget(banner, input_area);
        } else if let (Some((body, rows)), Some(p)) = (prompt, self.pending.as_mut()) {
            let max_scroll = rows.saturating_sub(input_area.height.saturating_sub(3));
            p.scroll = p.scroll.min(max_scroll);
            let title = if max_scroll > 0 {
                "permission (↑/↓ scroll)"
            } else {
                "permission"
            };
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(self.theme.warn)
                .title(Span::styled(
                    title,
                    self.theme.warn.add_modifier(Modifier::BOLD),
                ));
            let [body_area, allow_area] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
                    .areas(block.inner(input_area));
            f.render_widget(block, input_area);
            f.render_widget(body.scroll((p.scroll, 0)), body_area);
            f.render_widget(
                Paragraph::new(Span::styled(
                    "Allow?  [y]es  /  [N]o",
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                allow_area,
            );
        } else if let Some(vim) = self.vim.as_mut() {
            let block = focused_input(&self.theme).title(vim.title(&self.theme));
            let inner = block.inner(input_area);
            f.render_widget(block, input_area);
            vim.render(inner, f.buffer_mut());
        } else {
            // Pre-wrapped into rows (see wrap_input) so the Paragraph needs no `Wrap`,
            // keeping the cursor mapping below exact.
            let input_body: Vec<Line> = input_rows.into_iter().map(Line::from).collect();
            let input = Paragraph::new(input_body).scroll((input_scroll, 0)).block(
                focused_input(&self.theme).title(Line::from(vec![
                    Span::raw("message "),
                    Span::styled("Enter send · Shift+Enter newline · /help", self.theme.hint),
                ])),
            );
            f.render_widget(input, input_area);

            let cursor_row_vis = (cursor_row as u16).saturating_sub(input_scroll);
            f.set_cursor_position(Position {
                x: input_area.x + 1 + cursor_col as u16,
                y: input_area.y + 1 + cursor_row_vis,
            });
        }

        // Pickers would cover the bottom-pane permission prompt, so they wait for its answer.
        if self.pending.is_some() {
            return;
        }

        if let Some(sel) = self.model_picker {
            let popup = centered_rect(50, 30, f.area());
            f.render_widget(Clear, popup);
            let mut body = Vec::new();
            for (i, ModelInfo { label, id, .. }) in self.models.iter().enumerate() {
                let marker = if i == sel { "❯ " } else { "  " };
                let current = if *id == self.model { "  (current)" } else { "" };
                let style = if i == sel {
                    self.theme.selection
                } else {
                    Style::default()
                };
                body.push(Line::from(Span::styled(
                    format!("{marker}{label} - {id}{current}"),
                    style,
                )));
            }
            body.push(Line::from(""));
            body.push(Line::from(Span::styled(
                "↑/↓ move · Enter select · Esc cancel",
                self.theme.muted,
            )));
            let para = Paragraph::new(body).block(self.panel("Select model"));
            f.render_widget(para, popup);
        }

        if self.help_open {
            let popup = centered_rect(90, 90, f.area());
            f.render_widget(Clear, popup);
            let para = Paragraph::new(self.help_lines())
                .wrap(Wrap { trim: false })
                .block(self.panel("Help"));
            f.render_widget(para, popup);
        }

        if let Some((sessions, sel)) = &self.session_picker {
            let popup = centered_rect(60, 40, f.area());
            f.render_widget(Clear, popup);
            let now = chrono::Utc::now().timestamp();
            let mut body = Vec::new();
            for (i, s) in sessions.iter().enumerate() {
                let marker = if i == *sel { "❯ " } else { "  " };
                let name = s
                    .name
                    .clone()
                    .unwrap_or_else(|| s.id.chars().take(8).collect());
                let state = if s.live { "live" } else { "ended" };
                let connected = if s.connected { "  (connected)" } else { "" };
                let style = if i == *sel {
                    self.theme.selection
                } else {
                    Style::default()
                };
                body.push(Line::from(Span::styled(
                    format!(
                        "{marker}{name} - {state} · {} turns · {}{connected}",
                        s.turns,
                        ago(now - s.last_activity)
                    ),
                    style,
                )));
            }
            body.push(Line::from(""));
            body.push(Line::from(Span::styled(
                "↑/↓ move · Enter connect · Esc cancel",
                self.theme.muted,
            )));
            let para = Paragraph::new(body).block(self.panel("Connect a peer session"));
            f.render_widget(para, popup);
        }
    }
}

// `↑1.2k ↓340 · cache 12k`: cache parts only when non-zero.
fn usage_line(in_tokens: u64, out_tokens: u64, cache_write: u64, cache_read: u64) -> String {
    let mut line = format!("↑{} ↓{}", tokens(in_tokens), tokens(out_tokens));
    if cache_read > 0 {
        line.push_str(&format!(" · cache {}", tokens(cache_read)));
    }
    if cache_write > 0 {
        line.push_str(&format!(" · cache write {}", tokens(cache_write)));
    }
    line
}

fn tokens(n: u64) -> String {
    let scaled = |n: u64, unit: u64, suffix: &str| {
        if n < 10 * unit {
            format!("{:.1}{suffix}", n as f64 / unit as f64).replace(".0", "")
        } else {
            format!("{}{suffix}", n / unit)
        }
    };
    match n {
        ..1_000 => n.to_string(),
        1_000..1_000_000 => scaled(n, 1_000, "k"),
        _ => scaled(n, 1_000_000, "M"),
    }
}

// `ctx ▰▰▰▰▰▰▰▰▱▱▱▱▱▱▱▱▱▱▱▱  42%`, or `ctx  84k` when the model's window is unknown. Numbers
// are padded so the status text after it doesn't shift as they grow.
fn ctx_pill(used: u64, window: Option<u64>, theme: &super::theme::Theme) -> Vec<Span<'static>> {
    const CELLS: u64 = 20;
    let normal = Style {
        bg: None,
        ..theme.pill
    };
    let Some(window) = window.filter(|w| *w > 0) else {
        return vec![Span::styled(format!("ctx {:>4}", tokens(used)), normal)];
    };
    let pct = (used * 100 + window / 2) / window;
    let filled = ((used * CELLS + window / 2) / window).min(CELLS) as usize;
    let usage = normal.fg(usage_color(used as f32 / window as f32, theme));
    vec![
        Span::styled("ctx ", normal),
        Span::styled("▰".repeat(filled), usage),
        Span::styled(
            "▱".repeat(CELLS as usize - filled),
            normal.patch(theme.border),
        ),
        Span::styled(format!(" {pct:>3}%"), usage),
    ]
}

// Success to 30%, fading to warn at 70% and error at 90%, as on Android. Colours that
// aren't RGB (256-colour terminals, named theme colours) step instead of fading.
fn usage_color(fraction: f32, theme: &super::theme::Theme) -> Color {
    let fg = |s: Style| s.fg.unwrap_or_default();
    let (success, warn, error) = (fg(theme.success), fg(theme.warn), fg(theme.error));
    let blend = |a, b, t| match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            gradient(&[[r1, g1, b1], [r2, g2, b2]], t)
        }
        _ => a,
    };
    if fraction >= 0.9 {
        error
    } else if fraction >= 0.7 {
        blend(warn, error, (fraction - 0.7) / 0.2)
    } else if fraction > 0.3 {
        blend(success, warn, (fraction - 0.3) / 0.4)
    } else {
        success
    }
}

// Free rather than a method: the vim branch holds `self.vim` mutably.
fn focused_input(theme: &super::theme::Theme) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.accent)
}

fn ago(secs: i64) -> String {
    match secs {
        ..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

// The splash logo, one span list per row; the greeting draws the same art.
pub(super) fn logo_lines(theme: &super::theme::Theme) -> Vec<Vec<Span<'static>>> {
    let logo_width = LOGO[0].chars().count();
    LOGO.iter()
        .map(|row| {
            if *TRUECOLOR {
                row.chars()
                    .enumerate()
                    .map(|(i, c)| {
                        let t = i as f32 / (logo_width - 1) as f32;
                        let color = gradient(&theme.gradient, t);
                        Span::styled(c.to_string(), Style::default().fg(color))
                    })
                    .collect()
            } else {
                vec![Span::styled(*row, theme.logo)]
            }
        })
        .collect()
}

pub(super) const LOGO: [&str; 5] = [
    "                    ██                ",
    "██▀▀█▄  ██  ██  ▄█▀▀██  ▄█▀▀██  ▄█▀▀█▄",
    "██  ██  ██  ██  ██  ██  ██  ██  ██▀▀▀▀",
    "██  ██  ▀█▄▄██  ▀█▄▄██  ▀█▄▄██  ▀█▄▄▄▄",
    "                        ▄▄▄▄█▀        ",
];

const INDENT: usize = 2;
const INFO_GAP: usize = 3;
const LABEL_WIDTH: usize = 10;

const TIPS: [(&str, &str); 6] = [
    ("/connect-peer", "connect to another agent session"),
    ("/yolo · /auto", "switch session mode"),
    ("/model", "switch model"),
    ("Ctrl-G", "open the conversation in your editor"),
    ("/background", "continue on your phone"),
    ("/help", "all commands and keys"),
];

// Handled by the TUI itself; everything else in /help comes from the daemon's catalog.
const LOCAL_COMMANDS: [(&str, &str); 7] = [
    (
        "/model",
        "pick a model from a list; /model <id> switches directly",
    ),
    (
        "/background, /bg",
        "detach this terminal and continue on your phone",
    ),
    ("/view", "open the conversation in your editor"),
    ("/vim", "switch between vim and standard input (remembered)"),
    (
        "/sessions",
        "the session list: start or open another session, this one stays open",
    ),
    ("/help", "this list"),
    ("exit", "quit"),
];

const KEYS: [(&str, &str); 10] = [
    ("Ctrl-O", "expand or collapse tool output and thinking"),
    ("Ctrl-G", "open the conversation in your editor"),
    ("Ctrl-S", "show or hide the session card"),
    (
        "PgUp / PgDn",
        "scroll the session card, else the focused panel, else the log (the mouse wheel too)",
    ),
    (
        "Alt-↑ / Alt-↓",
        "the same, a row at a time (the card or panel only)",
    ),
    ("Ctrl-P", "show or hide the subagent activity panels"),
    ("Tab", "focus the next subagent panel"),
    (
        "Ctrl-T",
        "the greeting, as /sessions: Tab moves between its Ask and Sessions panes, Esc comes back",
    ),
    ("Ctrl-C", "quit"),
    ("Ctrl-D", "quit, when the message box is empty"),
];

const EDITING_KEYS: [(&str, &str); 7] = [
    ("Enter", "send"),
    ("Shift+Enter, \\ Enter", "new line"),
    (
        "↑ / ↓",
        "move between lines, then through your message history",
    ),
    ("Ctrl-A / Ctrl-E", "go to the start / end of the line"),
    ("Ctrl-U / Ctrl-K", "delete to the start / end of the line"),
    ("Ctrl-W", "delete the previous word"),
    ("Home / End", "scroll to the top / follow the newest output"),
];

const VIM_KEYS: [(&str, &str); 4] = [
    ("Esc / i", "normal mode / insert mode"),
    ("Enter", "new line in insert mode, send in normal mode"),
    ("k / j", "message history (normal mode, first / last line)"),
    ("Ctrl-E", "edit the draft in your editor (normal mode)"),
];

fn gradient(stops: &[[u8; 3]], t: f32) -> Color {
    let x = t.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let i = (x as usize).min(stops.len() - 2);
    let f = x - i as f32;
    let (a, b) = (stops[i], stops[i + 1]);
    let mix = |k: usize| (a[k] as f32 + (b[k] as f32 - a[k] as f32) * f) as u8;
    Color::Rgb(mix(0), mix(1), mix(2))
}

// Greedy word wrap that keeps span styles. Continuation rows start `indent` columns in;
// only a word wider than a whole row is broken mid-word.
fn wrap_spans(spans: Vec<Span<'static>>, width: usize, indent: usize) -> Vec<Line<'static>> {
    let new_row = |lines: &mut Vec<Line<'static>>, line: &mut Vec<Span<'static>>| {
        lines.push(Line::from(std::mem::take(line)));
        line.push(Span::raw(" ".repeat(indent)));
    };
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut used = 0;
    let mut fresh = true;
    let mut gap = Span::default();
    for span in spans {
        let mut rest: &str = &span.content;
        while !rest.is_empty() {
            let trimmed = rest.trim_start();
            if trimmed.len() < rest.len() {
                gap = Span::styled(
                    format!("{}{}", gap.content, &rest[..rest.len() - trimmed.len()]),
                    span.style,
                );
                rest = trimmed;
                continue;
            }
            let (word, tail) = rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()));
            rest = tail;
            let gap_width = if fresh { 0 } else { gap.width() };
            let fits_a_row = word.width() <= width.saturating_sub(indent);
            if !fresh && used + gap_width + word.width() > width && fits_a_row {
                new_row(&mut lines, &mut line);
                used = indent;
                fresh = true;
            }
            let pending = std::mem::take(&mut gap);
            if !fresh {
                used += gap_width;
                line.push(pending);
            }
            let mut row_start = if lines.is_empty() { 0 } else { indent };
            let mut piece = String::new();
            for c in word.chars() {
                let w = c.width().unwrap_or(0);
                if used + w > width && used > row_start {
                    line.push(Span::styled(std::mem::take(&mut piece), span.style));
                    new_row(&mut lines, &mut line);
                    used = indent;
                    row_start = indent;
                }
                piece.push(c);
                used += w;
            }
            line.push(Span::styled(piece, span.style));
            fresh = false;
        }
    }
    lines.push(Line::from(line));
    lines
}

fn truncate_chars_left(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        std::iter::once('…')
            .chain(s.chars().skip(n + 1 - max))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::UiConfig;
    use super::*;

    fn app(splash: bool) -> App {
        let mut app = App::new(UiConfig {
            session_id: "s".into(),
            session_name: None,
            auto: false,
            model: "claude-x".into(),
            thinking_display: "".into(),
            pairing_qr: None,
            pairing_code: None,
            pairing_qr_watch: None,
            pairing_code_watch: None,
            pairing_qr_agent: None,
            pairing_code_agent: None,
            is_owner: true,
            user_name: "u".into(),
            models: Vec::new(),
            input_mode: crate::core::store::InputMode::Standard,
            save_input_mode: |_| Ok(()),
            yolo: false,
            splash,
            theme: super::super::theme::Theme::builtin(true),
        });
        app.cwd_display = "~/proj".into();
        app.git_branch = Some("main".into());
        app
    }

    fn log_rows(app: &mut App, width: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        (1..14)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

    fn long_app() -> App {
        let mut app = app(true);
        app.model = "claude-sonnet-4-5-20250929".into();
        app.cwd_display = "~/knowledge_base/LLMwiki-ai_agents/repos/nudge".into();
        app.git_branch = Some("feat/yolo-mode".into());
        app
    }

    #[test]
    fn wide_log_shows_the_info_beside_the_logo_and_the_tips() {
        let rows = log_rows(&mut app(true), 100);
        let info = ["", VERSION, "claude-x", "~/proj", "main"];
        for (row, (logo, item)) in rows.iter().zip(LOGO.iter().zip(info)) {
            let gap = if item.is_empty() { "" } else { "   " };
            assert_eq!(*row, format!("  {logo}{gap}{item}").trim_end());
        }
        assert!(rows[5].is_empty(), "{rows:#?}");
        assert_eq!(rows[6], "  /connect-peer  connect to another agent session");
        assert_eq!(rows[7], "  /yolo · /auto  switch session mode");
        assert_eq!(rows[10], "  /background    continue on your phone");
        assert_eq!(rows[11], "  /help          all commands and keys");
    }

    #[test]
    fn long_cwd_keeps_its_tail_and_long_model_its_head() {
        let rows = log_rows(&mut long_app(), 100);
        assert_eq!(
            rows[2],
            format!("  {}   claude-sonnet-4-5-20250929", LOGO[2])
        );
        assert_eq!(
            rows[3],
            format!(
                "  {}   ~/knowledge_base/LLMwiki-ai_agents/repos/nudge",
                LOGO[3]
            )
        );

        let rows = log_rows(&mut long_app(), 60);
        assert_eq!(rows[2], format!("  {}   claude-sonnet-4-…", LOGO[2]));
        assert_eq!(rows[3], format!("  {}   …ents/repos/nudge", LOGO[3]));
    }

    #[test]
    fn the_sender_prefix_takes_the_role_color_and_the_text_does_not() {
        let mut app = app(false);
        let entries = [
            ("u", SenderRole::Supervisor, "> "),
            ("kid", SenderRole::Supervised, "kid > "),
            ("other", SenderRole::Peer, "other > "),
        ];
        for (sender, role, _) in entries {
            app.push(LogEntry::User {
                text: "hi".into(),
                sender: sender.into(),
                role,
            });
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let theme = super::super::theme::Theme::builtin(true);
        let styles = [
            theme.sender_supervisor,
            theme.sender_supervised,
            theme.sender_peer,
        ];
        for (row, ((_, _, prefix), style)) in entries.iter().zip(styles).enumerate() {
            let y = row as u16 + 1;
            let x = prefix.chars().count() as u16;
            for px in 0..x - 1 {
                assert_eq!(buf[(px, y)].fg, style.fg.unwrap(), "{prefix} at {px}");
                assert!(buf[(px, y)].modifier.contains(Modifier::BOLD), "{prefix}");
            }
            assert_eq!(buf[(x, y)].symbol(), "h");
            assert_eq!(buf[(x, y)].fg, Color::Reset, "{prefix} text");
        }
    }

    #[test]
    fn continuation_lines_are_indented_without_the_prefix() {
        let mut app = app(false);
        app.push(LogEntry::User {
            text: "one\ntwo\nthree".into(),
            sender: "other".into(),
            role: SenderRole::Peer,
        });
        let buf = draw(&mut app, 60, 20);
        let rows = log_rows(&mut app, 60);
        let peer = super::super::theme::Theme::builtin(true).sender_peer;
        assert_eq!(rows[0], "other > one");
        assert_eq!(buf[(0, 1)].fg, peer.fg.unwrap());
        assert_eq!(&rows[1..3], ["  two", "  three"]);
    }

    fn draw(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal.backend().buffer().clone()
    }

    // The first cell of `needle` on row `y`; every glyph on these rows is single-width.
    fn cell_of<'a>(
        buf: &'a ratatui::buffer::Buffer,
        y: u16,
        needle: &str,
    ) -> &'a ratatui::buffer::Cell {
        let row: Vec<&str> = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        let x = row
            .windows(needle.chars().count())
            .position(|w| w.concat() == needle)
            .unwrap_or_else(|| panic!("{needle:?} not on row {y}: {}", row.concat()));
        &buf[(x as u16, y)]
    }

    #[test]
    fn notices_use_notice_in_the_log_and_muted_in_subagent_panels() {
        let mut app = app(false);
        app.push(LogEntry::Info("main note".into()));
        app.handle_agent_event(crate::core::ControllerEvent::Notice {
            text: "[peer c1] panel note".into(),
            peer: Some("c1".into()),
        });
        app.panels_open = true;
        let buf = draw(&mut app, 120, 20);
        let fg_of = |needle: &str| {
            let y = (0..buf.area.height)
                .find(|&y| {
                    let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    row.contains(needle)
                })
                .unwrap_or_else(|| panic!("{needle:?} not drawn"));
            cell_of(&buf, y, needle).fg
        };
        assert_eq!(Some(fg_of("main note")), app.theme.notice.fg);
        assert_eq!(Some(fg_of("panel note")), app.theme.muted.fg);
    }

    #[test]
    fn a_status_row_names_the_subagent_in_teal_and_its_activity_muted_or_warn() {
        let mut app = app(false);
        for (peer, text) in [
            ("c1", "[peer c1] uses Bash: ls"),
            ("c2", "[peer c2] checks in — Bash: rm x"),
        ] {
            app.handle_agent_event(crate::core::ControllerEvent::Notice {
                text: text.into(),
                peer: Some(peer.into()),
            });
        }
        app.peers = ["c1", "c2"]
            .map(|name| crate::core::events::PeerInfo {
                name: name.into(),
                kind: crate::core::ClientKind::Agent,
                supervised: true,
                session_id: None,
                task: None,
                summary: None,
            })
            .into();
        let spans = |width| -> Vec<Vec<(String, Style)>> {
            app.peer_status_lines(width)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| (s.content.to_string(), s.style))
                        .collect()
                })
                .collect()
        };
        let t = &app.theme;
        let s = |text: &str, style| (text.to_string(), style);
        assert_eq!(
            spans(80),
            [
                [
                    s("▸ c1", t.sender_supervised),
                    s(": uses Bash: ls", t.muted)
                ],
                [
                    s("▸ c2", t.sender_supervised),
                    s(": checks in — Bash: rm x", t.warn)
                ],
            ]
        );
        assert_eq!(
            spans(8)[0],
            [s("▸ c1", t.sender_supervised), s(": u…", t.muted)]
        );
        assert_eq!(spans(3)[0], [s("▸ …", t.sender_supervised), s("", t.muted)]);
    }

    #[test]
    fn usage_is_compact_and_shows_cache_only_when_used() {
        assert_eq!(usage_line(12, 340, 0, 0), "↑12 ↓340");
        assert_eq!(usage_line(1_234, 999, 0, 12_345), "↑1.2k ↓999 · cache 12k");
        assert_eq!(
            usage_line(1_000, 2_150_000, 3_000, 0),
            "↑1k ↓2.1M · cache write 3k"
        );
        assert_eq!(tokens(9_999), "10k");
        assert_eq!(tokens(15_000_000), "15M");
    }

    #[test]
    fn log_glyphs_are_single_width() {
        use unicode_width::UnicodeWidthStr;
        for glyph in ["ℹ", "⚠", "✗", "✓", "↑", "↓", "·"] {
            assert_eq!(glyph.width(), 1, "{glyph}");
        }
    }

    #[test]
    fn collapsed_lines_never_wrap() {
        let mut app = app(false);
        let long = "word ".repeat(40);
        app.push(LogEntry::Thinking(long.clone()));
        app.push(LogEntry::ToolCall {
            id: "t".into(),
            name: "Bash".into(),
            summary: long.clone(),
            result: Some(super::super::app::ToolOutcome {
                content: format!("{long}\nsecond line"),
                is_error: false,
            }),
        });
        for width in [40, 80, 120] {
            for line in app.render_log(width) {
                assert!(line.width() <= width, "{width}: {line:?}");
            }
        }
    }

    #[test]
    fn status_row_leads_with_ctx_then_the_spinner_and_right_aligns_pills() {
        let mut app = app(false);
        app.status = "thinking".into();
        app.thinking_display = "summarized".into();
        app.expanded = true;
        app.models = vec![ModelInfo {
            id: "claude-x".into(),
            label: "X".into(),
            context_window: Some(200_000),
        }];
        let buf = draw(&mut app, 80, 10);
        let theme = super::super::theme::Theme::builtin(true);
        // 10 rows: the input box takes the last 3, the status row sits just above it.
        let y = 6;
        let ctx = cell_of(&buf, y, "ctx");
        assert_eq!(
            (ctx.fg, ctx.bg),
            (theme.pill.fg.unwrap(), Color::Reset),
            "ctx has no background"
        );
        assert_eq!(buf[(0, y)].symbol(), "c", "ctx flush left");
        assert_eq!(buf[(31, y)].fg, theme.accent.fg.unwrap(), "spinner");
        for pill in ["thinking: summarized", "expanded"] {
            let cell = cell_of(&buf, y, pill);
            assert_eq!(
                (cell.fg, cell.bg),
                (theme.pill.fg.unwrap(), theme.pill.bg.unwrap())
            );
        }
        assert_eq!(buf[(79, y)].bg, theme.pill.bg.unwrap(), "flush right");
        assert_eq!(buf[(40, y)].bg, Color::Reset, "padding is not a pill");
    }

    #[test]
    fn ctx_pill_formats_and_colours_by_usage() {
        let theme = super::super::theme::Theme::builtin(true);
        let normal = Style {
            bg: None,
            ..theme.pill
        };
        let fg = |s: Style| s.fg.unwrap();
        let (success, warn, error) = (fg(theme.success), fg(theme.warn), fg(theme.error));
        let rgb = |c| match c {
            Color::Rgb(r, g, b) => [r, g, b],
            _ => panic!("{c:?}"),
        };
        let halfway = gradient(&[rgb(success), rgb(warn)], (0.5 - 0.3) / 0.4);
        assert!(halfway != success && halfway != warn);
        let w = Some(200_000);
        for (used, filled, pct, colour) in [
            (0, 0, "  0%", success),
            (40_000, 4, " 20%", success),
            (100_000, 10, " 50%", halfway),
            (140_000, 14, " 70%", warn),
            (180_000, 18, " 90%", error),
            (210_000, 20, "105%", error),
        ] {
            let usage = normal.fg(colour);
            let expected = [
                ("ctx ".to_string(), normal),
                ("▰".repeat(filled), usage),
                ("▱".repeat(20 - filled), normal.patch(theme.border)),
                (format!(" {pct}"), usage),
            ];
            let got: Vec<_> = ctx_pill(used, w, &theme)
                .into_iter()
                .map(|s| (s.content.into_owned(), s.style))
                .collect();
            assert_eq!(got, expected, "{used}");
        }
        for window in [None, Some(0)] {
            assert_eq!(
                ctx_pill(84_000, window, &theme),
                vec![Span::styled("ctx  84k", normal)]
            );
        }
    }

    #[test]
    fn usage_colour_steps_when_the_theme_is_not_rgb() {
        let mut theme = super::super::theme::Theme::builtin(true);
        theme.success = Style::default().fg(Color::Indexed(2));
        theme.warn = Style::default().fg(Color::Indexed(3));
        theme.error = Style::default().fg(Color::Indexed(1));
        for (fraction, colour) in [(0.5, 2), (0.8, 3), (0.9, 1)] {
            assert_eq!(usage_color(fraction, &theme), Color::Indexed(colour));
        }
    }

    #[test]
    fn context_tokens_take_the_latest_usage_or_resume_count() {
        let mut app = app(false);
        for (in_tokens, cache_read) in [(1_000, 0), (200, 1_500)] {
            app.handle_agent_event(crate::core::ControllerEvent::Usage {
                in_tokens,
                out_tokens: 300,
                cache_write: 10,
                cache_read,
            });
        }
        assert_eq!(app.context_tokens, 200 + 1_500 + 10 + 300);

        let before = app.log.len();
        app.handle_agent_event(crate::core::ControllerEvent::ContextTokens { tokens: 84_000 });
        assert_eq!(app.context_tokens, 84_000);
        assert_eq!(app.log.len(), before, "no log line for a resume count");
    }

    #[test]
    fn a_guest_status_row_says_leaving_keeps_the_session_running() {
        let row = |app: &mut App, width: u16| {
            let buf = draw(app, width, 10);
            (0..width).map(|x| buf[(x, 6)].symbol()).collect::<String>()
        };
        let mut app = app(false);
        app.thinking_display = "summarized".into();
        assert!(
            !row(&mut app, 100).contains("guest"),
            "an owner is no guest"
        );

        app.is_owner = false;
        let wide = row(&mut app, 100);
        assert!(wide.ends_with(GUEST_PILL), "{wide}");
        assert!(wide.contains("thinking: summarized"), "{wide}");
        let narrow = row(&mut app, 70);
        assert!(
            narrow.contains(GUEST_PILL.trim()),
            "kept over thinking: {narrow}"
        );
        assert!(!narrow.contains("thinking:"), "{narrow}");
    }

    #[test]
    fn narrow_status_rows_drop_thinking_then_expanded_and_keep_ctx() {
        let mut app = app(false);
        app.status = "thinking".into();
        app.thinking_display = "summarized".into();
        app.expanded = true;
        app.models = vec![ModelInfo {
            id: "claude-x".into(),
            label: "X".into(),
            context_window: Some(200_000),
        }];
        let row = |app: &mut App, width: u16| {
            let buf = draw(app, width, 10);
            (0..width).map(|x| buf[(x, 6)].symbol()).collect::<String>()
        };

        app.context_tokens = 84_000;
        // Left side `ctx bar  ⠋ thinking…` is 42 wide; pills need 33 with the gap, plus
        // a 2-cell margin.
        let cases: [(u16, &[&str]); 4] = [
            (77, &["thinking: summarized", "expanded"]),
            (76, &["expanded"]),
            (54, &["expanded"]),
            (53, &[]),
        ];
        for (width, shown) in cases {
            let row = row(&mut app, width);
            assert!(
                row.starts_with("ctx ▰▰▰▰▰▰▰▰▱▱▱▱▱▱▱▱▱▱▱▱  42%"),
                "width {width}: {row}"
            );
            for pill in shown {
                assert!(row.contains(pill), "{pill} at width {width}: {row}");
            }
            for pill in ["thinking:", "expanded"] {
                if !shown.iter().any(|s| s.starts_with(pill)) {
                    assert!(!row.contains(pill), "{pill} at width {width}: {row}");
                }
            }
        }
    }

    #[test]
    fn header_segments_take_their_roles() {
        let mut app = app(false);
        let buf = draw(&mut app, 100, 10);
        let theme = super::super::theme::Theme::builtin(true);
        for (needle, style) in [("nudge", theme.accent), ("claude-x", theme.header_model)] {
            let cell = cell_of(&buf, 0, needle);
            assert_eq!(cell.fg, style.fg.unwrap(), "{needle}");
            assert_eq!(cell.modifier, style.add_modifier, "{needle}");
        }
        assert_eq!(cell_of(&buf, 0, "─").fg, theme.border.fg.unwrap());
    }

    #[test]
    fn header_leaves_the_directory_branch_and_platform_to_the_card() {
        let mut app = app(false);
        let buf = draw(&mut app, 160, 10);
        let header: String = (0..160).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(header.contains(" owner  nudge · s · claude-x─"), "{header}");
        for gone in ["~/proj", "main", &app.platform] {
            assert!(!header.contains(gone), "{gone}: {header}");
        }
    }

    fn card_app() -> App {
        use crate::core::events::{McpServerInfo, PeerInfo};
        let mut app = app(false);
        app.card_open = true;
        app.session_name = Some("card-demo".into());
        app.session_id = "0193f6a2-7c1e-7d2b-9a4f-3e5b8c1d2f60".into();
        app.models = vec![ModelInfo {
            id: "claude-x".into(),
            label: "Claude X".into(),
            context_window: Some(200_000),
        }];
        app.context_tokens = 84_000;
        app.thinking_display = "summarized".into();
        let peer = |name: &str, supervised, task: Option<&str>| PeerInfo {
            name: name.into(),
            kind: crate::core::ClientKind::Agent,
            supervised,
            session_id: Some(format!("{name}-session-id")),
            task: task.map(Into::into),
            summary: None,
        };
        app.peers = vec![
            peer(
                "worker",
                true,
                Some("fix the flaky tests in the relay crate and report back\nsecond line"),
            ),
            peer("alice", false, None),
        ];
        app.mcp = vec![
            McpServerInfo {
                name: "xerj".into(),
                description: None,
                loaded: true,
            },
            McpServerInfo {
                name: "everything".into(),
                description: None,
                loaded: false,
            },
        ];
        app
    }

    fn rows_of(buf: &ratatui::buffer::Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn the_card_is_a_right_side_panel_with_logo_metadata_peers_and_mcp() {
        let mut app = card_app();
        app.push(LogEntry::Info("log line under the card".into()));
        let buf = draw(&mut app, 120, 50);
        let rows = rows_of(&buf);
        // 35% of 120 is 42, so the 44-column minimum wins.
        let left: Vec<String> = rows.iter().map(|r| r.chars().take(76).collect()).collect();
        let card: Vec<String> = rows.iter().map(|r| r.chars().skip(76).collect()).collect();
        assert!(card[0].starts_with("╭Session"), "{}", card[0]);
        assert!(card[0].ends_with('╮'), "{}", card[0]);
        assert!(
            left[1].starts_with("ℹ log line under the card"),
            "{}",
            left[1]
        );
        assert_eq!(card[1], format!("│ {:<40} │", LOGO[0]));
        assert_eq!(card[5], format!("│ {:<40} │", LOGO[4]));
        let text = card.join("\n");
        for needle in [
            &format!("nudge {VERSION}"),
            "name      card-demo",
            "id        0193f6a2-7c1e-7d2b-9a4f-3e5b8c",
            "          1d2f60",
            "you       owner · u",
            "mode      normal",
            "model     Claude X (claude-x)",
            "context   84k / 200k (42%)",
            "dir       ~/proj",
            "git       main",
            "worker  supervised",
            "session   worker-session-id",
            "task      fix the flaky tests in the",
            "          relay crate and report back…",
            "alice  unsupervised",
            "xerj  loaded",
            "everything  not loaded",
            "Ctrl-S / Esc close╯",
        ] {
            assert!(text.contains(needle), "{needle} missing:\n{text}");
        }
        assert!(!text.contains("more"), "everything fits: {text}");
        assert!(
            !text.contains("second line"),
            "a task keeps two rows: {text}"
        );
        assert!(!text.contains("summary"), "no summary yet: {text}");
    }

    #[test]
    fn the_card_shows_the_session_summary_and_a_peers_summary_in_place_of_its_task() {
        let mut app = card_app();
        app.summary = Some("Adding session summaries to the card and its peers.".into());
        app.peers[0].summary = Some("Fixing flaky relay tests.".into());
        let card: Vec<String> = rows_of(&draw(&mut app, 120, 50))
            .iter()
            .map(|r| r.chars().skip(76).collect())
            .collect();
        let at = card
            .iter()
            .position(|r| r.contains(&format!("nudge {VERSION}")))
            .unwrap();
        assert!(
            card[at + 1].contains("summary   Adding session summaries to"),
            "{}",
            card[at + 1]
        );
        assert!(
            card[at + 2].contains("          the card and its peers."),
            "{}",
            card[at + 2]
        );
        let text = card.join("\n");
        assert!(
            text.contains("summary   Fixing flaky relay tests."),
            "{text}"
        );
        assert!(
            !text.contains("task "),
            "the summary replaces the task: {text}"
        );
    }

    #[test]
    fn an_overflowing_card_clamps_its_scroll_and_marks_the_hidden_side() {
        let mut app = card_app();
        let card = |app: &mut App| -> Vec<String> {
            rows_of(&draw(app, 120, 30))
                .iter()
                .map(|r| r.chars().skip(76).collect())
                .collect()
        };
        let rows = card(&mut app);
        assert!(rows[0].starts_with("╭Session──"), "{}", rows[0]);
        assert!(rows[25].starts_with("╰↓ more──"), "{}", rows[25]);

        app.card_scroll = u16::MAX;
        let rows = card(&mut app);
        assert!(
            app.card_scroll > 0 && app.card_scroll < 100,
            "{}",
            app.card_scroll
        );
        assert!(rows[0].ends_with("↑ more╮"), "{}", rows[0]);
        assert!(rows[25].starts_with("╰───"), "{}", rows[25]);
        assert!(rows[24].contains("everything  not loaded"), "{}", rows[24]);
    }

    fn wrapped(spans: Vec<Span<'static>>, width: usize, indent: usize) -> Vec<String> {
        wrap_spans(spans, width, indent)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn card_rows_wrap_at_words_under_the_value_column() {
        let row = |value: &str| vec![Span::raw("task      "), Span::raw(value.to_string())];
        assert_eq!(
            wrapped(row("alpha beta gamma delta"), 20, LABEL_WIDTH),
            ["task      alpha beta", "          gamma", "          delta"]
        );

        let words: Vec<String> = (0..40).map(|i| format!("word{i}")).collect();
        let rows = wrapped(row(&words.join(" ")), 30, LABEL_WIDTH);
        assert!(rows.len() > 5);
        for r in &rows[1..] {
            assert!(
                r.starts_with("          ") && !r[10..].starts_with(' '),
                "{r}"
            );
        }
        assert!(rows.iter().all(|r| r.chars().count() <= 30), "{rows:#?}");
        let back: Vec<&str> = rows
            .iter()
            .flat_map(|r| r.split_whitespace())
            .skip(1)
            .collect();
        assert_eq!(back, words);

        assert_eq!(
            wrapped(
                vec![
                    Span::raw("id        "),
                    Span::raw("0193f6a2-7c1e-7d2b-9a4f-3e5b8c1d2f60"),
                ],
                30,
                LABEL_WIDTH
            ),
            [
                "id        0193f6a2-7c1e-7d2b-9",
                "          a4f-3e5b8c1d2f60"
            ]
        );
    }

    #[test]
    fn a_wrapped_peer_header_hangs_by_two_and_keeps_its_styles() {
        let style = Style::default().fg(Color::Green);
        let lines = wrap_spans(
            vec![
                Span::raw("a-very-long-peer-name"),
                Span::raw("  "),
                Span::styled("unsupervised", style),
            ],
            24,
            2,
        );
        let rows: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(rows, ["a-very-long-peer-name", "  unsupervised"]);
        assert_eq!(lines[1].spans.last().unwrap().style, style);
    }

    #[test]
    fn an_empty_card_says_none_and_widens_with_the_frame() {
        let mut app = app(false);
        app.card_open = true;
        let buf = draw(&mut app, 200, 50);
        let rows = rows_of(&buf);
        assert_eq!(rows[0].chars().nth(130), Some('╭'), "35% of 200 is 70");
        let text = rows.join("\n");
        assert_eq!(text.matches("none").count(), 2, "{text}");
        assert!(text.contains("git       main"), "{text}");
    }

    #[test]
    fn the_card_fits_a_frame_narrower_than_its_minimum() {
        let mut app = card_app();
        let rows = rows_of(&draw(&mut app, 30, 20));
        assert!(rows[0].starts_with("╭Session"), "{}", rows[0]);
        assert!(
            rows[1].contains("nudge"),
            "the logo is skipped: {}",
            rows[1]
        );
    }

    #[test]
    fn no_splash_leaves_the_log_empty() {
        let rows = log_rows(&mut app(false), 100);
        assert!(rows.iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn mid_width_log_puts_the_info_below_the_logo_and_drops_the_tips() {
        let rows = log_rows(&mut app(true), 45);
        for (row, logo) in rows.iter().zip(LOGO) {
            assert_eq!(*row, format!("  {logo}").trim_end());
        }
        assert_eq!(
            rows[5..9],
            [
                format!("  {VERSION}"),
                "  claude-x".into(),
                "  ~/proj".into(),
                "  main".into()
            ]
        );
        assert!(rows[9..].iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn narrow_log_falls_back_to_a_one_line_name() {
        let rows = log_rows(&mut long_app(), 30);
        assert_eq!(
            rows[..5],
            [
                "  nudge".to_string(),
                format!("  {VERSION}"),
                "  claude-sonnet-4-5-20250929".into(),
                "  …Mwiki-ai_agents/repos/nudge".into(),
                "  feat/yolo-mode".into(),
            ]
        );
        assert!(rows[5..].iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn splash_never_wraps() {
        let app = long_app();
        for width in [30, 39, 40, 45, 52, 53, 54, 55, 60, 100, 160] {
            let lines = app.render_log(width);
            assert!(lines.iter().all(|l| l.width() <= width), "{width}");
            let rows = Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(width as u16);
            assert_eq!(rows, lines.len(), "{width}");
        }
    }

    // Renders a frame, then checks the log area against the whole log wrapped as one
    // paragraph and scrolled to the same row, which is how it rendered before the cache.
    fn assert_log_matches_full_render(app: &mut App, width: u16) {
        let height = 30;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let log_area = Rect::new(0, 0, width, height - 4);
        let mut want = ratatui::buffer::Buffer::empty(log_area);
        ratatui::widgets::Widget::render(
            Paragraph::new(app.render_log(width as usize))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::TOP)
                        .border_style(app.theme.border)
                        .title(app.header()),
                )
                .scroll((app.scroll as u16, 0)),
            log_area,
            &mut want,
        );
        let got = terminal.backend().buffer();
        for y in 0..log_area.height {
            for x in 0..width {
                assert_eq!(
                    got[(x, y)].symbol(),
                    want[(x, y)].symbol(),
                    "width {width}, scroll {}, cell ({x}, {y})",
                    app.scroll
                );
            }
        }
    }

    fn scroll_to(app: &mut App, row: usize) {
        app.auto_scroll = false;
        app.scroll = row;
    }

    #[test]
    fn the_visible_slice_renders_like_the_whole_log_at_every_width_and_scroll() {
        for splash in [false, true] {
            let mut app = long_session(30);
            app.splash = splash;
            for width in [120, 47, 80] {
                assert_log_matches_full_render(&mut app, width);
                let bottom = app.scroll;
                for row in [0, 1, 7, bottom / 2, bottom.saturating_sub(3)] {
                    scroll_to(&mut app, row);
                    assert_log_matches_full_render(&mut app, width);
                }
                app.auto_scroll = true;
            }
            app.expanded = true;
            assert_log_matches_full_render(&mut app, 80);
            scroll_to(&mut app, 40);
            assert_log_matches_full_render(&mut app, 80);
        }
    }

    #[test]
    fn the_cache_follows_appends_a_tool_result_landing_and_a_reattach() {
        let mut app = long_session(10);
        assert_log_matches_full_render(&mut app, 90);

        app.handle_agent_event(crate::core::ControllerEvent::ToolUseStart {
            id: "late".into(),
            name: "Bash".into(),
            summary: "sleep 1".into(),
        });
        assert_log_matches_full_render(&mut app, 90);
        app.handle_agent_event(crate::core::ControllerEvent::ToolResult {
            id: "late".into(),
            content: "done\n".repeat(4),
            is_error: false,
        });
        assert_log_matches_full_render(&mut app, 90);
        let rows: Vec<String> = log_rows(&mut app, 90);
        assert!(!rows.iter().any(|r| r.contains("running…")), "{rows:#?}");

        app.handle_agent_event(crate::core::ControllerEvent::AssistantText {
            text: "a new reply ".repeat(30),
        });
        assert_log_matches_full_render(&mut app, 90);

        app.enter_foreground();
        app.push(LogEntry::Info("replayed".into()));
        assert_log_matches_full_render(&mut app, 90);
        assert_eq!(app.log_cache.entries.len(), 1);
    }

    #[test]
    fn a_panel_cache_drops_its_front_with_the_capped_log() {
        let mut app = app(false);
        for i in 0..2005 {
            app.handle_agent_event(crate::core::ControllerEvent::Notice {
                text: format!("[peer c1] line {i}"),
                peer: Some("c1".into()),
            });
            if i == 1000 {
                app.panels_open = true;
                log_rows(&mut app, 80);
            }
        }
        log_rows(&mut app, 80);
        let panel = &app.peer_panels[0];
        assert_eq!(panel.cache.entries.len(), panel.log.len());
        for (cached, entry) in panel.cache.entries.iter().zip(&panel.log) {
            let fresh = app.render_entries(
                std::slice::from_ref(entry),
                panel.cache.width as usize,
                app.theme.muted,
            );
            assert_eq!(cached.lines, fresh);
        }
    }

    fn long_session(turns: usize) -> App {
        use super::super::app::ToolOutcome;
        let mut app = app(false);
        let para = "The quick brown fox jumps over the lazy dog while the build runs, ".repeat(6);
        for i in 0..turns {
            app.push(LogEntry::User {
                text: format!("turn {i}: please look at the failing test"),
                sender: "u".into(),
                role: SenderRole::Supervisor,
            });
            app.push(LogEntry::Assistant(format!(
                "## Step {i}\n\n{para}\n\n- {para}\n- `code` and **bold** {para}"
            )));
            app.push(LogEntry::ToolCall {
                id: format!("t{i}"),
                name: "Bash".into(),
                summary: format!("cargo test --workspace -- module_{i} {para}"),
                result: Some(ToolOutcome {
                    content: format!("{para}\n").repeat(5),
                    is_error: false,
                }),
            });
            app.push(LogEntry::Blank);
        }
        app
    }

    fn time_frames(
        app: &mut App,
        width: u16,
        frames: usize,
        step: impl Fn(&mut App, usize),
    ) -> f64 {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 40)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let start = std::time::Instant::now();
        for i in 0..frames {
            step(app, i);
            terminal.draw(|f| app.render(f)).unwrap();
        }
        start.elapsed().as_secs_f64() * 1000.0 / frames as f64
    }

    // `cargo test --release bench_render -- --ignored --nocapture` (or without --release).
    #[test]
    #[ignore]
    fn bench_render() {
        for turns in [100, 500, 2000] {
            let mut app = long_session(turns);
            app.status = "running Bash".into();
            let start = std::time::Instant::now();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
            terminal.draw(|f| app.render(f)).unwrap();
            let cold = start.elapsed().as_secs_f64() * 1000.0;
            let spinner = time_frames(&mut app, 120, 10, |app, _| {
                app.spinner_frame = app.spinner_frame.wrapping_add(1)
            });
            let scroll = time_frames(&mut app, 120, 20, |app, i| {
                if i < 10 {
                    app.auto_scroll = false;
                    app.scroll = app.scroll.saturating_sub(10);
                } else {
                    app.scroll = app.scroll.saturating_add(10);
                }
            });
            for i in 0..turns * 2 {
                app.handle_agent_event(crate::core::ControllerEvent::Notice {
                    text: format!("[peer c1] uses Bash: cargo test {i} {}", "x ".repeat(80)),
                    peer: Some("c1".into()),
                });
            }
            app.panels_open = true;
            let panels = time_frames(&mut app, 160, 10, |app, _| {
                app.spinner_frame = app.spinner_frame.wrapping_add(1)
            });
            let entries = app.log.len();
            println!(
                "{entries} entries: first frame {cold:.1} ms, spinner {spinner:.2} ms/frame, \
                 scroll {scroll:.2} ms/frame, with panels {panels:.2} ms/frame"
            );
        }
    }
}
