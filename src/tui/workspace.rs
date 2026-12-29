use std::future::Future;
use std::task::{Context, Poll};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use tokio::sync::mpsc;

use crate::core::store::SessionCard;
use crate::core::{
    ClientIdentity, Controller, ControllerEvent, HandoffStatus, SessionHandle, UiEvent,
};

use super::app::{App, LogEntry, Mode, UiConfig};
use super::greeting::{Greeting, Request};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Fresh,
    Resume { id: String },
    Pairing(String),
}

pub struct Opened<L> {
    pub cfg: UiConfig,
    pub link: L,
    pub controller: Controller,
    pub handoff: Option<mpsc::Receiver<HandoffStatus>>,
}

// A session row on the greeting; `note` says why a search matched it.
#[derive(Clone)]
pub struct Listing {
    pub card: SessionCard,
    pub note: Option<String>,
}

// The greeting agent's answer to one message: what it says, the sessions it suggests (each
// noted with why), or the session it opens.
#[derive(Default)]
pub struct Reply {
    pub message: String,
    pub candidates: Vec<Listing>,
    pub open: Option<OpenTarget>,
}

// How the TUI reaches sessions. The front-end names no transport, so the link type is
// the opener's.
pub trait Opener {
    type Link: SessionHandle;
    fn open(&self, target: OpenTarget) -> impl Future<Output = Result<Opened<Self::Link>>>;
    // Recent sessions for an empty query, else the matches; with the total available.
    fn find(&self, query: &str) -> impl Future<Output = Result<(Vec<Listing>, usize)>> + 'static;
    // The greeting's agent pane: one user message, one reply, and what the agent does on the
    // way as lines sent to `activity`.
    fn ask(
        &self,
        message: String,
        activity: mpsc::UnboundedSender<String>,
    ) -> impl Future<Output = Result<Reply>>;
    // Drops the agent's conversation; the next message starts a new one.
    fn reset_ask(&self);
}

// Dropping a page drops its link, so an owner page's lease closes and its session ends,
// while a guest page only detaches.
pub(super) struct SessionPage<L> {
    pub(super) app: App,
    link: L,
    // None while backgrounded.
    events: Option<mpsc::UnboundedReceiver<ControllerEvent>>,
    pub(super) ui_tx: Option<mpsc::Sender<UiEvent>>,
    handoff: Option<mpsc::Receiver<HandoffStatus>>,
}

pub(super) enum PageEvent {
    Event(usize, Option<ControllerEvent>),
    Handoff(usize, Option<HandoffStatus>),
}

// Session pages plus the greeting; one is shown. Every page keeps draining its events,
// so switching back is instant. Tabs add a bar over this.
pub(super) struct Workspace<L> {
    pub(super) pages: Vec<SessionPage<L>>,
    pub(super) greeting: Greeting,
    // None shows the greeting.
    pub(super) active: Option<usize>,
    // The page Esc on the greeting returns to.
    last: Option<usize>,
    pub(super) quit: bool,
    who: ClientIdentity,
}

impl<L: SessionHandle> Workspace<L> {
    pub(super) fn new(greeting: Greeting, who: ClientIdentity) -> Self {
        Self {
            pages: Vec::new(),
            greeting,
            active: None,
            last: None,
            quit: false,
            who,
        }
    }

    pub(super) fn add(&mut self, opened: Opened<L>) {
        self.pages.push(SessionPage {
            app: App::new(opened.cfg),
            link: opened.link,
            events: Some(opened.controller.events),
            ui_tx: Some(opened.controller.ui_tx),
            handoff: opened.handoff,
        });
        self.show(Some(self.pages.len() - 1));
    }

    pub(super) fn show(&mut self, page: Option<usize>) {
        if self.active.is_some() {
            self.last = self.active;
        }
        if page.is_none() {
            self.greeting.reset();
        }
        self.active = page;
    }

    pub(super) fn active_app(&mut self) -> Option<&mut App> {
        self.active.map(|i| &mut self.pages[i].app)
    }

    pub(super) fn page_of(&self, session_id: &str) -> Option<usize> {
        self.pages
            .iter()
            .position(|p| p.app.session_id == session_id)
    }

    pub(super) fn open_ids(&self) -> Vec<String> {
        self.pages
            .iter()
            .map(|p| p.app.session_id.clone())
            .collect()
    }

    // The last page closing ends the TUI, as a session ending always has.
    pub(super) fn close(&mut self, i: usize) {
        self.pages.remove(i);
        let shift = |p: Option<usize>| match p {
            Some(p) if p == i => None,
            Some(p) if p > i => Some(p - 1),
            p => p,
        };
        let was_active = self.active == Some(i);
        self.active = shift(self.active);
        self.last = shift(self.last);
        if self.pages.is_empty() {
            self.quit = true;
        } else if was_active {
            self.active = None;
        }
    }

    pub(super) fn poll_pages(&mut self, cx: &mut Context<'_>) -> Poll<PageEvent> {
        for (i, page) in self.pages.iter_mut().enumerate() {
            if let Some(rx) = &mut page.events
                && let Poll::Ready(event) = rx.poll_recv(cx)
            {
                return Poll::Ready(PageEvent::Event(i, event));
            }
            if let Some(rx) = &mut page.handoff
                && let Poll::Ready(status) = rx.poll_recv(cx)
            {
                return Poll::Ready(PageEvent::Handoff(i, status));
            }
        }
        Poll::Pending
    }

    // Returns whether the shown page changed.
    pub(super) fn apply(&mut self, event: PageEvent) -> bool {
        match event {
            PageEvent::Event(i, Some(event)) => {
                let page = &mut self.pages[i];
                page.app.handle_agent_event(event);
                // Drain the queue before redrawing: a bulk replay floods the channel, and
                // this collapses N re-renders into ~1.
                if let Some(rx) = page.events.as_mut() {
                    while let Ok(event) = rx.try_recv() {
                        page.app.handle_agent_event(event);
                    }
                }
                self.active == Some(i)
            }
            PageEvent::Event(i, None) => {
                self.close(i);
                true
            }
            PageEvent::Handoff(i, Some(status)) => {
                self.pages[i].app.handoff_status = Some(status);
                self.active == Some(i)
            }
            // Closed: stop polling so it doesn't spin.
            PageEvent::Handoff(i, None) => {
                self.pages[i].handoff = None;
                false
            }
        }
    }

    // Returns whether the event changed anything worth a redraw.
    pub(super) fn handle_input(&mut self, ev: Event) -> bool {
        let Some(i) = self.active else {
            return self.greeting.handle_input(ev);
        };
        let page = &mut self.pages[i];
        if let Event::Key(key) = &ev
            && key.kind == KeyEventKind::Press
            && key.code == KeyCode::Char('t')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && page.app.mode == Mode::Foreground
        {
            self.show(None);
            return true;
        }
        handle_page_input(&mut page.app, ev, page.ui_tx.as_ref())
    }

    // Input after this waits: the run loop has something to do first.
    pub(super) fn must_act(&mut self) -> bool {
        if self.quit {
            return true;
        }
        match self.active_app() {
            Some(app) => {
                app.pending_transition.is_some()
                    || app.quit
                    || app.view_requested
                    || app.draft_requested
                    || app.show_greeting
            }
            None => self.greeting.request.is_some(),
        }
    }

    // What the greeting asked for that needs the opener (an open or a message to its
    // agent); the rest is applied here.
    pub(super) fn take_request(&mut self) -> Option<Request> {
        if let Some(app) = self.active_app()
            && std::mem::take(&mut app.show_greeting)
        {
            self.show(None);
        }
        match self.greeting.request.take()? {
            Request::Open(OpenTarget::Resume { id }) if self.page_of(&id).is_some() => {
                self.show(self.page_of(&id));
                None
            }
            request @ (Request::Open(_) | Request::Ask(_)) => Some(request),
            Request::Back => {
                if let Some(last) = self.last.filter(|&l| l < self.pages.len()) {
                    self.active = Some(last);
                }
                None
            }
            Request::Quit => {
                self.quit = true;
                None
            }
        }
    }

    // A reply that lands after the user left the greeting is dropped: its open would pull
    // them off their page, and its suggestions would be stale by the next showing.
    pub(super) fn answered(&mut self, reply: Result<Reply>) {
        self.greeting.asking = false;
        if self.active.is_some() {
            return;
        }
        match reply {
            Ok(reply) => self.greeting.answered(reply),
            Err(e) => self.greeting.error = Some(format!("{e:#}")),
        }
    }

    // Dropped once the user left the greeting, as its reply will be.
    pub(super) fn activity(&mut self, line: String) {
        if self.active.is_none() {
            self.greeting.activity(line);
        }
    }

    // A quit from a session page ends the whole TUI; every page closes as it drops.
    pub(super) fn quitting(&mut self) -> bool {
        self.quit || self.active_app().is_some_and(|app| app.quit)
    }

    // /background and foreground on the shown page.
    pub(super) async fn apply_transition(&mut self) {
        let Some(i) = self.active else { return };
        let page = &mut self.pages[i];
        match page.app.pending_transition.take() {
            Some(Mode::Background) => {
                // detach() fires the host's handoff hook (bind socket / dial relay).
                page.link.detach();
                page.events = None;
                page.ui_tx = None;
                page.app.enter_background();
            }
            Some(Mode::Foreground) => {
                // No reclaim: the broker is multi-attach, so this controller rejoins
                // alongside any others (e.g. a paired phone).
                match page.link.attach_force(self.who.clone()).await {
                    Some(c) => {
                        page.app.enter_foreground();
                        page.events = Some(c.events);
                        page.ui_tx = Some(c.ui_tx);
                    }
                    // attach fails only if the broker is gone (session ended).
                    None => page.app.push(LogEntry::Warn(
                        "could not foreground — session has ended".into(),
                    )),
                }
            }
            None => {}
        }
    }

    pub(super) fn render(&mut self, f: &mut ratatui::Frame) {
        match self.active {
            Some(i) => self.pages[i].app.render(f),
            None => {
                let open = self.open_ids();
                self.greeting.render(f, &open);
            }
        }
    }
}

pub(super) fn handle_page_input(
    app: &mut App,
    ev: Event,
    ui_tx: Option<&mpsc::Sender<UiEvent>>,
) -> bool {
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Dropping it stands for dropping an owner's lease or a guest's connection.
    pub(in crate::tui) struct FakeLink(Arc<AtomicBool>);

    impl SessionHandle for FakeLink {
        async fn attach(&self, _who: ClientIdentity) -> Option<Controller> {
            None
        }
        fn detach(&self) {}
    }

    impl Drop for FakeLink {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // The host's side of a page.
    pub(in crate::tui) struct Remote {
        events: mpsc::UnboundedSender<ControllerEvent>,
        ui: mpsc::Receiver<UiEvent>,
        dropped: Arc<AtomicBool>,
    }

    impl Remote {
        fn say(&self, text: &str) {
            let _ = self
                .events
                .send(ControllerEvent::AssistantText { text: text.into() });
        }
        fn dropped(&self) -> bool {
            self.dropped.load(Ordering::SeqCst)
        }
    }

    pub(in crate::tui) fn workspace() -> Workspace<FakeLink> {
        Workspace::new(
            Greeting::new("/proj".into(), super::super::theme::Theme::builtin(true)),
            ClientIdentity::human("u"),
        )
    }

    pub(in crate::tui) fn open(ws: &mut Workspace<FakeLink>, id: &str) -> Remote {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (ui_tx, ui) = mpsc::channel(16);
        let dropped = Arc::new(AtomicBool::new(false));
        ws.add(Opened {
            cfg: super::super::input::tests::test_cfg(id),
            link: FakeLink(dropped.clone()),
            controller: Controller {
                events: events_rx,
                ui_tx,
            },
            handoff: None,
        });
        Remote {
            events,
            ui,
            dropped,
        }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn ctrl(c: char) -> Event {
        key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_text(ws: &mut Workspace<FakeLink>, text: &str) {
        for c in text.chars() {
            ws.handle_input(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    async fn next(ws: &mut Workspace<FakeLink>) -> PageEvent {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            std::future::poll_fn(|cx| ws.poll_pages(cx)),
        )
        .await
        .expect("no page event")
    }

    fn assistant_text(app: &App) -> Vec<&str> {
        app.log
            .iter()
            .filter_map(|e| match e {
                LogEntry::Assistant(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn an_inactive_page_keeps_applying_its_events_without_a_redraw() {
        let mut ws = workspace();
        let a = open(&mut ws, "a");
        let _b = open(&mut ws, "b");
        assert_eq!(ws.active, Some(1), "an opened page is shown");

        a.say("while hidden");
        let event = next(&mut ws).await;
        assert!(!ws.apply(event), "a hidden page doesn't redraw");
        assert_eq!(assistant_text(&ws.pages[0].app), ["while hidden"]);
    }

    #[tokio::test]
    async fn switching_pages_keeps_each_pages_input_and_scroll() {
        let mut ws = workspace();
        let _a = open(&mut ws, "a");
        type_text(&mut ws, "draft a");
        ws.pages[0].app.auto_scroll = false;
        ws.pages[0].app.scroll = 7;

        ws.greeting.filter.text = "stale".into();
        ws.handle_input(ctrl('t'));
        assert_eq!(ws.active, None, "Ctrl-T shows the greeting");
        assert!(
            ws.greeting.filter.text.is_empty() && ws.greeting.refilter,
            "a fresh, reloaded list"
        );
        let _b = open(&mut ws, "b");
        type_text(&mut ws, "draft b");

        ws.handle_input(ctrl('t'));
        ws.greeting.request = Some(Request::Open(OpenTarget::Resume { id: "a".into() }));
        assert_eq!(
            ws.take_request(),
            None,
            "an open session is shown, not reopened"
        );
        assert_eq!(ws.active, Some(0));
        let a = &ws.pages[0].app;
        assert_eq!(
            (a.input.as_str(), a.scroll, a.auto_scroll),
            ("draft a", 7, false)
        );
        assert_eq!(ws.pages[1].app.input, "draft b");
    }

    #[tokio::test]
    async fn esc_on_the_greeting_returns_to_the_last_page_and_sessions_opens_it() {
        let mut ws = workspace();
        let _a = open(&mut ws, "a");
        type_text(&mut ws, "/sessions");
        ws.handle_input(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(ws.must_act());
        assert_eq!(ws.take_request(), None);
        assert_eq!(ws.active, None, "/sessions shows the greeting");

        type_text(&mut ws, "x");
        ws.handle_input(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(
            ws.greeting.filter.text, "",
            "the first Esc clears the filter"
        );
        assert_eq!(ws.take_request(), None);
        assert_eq!(ws.active, None);
        ws.handle_input(key(KeyCode::Esc, KeyModifiers::NONE));
        ws.take_request();
        assert_eq!(ws.active, Some(0));
    }

    #[tokio::test]
    async fn closing_a_page_drops_only_its_link() {
        let mut ws = workspace();
        let a = open(&mut ws, "a");
        let b = open(&mut ws, "b");
        ws.close(1);
        assert!(b.dropped(), "the closed page let go of its session");
        assert!(!a.dropped());
        assert_eq!(
            ws.active, None,
            "the shown page closed: back to the greeting"
        );
        assert!(!ws.quit);
    }

    #[tokio::test]
    async fn a_page_whose_session_ends_closes_and_the_last_one_ends_the_tui() {
        let mut ws = workspace();
        let a = open(&mut ws, "a");
        let b = open(&mut ws, "b");
        drop(b.events);
        let event = next(&mut ws).await;
        assert!(matches!(event, PageEvent::Event(1, None)));
        ws.apply(event);
        assert_eq!(ws.pages.len(), 1);
        assert!(!ws.quit);

        drop(a.events);
        let event = next(&mut ws).await;
        ws.apply(event);
        assert!(ws.quit, "no page left");
    }

    #[tokio::test]
    async fn quitting_from_a_page_tells_that_session_and_drops_every_page() {
        let mut ws = workspace();
        let mut a = open(&mut ws, "a");
        ws.handle_input(ctrl('t'));
        let mut b = open(&mut ws, "b");
        ws.handle_input(ctrl('c'));
        assert!(ws.quitting());
        assert!(matches!(b.ui.try_recv(), Ok(UiEvent::Quit)));
        assert!(a.ui.try_recv().is_err(), "a hidden page only detaches");
        let (a_dropped, b_dropped) = (a.dropped.clone(), b.dropped.clone());
        drop(ws);
        assert!(a_dropped.load(Ordering::SeqCst) && b_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_agent_reply_after_leaving_the_greeting_is_dropped() {
        let mut ws = workspace();
        let _a = open(&mut ws, "a");
        ws.handle_input(ctrl('t'));
        ws.greeting.asking = true;
        ws.handle_input(key(KeyCode::Esc, KeyModifiers::NONE));
        ws.take_request();
        assert_eq!(ws.active, Some(0), "back on the page");
        ws.answered(Ok(Reply {
            open: Some(OpenTarget::Resume { id: "b".into() }),
            ..Reply::default()
        }));
        assert!(!ws.greeting.asking);
        assert_eq!(ws.take_request(), None, "the late open went nowhere");
        assert_eq!(ws.active, Some(0));

        ws.handle_input(ctrl('t'));
        ws.answered(Ok(Reply {
            open: Some(OpenTarget::Fresh),
            ..Reply::default()
        }));
        assert_eq!(ws.take_request(), Some(Request::Open(OpenTarget::Fresh)));
    }

    #[tokio::test]
    async fn the_greeting_quits_on_ctrl_c_and_opens_fresh_on_enter() {
        let mut ws = workspace();
        ws.handle_input(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ws.take_request(), Some(Request::Open(OpenTarget::Fresh)));
        ws.handle_input(ctrl('c'));
        ws.take_request();
        assert!(ws.quitting());
    }
}
