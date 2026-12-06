use std::sync::LazyLock;

use ratatui::layout::{Constraint, Direction, Layout, Position};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::coding::tools;
use crate::core::HandoffStatus;

use super::app::{App, LogEntry, Mode, PairScope};
use super::input::wrap_input;
use super::markdown;
use super::text::{
    centered_rect, emit_collapsed_result, emit_expanded_result, emit_expanded_thinking,
    emit_prefixed, emit_prefixed_lines, first_content_line, sanitize_span_text, truncate_chars,
};
use super::{MAX_INPUT_LINES, SPINNER_FRAMES};

impl App {
    // `width` is the log viewport's inner width — collapsed lines truncate to it.
    fn render_log(&self, width: usize) -> Vec<Line<'static>> {
        let mut out = if self.splash {
            self.splash_lines(width)
        } else {
            Vec::new()
        };
        for entry in &self.log {
            match entry {
                LogEntry::Blank => out.push(Line::from("")),
                LogEntry::User { text, sender } => {
                    // An empty sender (an unattributed replayed entry) renders as an own
                    // turn rather than a stray " > ".
                    let prefix = if sender.is_empty() || *sender == self.self_name {
                        "> ".to_string()
                    } else {
                        format!("{sender} > ")
                    };
                    emit_prefixed(
                        &mut out,
                        text,
                        &prefix,
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    );
                }
                LogEntry::Assistant(text) => {
                    let body = markdown::render(text);
                    emit_prefixed_lines(&mut out, body, "* ", Style::default().fg(Color::Cyan))
                }
                LogEntry::Thinking(text) => {
                    let style = Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::ITALIC | Modifier::DIM);
                    if self.expanded {
                        emit_expanded_thinking(&mut out, text, style);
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
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(o) if o.is_error => ('⏺', Style::default().fg(Color::Red)),
                        Some(_) => ('⏺', Style::default().fg(Color::Green)),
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
                        None => out.push(Line::from(Span::styled(
                            "  ⎿ running…",
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ))),
                        Some(outcome) => {
                            let elbow_style = if outcome.is_error {
                                Style::default().fg(Color::Red)
                            } else {
                                Style::default().fg(Color::DarkGray)
                            };
                            if self.expanded || tools::always_expand(name) {
                                emit_expanded_result(&mut out, &outcome.content, elbow_style);
                            } else {
                                // Errors always preview, even for count-only tools.
                                let preview = outcome.is_error || tools::preview_output(name);
                                emit_collapsed_result(
                                    &mut out,
                                    &outcome.content,
                                    elbow_style,
                                    width,
                                    preview,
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
                        format!(
                            "[usage] in={in_tokens} out={out_tokens} cache_write={cache_write} cache_read={cache_read}"
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                LogEntry::Allow(name) => {
                    out.push(Line::from(Span::styled(
                        format!("[allow] {name}"),
                        Style::default().fg(Color::Green),
                    )));
                }
                LogEntry::Deny(name) => {
                    out.push(Line::from(Span::styled(
                        format!("[deny] {name}"),
                        Style::default().fg(Color::Red),
                    )));
                }
                LogEntry::Info(text) => {
                    out.push(Line::from(Span::styled(
                        format!("[info] {}", sanitize_span_text(text)),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                LogEntry::Warn(text) => {
                    out.push(Line::from(Span::styled(
                        format!("[warn] {}", sanitize_span_text(text)),
                        Style::default().fg(Color::Yellow),
                    )));
                }
                LogEntry::Error(text) => {
                    out.push(Line::from(Span::styled(
                        format!("[error] {}", sanitize_span_text(text)),
                        Style::default().fg(Color::Red),
                    )));
                }
            }
        }
        out
    }

    fn splash_lines(&self, width: usize) -> Vec<Line<'static>> {
        let muted = Style::default().fg(Color::DarkGray);
        let accent = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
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
        let below = |out: &mut Vec<Line<'static>>| {
            out.extend(fit(width).into_iter().map(|s| centered(vec![s], width)));
        };

        let logo_width = LOGO[0].chars().count();
        let mut out = Vec::new();
        let mut logo_pad = 0;
        if width < logo_width {
            out.push(centered(vec![Span::styled("nudge", accent)], width));
            below(&mut out);
        } else {
            let logo = LOGO.iter().map(|row| {
                if *TRUECOLOR {
                    row.chars()
                        .enumerate()
                        .map(|(i, c)| {
                            let t = i as f32 / (logo_width - 1) as f32;
                            Span::styled(c.to_string(), Style::default().fg(gradient(t)))
                        })
                        .collect()
                } else {
                    vec![Span::styled(*row, Style::default().fg(Color::Cyan))]
                }
            });
            if width >= logo_width + INFO_GAP + 12 {
                let longest = info.iter().map(|(s, ..)| s.chars().count()).max();
                let col = longest.unwrap_or(0).min(width - logo_width - INFO_GAP);
                let items = fit(col);
                logo_pad = (width - logo_width - INFO_GAP - col) / 2;
                for (i, mut spans) in logo.enumerate() {
                    spans.insert(0, Span::raw(" ".repeat(logo_pad)));
                    if let Some(item) = i.checked_sub(1).and_then(|i| items.get(i)) {
                        spans.push(Span::raw(" ".repeat(INFO_GAP)));
                        spans.push(item.clone());
                    }
                    out.push(Line::from(spans));
                }
            } else {
                logo_pad = (width - logo_width) / 2;
                out.extend(logo.map(|spans| centered(spans, width)));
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
        if width >= tips_width {
            out.push(Line::from(""));
            let indent = " ".repeat(logo_pad.min(width - tips_width));
            for tip in tips {
                out.push(Line::from(Span::styled(format!("{indent}{tip}"), muted)));
            }
        }
        out.push(Line::from(""));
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
            Style::default().fg(Color::Cyan),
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
                out.push(Line::from(Span::styled(
                    s,
                    Style::default().fg(Color::DarkGray),
                )));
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
        out.push(Line::from(Span::styled(
            footer,
            Style::default().fg(Color::Yellow),
        )));
        out
    }

    // Background panel when there's no scannable QR (dialing/failed/no relay/guest).
    fn background_banner_body(&self) -> Vec<Line<'static>> {
        let hint = Line::from(Span::styled(
            "Enter = foreground · Ctrl-C = quit",
            Style::default().fg(Color::Yellow),
        ));
        if self.pairing_qr.is_some() {
            let msg = match &self.handoff_status {
                Some(HandoffStatus::Failed(e)) => Line::from(Span::styled(
                    format!("relay unreachable — phone handoff unavailable ({e})"),
                    Style::default().fg(Color::Red),
                )),
                _ => Line::from(Span::styled(
                    "connecting to relay…",
                    Style::default().fg(Color::DarkGray),
                )),
            };
            vec![msg, hint]
        } else if self.is_owner {
            vec![
                Line::from(Span::styled(
                    "backgrounded — phone handoff off (set NUDGE_RELAY to enable it)",
                    Style::default().fg(Color::DarkGray),
                )),
                hint,
            ]
        } else {
            vec![Line::from(Span::styled(
                "⏸  backgrounded — Enter to foreground · Ctrl-C to quit",
                Style::default().fg(Color::DarkGray),
            ))]
        }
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

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                log_constraint,
                Constraint::Length(1),
                Constraint::Length(bottom_height),
            ])
            .split(f.area());

        let log_area = chunks[0];
        let status_area = chunks[1];
        let input_area = chunks[2];

        // The log has only a top border, so terminal selection doesn't pick up `│`.
        let inner_width = log_area.width;
        let visible = log_area.height.saturating_sub(1);
        let lines = self.render_log(inner_width as usize);

        // Count post-wrap rows, not source lines: with Wrap a long line spans several
        // rows, and using lines.len() would strand auto-scroll above the true bottom.
        let log_paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let total = log_paragraph.line_count(inner_width) as u16;
        let max_scroll = total.saturating_sub(visible);
        if self.auto_scroll {
            self.scroll = max_scroll;
        } else if self.scroll >= max_scroll {
            self.scroll = max_scroll;
            self.auto_scroll = true;
        }

        let git_tag = match &self.git_branch {
            Some(branch) => format!("git:{branch}"),
            None => "no git".into(),
        };
        // Leading badge so the role survives title clipping on narrow terminals.
        let (badge, badge_style) = if self.is_owner {
            (
                " owner ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                " guest ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        };
        let session_label = self.session_name.as_deref().unwrap_or(&self.session_id);
        let mut title_spans = vec![Span::styled(badge, badge_style)];
        if self.auto {
            title_spans.push(Span::styled(
                " AUTO ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if self.yolo {
            title_spans.push(Span::styled(
                " YOLO ",
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        title_spans.push(Span::raw(format!(
            " nudge · {} · {} · {git_tag} · {} · {}",
            session_label, self.cwd_display, self.model, self.platform
        )));
        let title = Line::from(title_spans);
        let log = log_paragraph
            .block(Block::default().borders(Borders::TOP).title(title))
            .scroll((self.scroll, 0));
        f.render_widget(log, log_area);

        let mut status_text = if self.status.is_empty() {
            String::new()
        } else {
            let frame = SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()];
            format!("{frame} {}…", self.status)
        };
        if !self.auto_scroll && max_scroll > 0 {
            if !status_text.is_empty() {
                status_text.push_str("  ");
            }
            // In vim mode End belongs to the editor; paging to the bottom resumes following.
            status_text.push_str(if self.vim.is_some() {
                "(scrolled — PgDn to follow)"
            } else {
                "(scrolled — End to follow)"
            });
        }
        // Mode tags right-aligned on the status row; dropped when the left side needs the room.
        let mut mode_tags = format!("thinking: {}", self.thinking_display);
        if self.expanded {
            mode_tags.push_str(" · expanded");
        }
        let status_width = status_area.width as usize;
        let left_len = status_text.chars().count();
        let right_len = mode_tags.chars().count();
        if left_len + right_len + 2 <= status_width {
            let pad = status_width - left_len - right_len;
            status_text.push_str(&" ".repeat(pad));
            status_text.push_str(&mode_tags);
        }
        let status = Paragraph::new(status_text).style(Style::default().fg(Color::DarkGray));
        f.render_widget(status, status_area);

        if show_qr {
            let body = self.pair_panel_body(input_area.width.saturating_sub(2) as usize);
            let panel = Paragraph::new(body).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("pair a device"),
            );
            f.render_widget(panel, input_area);
        } else if self.mode == Mode::Background {
            let banner = Paragraph::new(self.background_banner_body())
                .wrap(Wrap { trim: true })
                .block(Block::default().borders(Borders::ALL).title("paused"));
            f.render_widget(banner, input_area);
        } else if let (Some((body, rows)), Some(p)) = (prompt, self.pending.as_mut()) {
            let max_scroll = rows.saturating_sub(input_area.height.saturating_sub(3));
            p.scroll = p.scroll.min(max_scroll);
            let title = if max_scroll > 0 {
                "permission (↑/↓ scroll)"
            } else {
                "permission"
            };
            let block = Block::default().borders(Borders::ALL).title(title);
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
            let block = Block::default().borders(Borders::ALL).title(vim.title());
            let inner = block.inner(input_area);
            f.render_widget(block, input_area);
            vim.render(inner, f.buffer_mut());
        } else {
            // Pre-wrapped into rows (see wrap_input) so the Paragraph needs no `Wrap`,
            // keeping the cursor mapping below exact.
            let input_body: Vec<Line> = input_rows.into_iter().map(Line::from).collect();
            let input = Paragraph::new(input_body)
                .scroll((input_scroll, 0))
                .block(
                    Block::default().borders(Borders::ALL).title(
                        "message (Enter=send · Shift+Enter or \\<Enter>=newline · Ctrl-U/K/W=delete · Ctrl-O=expand · /background · Ctrl-C=quit)",
                    ),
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
            for (i, (label, id)) in self.models.iter().enumerate() {
                let marker = if i == sel { "❯ " } else { "  " };
                let current = if *id == self.model { "  (current)" } else { "" };
                let style = if i == sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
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
                Style::default().fg(Color::DarkGray),
            )));
            let para = Paragraph::new(body)
                .block(Block::default().borders(Borders::ALL).title("Select model"));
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
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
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
                Style::default().fg(Color::DarkGray),
            )));
            let para = Paragraph::new(body).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Connect a peer session"),
            );
            f.render_widget(para, popup);
        }
    }
}

fn ago(secs: i64) -> String {
    match secs {
        ..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

const LOGO: [&str; 5] = [
    "                    ██                ",
    "██▀▀█▄  ██  ██  ▄█▀▀██  ▄█▀▀██  ▄█▀▀█▄",
    "██  ██  ██  ██  ██  ██  ██  ██  ██▀▀▀▀",
    "██  ██  ▀█▄▄██  ▀█▄▄██  ▀█▄▄██  ▀█▄▄▄▄",
    "                        ▄▄▄▄█▀        ",
];

const INFO_GAP: usize = 3;

const TIPS: [(&str, &str); 5] = [
    ("/connect-peer", "connect to another agent session"),
    ("/yolo · /auto", "switch session mode"),
    ("/model", "switch model"),
    ("Ctrl-G", "open the conversation in your editor"),
    ("/background", "continue on your phone"),
];

static TRUECOLOR: LazyLock<bool> =
    LazyLock::new(|| std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit"));

// Cyan → blue → magenta.
fn gradient(t: f32) -> Color {
    const STOPS: [(f32, f32, f32); 3] = [
        (0.0, 215.0, 255.0),
        (95.0, 135.0, 255.0),
        (215.0, 95.0, 255.0),
    ];
    let x = t.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let i = (x as usize).min(STOPS.len() - 2);
    let f = x - i as f32;
    let (a, b) = (STOPS[i], STOPS[i + 1]);
    let mix = |p: f32, q: f32| (p + (q - p) * f) as u8;
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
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

fn centered(mut spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let used: usize = spans.iter().map(Span::width).sum();
    spans.insert(0, Span::raw(" ".repeat(width.saturating_sub(used) / 2)));
    Line::from(spans)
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
            input_mode: crate::config::InputMode::Standard,
            splash,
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
        let pad = " ".repeat((100 - 38 - 3 - 8) / 2);
        let info = ["", VERSION, "claude-x", "~/proj", "main"];
        for (row, (logo, item)) in rows.iter().zip(LOGO.iter().zip(info)) {
            let gap = if item.is_empty() { "" } else { "   " };
            assert_eq!(*row, format!("{pad}{logo}{gap}{item}").trim_end());
        }
        assert!(rows[5].is_empty(), "{rows:#?}");
        assert_eq!(
            rows[6],
            format!("{pad}/connect-peer  connect to another agent session")
        );
        assert_eq!(rows[7], format!("{pad}/yolo · /auto  switch session mode"));
        assert!(rows[10].contains("/background"), "{rows:#?}");
    }

    #[test]
    fn long_cwd_keeps_its_tail_and_long_model_its_head() {
        let rows = log_rows(&mut long_app(), 100);
        assert!(
            rows[2].ends_with("   claude-sonnet-4-5-20250929"),
            "{rows:#?}"
        );
        let pad = " ".repeat((100 - 38 - 3 - 46) / 2);
        assert_eq!(
            rows[3],
            format!(
                "{pad}{}   ~/knowledge_base/LLMwiki-ai_agents/repos/nudge",
                LOGO[3]
            )
        );
        assert!(
            rows[6].starts_with(&format!("{pad}/connect-peer")),
            "{rows:#?}"
        );

        let rows = log_rows(&mut long_app(), 60);
        assert!(rows[2].ends_with("   claude-sonnet-4-5-…"), "{rows:#?}");
        assert!(rows[3].ends_with("   …agents/repos/nudge"), "{rows:#?}");
    }

    #[test]
    fn no_splash_leaves_the_log_empty() {
        let rows = log_rows(&mut app(false), 100);
        assert!(rows.iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn mid_width_log_puts_the_info_below_the_logo_and_drops_the_tips() {
        let rows = log_rows(&mut app(true), 45);
        let pad = " ".repeat((45 - 38) / 2);
        for (row, logo) in rows.iter().zip(LOGO) {
            assert_eq!(*row, format!("{pad}{logo}").trim_end());
        }
        let items: Vec<&str> = rows[5..9].iter().map(|r| r.trim_start()).collect();
        assert_eq!(items, [VERSION, "claude-x", "~/proj", "main"]);
        assert!(rows[9..].iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn narrow_log_falls_back_to_a_one_line_name() {
        let rows = log_rows(&mut long_app(), 30);
        let items: Vec<&str> = rows[..5].iter().map(|r| r.trim_start()).collect();
        assert_eq!(
            items,
            [
                "nudge",
                VERSION,
                "claude-sonnet-4-5-20250929",
                "…LLMwiki-ai_agents/repos/nudge",
                "feat/yolo-mode"
            ]
        );
        assert!(rows[5..].iter().all(|r| r.is_empty()), "{rows:#?}");
    }

    #[test]
    fn splash_never_wraps() {
        let app = long_app();
        for width in [30, 45, 50, 52, 53, 60, 100, 160] {
            let lines = app.render_log(width);
            assert!(lines.iter().all(|l| l.width() <= width), "{width}");
            let rows = Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(width as u16);
            assert_eq!(rows, lines.len(), "{width}");
        }
    }
}
