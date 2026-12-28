use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::future::Future;
use std::io::{self, Stdout, Write};
use std::pin::Pin;
use std::task::Poll;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::core::{ClientIdentity, SessionHandle};

use super::SPINNER_TICK;
use super::app::{App, LogEntry};
use super::greeting::{Greeting, Request};
use super::theme::Theme;
use super::view::{self, Edited};
use super::vim;
use super::workspace::{Listing, Opened, Opener, Reply, Workspace};

pub async fn run<O: Opener>(
    opener: &O,
    who: ClientIdentity,
    first: Option<Opened<O::Link>>,
    cwd: String,
    theme: Theme,
) -> Result<()> {
    let mut terminal = setup_terminal()?;
    let mut ws = Workspace::new(Greeting::new(cwd, theme), who);
    match first {
        Some(opened) => ws.add(opened),
        None => ws.greeting.refilter = true,
    }
    let result = run_loop(&mut terminal, opener, &mut ws).await;
    restore_terminal(&mut terminal)?;
    result
}

type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + 'a>>;

// Never resolves while there is nothing to wait for, so the select! branch stays inert.
async fn settled<T>(pending: &mut Option<Pending<'_, T>>) -> Result<T> {
    match pending {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

async fn next_line(lines: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match lines {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn run_loop<O: Opener>(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    opener: &O,
    ws: &mut Workspace<O::Link>,
) -> Result<()> {
    let mut input_stream = EventStream::new();
    let mut tick = tokio::time::interval(SPINNER_TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut opening: Option<Pending<'_, Opened<O::Link>>> = None;
    // A newer query replaces the search in flight.
    let mut finding: Option<Pending<'_, (Vec<Listing>, usize)>> = None;
    let mut asking: Option<Pending<'_, Reply>> = None;
    let mut activity: Option<mpsc::UnboundedReceiver<String>> = None;

    let mut redraw = true;
    loop {
        match ws.take_request() {
            Some(Request::Open(target)) => opening = Some(Box::pin(opener.open(target))),
            Some(Request::Ask(message)) => {
                let (tx, rx) = mpsc::unbounded_channel();
                asking = Some(Box::pin(opener.ask(message, tx)));
                activity = Some(rx);
            }
            _ => {}
        }
        if std::mem::take(&mut ws.greeting.reset_ask) {
            asking = None;
            activity = None;
            opener.reset_ask();
        }
        if std::mem::take(&mut ws.greeting.refilter) {
            finding = Some(Box::pin(opener.find(&ws.greeting.filter.text)));
        }
        ws.apply_transition().await;

        if let Some(text) = ws
            .active_app()
            .and_then(|app| app.vim.as_mut())
            .and_then(|v| v.take_clipboard())
        {
            let out = terminal.backend_mut();
            out.write_all(vim::osc52(&text).as_bytes())?;
            out.flush()?;
        }

        if let Some(app) = ws.active_app()
            && let Some((is_draft, text, line)) = editor_job(app)
        {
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

        if ws.quitting() {
            break;
        }
        if redraw {
            terminal.draw(|f| ws.render(f))?;
        }

        redraw = true;
        tokio::select! {
            event = std::future::poll_fn(|cx| ws.poll_pages(cx)) => redraw = ws.apply(event),
            found = settled(&mut finding) => {
                finding = None;
                match found {
                    Ok((rows, total)) => ws.greeting.set_rows(rows, total),
                    Err(e) => ws.greeting.error = Some(format!("{e:#}")),
                }
                redraw = ws.active.is_none();
            }
            Some(line) = next_line(&mut activity) => {
                ws.activity(line);
                redraw = ws.active.is_none();
            }
            reply = settled(&mut asking) => {
                asking = None;
                // select! may pick the reply before lines sent just ahead of it.
                if let Some(mut rx) = activity.take() {
                    while let Ok(line) = rx.try_recv() {
                        ws.activity(line);
                    }
                }
                ws.answered(reply);
                redraw = ws.active.is_none();
            }
            result = settled(&mut opening) => {
                opening = None;
                ws.greeting.opening = None;
                match result {
                    Ok(page) => ws.add(page),
                    Err(e) => ws.greeting.error = Some(format!("{e:#}")),
                }
            }
            maybe_input = input_stream.next() => {
                match maybe_input {
                    Some(Ok(ev)) => {
                        redraw = ws.handle_input(ev);
                        redraw |= drain_ready(&mut input_stream, ws).await?;
                    }
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                }
            }
            _ = tick.tick() => {
                let spinner = match ws.active {
                    Some(i) => (!ws.pages[i].app.status.is_empty())
                        .then_some(&mut ws.pages[i].app.spinner_frame),
                    None => (ws.greeting.opening.is_some() || ws.greeting.asking)
                        .then_some(&mut ws.greeting.spinner_frame),
                };
                match spinner {
                    Some(frame) => *frame = frame.wrapping_add(1),
                    None => redraw = false, // idle — no spinner to animate
                }
            }
        }
    }

    Ok(())
}

fn editor_job(app: &mut App) -> Option<(bool, String, usize)> {
    if std::mem::take(&mut app.view_requested) {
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
    }
}

// Takes the input already queued behind an event, so a wheel flick or a burst of keys
// costs one redraw. Stops at anything the run loop must act on before more input.
// `poll!` registers this task's waker: a no-op waker would park crossterm's wake thread
// on it and stall input.
async fn drain_ready<S, L: SessionHandle>(input: &mut S, ws: &mut Workspace<L>) -> io::Result<bool>
where
    S: futures::Stream<Item = io::Result<Event>> + Unpin,
{
    let mut redraw = false;
    while !ws.must_act() {
        match futures::poll!(input.next()) {
            Poll::Ready(Some(ev)) => redraw |= ws.handle_input(ev?),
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
        let mut ws = super::super::workspace::tests::workspace();
        let _remote = super::super::workspace::tests::open(&mut ws, "s");
        let typed = ['a', 'b', 'c'].map(|c| key(KeyCode::Char(c), KeyModifiers::NONE));
        let mut input = futures::stream::iter(typed).chain(futures::stream::pending());
        assert!(drain_ready(&mut input, &mut ws).await.unwrap());
        assert_eq!(
            ws.pages[0].app.input, "abc",
            "drained up to the first pending poll"
        );

        let burst = [
            key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            key(KeyCode::Char('x'), KeyModifiers::NONE),
        ];
        let mut input = futures::stream::iter(burst);
        drain_ready(&mut input, &mut ws).await.unwrap();
        assert!(ws.pages[0].app.view_requested);
        assert_eq!(
            ws.pages[0].app.input, "abc",
            "keys after an editor request wait for it"
        );
        assert!(input.next().await.is_some());
    }

    #[tokio::test]
    async fn an_open_request_from_the_greeting_stops_the_drain() {
        let mut ws = super::super::workspace::tests::workspace();
        let burst = [
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char('x'), KeyModifiers::NONE),
        ];
        let mut input = futures::stream::iter(burst);
        drain_ready(&mut input, &mut ws).await.unwrap();
        assert_eq!(
            ws.take_request(),
            Some(Request::Open(super::super::workspace::OpenTarget::Fresh))
        );
        assert_eq!(
            ws.greeting.filter.text, "",
            "typing waits for the open to start"
        );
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
