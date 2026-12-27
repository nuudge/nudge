use chrono::{DateTime, Utc};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph};

use super::SPINNER_FRAMES;
use super::render::{LOGO, logo_lines};
use super::text::{sanitize_span_text, truncate_chars};
use super::theme::Theme;
use super::workspace::{Listing, OpenTarget, Reply};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
    Open(OpenTarget),
    Ask(String),
    Back,
    Quit,
}

const COLUMN_MAX: u16 = 86;
const BADGE_HEIGHT: u16 = LOGO.len() as u16 + 1;
const ASK_HEIGHT: u16 = 4;
// Session list items, New session included; each is two rows.
const MAX_ITEMS: usize = 6;
const MIN_ITEMS: usize = 3;
const MAX_ERROR_LINES: usize = 4;

// Where the greeting's column goes: bounded, centered both ways. A short terminal gives up
// spacing first, then list items, then the full badge; the inputs always get their rows.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) column: Rect,
    pub(super) full_badge: bool,
    pub(super) gap: u16,
    pub(super) items: usize,
}

// `footer` is the status rows under Sessions: one, or a wrapped error's.
pub(super) fn plan(area: Rect, footer: u16) -> Plan {
    let width = column_width(area);
    let height = |full: bool, gap: u16, items: usize| {
        (if full { BADGE_HEIGHT } else { 1 }) + ASK_HEIGHT + 3 + 2 * items as u16 + footer + 3 * gap
    };
    let badges: &[bool] = if width as usize >= LOGO[0].chars().count() {
        &[true, false]
    } else {
        &[false]
    };
    let (full_badge, gap, items) = badges
        .iter()
        .flat_map(|&full| {
            std::iter::once((full, 1, MAX_ITEMS)).chain(
                (MIN_ITEMS..=MAX_ITEMS)
                    .rev()
                    .map(move |items| (full, 0, items)),
            )
        })
        .find(|&(full, gap, items)| height(full, gap, items) <= area.height)
        .unwrap_or_else(|| {
            let spare = area.height.saturating_sub(height(false, 0, 0)) / 2;
            (false, 0, spare as usize)
        });
    let used = height(full_badge, gap, items).min(area.height);
    Plan {
        column: Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - used) / 2,
            width,
            used,
        ),
        full_badge,
        gap,
        items,
    }
}

fn column_width(area: Rect) -> u16 {
    area.width.min(COLUMN_MAX)
}

// Word-wraps an error into at most `max` lines of `width`, ending in … if it runs over.
fn wrap_error(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in sanitize_span_text(paragraph).split_whitespace() {
            let mut word: Vec<char> = word.chars().collect();
            loop {
                let used = line.chars().count();
                let sep = usize::from(used > 0);
                if used + sep + word.len() <= width {
                    if sep == 1 {
                        line.push(' ');
                    }
                    line.extend(word);
                    break;
                }
                if used > 0 {
                    lines.push(std::mem::take(&mut line));
                } else {
                    let rest = word.split_off(width);
                    lines.push(word.into_iter().collect());
                    word = rest;
                }
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    if lines.len() > max {
        lines.truncate(max);
        let last = &mut lines[max - 1];
        *last = truncate_chars(&format!("{last} …"), width);
    }
    lines
}

// Typing goes to the focused pane; Tab moves between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Focus {
    Catalog,
    Agent,
}

// Fixed text with a char cursor: the filter and the message box.
#[derive(Default)]
pub(super) struct Field {
    pub(super) text: String,
    cursor: usize,
}

impl Field {
    fn byte(&self, at: usize) -> usize {
        self.text
            .char_indices()
            .nth(at)
            .map_or(self.text.len(), |(b, _)| b)
    }

    // Returns whether the text changed.
    fn edit(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('u') if ctrl => self.clear(),
            KeyCode::Char('w') if ctrl => {
                let before: String = self.text.chars().take(self.cursor).collect();
                let kept = before
                    .trim_end()
                    .rfind(char::is_whitespace)
                    .map_or(0, |i| before[..=i].chars().count());
                let (from, to) = (self.byte(kept), self.byte(self.cursor));
                self.text.replace_range(from..to, "");
                self.cursor = kept;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.text.chars().count(),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(&c.to_string()),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let at = self.byte(self.cursor);
                self.text.remove(at);
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                return false;
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.text.chars().count());
                return false;
            }
            _ => return false,
        }
        true
    }

    fn insert(&mut self, s: &str) {
        let at = self.byte(self.cursor);
        self.text.insert_str(at, s);
        self.cursor += s.chars().count();
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    // The visible slice of a one-line box `width` wide, and the cursor's column in it.
    fn view(&self, width: usize) -> (String, u16) {
        let skip = (self.cursor + 1).saturating_sub(width);
        let shown = self.text.chars().skip(skip).take(width).collect();
        (shown, (self.cursor - skip) as u16)
    }
}

// What plain `nudge` opens: an agent pane above a catalog pane, which has focus with Fresh
// preselected. Runs before any session exists and leaves nothing behind.
pub(super) struct Greeting {
    pub(super) focus: Focus,
    pub(super) filter: Field,
    pub(super) message: Field,
    // The agent's latest reply.
    pub(super) reply: Option<String>,
    pub(super) asking: bool,
    // Set on each showing; the run loop drops the agent's conversation.
    pub(super) reset_ask: bool,
    rows: Vec<Listing>,
    // The rows are the agent's candidates, not the catalog's.
    suggested: bool,
    total: usize,
    // 0 is Fresh; i + 1 is rows[i].
    pub(super) selected: usize,
    // First item shown; every item is two lines tall.
    top: usize,
    cwd: String,
    home: Option<String>,
    // What is being opened, while it is.
    pub(super) opening: Option<String>,
    pub(super) error: Option<String>,
    // Set on a filter edit; the run loop refilters once per input batch.
    pub(super) refilter: bool,
    pub(super) request: Option<Request>,
    pub(super) spinner_frame: usize,
    theme: Theme,
}

impl Greeting {
    pub(super) fn new(cwd: String, theme: Theme) -> Self {
        Self {
            focus: Focus::Catalog,
            filter: Field::default(),
            message: Field::default(),
            reply: None,
            asking: false,
            reset_ask: false,
            rows: Vec::new(),
            suggested: false,
            total: 0,
            selected: 0,
            top: 0,
            cwd,
            home: std::env::var("HOME").ok().filter(|h| !h.is_empty()),
            opening: None,
            error: None,
            refilter: false,
            request: None,
            spinner_frame: 0,
            theme,
        }
    }

    // Each showing starts over in the catalog, unfiltered and reloaded, so liveness and new
    // sessions are current, and with a new agent conversation.
    pub(super) fn reset(&mut self) {
        self.focus = Focus::Catalog;
        self.filter.clear();
        self.message.clear();
        self.reply = None;
        self.asking = false;
        self.reset_ask = true;
        self.suggested = false;
        self.error = None;
        self.refilter = true;
    }

    // A query preselects its best match; with none, Fresh stays selected.
    pub(super) fn set_rows(&mut self, rows: Vec<Listing>, total: usize) {
        self.selected = usize::from(!self.filter.text.trim().is_empty() && !rows.is_empty());
        self.rows = rows;
        self.suggested = false;
        self.total = total;
        self.top = 0;
    }

    // Candidates replace the list, their top one selected; an open opens as a picked row does.
    pub(super) fn answered(&mut self, reply: Reply) {
        self.asking = false;
        self.reply = Some(reply.message);
        if let Some(target) = reply.open {
            if self.opening.is_none() {
                self.opening = Some(match &target {
                    OpenTarget::Resume { id } => self
                        .rows
                        .iter()
                        .find(|r| &r.card.id == id)
                        .map_or_else(|| id.chars().take(8).collect(), card_label),
                    _ => "a new session".into(),
                });
                self.request = Some(Request::Open(target));
            }
        } else if !reply.candidates.is_empty() {
            self.filter.clear();
            self.total = reply.candidates.len();
            self.rows = reply.candidates;
            self.suggested = true;
            self.selected = 1;
            self.top = 0;
            self.focus = Focus::Catalog;
        }
    }

    pub(super) fn selected_target(&self) -> OpenTarget {
        match self.selected {
            0 => OpenTarget::Fresh,
            i => OpenTarget::Resume {
                id: self.rows[i - 1].card.id.clone(),
            },
        }
    }

    fn label(&self) -> String {
        match self.selected {
            0 => "a new session".into(),
            i => card_label(&self.rows[i - 1]),
        }
    }

    fn focused(&mut self) -> &mut Field {
        match self.focus {
            Focus::Catalog => &mut self.filter,
            Focus::Agent => &mut self.message,
        }
    }

    pub(super) fn handle_input(&mut self, ev: Event) -> bool {
        match ev {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.handle_key(key);
                true
            }
            Event::Paste(text) => {
                self.focused()
                    .insert(&sanitize_span_text(text.lines().next().unwrap_or("")));
                self.refilter |= self.focus == Focus::Catalog;
                true
            }
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => self.step(-1),
                MouseEventKind::ScrollDown => self.step(1),
                _ => false,
            },
            Event::Resize(..) => true,
            _ => false,
        }
    }

    fn step(&mut self, delta: isize) -> bool {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.rows.len());
        true
    }

    fn handle_key(&mut self, key: KeyEvent) {
        self.error = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.request = Some(Request::Quit),
            KeyCode::Char('d') if ctrl && self.focused().text.is_empty() => {
                self.request = Some(Request::Quit)
            }
            KeyCode::Char('t') if ctrl => self.request = Some(Request::Back),
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Catalog => Focus::Agent,
                    Focus::Agent => Focus::Catalog,
                };
            }
            _ => match self.focus {
                Focus::Catalog => self.catalog_key(key),
                Focus::Agent => self.agent_key(key),
            },
        }
    }

    fn catalog_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('p') if ctrl => _ = self.step(-1),
            KeyCode::Char('n') if ctrl => _ = self.step(1),
            KeyCode::Up => _ = self.step(-1),
            KeyCode::Down => _ = self.step(1),
            KeyCode::PageUp => _ = self.step(-5),
            KeyCode::PageDown => _ = self.step(5),
            KeyCode::Enter if self.opening.is_none() => {
                self.error = None;
                self.opening = Some(self.label());
                self.request = Some(Request::Open(self.selected_target()));
            }
            KeyCode::Esc if !self.filter.text.is_empty() => {
                self.filter.clear();
                self.refilter = true;
            }
            KeyCode::Esc if self.suggested => self.refilter = true,
            KeyCode::Esc => self.request = Some(Request::Back),
            _ => self.refilter |= self.filter.edit(key),
        }
    }

    fn agent_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter if !self.asking && !self.message.text.trim().is_empty() => {
                self.asking = true;
                self.request = Some(Request::Ask(self.message.take()));
            }
            KeyCode::Esc => self.message.clear(),
            _ => _ = self.message.edit(key),
        }
    }

    fn pane(&self, title: &'static str, focus: Focus) -> Block<'static> {
        let style = if self.focus == focus {
            self.theme.accent
        } else {
            self.theme.border
        };
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(style)
            .padding(Padding::horizontal(1))
            .title(Span::styled(format!(" {title} "), style))
    }

    pub(super) fn render(&mut self, f: &mut ratatui::Frame, open: &[String]) {
        // Inside the footer's one-column indent.
        let error_lines = match (&self.opening, &self.error) {
            (None, Some(e)) => wrap_error(e, column_width(f.area()) as usize - 1, MAX_ERROR_LINES),
            _ => Vec::new(),
        };
        let plan = plan(f.area(), error_lines.len().max(1) as u16);
        let gap = Constraint::Length(plan.gap);
        let [badge, _, agent, _, catalog, _, footer] = Layout::vertical([
            Constraint::Length(if plan.full_badge { BADGE_HEIGHT } else { 1 }),
            gap,
            Constraint::Length(ASK_HEIGHT),
            gap,
            Constraint::Length(3 + 2 * plan.items as u16),
            gap,
            Constraint::Length(error_lines.len().max(1) as u16),
        ])
        .areas(plan.column);
        let width = plan.column.width as usize;
        let theme = &self.theme;
        let version = concat!("v", env!("CARGO_PKG_VERSION"));

        let badge_lines: Vec<Line> = if plan.full_badge {
            logo_lines(theme)
                .into_iter()
                .map(|row| Line::from(row).centered())
                .chain([Line::styled(version, theme.accent).centered()])
                .collect()
        } else {
            vec![
                Line::from(vec![
                    Span::styled("nudge ", theme.accent),
                    Span::styled(version, theme.muted),
                ])
                .centered(),
            ]
        };
        f.render_widget(Paragraph::new(badge_lines), badge);

        let block = self.pane("Ask", Focus::Agent);
        let inner = block.inner(agent);
        f.render_widget(block, agent);
        let [said, typed] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);
        let said_line = if self.asking {
            let spin = SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()];
            Line::styled(format!("{spin} …"), theme.muted)
        } else if let Some(reply) = &self.reply {
            Line::raw(truncate_chars(
                &sanitize_span_text(reply),
                inner.width as usize,
            ))
        } else {
            Line::styled(
                truncate_chars(
                    "Describe a session to find it, e.g. \"the relay reconnect fix\"",
                    inner.width as usize,
                ),
                theme.hint,
            )
        };
        f.render_widget(Paragraph::new(said_line), said);
        let message_cursor = self.input_line(f, typed, "> ", Focus::Agent);

        let title = if self.suggested {
            "Suggested"
        } else {
            "Sessions"
        };
        let block = self.pane(title, Focus::Catalog);
        let inner = block.inner(catalog);
        f.render_widget(block, catalog);
        let [list, filter] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        self.render_list(f, list, open);
        let filter_cursor = self.input_line(f, filter, "/ ", Focus::Catalog);
        f.set_cursor_position(match self.focus {
            Focus::Agent => message_cursor,
            Focus::Catalog => filter_cursor,
        });

        let theme = &self.theme;
        if !error_lines.is_empty() {
            let lines: Vec<Line> = error_lines
                .into_iter()
                .map(|l| Line::styled(format!(" {l}"), theme.error))
                .collect();
            f.render_widget(Paragraph::new(lines), footer);
            return;
        }
        let status = if let Some(label) = &self.opening {
            let spin = SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()];
            Line::styled(
                truncate_chars(&format!(" {spin} opening {label}…"), width),
                theme.muted,
            )
        } else {
            let count = if self.total > self.rows.len() {
                format!("{} of {} ", self.rows.len(), self.total)
            } else {
                String::new()
            };
            let hint = match self.focus {
                Focus::Catalog if self.suggested => {
                    " ↑↓ select · Enter open · Esc all sessions · Ctrl-C quit"
                }
                Focus::Catalog => " ↑↓ select · Enter open · Tab ask · Esc back · Ctrl-C quit",
                Focus::Agent => " Enter send · Tab sessions · Esc clear · Ctrl-C quit",
            };
            let room = width.saturating_sub(count.chars().count());
            let hint = truncate_chars(hint, room);
            let pad = room.saturating_sub(hint.chars().count());
            Line::from(vec![
                Span::styled(hint, theme.keys),
                Span::raw(" ".repeat(pad)),
                Span::styled(count, theme.muted),
            ])
        };
        f.render_widget(Paragraph::new(status), footer);
    }

    // Draws a prompt and its field; returns where the cursor goes when the pane has focus.
    fn input_line(
        &self,
        f: &mut ratatui::Frame,
        area: Rect,
        prompt: &'static str,
        pane: Focus,
    ) -> Position {
        let field = match pane {
            Focus::Catalog => &self.filter,
            Focus::Agent => &self.message,
        };
        let room = (area.width as usize).saturating_sub(prompt.len());
        let (shown, col) = field.view(room);
        let style = if self.focus == pane {
            self.theme.accent
        } else {
            self.theme.muted
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prompt, style),
                Span::raw(shown),
            ])),
            area,
        );
        Position::new(area.x + prompt.len() as u16 + col, area.y)
    }

    fn render_list(&mut self, f: &mut ratatui::Frame, list: Rect, open: &[String]) {
        let width = list.width as usize;
        let visible = (list.height as usize / 2).max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + visible {
            self.top = self.selected + 1 - visible;
        }
        let now = Utc::now();
        let mut lines = Vec::new();
        for item in self.top..=self.rows.len() {
            let selected = item == self.selected;
            let pair = match item {
                0 => self.fresh_lines(selected, width),
                i => {
                    let row = &self.rows[i - 1];
                    let is_open = open.contains(&row.card.id);
                    card_lines(
                        row,
                        selected,
                        is_open,
                        width,
                        now,
                        self.home.as_deref(),
                        &self.theme,
                    )
                }
            };
            lines.extend(pair);
            if lines.len() >= list.height as usize {
                break;
            }
        }
        if self.rows.is_empty() && !self.filter.text.trim().is_empty() {
            lines.push(Line::styled(
                truncate_chars("  no session matches; Enter starts a new one", width),
                self.theme.muted,
            ));
        }
        f.render_widget(Paragraph::new(lines), list);
    }

    fn fresh_lines(&self, selected: bool, width: usize) -> [Line<'static>; 2] {
        let theme = &self.theme;
        let (marker, style) = marker(selected, theme);
        let dir = tilde(&self.cwd, self.home.as_deref());
        [
            Line::from(vec![
                Span::styled(marker, style),
                Span::styled("+ New session", style),
            ]),
            Line::styled(truncate_chars(&format!("    in {dir}"), width), theme.muted),
        ]
    }
}

fn marker(selected: bool, theme: &Theme) -> (&'static str, Style) {
    if selected {
        ("▸ ", theme.selection)
    } else {
        ("  ", Style::default())
    }
}

fn card_label(row: &Listing) -> String {
    let card = &row.card;
    let label = card
        .name
        .clone()
        .unwrap_or_else(|| card.id.chars().take(8).collect());
    sanitize_span_text(&label)
}

// Two lines: what identifies the session, then what it was about. Parts drop in reverse
// priority to fit the width: child count, then branch, then the directory.
fn card_lines(
    row: &Listing,
    selected: bool,
    open: bool,
    width: usize,
    now: DateTime<Utc>,
    home: Option<&str>,
    theme: &Theme,
) -> [Line<'static>; 2] {
    let card = &row.card;
    let (marker, style) = marker(selected, theme);
    let (dot, dot_style) = if card.live {
        ("● ", theme.success)
    } else {
        ("○ ", theme.muted)
    };
    let label = truncate_chars(&card_label(row), (width / 3).max(12));
    let mut ago = ago(&card.last_activity, now);
    if open {
        ago.push_str(" · open");
    }
    let used = 4 + label.chars().count() + 2 + ago.chars().count();
    let mut room = width.saturating_sub(used);

    let mut dir = tilde(&card.cwd, home);
    let mut branch = card
        .branch
        .as_deref()
        .map(|b| format!("⎇ {}", sanitize_span_text(b)));
    let mut children = match card.children {
        0 => None,
        1 => Some("1 subagent".to_string()),
        n => Some(format!("{n} subagents")),
    };
    let len = |s: &Option<String>| s.as_ref().map_or(0, |s| s.chars().count() + 2);
    let need = |dir: &str, branch: &Option<String>, children: &Option<String>| {
        dir.chars().count() + 2 + len(branch) + len(children)
    };
    if need(&dir, &branch, &children) > room {
        children = None;
    }
    if need(&dir, &branch, &children) > room {
        branch = None;
    }
    room = room.saturating_sub(2);
    if dir.chars().count() > room {
        dir = if room >= 8 {
            truncate_left(&dir, room)
        } else {
            String::new()
        };
    }

    let mut top = vec![
        Span::styled(marker, style),
        Span::styled(dot, dot_style),
        Span::styled(label, if selected { style } else { Style::default() }),
        Span::raw("  "),
        Span::styled(ago, theme.muted),
    ];
    for part in [Some(dir).filter(|d| !d.is_empty()), branch, children]
        .into_iter()
        .flatten()
    {
        top.push(Span::raw("  "));
        top.push(Span::styled(part, theme.muted));
    }
    let about = row
        .note
        .as_deref()
        .or(card.summary.as_deref())
        .or(card.first_prompt.as_deref())
        .unwrap_or("(no messages yet)");
    let about = truncate_chars(&sanitize_span_text(about), width.saturating_sub(4));
    [
        Line::from(top),
        Line::from(vec![Span::raw("    "), Span::styled(about, theme.hint)]),
    ]
}

fn tilde(path: &str, home: Option<&str>) -> String {
    let path = sanitize_span_text(path);
    match home.and_then(|h| path.strip_prefix(h)) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path,
    }
}

fn truncate_left(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    std::iter::once('…')
        .chain(s.chars().skip(n + 1 - max))
        .collect()
}

fn ago(rfc3339: &str, now: DateTime<Utc>) -> String {
    let Ok(at) = DateTime::parse_from_rfc3339(rfc3339) else {
        return String::new();
    };
    let secs = (now - at.with_timezone(&Utc)).num_seconds().max(0);
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        86400..604800 => format!("{}d ago", secs / 86400),
        _ => at.format("%Y-%m-%d").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::store::{SessionCard, SessionState};

    fn listing(id: &str, name: Option<&str>, live: bool) -> Listing {
        Listing {
            card: SessionCard {
                id: id.into(),
                name: name.map(String::from),
                branch: Some("feat/a-rather-long-branch-name".into()),
                cwd: "/Users/someone/projects/a/very/deep/directory/tree/nudge".into(),
                last_activity: (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339(),
                turns: 3,
                state: if live {
                    SessionState::Running
                } else {
                    SessionState::Ended
                },
                live,
                summary: Some("Fixing the relay reconnect after a laptop sleeps ".repeat(4)),
                first_prompt: None,
                children: 2,
            },
            note: None,
        }
    }

    fn greeting() -> Greeting {
        let mut g = Greeting::new("/proj".into(), Theme::builtin(true));
        g.set_rows(
            vec![
                listing("0e1b8a08-aaaa", Some("relay-fix"), true),
                listing("77777777-bbbb", None, false),
            ],
            9,
        );
        g
    }

    fn press(g: &mut Greeting, code: KeyCode) {
        g.handle_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    #[test]
    fn fresh_is_preselected_and_an_empty_enter_starts_it() {
        let mut g = greeting();
        assert_eq!(g.selected_target(), OpenTarget::Fresh);
        press(&mut g, KeyCode::Enter);
        assert!(matches!(g.request, Some(Request::Open(OpenTarget::Fresh))));
        assert_eq!(g.opening.as_deref(), Some("a new session"));
    }

    #[test]
    fn arrows_move_through_the_list_and_stop_at_its_ends() {
        let mut g = greeting();
        press(&mut g, KeyCode::Up);
        assert_eq!(g.selected, 0);
        for _ in 0..5 {
            press(&mut g, KeyCode::Down);
        }
        assert_eq!(g.selected, 2);
        press(&mut g, KeyCode::Up);
        press(&mut g, KeyCode::Enter);
        assert!(matches!(
            &g.request,
            Some(Request::Open(OpenTarget::Resume { id })) if id == "0e1b8a08-aaaa"
        ));
    }

    #[test]
    fn typing_asks_for_a_refilter_and_a_query_preselects_its_best_match() {
        let mut g = greeting();
        for c in "relay".chars() {
            press(&mut g, KeyCode::Char(c));
        }
        assert!(g.refilter);
        assert_eq!(g.filter.text, "relay");
        g.set_rows(vec![listing("0e1b8a08-aaaa", Some("relay-fix"), true)], 1);
        assert_eq!(g.selected, 1, "the top match, not Fresh");
        g.set_rows(Vec::new(), 0);
        assert_eq!(g.selected, 0, "nothing matched: Fresh");
        press(&mut g, KeyCode::Esc);
        assert_eq!(g.filter.text, "", "Esc clears the filter first");
        assert!(g.request.is_none());
        press(&mut g, KeyCode::Esc);
        assert!(matches!(g.request, Some(Request::Back)));
    }

    fn typed(g: &mut Greeting, text: &str) {
        for c in text.chars() {
            press(g, KeyCode::Char(c));
        }
    }

    #[test]
    fn the_catalog_has_focus_first_and_tab_moves_typing_to_the_agent() {
        let mut g = greeting();
        assert_eq!(g.focus, Focus::Catalog);
        press(&mut g, KeyCode::Tab);
        assert_eq!(g.focus, Focus::Agent);
        g.refilter = false;
        typed(&mut g, "the relay fix");
        assert_eq!(g.message.text, "the relay fix");
        assert!(
            g.filter.text.is_empty() && !g.refilter,
            "the agent's text doesn't filter"
        );
        press(&mut g, KeyCode::Left);
        press(&mut g, KeyCode::Backspace);
        assert_eq!(g.message.text, "the relay fx");
        press(&mut g, KeyCode::Tab);
        assert_eq!(g.focus, Focus::Catalog);
        typed(&mut g, "x");
        assert_eq!(g.filter.text, "x");
        assert_eq!(g.message.text, "the relay fx", "the draft survives a Tab");
    }

    #[test]
    fn enter_in_the_agent_pane_sends_the_message_and_shows_the_reply() {
        let mut g = greeting();
        press(&mut g, KeyCode::Tab);
        press(&mut g, KeyCode::Enter);
        typed(&mut g, "  ");
        press(&mut g, KeyCode::Enter);
        press(&mut g, KeyCode::Down);
        assert_eq!(g.request, None, "nothing to send");
        g.message.clear();
        typed(&mut g, "find it");
        press(&mut g, KeyCode::Enter);
        assert_eq!(g.request, Some(Request::Ask("find it".into())));
        assert!(g.message.text.is_empty() && g.asking);
        g.answered(Reply {
            message: "Which project?".into(),
            ..Reply::default()
        });
        assert_eq!(g.reply.as_deref(), Some("Which project?"));
        assert!(!g.asking);
        assert!(!g.suggested, "no candidates leave the list alone");
    }

    #[test]
    fn candidates_replace_the_list_with_their_reasons_and_esc_restores_it() {
        let mut g = greeting();
        press(&mut g, KeyCode::Tab);
        let mut candidate = listing("cccccccc-dddd", Some("tap-setup"), false);
        candidate.note = Some("set up the homebrew tap".into());
        g.answered(Reply {
            message: "One of these?".into(),
            candidates: vec![candidate],
            open: None,
        });
        assert_eq!(g.focus, Focus::Catalog, "focus moves to the list");
        assert_eq!(
            g.selected_target(),
            OpenTarget::Resume {
                id: "cccccccc-dddd".into()
            }
        );
        let text = screen(&mut g, 80, 24).join("\n");
        assert!(text.contains("╭ Suggested"), "{text}");
        assert!(text.contains("set up the homebrew tap"), "{text}");
        assert!(!text.contains("relay-fix"), "{text}");
        assert!(text.contains("Esc all sessions"), "{text}");

        g.refilter = false;
        press(&mut g, KeyCode::Esc);
        assert!(g.refilter && g.request.is_none(), "Esc reloads the list");
        g.set_rows(vec![listing("0e1b8a08-aaaa", Some("relay-fix"), true)], 1);
        let text = screen(&mut g, 80, 24).join("\n");
        assert!(
            text.contains("╭ Sessions") && text.contains("relay-fix"),
            "{text}"
        );
        press(&mut g, KeyCode::Esc);
        assert_eq!(g.request, Some(Request::Back));
    }

    #[test]
    fn the_agents_open_opens_the_session_and_showing_again_resets_the_agent() {
        let mut g = greeting();
        g.answered(Reply {
            open: Some(OpenTarget::Resume {
                id: "0e1b8a08-aaaa".into(),
            }),
            ..Reply::default()
        });
        assert_eq!(
            g.request,
            Some(Request::Open(OpenTarget::Resume {
                id: "0e1b8a08-aaaa".into()
            }))
        );
        assert_eq!(g.opening.as_deref(), Some("relay-fix"));

        g.asking = true;
        g.reset();
        assert!(g.reset_ask && !g.asking);
    }

    #[test]
    fn esc_clears_the_message_in_the_agent_pane() {
        let mut g = greeting();
        press(&mut g, KeyCode::Tab);
        typed(&mut g, "draft");
        press(&mut g, KeyCode::Esc);
        assert!(g.message.text.is_empty());
        assert_eq!(g.request, None, "Esc in the agent pane never leaves");
    }

    fn screen(g: &mut Greeting, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| g.render(f, &["77777777-bbbb".into()]))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn row_of(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing:\n{}", rows.join("\n")))
    }

    #[test]
    fn short_terminals_give_up_spacing_then_items_then_the_full_badge() {
        let at = |w, h| plan(Rect::new(0, 0, w, h), 1);
        let roomy = at(120, 40);
        assert_eq!(
            (roomy.full_badge, roomy.gap, roomy.items),
            (true, 1, MAX_ITEMS)
        );
        assert_eq!(
            roomy.column,
            Rect::new(17, 5, 86, 29),
            "bounded and centered"
        );
        let standard = at(80, 24);
        assert_eq!(
            (standard.full_badge, standard.gap, standard.items),
            (true, 0, 5)
        );
        assert_eq!(standard.column, Rect::new(0, 0, 80, 24));
        let short = at(80, 18);
        assert_eq!((short.full_badge, short.gap, short.items), (false, 0, 4));
        let tiny = at(80, 12);
        assert_eq!((tiny.full_badge, tiny.items), (false, 1));
        assert!(!at(30, 40).full_badge, "the art is wider than the terminal");
    }

    #[test]
    fn the_badge_and_both_panes_fit_from_roomy_to_short_terminals() {
        for (w, h) in [(120, 40), (80, 24), (80, 18), (40, 24), (80, 12)] {
            let mut g = greeting();
            let rows = screen(&mut g, w, h);
            let text = rows.join("\n");
            assert!(text.contains("Ask") && text.contains("Sessions"), "{text}");
            assert!(row_of(&rows, "│ > ") < row_of(&rows, "│ / "), "{text}");
            assert!(text.contains("New session"), "{text}");
            let full = plan(Rect::new(0, 0, w, h), 1).full_badge;
            assert_eq!(text.contains(LOGO[1]), full, "{w}×{h}:\n{text}");
            if !full {
                assert!(text.contains("nudge v"), "the one-line badge:\n{text}");
            }
            if h >= 18 {
                assert!(text.contains("relay-fix"), "{text}");
            }
            if w >= 80 {
                assert!(text.contains("Ctrl-C quit"), "{text}");
            }
        }
        let rows = screen(&mut greeting(), 80, 24);
        let text = rows.join("\n");
        assert!(
            text.contains("● relay-fix") && text.contains("○ 77777777"),
            "{text}"
        );
        assert!(
            text.contains("5m ago · open") && text.contains("2 of 9"),
            "{text}"
        );
    }

    #[test]
    fn a_wide_terminal_keeps_the_column_bounded_and_centered() {
        let rows = screen(&mut greeting(), 200, 50);
        let (left, right) = (57, 57 + 86);
        for row in &rows {
            let cells: Vec<char> = row.chars().collect();
            assert!(
                cells[..left]
                    .iter()
                    .chain(&cells[right..])
                    .all(|c| *c == ' '),
                "outside the column: {row:?}"
            );
        }
        let border = &rows[row_of(&rows, "╭ Sessions")];
        assert_eq!(border.chars().position(|c| c == '╭'), Some(left));
    }

    #[test]
    fn the_list_shows_a_handful_and_scrolls_to_the_selection() {
        let mut g = greeting();
        let many = (0..20)
            .map(|i| listing(&format!("{i:08}-x"), Some(&format!("s{i}")), false))
            .collect();
        g.set_rows(many, 20);
        let rows = screen(&mut g, 120, 40);
        let shown = rows.iter().filter(|r| r.contains("○ s")).count();
        assert_eq!(shown, MAX_ITEMS - 1, "New session takes the first item");
        for _ in 0..12 {
            press(&mut g, KeyCode::Down);
        }
        let rows = screen(&mut g, 120, 40);
        assert!(
            rows.iter().any(|r| r.contains("▸ ○ s11")),
            "{}",
            rows.join("\n")
        );
    }

    const LONG_ERROR: &str = "starting session b9b431da-1111-2222-3333-444444444444: running \
        /Users/someone/knowledge_base/projects/nudge/target/release/nudge: No such file or \
        directory (os error 2)";

    #[test]
    fn a_long_error_is_shown_in_full_over_several_lines_and_the_inputs_stay() {
        for (w, h) in [(80, 24), (120, 40)] {
            let mut g = greeting();
            g.error = Some(LONG_ERROR.into());
            let rows = screen(&mut g, w, h);
            let text = rows.join("\n");
            let shown: String = rows
                .iter()
                .filter(|r| !r.contains('│') && !r.contains('╰') && !r.contains('╭'))
                .flat_map(|r| r.split_whitespace())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(shown.contains(LONG_ERROR), "{w}×{h}:\n{text}");
            assert!(text.contains("│ > ") && text.contains("│ / "), "{text}");
            assert!(
                !text.contains("Ctrl-C quit"),
                "the error replaces the hints"
            );
            if (w, h) == (80, 24) {
                let p = plan(Rect::new(0, 0, w, h), 3);
                assert_eq!(
                    (p.full_badge, p.items),
                    (true, 4),
                    "the list gave up a row pair"
                );
            }
            press(&mut g, KeyCode::Down);
            assert!(g.error.is_none(), "a keypress clears it");
        }
    }

    #[test]
    fn an_error_past_four_lines_ends_in_an_ellipsis_and_long_words_break() {
        let lines = wrap_error(&"word ".repeat(40), 20, 4);
        assert_eq!(lines.len(), 4);
        assert!(
            lines[3].ends_with('…') && lines[3].chars().count() <= 20,
            "{lines:?}"
        );
        assert_eq!(
            wrap_error("abcdefghij", 4, 4),
            ["abcd", "efgh", "ij"],
            "a word wider than the line breaks"
        );
        assert_eq!(wrap_error("a\nb", 10, 4), ["a", "b"], "newlines are kept");
    }

    // `cargo test greeting_snapshot -- --ignored --nocapture` prints the screens.
    #[test]
    #[ignore]
    fn greeting_snapshot() {
        for (w, h) in [(120, 40), (80, 24)] {
            println!("{w}×{h}\n{}\n", screen(&mut greeting(), w, h).join("\n"));
        }
        let mut g = greeting();
        g.error = Some(LONG_ERROR.into());
        println!("80×24, an error\n{}", screen(&mut g, 80, 24).join("\n"));
    }

    #[test]
    fn last_activity_reads_as_a_relative_age() {
        let now = Utc::now();
        let at = |mins: i64| (now - chrono::Duration::minutes(mins)).to_rfc3339();
        assert_eq!(ago(&at(0), now), "just now");
        assert_eq!(ago(&at(90), now), "1h ago");
        assert_eq!(ago(&at(60 * 24 * 3), now), "3d ago");
        assert_eq!(ago(&at(60 * 24 * 30), now).len(), "2026-01-01".len());
        assert_eq!(tilde("/home/me/x", Some("/home/me")), "~/x");
        assert_eq!(tilde("/home/meow", Some("/home/me")), "/home/meow");
    }
}
