use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{self, Stdout, Write};
use std::task::Poll;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::core::{
    ClientIdentity, Controller, ControllerEvent, HandoffStatus, SessionHandle, UiEvent,
};

use super::SPINNER_TICK;
use super::app::{App, LogEntry, Mode, UiConfig};
use super::view::{self, Edited};
use super::vim;

pub async fn run<H: SessionHandle>(
    host: &H,
    cfg: UiConfig,
    who: ClientIdentity,
    initial: Controller,
    handoff_rx: Option<mpsc::Receiver<HandoffStatus>>,
) -> Result<()> {
    let mut terminal = setup_terminal()?;
    let result = run_loop(&mut terminal, host, cfg, who, initial, handoff_rx).await;
    restore_terminal(&mut terminal)?;
    result
}

// Never resolves while detached (None), so the select! branch stays inert.
async fn recv_events(
    events: &mut Option<mpsc::UnboundedReceiver<ControllerEvent>>,
) -> Option<ControllerEvent> {
    match events {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

// Inert when no relay is configured.
async fn recv_handoff(rx: &mut Option<mpsc::Receiver<HandoffStatus>>) -> Option<HandoffStatus> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn run_loop<H: SessionHandle>(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    host: &H,
    cfg: UiConfig,
    who: ClientIdentity,
    initial: Controller,
    mut handoff_rx: Option<mpsc::Receiver<HandoffStatus>>,
) -> Result<()> {
    let mut app = App::new(cfg);

    // Some while Foreground, None while Background; swapped at the transitions below.
    let mut events: Option<mpsc::UnboundedReceiver<ControllerEvent>> = Some(initial.events);
    let mut ui_tx: Option<mpsc::Sender<UiEvent>> = Some(initial.ui_tx);

    let mut input_stream = EventStream::new();
    let mut tick = tokio::time::interval(SPINNER_TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    terminal.draw(|f| app.render(f))?;

    loop {
        let mut redraw = true;
        tokio::select! {
            maybe_event = recv_events(&mut events) => {
                match maybe_event {
                    Some(event) => {
                        app.handle_agent_event(event);
                        // Drain the queue before redrawing: a bulk replay floods the
                        // channel, and this collapses N re-renders into ~1.
                        if let Some(rx) = events.as_mut() {
                            while let Ok(event) = rx.try_recv() {
                                app.handle_agent_event(event);
                            }
                        }
                    }
                    None => break, // stream closed (session ended)
                }
            }
            maybe_status = recv_handoff(&mut handoff_rx) => {
                match maybe_status {
                    Some(status) => app.handoff_status = Some(status),
                    // Channel closed — stop polling so the branch doesn't spin.
                    None => {
                        handoff_rx = None;
                        redraw = false;
                    }
                }
            }
            maybe_input = input_stream.next() => {
                match maybe_input {
                    Some(Ok(ev)) => {
                        redraw = handle_input(&mut app, ev, ui_tx.as_ref());
                        redraw |= drain_ready(&mut input_stream, &mut app, ui_tx.as_ref()).await?;
                    }
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                }
            }
            _ = tick.tick() => {
                if app.status.is_empty() {
                    redraw = false; // idle — no spinner to animate
                } else {
                    app.spinner_frame = app.spinner_frame.wrapping_add(1);
                }
            }
        }

        if let Some(target) = app.pending_transition.take() {
            match target {
                Mode::Background => {
                    // detach() fires the host's handoff hook (bind socket / dial relay).
                    host.detach();
                    events = None;
                    ui_tx = None;
                    app.enter_background();
                }
                Mode::Foreground => {
                    // No reclaim: the broker is multi-attach, so this controller rejoins
                    // alongside any others (e.g. a paired phone).
                    match host.attach_force(who.clone()).await {
                        Some(c) => {
                            app.enter_foreground();
                            events = Some(c.events);
                            ui_tx = Some(c.ui_tx);
                        }
                        // attach fails only if the broker is gone (session ended).
                        None => app.push(LogEntry::Warn(
                            "could not foreground — session has ended".into(),
                        )),
                    }
                }
            }
        }

        if let Some(text) = app.vim.as_mut().and_then(|v| v.take_clipboard()) {
            let out = terminal.backend_mut();
            out.write_all(vim::osc52(&text).as_bytes())?;
            out.flush()?;
        }

        let editor_job = if std::mem::take(&mut app.view_requested) {
            match view::conversation_markdown(&app.log, &app.self_name) {
                None => {
                    app.push(LogEntry::Info("nothing to view yet".into()));
                    app.auto_scroll = true;
                    None
                }
                Some((text, line)) => Some((false, text, line)),
            }
        } else if std::mem::take(&mut app.draft_requested) {
            app.vim.as_ref().map(|v| {
                let draft = v.text();
                let last_line = draft.split('\n').count();
                (true, format!("{draft}\n"), last_line)
            })
        } else {
            None
        };
        if let Some((is_draft, text, line)) = editor_job {
            // EventStream's reader thread would steal the editor's keystrokes;
            // dropping the stream stops it.
            drop(input_stream);
            disable_raw_mode()?;
            leave_screen(terminal.backend_mut())?;
            terminal.show_cursor()?;
            let label = if is_draft { "draft" } else { "view" };
            let result = view::edit_in_editor(&text, line, label).await;
            enable_raw_mode()?;
            enter_screen(terminal.backend_mut())?;
            // Not clear(): since ratatui 0.30 it first queries the cursor position,
            // which can time out. Resizing to the same size clears without querying.
            terminal.resize(terminal.size()?.into())?;
            input_stream = EventStream::new();
            match result {
                Ok(Edited::Saved(contents)) if is_draft => {
                    if let Some(vim) = app.vim.as_mut() {
                        vim.set_text(&view::draft_from_file(contents));
                    }
                }
                Ok(Edited::Saved(_)) => {}
                // A non-zero exit from the draft editor is a deliberate cancel (`:cq`).
                Ok(Edited::Cancelled(_)) if is_draft => {}
                Ok(Edited::Cancelled(e)) | Err(e) => {
                    app.push(LogEntry::Warn(e));
                    app.auto_scroll = true;
                }
            }
        }

        if app.quit {
            break;
        }
        if redraw {
            terminal.draw(|f| app.render(f))?;
        }
    }

    Ok(())
}

// Returns whether the event changed anything worth a redraw.
fn handle_input(app: &mut App, ev: Event, ui_tx: Option<&mpsc::Sender<UiEvent>>) -> bool {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            match app.mode {
                Mode::Foreground => {
                    if let Some(tx) = ui_tx {
                        app.handle_key(key, tx);
                    }
                }
                Mode::Background => app.handle_background_key(key),
            }
            true
        }
        Event::Paste(text) if app.mode == Mode::Foreground => {
            app.handle_paste(text);
            true
        }
        // False for a motion or button report nudge doesn't act on.
        Event::Mouse(ev) if app.mode == Mode::Foreground => app.handle_mouse(ev),
        Event::Resize(..) => true,
        _ => false,
    }
}

// Takes the input already queued behind an event, so a wheel flick or a burst of keys
// costs one redraw. Stops at anything the run loop must act on before more input.
// `poll!` registers this task's waker: a no-op waker would park crossterm's wake thread
// on it and stall input.
async fn drain_ready<S>(
    input: &mut S,
    app: &mut App,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) -> io::Result<bool>
where
    S: futures::Stream<Item = io::Result<Event>> + Unpin,
{
    let mut redraw = false;
    while app.pending_transition.is_none()
        && !app.quit
        && !app.view_requested
        && !app.draft_requested
    {
        match futures::poll!(input.next()) {
            Poll::Ready(Some(ev)) => redraw |= handle_input(app, ev?, ui_tx),
            Poll::Ready(None) | Poll::Pending => break,
        }
    }
    Ok(redraw)
}

// Button and wheel reports in SGR encoding, nothing more. crossterm's EnableMouseCapture
// also turns on motion tracking, a report per pointer move that nudge ignores; through
// tmux that stream can tangle with a late terminal reply and leak into the input.
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1000l";

// Raw mode is owned separately (it stays on across a pair-screen suspend), so it's
// not toggled here.
fn enter_screen<W: Write>(w: &mut W) -> io::Result<()> {
    execute!(
        w,
        EnterAlternateScreen,
        EnableBracketedPaste,
        Print(MOUSE_ON)
    )?;
    // Opt into the kitty keyboard protocol so Shift+Enter arrives as distinct
    // events. Best-effort: unsupported terminals ignore the CSI, so don't error.
    let _ = execute!(
        w,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS,
        ),
    );
    Ok(())
}

fn leave_screen<W: Write>(w: &mut W) -> io::Result<()> {
    let _ = execute!(w, PopKeyboardEnhancementFlags);
    execute!(
        w,
        Print(MOUSE_OFF),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    Ok(())
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    enter_screen(&mut stdout)?;

    // Restore the terminal on panic so a bug doesn't wreck the user's shell.
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = leave_screen(&mut io::stdout());
        original_hook(info);
    }));

    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    leave_screen(terminal.backend_mut())?;
    terminal.show_cursor()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> io::Result<Event> {
        Ok(Event::Key(KeyEvent::new(code, modifiers)))
    }

    #[tokio::test]
    async fn queued_input_is_handled_in_one_pass_and_stops_where_the_loop_must_act() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = super::super::input::tests::test_app();
        let typed = ['a', 'b', 'c'].map(|c| key(KeyCode::Char(c), KeyModifiers::NONE));
        let mut input = futures::stream::iter(typed).chain(futures::stream::pending());
        assert!(drain_ready(&mut input, &mut app, Some(&tx)).await.unwrap());
        assert_eq!(app.input, "abc", "drained up to the first pending poll");

        let burst = [
            key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            key(KeyCode::Char('x'), KeyModifiers::NONE),
        ];
        let mut input = futures::stream::iter(burst);
        drain_ready(&mut input, &mut app, Some(&tx)).await.unwrap();
        assert!(app.view_requested);
        assert_eq!(app.input, "abc", "keys after an editor request wait for it");
        assert!(input.next().await.is_some());
    }

    #[test]
    fn mouse_tracking_is_buttons_and_wheel_only_and_undone_on_leave() {
        let mut out = Vec::new();
        enter_screen(&mut out).unwrap();
        let entered = String::from_utf8(out).unwrap();
        assert!(entered.contains("\x1b[?1000h") && entered.contains("\x1b[?1006h"));
        for motion in ["\x1b[?1002h", "\x1b[?1003h"] {
            assert!(
                !entered.contains(motion),
                "{motion:?} enables motion reports"
            );
        }

        let mut out = Vec::new();
        leave_screen(&mut out).unwrap();
        let left = String::from_utf8(out).unwrap();
        assert!(left.contains("\x1b[?1000l") && left.contains("\x1b[?1006l"));
    }
}
