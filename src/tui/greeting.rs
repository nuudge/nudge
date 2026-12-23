use chrono::{DateTime, Utc};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use super::SPINNER_FRAMES;
use super::text::{sanitize_span_text, truncate_chars};
use super::theme::Theme;
use super::workspace::{Listing, OpenTarget};

pub(super) enum Request {
    Open(OpenTarget),
    Back,
    Quit,
}

// What plain `nudge` opens: Fresh preselected, then recent sessions, filtered by the text
// box. Runs before any session exists and leaves nothing behind.
pub(super) struct Greeting {
    pub(super) query: String,
    rows: Vec<Listing>,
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
    // Set on a query edit; the run loop refilters once per input batch.
    pub(super) refilter: bool,
    pub(super) request: Option<Request>,
    pub(super) spinner_frame: usize,
    theme: Theme,
}

impl Greeting {
    pub(super) fn new(cwd: String, theme: Theme) -> Self {
        Self {
            query: String::new(),
            rows: Vec::new(),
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

    // Each showing starts unfiltered and reloads, so liveness and new sessions are current.
    pub(super) fn reset(&mut self) {
        self.query.clear();
        self.error = None;
        self.refilter = true;
    }

    // A query preselects its best match; with none, Fresh stays selected.
    pub(super) fn set_rows(&mut self, rows: Vec<Listing>, total: usize) {
        self.selected = usize::from(!self.query.trim().is_empty() && !rows.is_empty());
        self.rows = rows;
        self.total = total;
        self.top = 0;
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

    pub(super) fn handle_input(&mut self, ev: Event) -> bool {
        match ev {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.handle_key(key);
                true
            }
            Event::Paste(text) => {
                self.query
                    .push_str(&sanitize_span_text(text.lines().next().unwrap_or("")));
                self.refilter = true;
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
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => self.request = Some(Request::Quit),
            KeyCode::Char('d') if ctrl && self.query.is_empty() => {
                self.request = Some(Request::Quit)
            }
            KeyCode::Char('t') if ctrl => self.request = Some(Request::Back),
            KeyCode::Char('p') if ctrl => _ = self.step(-1),
            KeyCode::Char('n') if ctrl => _ = self.step(1),
            KeyCode::Char('u') if ctrl => self.edit(String::clear),
            KeyCode::Char('w') if ctrl => self.edit(|q| {
                let kept = q.trim_end().rfind(char::is_whitespace).map_or(0, |i| i + 1);
                q.truncate(kept);
            }),
            KeyCode::Char(c) if !ctrl && !alt => self.edit(|q| q.push(c)),
            KeyCode::Backspace => self.edit(|q| _ = q.pop()),
            KeyCode::Up => _ = self.step(-1),
            KeyCode::Down => _ = self.step(1),
            KeyCode::PageUp => _ = self.step(-5),
            KeyCode::PageDown => _ = self.step(5),
            KeyCode::Enter if self.opening.is_none() => {
                self.error = None;
                self.opening = Some(self.label());
                self.request = Some(Request::Open(self.selected_target()));
            }
            KeyCode::Esc if !self.query.is_empty() => self.edit(String::clear),
            KeyCode::Esc => self.request = Some(Request::Back),
            _ => {}
        }
    }

    fn edit(&mut self, f: impl FnOnce(&mut String)) {
        f(&mut self.query);
        self.refilter = true;
    }

    pub(super) fn render(&mut self, f: &mut ratatui::Frame, open: &[String]) {
        let [title, input, list, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let width = f.area().width as usize;
        let theme = &self.theme;

        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" nudge", theme.accent),
                Span::styled(concat!(" v", env!("CARGO_PKG_VERSION")), theme.muted),
                Span::styled("  pick a session or start fresh", theme.hint),
            ])),
            title,
        );

        let box_width = input.width.saturating_sub(2) as usize;
        let shown = if self.query.is_empty() {
            Span::styled(
                truncate_chars(
                    "type to filter by name, branch, summary or message",
                    box_width,
                ),
                theme.hint,
            )
        } else {
            // Keep the tail, where the cursor is.
            let n = self.query.chars().count();
            Span::raw(
                self.query
                    .chars()
                    .skip((n + 1).saturating_sub(box_width))
                    .collect::<String>(),
            )
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme.border)
            .title(Span::styled(" find a session ", theme.muted));
        f.render_widget(Paragraph::new(Line::from(shown)).block(block), input);
        let typed = self.query.chars().count().min(box_width.saturating_sub(1)) as u16;
        f.set_cursor_position(Position::new(input.x + 1 + typed, input.y + 1));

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
                        theme,
                    )
                }
            };
            lines.extend(pair);
            if lines.len() >= list.height as usize {
                break;
            }
        }
        if self.rows.is_empty() && !self.query.trim().is_empty() {
            lines.push(Line::styled(
                truncate_chars("  no session matches; Enter starts a new one", width),
                theme.muted,
            ));
        }
        f.render_widget(Paragraph::new(lines), list);

        let status = if let Some(label) = &self.opening {
            let spin = SPINNER_FRAMES[self.spinner_frame % SPINNER_FRAMES.len()];
            Line::styled(
                truncate_chars(&format!(" {spin} opening {label}…"), width),
                theme.muted,
            )
        } else if let Some(e) = &self.error {
            Line::styled(
                truncate_chars(&format!(" {}", sanitize_span_text(e)), width),
                theme.error,
            )
        } else {
            let count = if self.total > self.rows.len() {
                format!("{} of {} ", self.rows.len(), self.total)
            } else {
                String::new()
            };
            let hint = " ↑↓ select · Enter open · Esc back · Ctrl-C quit";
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
        assert_eq!(g.query, "relay");
        g.set_rows(vec![listing("0e1b8a08-aaaa", Some("relay-fix"), true)], 1);
        assert_eq!(g.selected, 1, "the top match, not Fresh");
        g.set_rows(Vec::new(), 0);
        assert_eq!(g.selected, 0, "nothing matched: Fresh");
        press(&mut g, KeyCode::Esc);
        assert_eq!(g.query, "", "Esc clears the filter first");
        assert!(g.request.is_none());
        press(&mut g, KeyCode::Esc);
        assert!(matches!(g.request, Some(Request::Back)));
    }

    #[test]
    fn rows_fit_narrow_terminals() {
        for width in [80u16, 40] {
            let mut g = greeting();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|f| g.render(f, &["77777777-bbbb".into()]))
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            let rows: Vec<String> = (0..24)
                .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
                .collect();
            let text = rows.join("\n");
            assert!(text.contains("+ New session"), "{text}");
            assert!(text.contains("relay-fix"), "{text}");
            assert!(
                text.contains("77777777"),
                "short id for an unnamed session:\n{text}"
            );
            assert!(text.contains("5m ago · open"), "{text}");
            assert!(text.contains("2 of 9"), "{text}");
            if width == 80 {
                assert!(text.contains("● relay-fix"), "{text}");
                assert!(text.contains("○ 77777777"), "{text}");
                assert!(
                    text.contains("…"),
                    "the directory or summary is cut:\n{text}"
                );
            }
        }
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
