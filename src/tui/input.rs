use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use edtui::EditorMode;
use ratatui::layout::Position;
use tokio::sync::mpsc;

use crate::core::store::InputMode;
use crate::core::{ModelInfo, UiEvent};

use super::app::{App, LogEntry, Mode};
use super::vim::{Intercept, Vim};

impl App {
    pub(super) fn handle_background_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.pending_transition = Some(Mode::Foreground),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.quit = true;
            }
            KeyCode::Char('w') => self.cycle_pairing(),
            _ => {}
        }
    }

    fn cursor_byte(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map(|(b, _)| b)
            .unwrap_or(self.input.len())
    }

    fn insert_char(&mut self, c: char) {
        let b = self.cursor_byte();
        self.input.insert(b, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor -= 1;
        let b = self.cursor_byte();
        self.input.remove(b);
    }

    fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
    }

    fn byte_at(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.input.len())
    }

    fn delete_chars(&mut self, start: usize, end: usize) {
        let range = self.byte_at(start)..self.byte_at(end);
        self.input.replace_range(range, "");
        self.cursor = start;
    }

    // readline Ctrl-W semantics: skip trailing whitespace, then the word.
    fn prev_word_start(&self) -> usize {
        let chars: Vec<char> = self.input.chars().take(self.cursor).collect();
        let mut i = chars.len();
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn move_cursor_row(&mut self, delta: isize) -> bool {
        let width = self.input_view_width.max(1);
        let (rows, row, col) = wrap_input(&self.input, self.cursor, width);
        let target = row as isize + delta;
        if target < 0 || target as usize >= rows.len() {
            return false;
        }
        self.cursor = char_index_at(&self.input, target as usize, col, width);
        true
    }

    fn set_input_from_history(&mut self, text: String) {
        self.cursor = text.chars().count();
        self.input = text;
    }

    fn history_prev(&mut self) {
        let Some(i) = self
            .history_pos
            .unwrap_or(self.history.len())
            .checked_sub(1)
        else {
            return;
        };
        if self.history_pos.is_none() {
            self.history_draft = std::mem::take(&mut self.input);
        }
        self.history_pos = Some(i);
        self.set_input_from_history(self.history[i].clone());
    }

    fn history_next(&mut self) {
        let Some(i) = self.history_pos else {
            return;
        };
        let text = if i + 1 < self.history.len() {
            self.history_pos = Some(i + 1);
            self.history[i + 1].clone()
        } else {
            self.history_pos = None;
            std::mem::take(&mut self.history_draft)
        };
        self.set_input_from_history(text);
    }

    fn line_start(&self) -> usize {
        let mut start = 0;
        for (i, c) in self.input.chars().take(self.cursor).enumerate() {
            if c == '\n' {
                start = i + 1;
            }
        }
        start
    }

    fn line_end(&self) -> usize {
        self.input
            .chars()
            .enumerate()
            .skip(self.cursor)
            .find(|(_, c)| *c == '\n')
            .map(|(i, _)| i)
            .unwrap_or_else(|| self.input.chars().count())
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, ui_tx: &mpsc::Sender<UiEvent>) {
        // DISAMBIGUATE_ESCAPE_CODES also reports Release/Repeat — ignore non-Press.
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let _ = ui_tx.try_send(UiEvent::Quit);
            self.quit = true;
            return;
        }
        if let Some(mut pending) = self.pending.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let _ = ui_tx.try_send(UiEvent::PermissionResponse {
                        tool_use_id: pending.tool_use_id,
                        allow: true,
                    });
                    self.auto_scroll = true;
                }
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n') | KeyCode::Char('N') => {
                    let _ = ui_tx.try_send(UiEvent::PermissionResponse {
                        tool_use_id: pending.tool_use_id,
                        allow: false,
                    });
                    self.auto_scroll = true;
                }
                KeyCode::Up => {
                    pending.scroll = pending.scroll.saturating_sub(1);
                    self.pending = Some(pending);
                }
                KeyCode::Down => {
                    pending.scroll = pending.scroll.saturating_add(1);
                    self.pending = Some(pending);
                }
                KeyCode::PageUp => {
                    pending.scroll = pending.scroll.saturating_sub(10);
                    self.pending = Some(pending);
                }
                KeyCode::PageDown => {
                    pending.scroll = pending.scroll.saturating_add(10);
                    self.pending = Some(pending);
                }
                _ => {
                    self.pending = Some(pending);
                }
            }
            return;
        }
        if let Some(sel) = self.model_picker {
            match key.code {
                KeyCode::Up => self.model_picker = Some(sel.saturating_sub(1)),
                KeyCode::Down => {
                    self.model_picker = Some((sel + 1).min(self.models.len() - 1));
                }
                KeyCode::Enter => {
                    self.model_picker = None;
                    let ModelInfo { label, id, .. } = self.models[sel].clone();
                    if id != self.model {
                        self.model = id.clone();
                        self.push(LogEntry::Info(format!("model set to {label} ({id})")));
                        self.push(LogEntry::Blank);
                        self.auto_scroll = true;
                        let _ = ui_tx.try_send(UiEvent::Command {
                            line: format!("/model {id}"),
                        });
                    }
                }
                KeyCode::Esc => self.model_picker = None,
                _ => {}
            }
            return;
        }
        if self.help_open {
            if key.code == KeyCode::Esc {
                self.help_open = false;
            }
            return;
        }
        if let Some((sessions, sel)) = &mut self.session_picker {
            match key.code {
                KeyCode::Up => *sel = sel.saturating_sub(1),
                KeyCode::Down => *sel = (*sel + 1).min(sessions.len() - 1),
                KeyCode::Enter => {
                    let line = format!("/connect-peer {}", sessions[*sel].id);
                    self.session_picker = None;
                    let _ = ui_tx.try_send(UiEvent::Command { line });
                }
                KeyCode::Esc => self.session_picker = None,
                _ => {}
            }
            return;
        }

        if self.handle_global_key(key, ui_tx) {
            return;
        }
        if let Some(vim) = &mut self.vim {
            match vim.on_key(key) {
                None => {}
                Some(Intercept::Submit) => self.submit_vim(ui_tx),
                Some(Intercept::Older) => self.recall_into_vim(Self::history_prev),
                Some(Intercept::Newer) => self.recall_into_vim(Self::history_next),
                Some(Intercept::EditDraft) => self.draft_requested = true,
            }
            return;
        }

        match key.code {
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert_char('\n');
            }
            // Swallow Ctrl+J so it doesn't type a literal 'j'.
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {}
            // Odd trailing-backslash count = newline (POSIX parity): the newline escape
            // hatch that works regardless of terminal quirks.
            KeyCode::Enter
                if self
                    .input
                    .chars()
                    .take(self.cursor)
                    .fold(0usize, |run, c| if c == '\\' { run + 1 } else { 0 })
                    % 2
                    == 1 =>
            {
                self.backspace();
                self.insert_char('\n');
            }
            KeyCode::Enter => self.submit(ui_tx),
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor = self.line_start();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor = self.line_end();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_chars(self.line_start(), self.cursor);
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_chars(self.cursor, self.line_end());
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_chars(self.prev_word_start(), self.cursor);
            }
            KeyCode::Up => {
                if !self.move_cursor_row(-1) {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if !self.move_cursor_row(1) {
                    self.history_next();
                }
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.input.chars().count());
            }
            KeyCode::Char(c) => self.insert_char(c),
            KeyCode::Backspace => {
                self.backspace();
            }
            KeyCode::Home => {
                self.auto_scroll = false;
                self.scroll = 0;
            }
            KeyCode::End => {
                self.auto_scroll = true;
            }
            _ => {}
        }
    }

    // Keys nudge keeps in both input modes. Returns whether the key was taken.
    fn handle_global_key(&mut self, key: KeyEvent, ui_tx: &mpsc::Sender<UiEvent>) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('d') if ctrl && self.input_is_empty() => {
                let _ = ui_tx.try_send(UiEvent::Quit);
                self.quit = true;
            }
            KeyCode::Char('o') if ctrl => {
                self.expanded = !self.expanded;
            }
            // Ctrl+Shift+G arrives as 'G', as 'g'+SHIFT, or (without kitty) as plain Ctrl+G.
            KeyCode::Char('g') | KeyCode::Char('G') if ctrl => {
                self.view_requested = true;
            }
            KeyCode::Char('s') if ctrl => {
                self.card_open = !self.card_open;
                self.card_scroll = 0;
            }
            KeyCode::Up if alt && self.card_open => {
                self.card_scroll = self.card_scroll.saturating_sub(1);
            }
            KeyCode::Down if alt && self.card_open => {
                self.card_scroll = self.card_scroll.saturating_add(1);
            }
            KeyCode::Char('p') if ctrl => {
                self.panels_open = !self.panels_shown() && !self.peer_panels.is_empty();
            }
            KeyCode::Up if alt && self.panels_shown() => self.scroll_panel(true, 1),
            KeyCode::Down if alt && self.panels_shown() => self.scroll_panel(false, 1),
            // Vim keeps Esc and Tab until it is in normal mode, so insert mode still has them.
            KeyCode::Tab if self.panels_shown() && self.vim_normal_or_off() => {
                self.panel_focus = (self.panel_focus + 1) % self.peer_panels.len();
            }
            KeyCode::Esc if self.card_open && self.vim_normal_or_off() => {
                self.card_open = false;
            }
            KeyCode::Esc if self.panels_shown() && self.vim_normal_or_off() => {
                self.panels_open = false;
            }
            KeyCode::PageUp if self.card_open => {
                self.card_scroll = self.card_scroll.saturating_sub(10);
            }
            KeyCode::PageDown if self.card_open => {
                self.card_scroll = self.card_scroll.saturating_add(10);
            }
            KeyCode::PageUp if self.panels_shown() => self.scroll_panel(true, 10),
            KeyCode::PageDown if self.panels_shown() => self.scroll_panel(false, 10),
            KeyCode::PageUp => {
                self.auto_scroll = false;
                self.scroll = self.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10);
            }
            _ => return false,
        }
        true
    }

    fn vim_normal_or_off(&self) -> bool {
        self.vim
            .as_ref()
            .is_none_or(|v| v.state.mode == EditorMode::Normal)
    }

    fn input_is_empty(&self) -> bool {
        match &self.vim {
            Some(vim) => vim.text().is_empty(),
            None => self.input.is_empty(),
        }
    }

    fn submit(&mut self, ui_tx: &mpsc::Sender<UiEvent>) {
        let trimmed = self.input.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.eq_ignore_ascii_case("exit") {
            let _ = ui_tx.try_send(UiEvent::Quit);
            self.quit = true;
            return;
        }
        self.history_pos = None;
        self.history_draft.clear();
        // Single-line `/...` is a slash command; multi-line starting with `/` is a message.
        if trimmed.starts_with('/') && !trimmed.contains('\n') {
            let cmd = trimmed.to_string();
            self.clear_input();
            self.push_history(cmd.clone());
            self.handle_command(&cmd, ui_tx);
            return;
        }
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        // Rendered on the broker's echo, not here, so live and replay match. The echo
        // also adds it to history.
        self.status = "thinking".into();
        self.auto_scroll = true;
        let _ = ui_tx.try_send(UiEvent::UserMessage { text });
    }

    // In vim mode `input` holds the editor's text only for the duration of a submit or a
    // history step, so both share the standard-mode code.
    fn submit_vim(&mut self, ui_tx: &mpsc::Sender<UiEvent>) {
        if let Some(vim) = &self.vim {
            self.input = vim.text();
        }
        self.submit(ui_tx);
        if self.input.trim().is_empty() {
            self.clear_input();
            if let Some(vim) = &mut self.vim {
                vim.clear();
            }
        }
    }

    fn recall_into_vim(&mut self, step: fn(&mut Self)) {
        if let Some(vim) = &self.vim {
            self.input = vim.text();
        }
        let before = self.history_pos;
        step(self);
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        if self.history_pos != before
            && let Some(vim) = &mut self.vim
        {
            vim.set_text(&text);
        }
    }

    // Only front-end UI commands are handled here; every other `/…` line (including
    // `/model <id>`) is sent verbatim and parsed server-side.
    fn handle_command(&mut self, cmd: &str, ui_tx: &mpsc::Sender<UiEvent>) {
        let mut parts = cmd.split_whitespace();
        match parts.next() {
            Some("/model") if parts.next().is_none() => {
                if self.models.is_empty() {
                    self.push(LogEntry::Warn("model list not available yet".into()));
                    self.push(LogEntry::Blank);
                    self.auto_scroll = true;
                    return;
                }
                let current = self
                    .models
                    .iter()
                    .position(|m| m.id == self.model)
                    .unwrap_or(0);
                self.model_picker = Some(current);
            }
            // The run loop performs the detach (it holds the SessionHost).
            Some("/background") | Some("/bg") => {
                self.pending_transition = Some(Mode::Background);
            }
            Some("/view") => self.view_requested = true,
            Some("/help") => self.help_open = true,
            Some("/sessions") => self.show_greeting = true,
            Some("/vim") => self.toggle_vim(),
            _ => {
                self.auto_scroll = true;
                let _ = ui_tx.try_send(UiEvent::Command {
                    line: cmd.to_string(),
                });
            }
        }
    }

    // The draft is the `/vim` line itself, which submit has already consumed, so both
    // modes start from an empty box.
    fn toggle_vim(&mut self) {
        let mode = if self.vim.take().is_some() {
            InputMode::Standard
        } else {
            self.vim = Some(Vim::new());
            InputMode::Vim
        };
        let state = if mode == InputMode::Vim { "on" } else { "off" };
        self.push(LogEntry::Info(format!("vim input {state}")));
        if let Err(e) = (self.save_input_mode)(mode) {
            self.push(LogEntry::Warn(format!(
                "could not remember the input mode: {e:#}"
            )));
        }
        self.push(LogEntry::Blank);
        self.auto_scroll = true;
    }

    // Returns true when visible state changed, so the caller can skip motion-only redraws.
    pub(super) fn handle_mouse(&mut self, ev: MouseEvent) -> bool {
        // A pending permission prompt is modal, so the wheel scrolls it rather than the log.
        if let Some(pending) = &mut self.pending {
            match ev.kind {
                MouseEventKind::ScrollUp => {
                    pending.scroll = pending.scroll.saturating_sub(3);
                    return true;
                }
                MouseEventKind::ScrollDown => {
                    pending.scroll = pending.scroll.saturating_add(3);
                    return true;
                }
                _ => return false,
            }
        }
        if self.card_open && self.card_area.contains(Position::new(ev.column, ev.row)) {
            match ev.kind {
                MouseEventKind::ScrollUp => {
                    self.card_scroll = self.card_scroll.saturating_sub(3);
                    return true;
                }
                MouseEventKind::ScrollDown => {
                    self.card_scroll = self.card_scroll.saturating_add(3);
                    return true;
                }
                _ => return false,
            }
        }
        if self.panels_shown() && self.panel_area.contains(Position::new(ev.column, ev.row)) {
            match ev.kind {
                MouseEventKind::ScrollUp => self.scroll_panel(true, 3),
                MouseEventKind::ScrollDown => self.scroll_panel(false, 3),
                _ => return false,
            }
            return true;
        }
        match ev.kind {
            MouseEventKind::ScrollUp => {
                self.auto_scroll = false;
                self.scroll = self.scroll.saturating_sub(3);
                true
            }
            MouseEventKind::ScrollDown => {
                self.scroll = self.scroll.saturating_add(3);
                true
            }
            _ => false,
        }
    }

    fn scroll_panel(&mut self, up: bool, rows: usize) {
        let panel = &mut self.peer_panels[self.panel_focus];
        if up {
            panel.follow = false;
            panel.scroll = panel.scroll.saturating_sub(rows);
        } else {
            panel.scroll = panel.scroll.saturating_add(rows);
        }
    }

    // Bracketed paste arrives as one event (newlines intact). Normalize tabs/control
    // chars here, since a literal tab garbles cells and desyncs the cursor math.
    pub(super) fn handle_paste(&mut self, text: String) {
        let mut normalized = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '\t' => normalized.push_str("    "),
                '\n' => normalized.push('\n'),
                c if c.is_control() => {}
                c => normalized.push(c),
            }
        }
        match &mut self.vim {
            Some(vim) => vim.insert_str(&normalized),
            None => {
                let b = self.cursor_byte();
                self.input.insert_str(b, &normalized);
                self.cursor += normalized.chars().count();
            }
        }
    }
}

// Char-based (not word) wrap so a row maps to an exact cell range. A width-filled
// final line gets a trailing empty row so the cursor has a cell to sit in.
pub(super) fn wrap_input(input: &str, cursor: usize, width: usize) -> (Vec<String>, usize, usize) {
    let width = width.max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut cursor_row = 0;
    let mut cursor_col = 0;
    let mut cursor_located = false;
    let mut remaining = cursor;

    for logical in input.split('\n') {
        let chars: Vec<char> = logical.chars().collect();
        let len = chars.len();
        let line_start_row = rows.len();
        if len == 0 {
            rows.push(String::new());
        } else {
            let mut start = 0;
            while start < len {
                let end = (start + width).min(len);
                rows.push(chars[start..end].iter().collect());
                start = end;
            }
        }
        if !cursor_located && remaining <= len {
            cursor_row = line_start_row + remaining / width;
            cursor_col = remaining % width;
            cursor_located = true;
        } else if !cursor_located {
            remaining -= len + 1; // line chars plus the '\n' separator
        }
    }

    while cursor_row >= rows.len() {
        rows.push(String::new());
    }
    (rows, cursor_row, cursor_col)
}

// Inverse of wrap_input's cursor mapping; must use the same char-wrap.
fn char_index_at(input: &str, row: usize, col: usize, width: usize) -> usize {
    let width = width.max(1);
    let mut char_pos = 0;
    let mut first_row = 0;
    for logical in input.split('\n') {
        let len = logical.chars().count();
        let line_rows = if len == 0 { 1 } else { len.div_ceil(width) };
        if row < first_row + line_rows {
            let row_start = (row - first_row) * width;
            let row_len = (len - row_start).min(width);
            return char_pos + row_start + col.min(row_len);
        }
        first_row += line_rows;
        char_pos += len + 1; // line chars plus the '\n' separator
    }
    input.chars().count()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::app::{PairScope, UiConfig};
    use super::*;

    pub(in crate::tui) fn test_app() -> App {
        App::new(test_cfg("s"))
    }

    pub(in crate::tui) fn test_cfg(session_id: &str) -> UiConfig {
        UiConfig {
            session_id: session_id.into(),
            session_name: None,
            auto: false,
            yolo: false,
            model: "m".into(),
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
            input_mode: InputMode::Standard,
            save_input_mode: |_| Ok(()),
            splash: false,
            theme: super::super::theme::Theme::builtin(true),
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn background_w_cycles_the_visible_pairing() {
        let mut app = test_app();
        app.pairing_qr = Some("FULL_QR".into());
        app.pairing_code = Some("full-code".into());
        app.pairing_qr_watch = Some("WATCH_QR".into());
        app.pairing_code_watch = Some("watch-code".into());
        app.pairing_qr_agent = Some("AGENT_QR".into());
        app.pairing_code_agent = Some("agent-code".into());
        app.mode = Mode::Background;

        assert_eq!(app.pair_scope, PairScope::Full);
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("FULL_QR")
        );

        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(app.pair_scope, PairScope::Watch);
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("WATCH_QR")
        );
        assert_eq!(
            app.visible_pairing_code().map(String::as_str),
            Some("watch-code")
        );

        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(app.pair_scope, PairScope::Agent);
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("AGENT_QR")
        );
        assert_eq!(
            app.visible_pairing_code().map(String::as_str),
            Some("agent-code")
        );

        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(app.pair_scope, PairScope::Full);
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("FULL_QR")
        );
    }

    #[tokio::test]
    async fn background_w_skips_a_missing_scope() {
        let mut app = test_app();
        app.pairing_qr = Some("FULL_QR".into());
        app.pairing_code = Some("full-code".into());
        app.pairing_qr_agent = Some("AGENT_QR".into());
        app.pairing_code_agent = Some("agent-code".into());
        app.mode = Mode::Background;

        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(app.pair_scope, PairScope::Agent, "watch is skipped");
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("AGENT_QR")
        );

        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(
            app.pair_scope,
            PairScope::Full,
            "wraps past the absent watch"
        );
    }

    #[tokio::test]
    async fn background_w_is_a_noop_with_only_full() {
        let mut app = test_app();
        app.pairing_qr = Some("FULL_QR".into());
        app.mode = Mode::Background;
        app.handle_background_key(press(KeyCode::Char('w')));
        assert_eq!(app.pair_scope, PairScope::Full);
        assert_eq!(
            app.visible_pairing_qr().map(String::as_str),
            Some("FULL_QR")
        );
    }

    #[tokio::test]
    async fn typing_exit_quits_case_insensitively() {
        for word in ["exit", "ExIt"] {
            let mut app = test_app();
            let (tx, mut rx) = mpsc::channel(4);
            for c in word.chars() {
                app.handle_key(press(KeyCode::Char(c)), &tx);
            }
            app.handle_key(press(KeyCode::Enter), &tx);

            assert!(app.quit);
            assert!(matches!(rx.try_recv(), Ok(UiEvent::Quit)));
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn app_with_input(text: &str, cursor: usize, width: usize) -> App {
        let mut app = test_app();
        app.input = text.into();
        app.cursor = cursor;
        app.input_view_width = width;
        app
    }

    #[tokio::test]
    async fn up_down_move_across_logical_lines() {
        let mut app = app_with_input("abc\ndef", 5, 80);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.cursor, 1);
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!(app.cursor, 5);
    }

    #[tokio::test]
    async fn up_down_move_across_wrapped_rows() {
        // width 4 wraps "abcdefghij" into "abcd" / "efgh" / "ij"
        let mut app = app_with_input("abcdefghij", 9, 4);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.cursor, 5);
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.cursor, 1);
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!(app.cursor, 5);
    }

    #[tokio::test]
    async fn down_clamps_to_short_row() {
        let mut app = app_with_input("abcdefghij", 7, 4);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!(app.cursor, 10);
    }

    #[tokio::test]
    async fn up_at_top_and_down_at_bottom_are_noops() {
        let mut app = app_with_input("abc\ndef", 1, 80);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.cursor, 1);
        app.cursor = 5;
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!(app.cursor, 5);
    }

    #[tokio::test]
    async fn ctrl_u_deletes_to_line_start() {
        let mut app = app_with_input("ab\ncdef", 5, 80);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(ctrl('u'), &tx);
        assert_eq!(app.input, "ab\nef");
        assert_eq!(app.cursor, 3);
    }

    #[tokio::test]
    async fn ctrl_k_deletes_to_line_end() {
        let mut app = app_with_input("hello world\nnext", 5, 80);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(ctrl('k'), &tx);
        assert_eq!(app.input, "hello\nnext");
        assert_eq!(app.cursor, 5);
    }

    #[tokio::test]
    async fn ctrl_w_deletes_previous_word() {
        let mut app = app_with_input("hello world ", 12, 80);
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(ctrl('w'), &tx);
        assert_eq!(app.input, "hello ");
        assert_eq!(app.cursor, 6);
    }

    #[tokio::test]
    async fn shift_enter_inserts_newline_without_sending() {
        let mut app = app_with_input("hi", 2, 80);
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), &tx);
        assert_eq!(app.input, "hi\n");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn alt_enter_sends() {
        let mut app = app_with_input("hi", 2, 80);
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), &tx);
        assert!(app.input.is_empty());
        match rx.try_recv() {
            Ok(UiEvent::UserMessage { text }) => assert_eq!(text, "hi"),
            other => panic!("expected the message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn backslash_enter_inserts_newline() {
        let mut app = app_with_input("hi\\", 3, 80);
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert_eq!(app.input, "hi\n");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn ctrl_j_inserts_nothing() {
        let mut app = app_with_input("hi", 2, 80);
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(ctrl('j'), &tx);
        assert_eq!(app.input, "hi");
        assert!(rx.try_recv().is_err());
    }

    fn header_after_session_info(auto: bool, yolo: bool) -> String {
        let mut app = test_app();
        app.handle_agent_event(crate::core::ControllerEvent::SessionInfo {
            model: "m".into(),
            cwd: "~/p".into(),
            git_branch: None,
            session_id: "s".into(),
            session_name: None,
            auto,
            yolo,
            summary: None,
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 10)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect()
    }

    #[test]
    fn header_shows_auto_badge_only_while_auto_is_on() {
        let on = header_after_session_info(true, false);
        assert!(on.contains(" owner  AUTO  nudge · s"), "{on}");
        let off = header_after_session_info(false, false);
        assert!(!off.contains("AUTO"), "{off}");
        assert!(off.contains(" owner  nudge · s"), "{off}");
    }

    #[test]
    fn header_shows_yolo_badge_only_while_yolo_is_on() {
        let on = header_after_session_info(false, true);
        assert!(on.contains(" owner  YOLO  nudge · s"), "{on}");
        assert!(!on.contains("AUTO"), "{on}");
        let off = header_after_session_info(false, false);
        assert!(!off.contains("YOLO"), "{off}");
    }

    #[tokio::test]
    async fn session_picker_enter_connects_by_id_and_esc_closes_it_keeping_typed_input() {
        let choice = |id: &str, name: &str| crate::core::SessionChoice {
            id: id.into(),
            name: Some(name.into()),
            live: true,
            turns: 0,
            last_activity: 0,
            connected: false,
        };
        let open = |app: &mut App| {
            app.handle_agent_event(crate::core::ControllerEvent::SessionPicker {
                sessions: vec![choice("id-a", "alpha"), choice("id-b", "beta")],
            })
        };
        let mut app = app_with_input("draft", 5, 80);
        let (tx, mut rx) = mpsc::channel(4);

        open(&mut app);
        app.handle_key(press(KeyCode::Down), &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.session_picker.is_none());
        match rx.try_recv() {
            Ok(UiEvent::Command { line }) => assert_eq!(line, "/connect-peer id-b"),
            other => panic!("expected the connect command, got {other:?}"),
        }

        open(&mut app);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(app.session_picker.is_none());
        assert!(rx.try_recv().is_err(), "Esc must send nothing");
        assert_eq!(app.input, "draft");
    }

    #[tokio::test]
    async fn ctrl_g_ctrl_shift_g_and_view_request_the_editor_without_sending() {
        let keys = [
            ctrl('g'),
            KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            KeyEvent::new(
                KeyCode::Char('G'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        ];
        for key in keys {
            let mut app = app_with_input("draft", 5, 80);
            let (tx, mut rx) = mpsc::channel(4);
            app.handle_key(key, &tx);
            assert!(app.view_requested, "{key:?}");
            assert_eq!(app.input, "draft");
            assert!(rx.try_recv().is_err());
        }

        let mut app = app_with_input("/view", 5, 80);
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.view_requested);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn log_rows_have_no_side_borders() {
        let mut app = test_app();
        app.push(super::super::app::LogEntry::Info("x".repeat(200)));
        let rows = render_rows(&mut app, 20);
        for row in &rows[..16] {
            let first = row.chars().next().unwrap();
            let last = row.chars().last().unwrap();
            assert!(first != '│' && last != '│', "{row}");
        }
        assert!(rows[1].starts_with("ℹ "), "{}", rows[1]);
        // The unbroken run wraps onto its own rows, filling every column.
        assert_eq!(rows[2], "x".repeat(80));
    }

    #[tokio::test]
    async fn help_lists_every_command_and_key_and_esc_closes_it() {
        let mut app = app_with_input("/help", 5, 80);
        app.commands = crate::core::control::command_catalog();
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.help_open);
        assert!(rx.try_recv().is_err(), "/help is local");

        let text = render_rows(&mut app, 60).join("\n");
        for command in app.commands.iter().map(|c| c.name.as_str()).chain([
            "/model",
            "/background, /bg",
            "/view",
            "/vim",
            "/sessions",
            "/help",
        ]) {
            assert!(text.contains(command), "{command} missing:\n{text}");
        }
        for key in [
            "Shift+Enter",
            "Ctrl-W",
            "Ctrl-O",
            "Ctrl-G",
            "Ctrl-S",
            "Ctrl-T",
            "Alt-↑ / Alt-↓",
            "PgUp / PgDn",
            "Esc close",
        ] {
            assert!(text.contains(key), "{key} missing:\n{text}");
        }

        assert_eq!(
            text.matches("│/model ").count(),
            1,
            "the catalog's /model folds into the local one:\n{text}"
        );

        app.handle_key(press(KeyCode::Char('q')), &tx);
        assert!(app.help_open, "only Esc closes it");
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(!app.help_open);
    }

    fn render_rows(app: &mut App, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn request_permission(app: &mut App, summary: &str) {
        app.handle_agent_event(crate::core::ControllerEvent::PermissionRequest {
            tool_use_id: "t".into(),
            tool_name: "Bash".into(),
            summary: summary.into(),
        });
    }

    #[tokio::test]
    async fn permission_prompt_replaces_the_input_box_and_keeps_the_log_visible() {
        let mut app = app_with_input("draft", 5, 80);
        app.push(super::super::app::LogEntry::Info("earlier log line".into()));
        request_permission(&mut app, "rm -rf target");

        let rows = render_rows(&mut app, 20);
        assert!(rows[1..10].iter().any(|r| r.contains("earlier log line")));
        let bottom = rows[10..].join("\n");
        assert!(bottom.contains("rm -rf target"), "{bottom}");
        assert!(rows[18].contains("Allow?"), "{}", rows[18]);
        assert!(!bottom.contains("draft"), "{bottom}");

        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Char('y')), &tx);
        let rows = render_rows(&mut app, 20);
        assert!(rows[17].contains("message Enter send"), "{}", rows[17]);
        assert!(rows[18].contains("draft"), "{}", rows[18]);
    }

    #[tokio::test]
    async fn long_permission_prompt_is_capped_and_keeps_the_allow_line() {
        let mut app = test_app();
        let summary: Vec<String> = (0..100).map(|i| format!("line {i}")).collect();
        request_permission(&mut app, &summary.join("\n"));

        let rows = render_rows(&mut app, 30);
        // 40% of 30 rows: the prompt's top border sits at row 18.
        assert!(rows[18].contains("permission (↑/↓ scroll)"), "{}", rows[18]);
        assert!(rows[28].contains("Allow?"), "{}", rows[28]);
    }

    #[tokio::test]
    async fn enter_on_a_permission_prompt_denies() {
        let mut app = test_app();
        request_permission(&mut app, "rm -rf target");
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.pending.is_none());
        match rx.try_recv() {
            Ok(UiEvent::PermissionResponse { tool_use_id, allow }) => {
                assert_eq!((tool_use_id.as_str(), allow), ("t", false));
            }
            other => panic!("expected a denial, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ctrl_c_quits_with_a_prompt_or_picker_open() {
        let opens: [fn(&mut App); 3] = [
            |app| request_permission(app, "rm -rf target"),
            |app| {
                app.models = vec![ModelInfo {
                    id: "m".into(),
                    label: "M".into(),
                    context_window: None,
                }];
                app.model_picker = Some(0);
            },
            |app| {
                app.handle_agent_event(crate::core::ControllerEvent::SessionPicker {
                    sessions: vec![crate::core::SessionChoice {
                        id: "id-a".into(),
                        name: None,
                        live: true,
                        turns: 0,
                        last_activity: 0,
                        connected: false,
                    }],
                })
            },
        ];
        for open in opens {
            let mut app = test_app();
            open(&mut app);
            let (tx, mut rx) = mpsc::channel(4);
            app.handle_key(ctrl('c'), &tx);
            assert!(app.quit);
            assert!(matches!(rx.try_recv(), Ok(UiEvent::Quit)));
        }
    }

    fn echo(app: &mut App, text: &str, sender: &str) {
        app.handle_agent_event(crate::core::ControllerEvent::UserMessage {
            text: text.into(),
            sender: sender.into(),
            role: crate::core::SenderRole::Supervisor,
        });
    }

    fn submit(app: &mut App, text: &str, tx: &mpsc::Sender<UiEvent>) {
        app.handle_paste(text.into());
        app.handle_key(press(KeyCode::Enter), tx);
    }

    #[tokio::test]
    async fn up_on_empty_box_recalls_newest_then_older_and_stops_at_oldest() {
        let mut app = app_with_input("", 0, 80);
        let (tx, _rx) = mpsc::channel(4);
        echo(&mut app, "one", "u");
        echo(&mut app, "two", "u");

        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!((app.input.as_str(), app.cursor), ("two", 3));
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.input, "one");
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.input, "one");
    }

    #[tokio::test]
    async fn down_past_newest_restores_the_draft() {
        let mut app = app_with_input("dra", 3, 80);
        let (tx, _rx) = mpsc::channel(4);
        echo(&mut app, "one", "u");

        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.input, "one");
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!((app.input.as_str(), app.cursor), ("dra", 3));
        app.handle_key(press(KeyCode::Down), &tx);
        assert_eq!(app.input, "dra");
    }

    #[tokio::test]
    async fn up_off_the_first_row_moves_the_cursor_and_multi_row_entries_are_walked_first() {
        let mut app = app_with_input("abc\ndef", 5, 80);
        let (tx, _rx) = mpsc::channel(4);
        echo(&mut app, "one", "u");
        echo(&mut app, "a\nb", "u");

        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!((app.input.as_str(), app.cursor), ("abc\ndef", 1));
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!((app.input.as_str(), app.cursor), ("a\nb", 3));
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!((app.input.as_str(), app.cursor), ("a\nb", 1));
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.input, "one");
    }

    #[tokio::test]
    async fn slash_commands_enter_history_without_consecutive_duplicates() {
        let mut app = test_app();
        let (tx, _rx) = mpsc::channel(4);
        submit(&mut app, "/view", &tx);
        submit(&mut app, "/peers", &tx);
        submit(&mut app, "/peers", &tx);
        echo(&mut app, "hi", "u");
        echo(&mut app, "hi", "u");
        submit(&mut app, "/view", &tx);
        assert_eq!(app.history, ["/view", "/peers", "hi", "/view"]);
    }

    #[tokio::test]
    async fn replay_seeds_own_messages_and_live_echo_and_reattach_add_nothing_twice() {
        let mut app = test_app();
        let (tx, mut rx) = mpsc::channel(4);
        echo(&mut app, "mine", "u");
        echo(&mut app, "theirs", "alice");

        submit(&mut app, "live", &tx);
        assert!(matches!(rx.try_recv(), Ok(UiEvent::UserMessage { .. })));
        echo(&mut app, "live", "u");
        assert_eq!(app.history, ["mine", "live"]);

        app.enter_foreground();
        for (text, sender) in [("mine", "u"), ("theirs", "alice"), ("live", "u")] {
            echo(&mut app, text, sender);
        }
        assert_eq!(app.history, ["mine", "live"]);
        echo(&mut app, "after", "u");
        assert_eq!(app.history, ["mine", "live", "after"]);
    }

    #[tokio::test]
    async fn sending_an_edited_recalled_entry_appends_and_keeps_the_original() {
        let mut app = test_app();
        let (tx, mut rx) = mpsc::channel(4);
        echo(&mut app, "fix it", "u");

        app.handle_key(press(KeyCode::Up), &tx);
        app.handle_key(press(KeyCode::Char('!')), &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        match rx.try_recv() {
            Ok(UiEvent::UserMessage { text }) => assert_eq!(text, "fix it!"),
            other => panic!("expected the edited message, got {other:?}"),
        }
        assert_eq!(app.history_pos, None);
        echo(&mut app, "fix it!", "u");
        assert_eq!(app.history, ["fix it", "fix it!"]);
    }
    fn vim_app() -> App {
        let mut app = test_app();
        app.vim = Some(super::super::vim::Vim::new());
        app
    }

    fn type_keys(app: &mut App, text: &str, tx: &mpsc::Sender<UiEvent>) {
        for c in text.chars() {
            app.handle_key(press(KeyCode::Char(c)), tx);
        }
    }

    fn vim_text(app: &App) -> String {
        app.vim.as_ref().unwrap().text()
    }

    fn vim_mode(app: &App) -> edtui::EditorMode {
        app.vim.as_ref().unwrap().state.mode
    }

    #[tokio::test]
    async fn vim_insert_mode_enter_inserts_a_newline_and_sends_nothing() {
        let mut app = vim_app();
        let (tx, mut rx) = mpsc::channel(4);
        type_keys(&mut app, "hi", &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert_eq!(vim_text(&app), "hi\n");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn vim_esc_then_enter_sends_and_leaves_an_empty_insert_mode_box() {
        let mut app = vim_app();
        let (tx, mut rx) = mpsc::channel(4);
        assert_eq!(vim_mode(&app), edtui::EditorMode::Insert);
        type_keys(&mut app, "hi", &tx);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert_eq!(vim_mode(&app), edtui::EditorMode::Normal);
        app.handle_key(press(KeyCode::Enter), &tx);
        match rx.try_recv() {
            Ok(UiEvent::UserMessage { text }) => assert_eq!(text, "hi"),
            other => panic!("expected the message, got {other:?}"),
        }
        assert_eq!(vim_text(&app), "");
        assert_eq!(vim_mode(&app), edtui::EditorMode::Insert);
    }

    #[tokio::test]
    async fn vim_normal_mode_enter_runs_slash_commands_through_the_shared_submit() {
        let mut app = vim_app();
        let (tx, mut rx) = mpsc::channel(4);
        type_keys(&mut app, "/view", &tx);
        app.handle_key(press(KeyCode::Esc), &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.view_requested);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.history, ["/view"]);
    }

    #[tokio::test]
    async fn vim_k_on_the_first_row_recalls_history_and_moves_up_elsewhere() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        echo(&mut app, "old", "u");
        type_keys(&mut app, "a", &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        type_keys(&mut app, "b", &tx);
        app.handle_key(press(KeyCode::Esc), &tx);

        app.handle_key(press(KeyCode::Char('k')), &tx);
        assert_eq!(vim_text(&app), "a\nb");
        assert_eq!(app.vim.as_ref().unwrap().state.cursor.row, 0);
        app.handle_key(press(KeyCode::Char('k')), &tx);
        assert_eq!(vim_text(&app), "old");
        app.handle_key(press(KeyCode::Char('j')), &tx);
        assert_eq!(
            vim_text(&app),
            "a\nb",
            "past the newest entry restores the draft"
        );
    }

    #[tokio::test]
    async fn vim_k_after_f_is_the_find_target_not_history() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        echo(&mut app, "old", "u");
        type_keys(&mut app, "xxk", &tx);
        app.handle_key(press(KeyCode::Esc), &tx);
        app.handle_key(press(KeyCode::Char('0')), &tx);
        type_keys(&mut app, "fk", &tx);
        assert_eq!(vim_text(&app), "xxk");
        assert_eq!(app.vim.as_ref().unwrap().state.cursor.col, 2);
    }

    #[tokio::test]
    async fn vim_ctrl_e_requests_the_draft_editor_only_in_normal_mode() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "draft", &tx);
        app.handle_key(ctrl('e'), &tx);
        assert!(!app.draft_requested);
        app.handle_key(press(KeyCode::Esc), &tx);
        app.handle_key(ctrl('e'), &tx);
        assert!(app.draft_requested);
    }

    #[tokio::test]
    async fn vim_ctrl_c_quits_and_ctrl_d_quits_only_on_an_empty_box() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "x", &tx);
        app.handle_key(ctrl('d'), &tx);
        assert!(!app.quit);
        app.handle_key(ctrl('c'), &tx);
        assert!(app.quit);

        let mut app = vim_app();
        app.handle_key(ctrl('d'), &tx);
        assert!(app.quit);
    }

    #[tokio::test]
    async fn vim_box_shows_the_mode_in_its_title_and_grows_with_its_rows() {
        let mut app = vim_app();
        app.vim.as_mut().unwrap().set_text("a\nb\nc");
        let rows = render_rows(&mut app, 20);
        assert!(rows[15].contains(" INSERT  Esc normal"), "{}", rows[15]);
        assert!(rows[16].starts_with("│a"), "{}", rows[16]);
        assert!(rows[18].starts_with("│c"), "{}", rows[18]);

        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(press(KeyCode::Esc), &tx);
        let rows = render_rows(&mut app, 20);
        assert!(rows[15].contains(" NORMAL  Enter send"), "{}", rows[15]);
    }

    #[test]
    fn scrolled_hint_names_pgdn_in_vim_mode_and_end_in_standard() {
        for (mut app, hint) in [
            (vim_app(), "(scrolled — PgDn to follow)"),
            (test_app(), "(scrolled — End to follow)"),
        ] {
            for i in 0..40 {
                app.push(super::super::app::LogEntry::Info(format!("line {i}")));
            }
            render_rows(&mut app, 20);
            app.auto_scroll = false;
            app.scroll = 0;
            let rows = render_rows(&mut app, 20);
            assert!(rows.iter().any(|r| r.contains(hint)), "{rows:#?}");
        }
    }

    #[test]
    fn wheel_up_stops_following_and_wheel_back_to_the_bottom_resumes_it() {
        let wheel = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let mut app = test_app();
        for i in 0..40 {
            app.push(LogEntry::Info(format!("line {i}")));
        }
        render_rows(&mut app, 20);
        let bottom = app.scroll;

        app.handle_mouse(wheel(MouseEventKind::ScrollUp));
        app.push(LogEntry::Info("new".into()));
        render_rows(&mut app, 20);
        assert!(!app.auto_scroll);
        assert_eq!(app.scroll, bottom - 3);

        for _ in 0..2 {
            app.handle_mouse(wheel(MouseEventKind::ScrollDown));
        }
        render_rows(&mut app, 20);
        assert!(app.auto_scroll);
        let caught_up = app.scroll;
        app.push(LogEntry::Info("newer".into()));
        render_rows(&mut app, 20);
        assert_eq!(app.scroll, caught_up + 1);
    }

    #[tokio::test]
    async fn incoming_events_leave_a_scrolled_reader_in_place_until_they_act() {
        use crate::core::ControllerEvent;
        let mut app = test_app();
        for i in 0..40 {
            app.push(LogEntry::Info(format!("line {i}")));
        }
        render_rows(&mut app, 20);
        app.auto_scroll = false;
        app.scroll = 5;

        app.handle_agent_event(ControllerEvent::Notice {
            text: "[peer ab12] uses Bash: ls".into(),
            peer: None,
        });
        app.handle_agent_event(ControllerEvent::Warn { text: "w".into() });
        app.handle_agent_event(ControllerEvent::PermissionResolved {
            tool_name: "Bash".into(),
            allow: true,
        });
        echo(&mut app, "from a peer", "ab12");
        render_rows(&mut app, 20);
        assert!(!app.auto_scroll);
        assert_eq!(app.scroll, 5);

        let (tx, _rx) = mpsc::channel(4);
        submit(&mut app, "/peers", &tx);
        assert!(app.auto_scroll);
    }

    #[tokio::test]
    async fn ctrl_s_toggles_the_card_and_typing_still_edits_the_input() {
        let mut app = test_app();
        let (tx, mut rx) = mpsc::channel(4);
        app.handle_key(ctrl('s'), &tx);
        assert!(app.card_open);
        type_keys(&mut app, "hi", &tx);
        assert_eq!(app.input, "hi");
        assert!(app.card_open, "the card is not modal");
        app.handle_key(ctrl('s'), &tx);
        assert!(!app.card_open);

        app.handle_key(ctrl('s'), &tx);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(!app.card_open);
        assert_eq!(app.input, "hi");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn vim_ctrl_s_toggles_the_card_and_esc_leaves_insert_mode_before_closing_it() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(ctrl('s'), &tx);
        assert!(app.card_open);
        type_keys(&mut app, "hi", &tx);
        assert_eq!(vim_text(&app), "hi");

        app.handle_key(press(KeyCode::Esc), &tx);
        assert_eq!(vim_mode(&app), edtui::EditorMode::Normal);
        assert!(app.card_open);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(!app.card_open);

        app.handle_key(ctrl('s'), &tx);
        assert!(app.card_open);
        app.handle_key(ctrl('s'), &tx);
        assert!(!app.card_open);
    }

    #[tokio::test]
    async fn esc_closes_a_picker_before_the_card() {
        let mut app = test_app();
        let (tx, _rx) = mpsc::channel(4);
        app.card_open = true;
        app.help_open = true;
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(!app.help_open);
        assert!(app.card_open);
    }

    #[test]
    fn the_wheel_over_the_card_scrolls_the_card_and_elsewhere_the_log() {
        let wheel = |kind, column| MouseEvent {
            kind,
            column,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        let mut app = test_app();
        app.card_open = true;
        app.card_area = ratatui::layout::Rect::new(76, 0, 44, 36);
        app.scroll = 20;
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, 80));
        assert_eq!((app.card_scroll, app.scroll), (3, 20));
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, 80));
        assert_eq!((app.card_scroll, app.scroll), (0, 20));
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, 10));
        assert_eq!((app.card_scroll, app.scroll), (0, 17));
        app.card_open = false;
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, 80));
        assert_eq!((app.card_scroll, app.scroll), (0, 20));
    }

    #[tokio::test]
    async fn alt_arrows_scroll_the_open_card_and_it_reopens_at_the_top() {
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        let mut app = test_app();
        app.history = vec!["older".into()];
        let (tx, _rx) = mpsc::channel(4);
        app.handle_key(ctrl('s'), &tx);
        app.handle_key(alt(KeyCode::Up), &tx);
        assert_eq!(app.card_scroll, 0);
        app.handle_key(alt(KeyCode::Down), &tx);
        app.handle_key(alt(KeyCode::Down), &tx);
        app.handle_key(alt(KeyCode::Up), &tx);
        assert_eq!(app.card_scroll, 1);
        assert_eq!(
            app.input, "",
            "Alt-arrows don't recall history while the card is open"
        );
        app.handle_key(press(KeyCode::Up), &tx);
        assert_eq!(app.input, "older", "plain Up still does");

        app.handle_key(alt(KeyCode::Down), &tx);
        app.handle_key(ctrl('s'), &tx);
        app.handle_key(ctrl('s'), &tx);
        assert_eq!(app.card_scroll, 0);
    }

    #[tokio::test]
    async fn vim_alt_arrows_scroll_the_card_without_touching_the_editor() {
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "hi", &tx);
        app.handle_key(ctrl('s'), &tx);
        app.handle_key(alt(KeyCode::Down), &tx);
        assert_eq!(app.card_scroll, 1);
        assert_eq!(vim_text(&app), "hi");
        assert_eq!(vim_mode(&app), edtui::EditorMode::Insert);
    }

    fn peer_notice(app: &mut App, peer: Option<&str>, text: &str) {
        app.handle_agent_event(crate::core::ControllerEvent::Notice {
            text: text.into(),
            peer: peer.map(Into::into),
        });
    }

    fn app_with_children() -> App {
        let mut app = test_app();
        peer_notice(&mut app, Some("c1"), "[peer c1] uses Bash: ls");
        peer_notice(&mut app, Some("c2"), "[peer c2] planning\nstep two");
        peer_notice(&mut app, Some("c1"), "[peer c1] checks in — Bash: rm x");
        peer_notice(&mut app, None, "[peer c1] error: boom");
        roster(&mut app, &["c1", "c2"]);
        app
    }

    fn roster(app: &mut App, names: &[&str]) {
        let peers = names
            .iter()
            .map(|name| crate::core::events::PeerInfo {
                name: name.to_string(),
                kind: crate::core::ClientKind::Agent,
                supervised: true,
                session_id: None,
                task: None,
                summary: None,
            })
            .collect();
        app.handle_agent_event(crate::core::ControllerEvent::Capabilities {
            commands: Vec::new(),
            models: Vec::new(),
            mcp: Vec::new(),
            peers,
        });
    }

    fn panel_text(app: &App, i: usize) -> Vec<String> {
        app.peer_panels[i]
            .log
            .iter()
            .map(|e| match e {
                LogEntry::Info(t) => format!("info: {t}"),
                LogEntry::Warn(t) => format!("warn: {t}"),
                _ => panic!("panels hold Info and Warn rows"),
            })
            .collect()
    }

    #[tokio::test]
    async fn peer_activity_and_check_ins_land_in_the_panel_and_errors_stay_in_the_log() {
        let app = app_with_children();
        let names: Vec<_> = app.peer_panels.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["c1", "c2"]);
        assert_eq!(
            panel_text(&app, 0),
            ["info: uses Bash: ls", "warn: checks in — Bash: rm x"]
        );
        assert_eq!(panel_text(&app, 1), ["info: planning", "info: step two"]);
        assert_eq!(logged(&app), ["info: [peer c1] error: boom"]);
    }

    #[tokio::test]
    async fn each_connected_child_gets_a_status_row() {
        let mut app = app_with_children();
        app.peers.retain(|p| p.name == "c1");
        let rows = render_rows(&mut app, 20).join("\n");
        assert!(rows.contains("▸ c1: checks in — Bash: rm x"), "{rows}");
        assert!(
            !rows.contains("▸ c2"),
            "a disconnected child has no row: {rows}"
        );
    }

    #[tokio::test]
    async fn status_rows_stop_at_three_and_count_the_rest() {
        let mut app = test_app();
        let names = ["c1", "c2", "c3", "c4", "c5"];
        for name in names {
            peer_notice(&mut app, Some(name), "working");
        }
        roster(&mut app, &names);
        let rows = render_rows(&mut app, 30);
        let status: Vec<_> = rows
            .iter()
            .filter(|r| r.contains('▸') || r.contains("more"))
            .collect();
        assert_eq!(status.len(), 4, "{rows:#?}");
        assert!(status[3].contains("+2 more"), "{rows:#?}");
    }

    #[tokio::test]
    async fn a_dismissed_or_disconnected_child_loses_its_panel() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = app_with_children();
        app.handle_key(ctrl('p'), &tx);
        app.handle_key(press(KeyCode::Tab), &tx);
        roster(&mut app, &["c2"]);
        let names: Vec<_> = app.peer_panels.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["c2"]);
        assert_eq!(app.panel_focus, 0, "focus follows c2");
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.panel_focus, 0, "Tab skips the dead panel");

        roster(&mut app, &[]);
        assert!(app.peer_panels.is_empty() && !app.panels_shown());
    }

    #[tokio::test]
    async fn ctrl_p_tab_alt_arrows_and_esc_drive_the_panels() {
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        let (tx, _rx) = mpsc::channel(4);
        let mut app = test_app();
        app.handle_key(ctrl('p'), &tx);
        assert!(!app.panels_open, "nothing to show yet");

        let mut app = app_with_children();
        app.handle_key(ctrl('p'), &tx);
        assert!(app.panels_open);
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.panel_focus, 1);
        app.handle_key(alt(KeyCode::Up), &tx);
        assert!(!app.peer_panels[1].follow);
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.panel_focus, 0);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(!app.panels_open);
        assert_eq!(app.input, "");
    }

    #[tokio::test]
    async fn vim_insert_mode_keeps_tab() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = vim_app();
        for name in ["c1", "c2"] {
            peer_notice(&mut app, Some(name), "working");
        }
        app.handle_key(ctrl('p'), &tx);
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.panel_focus, 0);
        app.handle_key(press(KeyCode::Esc), &tx);
        assert!(app.panels_open, "Esc first leaves insert mode");
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.panel_focus, 1);
    }

    #[tokio::test]
    async fn page_keys_scroll_the_card_then_the_focused_panel_then_the_log() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = app_with_children();
        app.handle_key(ctrl('p'), &tx);
        app.handle_key(ctrl('s'), &tx);
        app.handle_key(press(KeyCode::PageDown), &tx);
        assert_eq!(app.card_scroll, 10);
        app.handle_key(ctrl('s'), &tx);
        app.handle_key(press(KeyCode::PageUp), &tx);
        assert!(!app.peer_panels[0].follow);
        assert!(app.auto_scroll, "the log stays put");
        app.handle_key(ctrl('p'), &tx);
        app.handle_key(press(KeyCode::PageUp), &tx);
        assert!(!app.auto_scroll);
    }

    #[tokio::test]
    async fn a_reattach_empties_the_panels_without_swallowing_their_keys() {
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        let (tx, _rx) = mpsc::channel(4);
        let mut app = app_with_children();
        app.handle_key(ctrl('p'), &tx);
        app.handle_key(press(KeyCode::Tab), &tx);
        app.history = vec!["older".into()];
        app.enter_foreground();
        assert_eq!(app.panel_focus, 0);
        app.handle_key(alt(KeyCode::Up), &tx);
        assert_eq!(app.input, "older");
    }

    fn panel_scroll_app(lines: usize) -> App {
        let mut app = test_app();
        for i in 0..lines {
            peer_notice(&mut app, Some("c1"), &format!("line {i}"));
        }
        app.panels_open = true;
        app
    }

    #[tokio::test]
    async fn a_scrolled_up_panel_holds_still_as_lines_arrive_and_follows_again_at_the_bottom() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = panel_scroll_app(40);
        render_rows(&mut app, 24);
        app.handle_key(press(KeyCode::PageUp), &tx);
        let before = render_rows(&mut app, 24);
        for i in 40..45 {
            peer_notice(&mut app, Some("c1"), &format!("line {i}"));
        }
        assert_eq!(render_rows(&mut app, 24), before);

        for _ in 0..3 {
            app.handle_key(press(KeyCode::PageDown), &tx);
        }
        render_rows(&mut app, 24);
        assert!(app.peer_panels[0].follow);
    }

    #[tokio::test]
    async fn a_collapsed_panel_keeps_its_place_for_when_it_is_refocused() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = panel_scroll_app(40);
        peer_notice(&mut app, Some("c2"), "working");
        let draw = |app: &mut App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
            terminal.draw(|f| app.render(f)).unwrap();
        };
        draw(&mut app);
        app.handle_key(press(KeyCode::PageUp), &tx);
        draw(&mut app);
        let saved = app.peer_panels[0].scroll;
        app.handle_key(press(KeyCode::Tab), &tx);
        draw(&mut app);
        app.handle_key(press(KeyCode::Tab), &tx);
        assert_eq!(app.peer_panels[0].scroll, saved);
        assert!(!app.peer_panels[0].follow);
    }

    #[tokio::test]
    async fn the_focused_panel_is_large_and_the_others_show_their_latest_line() {
        let mut app = app_with_children();
        app.panels_open = true;
        app.peers.clear();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let wide: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(wide.contains("uses Bash: ls"), "{wide}");
        assert!(wide.contains(" c2 ") && wide.contains("step two"), "{wide}");
        assert!(!wide.contains("planning"), "{wide}");
        assert!(
            wide.contains("error: boom"),
            "the log stays beside the panels: {wide}"
        );

        let narrow = render_rows(&mut app, 24).join("\n");
        assert!(narrow.contains("uses Bash: ls"), "{narrow}");
        assert!(!narrow.contains("step two"), "{narrow}");
    }

    #[tokio::test]
    async fn vim_paste_lands_at_the_cursor_with_tabs_expanded() {
        let mut app = vim_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "ad", &tx);
        app.handle_key(press(KeyCode::Left), &tx);
        app.handle_paste("b\tc\u{7}".into());
        assert_eq!(vim_text(&app), "ab    cd");
    }

    #[tokio::test]
    async fn paste_lands_at_the_cursor_and_leaves_it_after_the_paste() {
        let mut app = test_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "héllo wörld", &tx);
        for _ in 0..5 {
            app.handle_key(press(KeyCode::Left), &tx);
        }
        app.handle_paste("ñ\t→\u{7}x\ny".into());
        assert_eq!(app.input, "héllo ñ    →x\nywörld");
        assert_eq!(app.cursor, "héllo ñ    →x\ny".chars().count());
        type_keys(&mut app, "!", &tx);
        assert_eq!(app.input, "héllo ñ    →x\ny!wörld");
    }

    // Untimed so it can't flake; `--nocapture` prints the duration.
    #[tokio::test]
    async fn a_large_paste_lands_whole() {
        let mut app = test_app();
        let (tx, _rx) = mpsc::channel(4);
        type_keys(&mut app, "[]", &tx);
        app.handle_key(press(KeyCode::Left), &tx);
        let text = "lorem ipsum dolor sit amet, ünïcödé\n".repeat(5_700);
        let start = std::time::Instant::now();
        app.handle_paste(text.clone());
        println!(
            "pasting {} KB took {:?}",
            text.len() / 1024,
            start.elapsed()
        );
        assert_eq!(app.input, format!("[{text}]"));
        assert_eq!(app.cursor, 1 + text.chars().count());
    }

    fn logged(app: &App) -> Vec<String> {
        app.log
            .iter()
            .filter_map(|e| match e {
                LogEntry::Info(t) => Some(format!("info: {t}")),
                LogEntry::Warn(t) => Some(format!("warn: {t}")),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn vim_command_toggles_locally_into_an_empty_insert_mode_box_and_back() {
        let mut app = test_app();
        let (tx, mut rx) = mpsc::channel(4);
        submit(&mut app, "/vim", &tx);
        assert_eq!(
            vim_text(&app),
            "",
            "the command line is not kept as a draft"
        );
        assert_eq!(vim_mode(&app), edtui::EditorMode::Insert);
        assert!(app.input.is_empty());

        type_keys(&mut app, "/vim", &tx);
        app.handle_key(press(KeyCode::Esc), &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.vim.is_none());
        assert_eq!((app.input.as_str(), app.cursor), ("", 0));

        assert!(rx.try_recv().is_err(), "/vim is never sent");
        assert_eq!(logged(&app), ["info: vim input on", "info: vim input off"]);
        assert_eq!(app.history, ["/vim"]);
    }

    #[tokio::test]
    async fn vim_command_saves_the_new_mode_and_a_failed_save_still_toggles() {
        let mut app = test_app();
        app.save_input_mode = |mode| anyhow::bail!("disk full saving {mode:?}");
        let (tx, _rx) = mpsc::channel(4);
        submit(&mut app, "/vim", &tx);
        assert!(app.vim.is_some());
        app.handle_paste("/vim".into());
        app.handle_key(press(KeyCode::Esc), &tx);
        app.handle_key(press(KeyCode::Enter), &tx);
        assert!(app.vim.is_none());
        assert_eq!(
            logged(&app),
            [
                "info: vim input on",
                "warn: could not remember the input mode: disk full saving Vim",
                "info: vim input off",
                "warn: could not remember the input mode: disk full saving Standard",
            ]
        );
    }
}
