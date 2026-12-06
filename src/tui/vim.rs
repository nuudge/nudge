use std::cell::RefCell;
use std::rc::Rc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use edtui::actions::{Execute, InsertChar};
use edtui::clipboard::ClipboardTrait;
use edtui::{EditorEventHandler, EditorMode, EditorState, EditorTheme, EditorView, Index2, Lines};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use super::theme::Theme;

const TAB_WIDTH: usize = 4;

pub(super) enum Intercept {
    Submit,
    Older,
    Newer,
    EditDraft,
}

#[derive(Default, Clone)]
struct Register {
    text: String,
    to_clipboard: Option<String>,
}

// Every yank or delete edtui makes lands here: `p` reads it back, and the run loop
// forwards it to the system clipboard.
struct SharedRegister(Rc<RefCell<Register>>);

impl ClipboardTrait for SharedRegister {
    fn set_text(&mut self, text: String) {
        let mut r = self.0.borrow_mut();
        r.to_clipboard = Some(text.clone());
        r.text = text;
    }

    fn get_text(&mut self) -> String {
        self.0.borrow().text.clone()
    }
}

pub(super) struct Vim {
    pub(super) state: EditorState,
    handler: EditorEventHandler,
    register: Rc<RefCell<Register>>,
    // edtui's `f`/`t` read the next key as their target; that key must reach edtui
    // even when it's `k` or `j`, and edtui doesn't expose its pending state.
    awaiting_target: bool,
}

impl Vim {
    pub(super) fn new() -> Self {
        let register = Rc::default();
        Self {
            state: fresh_state(&register),
            handler: EditorEventHandler::default(),
            register,
            awaiting_target: false,
        }
    }

    pub(super) fn text(&self) -> String {
        self.state.lines.to_string()
    }

    pub(super) fn set_text(&mut self, text: &str) {
        self.state.lines = Lines::from(text);
        let row = self.state.lines.len().saturating_sub(1);
        let col = self.state.lines.len_col(row).unwrap_or(0);
        self.state.cursor = Index2::new(row, col);
        self.state.selection = None;
    }

    pub(super) fn clear(&mut self) {
        self.state = fresh_state(&self.register);
        self.awaiting_target = false;
    }

    pub(super) fn insert_str(&mut self, text: &str) {
        for c in text.chars() {
            InsertChar(c).execute(&mut self.state);
        }
    }

    pub(super) fn take_clipboard(&mut self) -> Option<String> {
        self.register.borrow_mut().to_clipboard.take()
    }

    pub(super) fn on_key(&mut self, key: KeyEvent) -> Option<Intercept> {
        let mode = self.state.mode;
        let plain = key.modifiers == KeyModifiers::NONE;
        if mode == EditorMode::Normal && !self.awaiting_target {
            // edtui's k/j move by logical line, so the first/last logical line is where
            // they'd stop moving; that's where history takes over.
            let last_row = self.state.lines.len().saturating_sub(1);
            match key.code {
                KeyCode::Enter => return Some(Intercept::Submit),
                KeyCode::Char('k') | KeyCode::Up if plain && self.state.cursor.row == 0 => {
                    return Some(Intercept::Older);
                }
                KeyCode::Char('j') | KeyCode::Down
                    if plain && self.state.cursor.row >= last_row =>
                {
                    return Some(Intercept::Newer);
                }
                KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Some(Intercept::EditDraft);
                }
                _ => {}
            }
        }
        self.awaiting_target = mode == EditorMode::Normal
            && !self.awaiting_target
            && plain
            && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('t'));
        // edtui's insert-mode Ctrl-W/Ctrl-U are delete actions that write the register;
        // like vim, insert mode must leave it (and the system clipboard) alone.
        let saved = (mode == EditorMode::Insert).then(|| self.register.borrow().clone());
        self.handler.on_key_event(key, &mut self.state);
        if let Some(saved) = saved {
            *self.register.borrow_mut() = saved;
        }
        None
    }

    pub(super) fn title(&self, theme: &Theme) -> Line<'static> {
        let (name, pill, rest) = match self.state.mode {
            EditorMode::Normal => (
                "NORMAL",
                theme.vim_normal,
                Span::styled(
                    "Enter send · i insert · k/j history · Ctrl-E editor",
                    theme.hint,
                ),
            ),
            EditorMode::Insert => (
                "INSERT",
                theme.vim_insert,
                Span::styled("Esc normal · Ctrl-C quit", theme.hint),
            ),
            EditorMode::Visual => (
                "VISUAL",
                theme.vim_visual,
                Span::styled("y copy · Esc normal", theme.hint),
            ),
            EditorMode::Search => (
                "SEARCH",
                theme.vim_search,
                Span::raw(format!("/{}", self.state.search_pattern())),
            ),
        };
        Line::from(vec![
            Span::styled(format!(" {name} "), pill),
            Span::raw(" "),
            rest,
        ])
    }

    // Mirrors edtui's char-by-char wrap. The cursor just past a width-filled line sits
    // on an extra row, as edtui draws it.
    pub(super) fn wrapped_rows(&self, width: usize) -> usize {
        let width = width.max(1);
        let cursor = self.state.cursor;
        let mut total = 0;
        for (i, line) in self.state.lines.iter_row().enumerate() {
            let (mut rows, mut row_width) = (0, 0);
            for &ch in line {
                let w = if ch == '\t' {
                    TAB_WIDTH
                } else {
                    ch.width().unwrap_or(0)
                };
                if row_width + w > width {
                    rows += 1;
                    row_width = 0;
                }
                row_width += w;
            }
            if !line.is_empty() {
                rows += 1;
            }
            total += rows.max(1);
            if i == cursor.row && cursor.col >= line.len() && row_width >= width {
                total += 1;
            }
        }
        total.max(1)
    }

    pub(super) fn render(&mut self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let theme = EditorTheme::default()
            .base(Style::default())
            .cursor_style(Style::default().add_modifier(Modifier::REVERSED))
            .selection_style(Style::default().add_modifier(Modifier::REVERSED))
            .hide_status_line();
        ratatui::widgets::Widget::render(
            EditorView::new(&mut self.state)
                .theme(theme)
                .wrap(true)
                .tab_width(TAB_WIDTH),
            area,
            buf,
        );
    }
}

fn fresh_state(register: &Rc<RefCell<Register>>) -> EditorState {
    let mut state = EditorState::default();
    state.mode = EditorMode::Insert;
    state.set_clipboard(SharedRegister(register.clone()));
    state
}

pub(super) fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_is_a_mode_pill_then_hints() {
        let theme = Theme::builtin(true);
        let check = |vim: &Vim, name: &str, pill: Style, rest: &str, rest_style: Style| {
            let line = vim.title(&theme);
            assert_eq!(line.spans[0].content, format!(" {name} "));
            assert_eq!(line.spans[0].style, pill, "{name} pill");
            assert_eq!(line.spans[2].content, rest);
            assert_eq!(line.spans[2].style, rest_style, "{name} hints");
        };
        let press = |vim: &mut Vim, code| {
            vim.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        };
        let mut vim = Vim::new();
        let hint = theme.hint;
        check(
            &vim,
            "INSERT",
            theme.vim_insert,
            "Esc normal · Ctrl-C quit",
            hint,
        );
        press(&mut vim, KeyCode::Esc);
        let normal = "Enter send · i insert · k/j history · Ctrl-E editor";
        check(&vim, "NORMAL", theme.vim_normal, normal, hint);
        press(&mut vim, KeyCode::Char('v'));
        check(
            &vim,
            "VISUAL",
            theme.vim_visual,
            "y copy · Esc normal",
            hint,
        );
        press(&mut vim, KeyCode::Esc);
        press(&mut vim, KeyCode::Char('/'));
        press(&mut vim, KeyCode::Char('x'));
        check(&vim, "SEARCH", theme.vim_search, "/x", Style::default());
    }

    #[test]
    fn osc52_wraps_base64_in_the_set_clipboard_sequence() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(osc52(""), "\x1b]52;c;\x07");
    }

    #[test]
    fn wrapped_rows_follow_edtuis_wrap() {
        let mut vim = Vim::new();
        assert_eq!(vim.wrapped_rows(4), 1);
        vim.set_text("abcdefghij\n\nxy");
        assert_eq!(vim.wrapped_rows(4), 3 + 1 + 1);
        vim.set_text("abcd");
        assert_eq!(vim.wrapped_rows(4), 2, "cursor past a full row adds one");
        vim.state.cursor = Index2::new(0, 1);
        assert_eq!(vim.wrapped_rows(4), 1);
        vim.set_text("ab界");
        assert_eq!(vim.wrapped_rows(3), 2, "a wide char moves to the next row");
    }

    #[test]
    fn yanks_reach_the_clipboard_and_p_pastes_them() {
        let mut vim = Vim::new();
        vim.set_text("word");
        vim.state.mode = EditorMode::Normal;
        vim.state.cursor = Index2::new(0, 0);
        for c in ['y', 'y', 'p'] {
            vim.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(vim.take_clipboard().as_deref(), Some("\nword"));
        assert_eq!(vim.text(), "word\nword");
    }

    #[test]
    fn insert_mode_deletes_leave_the_register_and_clipboard_alone() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut vim = Vim::new();
        vim.set_text("keep");
        vim.state.mode = EditorMode::Normal;
        vim.state.cursor = Index2::new(0, 0);
        vim.on_key(key('y'));
        vim.on_key(key('y'));
        vim.take_clipboard();

        vim.on_key(key('o'));
        assert_eq!(vim.state.mode, EditorMode::Insert);
        for c in "typo".chars() {
            vim.on_key(key(c));
        }
        vim.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(vim.text(), "keep\n");
        assert_eq!(vim.take_clipboard(), None);

        vim.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        vim.on_key(key('p'));
        assert_eq!(vim.text(), "keep\nkeep\n");
    }

    #[test]
    fn normal_mode_dd_reaches_the_clipboard() {
        let mut vim = Vim::new();
        vim.set_text("gone\nstays");
        vim.state.mode = EditorMode::Normal;
        vim.state.cursor = Index2::new(0, 0);
        for _ in 0..2 {
            vim.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        }
        assert_eq!(vim.text(), "stays");
        assert!(vim.take_clipboard().is_some_and(|t| t.contains("gone")));
    }
}
