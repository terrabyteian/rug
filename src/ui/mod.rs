pub mod clipboard;
pub mod input;
pub mod keybar;
pub mod layout;
pub mod output;
pub mod output_layout;
pub mod run;
pub mod select;
pub mod theme;
pub mod widgets;

/// Outcome of a key handler that the caller must act on.
pub enum ScreenAction {
    /// Nothing further to do.
    None,
    /// From a screen's `handle_key`: the user pressed its quit key, which
    /// `App::quit_step` then weighs against running tasks. From
    /// `handle_key_event`: leave the event loop now.
    Quit,
}

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
        MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::time::{Duration, Instant, SystemTime};

use crate::app::{
    App, ConfirmKind, ExplorerOpKind, Modal, OpOutcome, OpResult, PendingConfirm, PendingOp,
    Request, RequestEnd, RequestState, Screen, SIGNAL_GRACE,
};
use crate::control::{Control, ControlStatus};
use crate::lock::HeldLock;
use crate::signals::{Signal, Signals};
use crate::task::ResourceCounts;

/// How long one event-loop pass waits for input before draining task events
/// and signals again.
const TICK: Duration = Duration::from_millis(100);

/// How long input has to pause, once a confirm dialog is on screen, before a
/// key can answer it. Longer than the gaps inside a burst that arrives in
/// pieces, shorter than anyone needs to read the dialog.
const CONFIRM_SETTLE: Duration = Duration::from_millis(150);

/// Keeps a confirm dialog from being answered by input that was on its way
/// before the user could have seen it. Pasted text reaches rug as single keys
/// when the terminal (or a multiplexer in between) has no bracketed paste, and
/// a slow link delivers typed keys in bursts: without this, `d` and `y` in one
/// burst would run a destroy whose dialog was never drawn.
#[derive(Default)]
enum ConfirmGuard {
    /// No dialog, or it has been up long enough to be answered.
    #[default]
    Off,
    /// A dialog went up and has not been drawn yet.
    Unseen,
    /// The dialog is on screen; keys are still dropped until then.
    Until(Instant),
}

impl ConfirmGuard {
    /// A frame has been drawn.
    fn drawn(&mut self, now: Instant) {
        if matches!(self, Self::Unseen) {
            *self = Self::Until(now + CONFIRM_SETTLE);
        }
    }

    /// Whether to drop `key` instead of handling it. Each dropped key starts
    /// the pause over, so a burst is dropped whole however long it is. The
    /// keys that back out are never dropped: they can only be meant.
    fn drops(&mut self, key: &event::KeyEvent, now: Instant) -> bool {
        match self {
            Self::Off => return false,
            Self::Until(until) if now >= *until => {
                *self = Self::Off;
                return false;
            }
            Self::Unseen | Self::Until(_) => {}
        }
        if key.code == KeyCode::Esc || is_ctrl_c(key) {
            return false;
        }
        if let Self::Until(until) = self {
            *until = now + CONFIRM_SETTLE;
        }
        true
    }
}

fn is_ctrl_c(key: &event::KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
}

/// The only key that confirms: a plain `y` or `Y`. Every other key means no,
/// as the dialogs say, including `Enter` and Ctrl-Y.
fn is_yes(key: &event::KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y'))
        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

/// The only key that declines a `rug ctl` request: a plain `n` or `N`.
fn is_no(key: &event::KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('n' | 'N'))
        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

/// Run the full TUI event loop until the user quits or a signal stops rug.
/// Returns the signal in the second case, once the tasks it interrupted are
/// gone and the terminal is restored.
pub fn run_tui(app: &mut App) -> Result<Option<Signal>> {
    // Installed before the terminal is touched: from here on SIGINT, SIGTERM
    // and SIGHUP are events for the loop below instead of an instant death
    // that would leave the shell in raw mode on the alternate screen and
    // orphan (or, on a hangup, kill) every running terraform.
    let mut signals = Signals::install()?;

    // Also before the terminal, so its status is known by the first frame.
    let mut control = Control::start(app);

    // A panic unwinds past the restore below; without this hook it would
    // leave the shell in raw mode on the alternate screen with mouse capture
    // on, and the panic message would be invisible.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        let _ = disable_raw_mode();
        let _ = execute!(
            stdout,
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        default_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Bracketed paste makes pasted text one event instead of a run of keys.
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // Where supported, ask for unambiguous Esc encoding so a lone Esc press
    // isn't at the mercy of escape-sequence timing heuristics (ssh and
    // multiplexers split byte streams mid-sequence). The probe needs raw mode
    // active; the drain loop already ignores the Release events this enables.
    let kitty_keys = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if kitty_keys {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // After the probe above, which reads its reply through the same reader.
    let input = input::spawn(TICK);
    let result = event_loop(&mut terminal, app, &mut signals, &input, &mut control);
    drop(input);

    // Every step is attempted and none can fail the exit: after a hangup
    // these writes all error, and a `?` on the first would skip the rest.
    // Pop before leaving the alternate screen (terminals may keep per-screen
    // flag stacks).
    if kitty_keys {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();
    // Everything `Terminal`'s own drop would do is done. Left to run, it
    // retries a failed `show_cursor` and reports the failure with
    // `eprintln!` — which panics once stderr is gone too, turning a clean
    // exit after a hangup into a crash.
    std::mem::forget(terminal);

    // Last, as they can take a moment: the terminal is restored already.
    clipboard::release();
    control.close(app);

    result
}

fn event_loop<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    signals: &mut Signals,
    input: &input::InputReader,
    control: &mut Control,
) -> Result<Option<Signal>> {
    // The first signal received; it decides the exit status.
    let mut stopped_by: Option<Signal> = None;
    // The error that took the terminal away, if that is what ended the run.
    let mut terminal_error: Option<anyhow::Error> = None;
    // The terminal is gone or presumed gone: stop drawing and reading, and
    // only wait for the shutdown to finish.
    let mut detached = false;
    let mut guard = ConfirmGuard::default();

    loop {
        // Drain pending task events.
        app.drain_events();
        control.tick(app, Instant::now());

        while let Some(sig) = signals.try_recv() {
            if stopped_by.is_none() {
                stopped_by = Some(sig);
                // A hangup means there is no terminal left to draw on.
                detached |= sig == Signal::Hangup;
                app.begin_shutdown(Instant::now() + SIGNAL_GRACE);
            } else {
                // A second signal is the sender running out of patience.
                app.engine.force_shutdown();
            }
        }

        if app.shutdown_tick(Instant::now()) {
            return match (stopped_by, terminal_error) {
                (None, Some(e)) => Err(e),
                (sig, _) => Ok(sig),
            };
        }

        if detached {
            std::thread::sleep(TICK);
            continue;
        }

        match draw_and_read(terminal, app, input, &mut guard) {
            Ok(ScreenAction::Quit) => return Ok(stopped_by),
            Ok(ScreenAction::None) => {}
            // The terminal failed. On a hangup this can beat the SIGHUP
            // here, so it gets the same treatment: returning the error
            // straight away would drop the runtime and SIGKILL every child
            // (`kill_on_drop`) instead of interrupting them.
            Err(e) => {
                detached = true;
                terminal_error.get_or_insert(e);
                app.begin_shutdown(Instant::now() + SIGNAL_GRACE);
            }
        }
    }
}

/// One interactive pass: draw, then handle whatever input arrives within
/// `TICK`. `ScreenAction::Quit` means leave the event loop now; an error
/// means the terminal is unusable.
fn draw_and_read<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    input: &input::InputReader,
    guard: &mut ConfirmGuard,
) -> Result<ScreenAction> {
    use std::sync::mpsc::RecvTimeoutError;

    terminal.draw(|f| draw(f, app))?;
    guard.drawn(Instant::now());

    // Wait for input with a short timeout so we keep draining task events.
    let mut next = match input.events.recv_timeout(TICK) {
        Ok(first) => Some(first),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => Some(input::Input::Closed),
    };
    // Drain everything already queued before the next render, so a burst of
    // input doesn't cost one full draw per event.
    while let Some(received) = next {
        if let input::Input::Event(event) = &received {
            if is_user_action(event) {
                app.last_input = Some(Instant::now());
            }
        }
        match received {
            input::Input::Event(Event::Mouse(mouse)) => handle_mouse(app, mouse),
            input::Input::Event(Event::Key(key)) => {
                // The kitty keyboard protocol can deliver Release events;
                // Press and Repeat both act.
                if key.kind != KeyEventKind::Release && !guard.drops(&key, Instant::now()) {
                    let was_asking = app.awaiting_confirm();
                    if matches!(handle_key_event(terminal, app, key), ScreenAction::Quit) {
                        return Ok(ScreenAction::Quit);
                    }
                    // A dialog went up, or a key that answers one led to a
                    // further one (a restaged apply, the next quit step).
                    let answered = matches!(key.code, KeyCode::Char('y' | 'Y' | 'q' | 'c'));
                    if app.awaiting_confirm() && (!was_asking || answered) {
                        *guard = ConfirmGuard::Unseen;
                    }
                }
            }
            input::Input::Event(Event::Paste(text)) => app.paste(&text),
            // A resize needs no handling: every draw measures the terminal.
            input::Input::Event(_) => {}
            input::Input::Closed => anyhow::bail!("the terminal closed"),
        }
        next = input.events.try_recv().ok();
    }
    Ok(ScreenAction::None)
}

/// Whether an event means the user is doing something, so `rug ctl show`
/// should not move the screen under them. The pointer merely passing over the
/// terminal does not count, and neither does a key being let go.
fn is_user_action(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::Mouse(mouse) => !matches!(mouse.kind, event::MouseEventKind::Moved),
        Event::Paste(_) => true,
        _ => false,
    }
}

/// Dispatch one key event against the app. Returns `ScreenAction::Quit`
/// when the event loop must exit immediately.
fn handle_key_event<B: ratatui::backend::Backend>(
    terminal: &Terminal<B>,
    app: &mut App,
    key: event::KeyEvent,
) -> ScreenAction {
    let ctrl_c = is_ctrl_c(&key);

    // A shutdown owns the keyboard, whatever is on screen: the tasks are
    // already interrupted, so nothing can be started or backed out of. The
    // quit keys escalate to a kill; everything else is swallowed. Leaving is
    // the event loop's call (`App::shutdown_tick`), once the tasks are gone.
    if app.engine.is_shutting_down() {
        if ctrl_c || key.code == KeyCode::Char('q') {
            app.quit_step();
        }
        return ScreenAction::None;
    }

    // Ctrl-C works from anywhere and is `q` by another name: quit at once if
    // no tasks are running, otherwise one step through the Quit modal.
    if ctrl_c {
        return quit_key(app);
    }

    // Min-size guard: below 40×10 the UI can't render, so swallow
    // everything except quit (Ctrl-C handled above).
    if terminal
        .size()
        .map(|s| s.width < layout::MIN_W || s.height < layout::MIN_H)
        .unwrap_or(false)
    {
        if key.code == KeyCode::Char('q') {
            return quit_key(app);
        }
        return ScreenAction::None;
    }

    // The Quit modal can go up over anything (Ctrl-C, above), including the
    // fullscreen output and the state explorer, so it is handled before
    // either: `q` confirms, Esc backs out and leaves the tasks running.
    if matches!(app.modal, Some(Modal::Quit)) {
        match key.code {
            KeyCode::Char('q') => return quit_key(app),
            KeyCode::Esc => app.modal = None,
            _ => {}
        }
        return ScreenAction::None;
    }

    // The output search field takes every key, in the board view and in
    // fullscreen output alike.
    if app.run_search_typing() {
        run::handle_search_input(app, key);
        return ScreenAction::None;
    }

    // Fullscreen output mode (Run session): Esc exits, search and scroll keys
    // pass through, all else swallowed.
    if app.session.as_ref().map(|s| s.fullscreen).unwrap_or(false) {
        if run::handle_search_key(app, key) {
            return ScreenAction::None;
        }
        match key.code {
            KeyCode::Esc => fullscreen_esc(app),
            KeyCode::Char('j') | KeyCode::Down => {
                app.run_scroll_output(-1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.run_scroll_output(1);
            }
            KeyCode::PageDown => {
                app.run_scroll_output(-(app.viewport.output.max(1) as i32));
            }
            KeyCode::PageUp => {
                app.run_scroll_output(app.viewport.output.max(1) as i32);
            }
            KeyCode::Char('g') => {
                app.run_scroll_to_top();
            }
            KeyCode::Char('G') => {
                app.run_scroll_to_bottom();
            }
            KeyCode::Char('e') => app.run_toggle_failed_output(),
            KeyCode::Char('w') => {
                if let Some(s) = app.session.as_mut() {
                    s.output_wrap = !s.output_wrap;
                }
            }
            KeyCode::Char('y') => {
                if let Some(text) = app.run_selected_text() {
                    let _ = crate::ui::clipboard::copy_to_clipboard(&text);
                }
            }
            KeyCode::Char('Y') => {
                if let Some(text) = app.run_all_output_text() {
                    let _ = crate::ui::clipboard::copy_to_clipboard(&text);
                }
            }
            _ => {}
        }
        return ScreenAction::None;
    }

    if scrolls_help(app, &key) {
        return ScreenAction::None;
    }

    // Modal overlay intercepts all keys (Quit was handled above): `y` acts on
    // Confirm/CancelTasks/KillTasks/ClearTasks/Reset and anything else
    // dismisses; Help (any key that doesn't scroll it closes). A dismissed `rug ctl` request stays
    // open: only `n` declines it, so a stray key doesn't answer the agent.
    if let Some(modal) = &app.modal {
        match modal {
            Modal::Confirm(_) if is_yes(&key) => app.confirm_execute(),
            // On a dialog of the user's own, `n` is any other key.
            Modal::Confirm(c) if c.request.is_some() && is_no(&key) => app.decline_request(),
            Modal::CancelTasks(_) | Modal::KillTasks(_) if is_yes(&key) => {
                app.cancel_staged_tasks()
            }
            Modal::ClearTasks if is_yes(&key) => app.clear_completed_tasks(),
            Modal::Reset if is_yes(&key) => app.reset_session(),
            _ => app.modal = None,
        }
        return ScreenAction::None;
    }

    // State explorer overlay.
    if app.state_explorer.is_some() {
        let has_op_result = app
            .state_explorer
            .as_ref()
            .map(|e| e.op_result.is_some())
            .unwrap_or(false);
        let op_confirm = app.state_explorer.as_ref().and_then(|e| e.op_confirm);
        let has_pending_op = app
            .state_explorer
            .as_ref()
            .map(|e| e.pending_op.is_some())
            .unwrap_or(false);
        let in_detail = app
            .state_explorer
            .as_ref()
            .map(|e| e.detail_view.is_some())
            .unwrap_or(false);
        let filter_active = app
            .state_explorer
            .as_ref()
            .map(|e| e.filter_active)
            .unwrap_or(false);

        let plan_queued = app
            .state_explorer
            .as_ref()
            .map(|e| e.plan_queued_notice)
            .unwrap_or(false);

        if has_op_result {
            // Any key dismisses the result overlay.
            app.dismiss_op_result();
        } else if plan_queued {
            if let Some(e) = app.state_explorer.as_mut() {
                e.plan_queued_notice = false;
            }
        } else if op_confirm.is_some() {
            if is_yes(&key) {
                app.start_op();
            } else {
                app.cancel_op_confirm();
            }
        } else if has_pending_op {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.leave_op();
                }
                KeyCode::Tab => app.follow_op(),
                KeyCode::Char('C') => app.stop_op(),
                _ => {}
            }
        } else if in_detail {
            match key.code {
                KeyCode::Esc => {
                    app.close_resource_detail();
                }
                KeyCode::Char('q') => {
                    app.close_state_explorer();
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    app.resource_detail_scroll(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    app.resource_detail_scroll(-1);
                }
                KeyCode::PageDown => {
                    app.resource_detail_scroll(explorer_page(app));
                }
                KeyCode::PageUp => {
                    app.resource_detail_scroll(-explorer_page(app));
                }
                KeyCode::Char('g') => {
                    app.resource_detail_go_first();
                }
                KeyCode::Char('G') => {
                    app.resource_detail_go_last();
                }
                KeyCode::Char('v') => {
                    app.resource_detail_toggle_reveal();
                }
                KeyCode::Char('?') => app.modal = Some(Modal::Help(0)),
                _ => {}
            }
        } else if filter_active {
            match key.code {
                KeyCode::Esc => {
                    app.state_explorer_clear_filter();
                }
                KeyCode::Enter => {
                    app.state_explorer_deactivate_filter();
                }
                KeyCode::Backspace => {
                    app.state_explorer_filter_pop();
                }
                KeyCode::Char(c) => {
                    app.state_explorer_filter_push(c);
                }
                _ => {}
            }
        } else {
            match key.code {
                KeyCode::Esc => app.state_explorer_back(),
                KeyCode::Char('q') => {
                    app.close_state_explorer();
                }
                KeyCode::Enter => {
                    app.open_resource_detail();
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    app.state_explorer_move(1);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    app.state_explorer_move(-1);
                }
                KeyCode::PageDown => {
                    app.state_explorer_move(explorer_page(app));
                }
                KeyCode::PageUp => {
                    app.state_explorer_move(-explorer_page(app));
                }
                KeyCode::Char('g') => {
                    app.state_explorer_go_first();
                }
                KeyCode::Char('G') => {
                    app.state_explorer_go_last();
                }
                KeyCode::Char('/') => {
                    app.state_explorer_activate_filter();
                }
                KeyCode::Char(' ') => {
                    app.state_explorer_toggle_select();
                }
                KeyCode::Char('c') => {
                    app.state_explorer_clear_select();
                }
                KeyCode::Char('t') => {
                    app.request_op_confirm(ExplorerOpKind::Taint);
                }
                KeyCode::Char('D') => {
                    app.request_op_confirm(ExplorerOpKind::StateRm);
                }
                KeyCode::Char('p') => {
                    app.enqueue_targeted_plan();
                }
                KeyCode::Char('a') => {
                    app.request_op_confirm(ExplorerOpKind::TargetedApply);
                }
                KeyCode::Char('d') => {
                    app.request_op_confirm(ExplorerOpKind::TargetedDestroy);
                }
                KeyCode::Char('r') => {
                    app.refresh_state_explorer();
                }
                KeyCode::Char('?') => app.modal = Some(Modal::Help(0)),
                _ => {}
            }
        }
        return ScreenAction::None;
    }

    let action = match app.screen {
        Screen::Select => select::handle_key(app, key),
        Screen::Run => run::handle_key(app, key),
    };
    match action {
        ScreenAction::Quit => quit_key(app),
        ScreenAction::None => ScreenAction::None,
    }
}

/// Scroll the help overlay, if `key` does that and there is more to see.
fn scrolls_help(app: &mut App, key: &event::KeyEvent) -> bool {
    let page = app.viewport.help as isize;
    let end = app.viewport.help_max as isize;
    app.scroll_help(match key.code {
        KeyCode::Char('j') | KeyCode::Down => 1,
        KeyCode::Char('k') | KeyCode::Up => -1,
        KeyCode::PageDown => page,
        KeyCode::PageUp => -page,
        KeyCode::Char('g') => -end,
        KeyCode::Char('G') => end,
        _ => return false,
    })
}

/// A quit key was pressed: take one `App::quit_step`, and leave the event
/// loop if that says nothing is left to wait for.
fn quit_key(app: &mut App) -> ScreenAction {
    if app.quit_step() {
        ScreenAction::Quit
    } else {
        ScreenAction::None
    }
}

/// Esc while the Run session is fullscreen: clear an active selection first;
/// only exit fullscreen once there is no selection left to clear.
fn fullscreen_esc(app: &mut App) {
    if app.session.as_ref().is_some_and(|s| s.selection.is_some()) {
        app.run_clear_selection();
    } else if let Some(s) = app.session.as_mut() {
        s.fullscreen = false;
    }
}

/// Handle a single mouse event against the current app state.
fn handle_mouse(app: &mut App, mouse: event::MouseEvent) {
    let wheel = match mouse.kind {
        MouseEventKind::ScrollUp => -1,
        MouseEventKind::ScrollDown => 1,
        _ => 0,
    };
    if wheel != 0 && app.scroll_help(wheel) {
        return;
    }

    // Hard overlays absorb all mouse events. Help does not.
    if app.filter_active
        || app.run_search_typing()
        || app
            .modal
            .as_ref()
            .is_some_and(|m| !matches!(m, Modal::Help(_)))
    {
        return;
    }

    // State explorer: only pass scroll events through.
    if app.state_explorer.is_some() {
        let in_detail = app
            .state_explorer
            .as_ref()
            .map(|e| e.detail_view.is_some())
            .unwrap_or(false);
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if in_detail {
                    app.resource_detail_scroll(-3);
                } else {
                    app.state_explorer_move(-1);
                }
            }
            MouseEventKind::ScrollDown => {
                if in_detail {
                    app.resource_detail_scroll(3);
                } else {
                    app.state_explorer_move(1);
                }
            }
            _ => {}
        }
        return;
    }

    // An in-progress drag (or a still-pending press anchor that a drag would
    // promote) owns the gesture regardless of pointer position: a drag that
    // wanders over the board must not click board rows, and a release
    // anywhere must end it.
    let gesture_active = app
        .session
        .as_ref()
        .is_some_and(|s| s.pending_sel.is_some() || s.selection.is_some_and(|sel| sel.dragging));
    if gesture_active
        && matches!(
            mouse.kind,
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
        )
    {
        handle_output_mouse(app, &mouse);
        return;
    }

    // Fullscreen output (Run session): selection gestures, then wheel scroll.
    if app.session.as_ref().map(|s| s.fullscreen).unwrap_or(false) {
        if handle_output_mouse(app, &mouse) {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                app.run_scroll_output(1);
            }
            MouseEventKind::ScrollDown => {
                app.run_scroll_output(-1);
            }
            _ => {}
        }
        return;
    }

    // Screen-specific: wheel moves the cursor / scrolls output;
    // a left click sets the cursor on the row it lands on.
    match app.screen {
        Screen::Select => match mouse.kind {
            MouseEventKind::ScrollUp => {
                app.move_module_selection(-1);
            }
            MouseEventKind::ScrollDown => {
                app.move_module_selection(1);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let top = app.viewport.list_top;
                let h = app.viewport.list;
                if mouse.row >= top && mouse.row < top.saturating_add(h) {
                    let pos = app.viewport.list_offset as usize + (mouse.row - top) as usize;
                    app.set_module_cursor(pos);
                }
            }
            _ => {}
        },
        Screen::Run => {
            // Selection gestures in the output pane take priority; a miss
            // (e.g. the board, or dead space) falls through unconsumed.
            if handle_output_mouse(app, &mouse) {
                return;
            }
            let board_top = app.viewport.board_top;
            let board_h = app.viewport.board;
            let output_top = app.viewport.output_top;
            let in_board = mouse.row >= board_top && mouse.row < board_top.saturating_add(board_h);
            let in_output = mouse.row >= output_top;
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    if in_output {
                        app.run_scroll_output(3);
                    } else {
                        app.run_move_cursor(-1);
                    }
                }
                MouseEventKind::ScrollDown => {
                    if in_output {
                        app.run_scroll_output(-3);
                    } else {
                        app.run_move_cursor(1);
                    }
                }
                MouseEventKind::Down(MouseButton::Left) if in_board => {
                    let pos = app.viewport.board_offset as usize + (mouse.row - board_top) as usize;
                    app.run_set_cursor(pos);
                }
                _ => {}
            }
        }
    }
}

/// True when `(mouse.column, mouse.row)` falls inside the output pane's
/// geometry from the last draw (independent of whether it lands on content).
fn point_in_output_region(app: &App, mouse: &event::MouseEvent) -> bool {
    let vp = app.viewport;
    if vp.output_top == u16::MAX || vp.output_width == 0 {
        return false;
    }
    mouse.row >= vp.output_top
        && mouse.row < vp.output_top.saturating_add(vp.output)
        && mouse.column >= vp.output_left
        && mouse.column < vp.output_left.saturating_add(vp.output_width)
}

/// Selection gestures (press/drag/release) over the Run output pane, shared
/// between the fullscreen viewer and the normal Run screen's output region.
/// Returns whether the event was consumed.
fn handle_output_mouse(app: &mut App, mouse: &event::MouseEvent) -> bool {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(pos) = app.output_hit_test(mouse.column, mouse.row, false) {
                // Arm a press anchor but don't select yet — a plain click
                // (no drag) must not create a (zero-length) selection.
                app.run_selection_arm(pos);
                true
            } else if point_in_output_region(app, mouse) {
                // A click inside the pane that didn't land on content (e.g.
                // below the last line): drop any stale selection.
                app.run_clear_selection();
                true
            } else {
                false
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let dragging = app
                .session
                .as_ref()
                .and_then(|s| s.selection)
                .is_some_and(|sel| sel.dragging);
            if !dragging && !app.run_selection_begin_from_pending() {
                return false;
            }
            // Edge auto-scroll: dragging past the top/bottom of the pane
            // reveals more content in that direction.
            let vp = app.viewport;
            if vp.output_top != u16::MAX {
                if mouse.row < vp.output_top {
                    app.run_scroll_output(1);
                } else if mouse.row >= vp.output_top.saturating_add(vp.output) {
                    app.run_scroll_output(-1);
                }
            }
            if let Some(pos) = app.output_hit_test(mouse.column, mouse.row, true) {
                app.run_selection_drag(pos);
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let dragging = app
                .session
                .as_ref()
                .and_then(|s| s.selection)
                .is_some_and(|sel| sel.dragging);
            if dragging {
                app.run_selection_end();
                // Auto-copy on mouse release.
                if let Some(text) = app.run_selected_text() {
                    let _ = crate::ui::clipboard::copy_to_clipboard(&text);
                }
                true
            } else {
                // No drag happened: consume the release iff a press anchor
                // is still pending (a plain click).
                app.run_discard_pending_sel()
            }
        }
        _ => false,
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    draw_app(f, app);
    neutralise_controls(f.buffer_mut());
}

/// Replace every control character in the frame. ratatui prints cells as they
/// are, so an escape sequence in a module's directory name, a resource key, a
/// lock holder or a load error would be obeyed by the terminal: it could write
/// the clipboard, or draw something other than what a confirm dialog says.
/// Done to the finished frame so that no widget can be forgotten.
fn neutralise_controls(buffer: &mut ratatui::buffer::Buffer) {
    for cell in &mut buffer.content {
        if cell.symbol().contains(char::is_control) {
            let shown = if cell.symbol() == "\t" {
                " "
            } else {
                "\u{fffd}"
            };
            cell.set_symbol(shown);
        }
    }
}

fn draw_app(f: &mut ratatui::Frame, app: &mut App) {
    let area = f.area();

    // Min-size guard runs before any other draw path (prevents panics in the
    // split math at degenerate sizes).
    if layout::too_small(area) {
        render_too_small(f, area);
        return;
    }

    // Fullscreen output (Run session) takes over the full window.
    if app.session.as_ref().map(|s| s.fullscreen).unwrap_or(false) {
        run::render_fullscreen_output(f, area, app);
        render_notice_over_takeover(f, area, app);
        render_quit_over_takeover(f, area, app);
        return;
    }

    // State explorer (list or detail) takes over the full window.
    if app.state_explorer.is_some() {
        app.viewport.explorer = area.height;
        let spinner = theme::spinner(app.spinner_tick);
        if let Some(explorer) = &app.state_explorer {
            render_state_explorer(f, area, explorer, spinner);
            // Op overlays render on top of the state explorer.
            if let Some(op_kind) = explorer.op_confirm {
                render_op_confirm(f, area, op_kind, explorer);
            } else if let Some(pt) = &explorer.pending_op {
                let task = app.engine.task(pt.running.0);
                let waiting = task.is_some_and(|t| t.status == crate::task::TaskStatus::Pending);
                render_op_progress(f, area, pt, waiting);
            } else if let Some(result) = &explorer.op_result {
                render_op_result(f, area, result);
            } else if explorer.plan_queued_notice {
                render_plan_queued_notice(f, area);
            }
        }
        render_notice_over_takeover(f, area, app);
        render_quit_over_takeover(f, area, app);
        render_help(f, area, app);
        return;
    }

    match app.screen {
        Screen::Select => select::render(f, area, app),
        Screen::Run => run::render(f, area, app),
    }

    match &app.modal {
        Some(Modal::Quit) => render_quit_wait(f, area, app),
        Some(Modal::Confirm(confirm)) => render_confirm(f, area, confirm),
        Some(Modal::RequestEnded(id)) => {
            if let Some(request) = app.request(*id) {
                render_request_ended(f, area, request);
            }
        }
        Some(Modal::NoLock {
            modules,
            local_gone,
        }) => render_no_lock(f, area, modules, *local_gone),
        Some(Modal::HeldLock { held, without_lock }) => {
            render_held_lock(f, area, held, *without_lock);
        }
        Some(Modal::CancelTasks(ids)) => render_cancel_task_confirm(f, area, app, ids, false),
        Some(Modal::KillTasks(ids)) => render_cancel_task_confirm(f, area, app, ids, true),
        Some(Modal::ClearTasks) => {
            let completed = app.completed_task_count();
            if completed > 0 {
                render_clear_tasks_confirm(
                    f,
                    area,
                    completed,
                    app.engine.tasks.len().saturating_sub(completed),
                );
            }
        }
        Some(Modal::Reset) => {
            let (plans, queued, finished) = app.reset_summary();
            let requests = app.open_requests().count();
            render_reset_confirm(f, area, plans, queued, finished, requests);
        }
        Some(Modal::Help(_)) => render_help(f, area, app),
        None => {}
    }
}

/// Render the minimum-size guard screen. No app state is mutated here.
fn render_too_small(f: &mut ratatui::Frame, area: ratatui::layout::Rect) {
    use ratatui::{
        layout::{Alignment, Rect},
        text::{Line, Span},
        widgets::{Clear, Paragraph},
    };

    let lines = vec![
        Line::from(Span::styled("terminal too small", theme::title())),
        Line::from(Span::styled(
            format!(
                "need ≥ {}×{} (now {}×{})",
                layout::MIN_W,
                layout::MIN_H,
                area.width,
                area.height
            ),
            theme::dim(),
        )),
        Line::from(Span::styled("resize, or q to quit", theme::dim())),
    ];

    let h = 3u16;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let r = Rect::new(area.x, y, area.width, h.min(area.height.max(1)));

    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), r);
}

/// Key-hint entries for the Select screen help table. In all of these a key has
/// at most 10 columns and its text 24, to fit the narrowest terminal.
const SELECT_HELP: &[(&str, &str)] = &[
    ("j/k ↑/↓", "move cursor"),
    ("PgUp/PgDn", "page up / down"),
    ("g / G", "first / last"),
    ("Space", "toggle select"),
    ("Ctrl+Space", "range select"),
    ("* / c", "all / clear"),
    ("/ Esc", "filter / clear"),
    ("[ / ]", "depth − / +"),
    ("Enter", "run selection"),
    ("Tab", "resume session"),
    ("i / u", "init / upgrade"),
    ("p / a", "plan / apply"),
    ("d / U", "destroy / unlock"),
    ("s", "state explorer"),
    ("o", "review rug ctl request"),
    ("r / R", "refresh / reset"),
    ("? / q", "help / quit"),
];

/// Key-hint entries for the Run screen help table.
const RUN_HELP: &[(&str, &str)] = &[
    ("j/k ↑/↓", "move cursor"),
    ("g / G", "first / last"),
    ("PgUp/PgDn", "scroll output"),
    ("Space", "toggle subset"),
    ("Ctrl+Space", "range select"),
    ("* / c", "all / clear subset"),
    ("!", "mark failed"),
    ("f / F", "next / prev failed"),
    ("e", "output of ✗ task"),
    ("i / p", "init / plan"),
    ("a / d", "apply / destroy"),
    ("u / U", "upgrade / unlock"),
    ("I/P/A/D", "same, this row"),
    ("+ row", "by rug ctl: mark to use"),
    ("C / x", "cancel / clear tasks"),
    ("Enter", "fullscreen output"),
    ("drag / y", "select / copy output"),
    ("Y", "copy all output"),
    ("w", "wrap output"),
    ("/ n N", "search, next / prev"),
    ("s", "state explorer"),
    ("o", "review rug ctl request"),
    ("Esc", "back (tasks run on)"),
    ("? / q", "help / quit"),
];

/// Key-hint entries for the state explorer help table.
const EXPLORER_HELP: &[(&str, &str)] = &[
    ("j/k ↑/↓", "move cursor"),
    ("PgUp/PgDn", "page up / down"),
    ("g / G", "first / last"),
    ("Space", "select row or module"),
    ("c", "clear selection"),
    ("/ Esc", "filter / clear"),
    ("Enter", "inspect resource"),
    ("v", "show / hide sensitive"),
    ("p", "targeted plan"),
    ("a / d", "targeted apply / destroy"),
    ("t", "taint"),
    ("D", "remove from state"),
    ("r", "refresh state"),
    ("?", "help"),
    ("Esc", "back / close"),
    ("q", "close explorer"),
];

/// The keys of the view the overlay is over. A terminal too short for all of them
/// gets a scrolling list, with a row that says so.
fn render_help(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &mut App) {
    use ratatui::{
        layout::Alignment,
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::{Clear, Paragraph},
    };

    let Some(Modal::Help(scroll)) = app.modal else {
        return;
    };
    let (entries, view) = match app.screen {
        _ if app.state_explorer.is_some() => (EXPLORER_HELP, "State"),
        Screen::Select => (SELECT_HELP, "Select"),
        Screen::Run => (RUN_HELP, "Run"),
    };

    // In the border, where it costs no row on a small terminal.
    let control = match &app.control_status {
        ControlStatus::On => " rug ctl: on ".to_string(),
        ControlStatus::Off(why) => format!(" rug ctl: off ({why}) "),
    };

    let key_style = Style::default()
        .fg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);
    let chars = |s: &str| s.chars().count();

    // Two columns at W1–W2 (≥80), single column at W3– (<80).
    let two_col = area.width >= 80;

    let (mut rows, mut content_w): (Vec<Line>, usize) = if two_col {
        let mid = entries.len().div_ceil(2);
        let (left, right) = entries.split_at(mid);
        let lk = left.iter().map(|(k, _)| chars(k)).max().unwrap_or(0);
        let ld = left.iter().map(|(_, d)| chars(d)).max().unwrap_or(0);
        let rk = right.iter().map(|(k, _)| chars(k)).max().unwrap_or(0);
        let rd = right.iter().map(|(_, d)| chars(d)).max().unwrap_or(0);

        let mut lines = Vec::with_capacity(mid);
        for (i, &(k, d)) in left.iter().enumerate() {
            let mut spans = vec![
                Span::styled(format!("{:<lk$}", k), key_style),
                Span::styled(format!("  {:<ld$}", d), Style::default()),
            ];
            if let Some(&(k2, d2)) = right.get(i) {
                spans.push(Span::styled(" │ ", theme::dim()));
                spans.push(Span::styled(format!("{:<rk$}", k2), key_style));
                spans.push(Span::styled(format!("  {d2}"), Style::default()));
            }
            lines.push(Line::from(spans));
        }
        let w = lk + 2 + ld + 3 + rk + 2 + rd;
        (lines, w)
    } else {
        let kw = entries.iter().map(|(k, _)| chars(k)).max().unwrap_or(0);
        let dw = entries.iter().map(|(_, d)| chars(d)).max().unwrap_or(0);
        let lines = entries
            .iter()
            .map(|&(k, d)| {
                Line::from(vec![
                    Span::styled(format!("{:<kw$}", k), key_style),
                    Span::styled(format!("  {d}"), Style::default()),
                ])
            })
            .collect();
        (lines, kw + 2 + dw)
    };

    // The popup leaves a margin of one row, and has a border.
    let room = area.height.saturating_sub(4) as usize;
    let mut title = format!(" Help — {view} (any key to close) ");
    app.viewport.help_max = 0;
    if rows.len() > room {
        let shown = room.saturating_sub(1);
        let max = rows.len() - shown;
        let above = scroll.min(max);
        app.viewport.help = shown;
        app.viewport.help_max = max;
        rows = rows.into_iter().skip(above).take(shown).collect();

        let mut more = String::new();
        for (arrow, hidden) in [("↑", above), ("↓", max - above)] {
            if hidden > 0 {
                more.push_str(&format!("{arrow}{hidden} "));
            }
        }
        let mut footer = vec![Span::styled(
            format!("{more}more  "),
            theme::multi_select_marker(),
        )];
        footer.extend(theme::key_hint("j/k", "scroll  "));
        footer.extend(theme::key_hint("esc", "close"));
        let footer = Line::from(footer);
        content_w = content_w.max(footer.width());
        rows.push(footer);
        title = format!(" Help — {view} ");
    }

    let desired_h = (rows.len() + 2) as u16; // + top/bottom border
    let desired_w = (content_w + 4) as u16; // + borders + 1-cell padding each side
    let popup = layout::popup_rect(desired_w, desired_h, area);

    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(rows)
            .block(
                widgets::panel(theme::overlay_border_accent())
                    .title(title)
                    .title_bottom(control),
            )
            .alignment(Alignment::Left),
        popup,
    );
}

/// A confirm dialog. The parts are kept apart so that running out of rows
/// only ever shortens the lists: a warning or the key hints scrolled off the
/// bottom would leave `y` working on a dialog that doesn't say what it does.
struct ConfirmDialog {
    title: String,
    border: ratatui::style::Style,
    header: ratatui::text::Line<'static>,
    /// What the command acts on, one row each. Shortened to fit.
    items: Vec<ratatui::text::Line<'static>>,
    warnings: Vec<ratatui::text::Line<'static>>,
    /// What the last warning is about, one row each. Shortened to fit.
    details: Vec<ratatui::text::Line<'static>>,
    footer: ratatui::text::Line<'static>,
}

impl ConfirmDialog {
    /// Most `details` rows shown, however much room there is.
    const MAX_DETAILS: usize = 5;

    /// Rows inside the largest popup: the area less its margin and border.
    fn max_rows(area: ratatui::layout::Rect) -> usize {
        area.height.saturating_sub(4) as usize
    }

    /// Rows left for the two lists, with this many warnings.
    fn room(area: ratatui::layout::Rect, warnings: usize) -> usize {
        let max_rows = Self::max_rows(area);
        let spacers = match (max_rows >= 12, warnings) {
            (false, _) => 0,
            (true, 0) => 2,
            (true, _) => 3,
        };
        // 2 = header + footer.
        max_rows.saturating_sub(2 + warnings + spacers)
    }

    fn render(self, f: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        use ratatui::{
            text::Line,
            widgets::{Clear, Paragraph},
        };

        let spacer = (Self::max_rows(area) >= 12).then(|| Line::from(""));
        let room = Self::room(area, self.warnings.len());
        let details_room = self.details.len().min(Self::MAX_DETAILS).min(room / 2);

        let mut header = self.header.style(theme::title());
        header.spans.insert(0, "  ".into());
        let mut lines = vec![header];
        lines.extend(spacer.clone());
        lines.extend(cap_lines(self.items, room - details_room, "    "));
        if !self.warnings.is_empty() {
            lines.extend(spacer.clone());
            lines.extend(self.warnings);
            lines.extend(cap_lines(self.details, details_room, "      "));
        }
        lines.extend(spacer);
        lines.push(self.footer);

        // Fit the longest row, plus the borders and a column of breathing room.
        let title = Line::from(self.title);
        let width = lines.iter().map(Line::width).max().unwrap_or(0) + 3;
        let popup = layout::popup_rect(
            width.max(title.width() + 2).min(area.width as usize) as u16,
            lines.len() as u16 + 2,
            area,
        );
        f.render_widget(Clear, popup);
        f.render_widget(
            Paragraph::new(lines).block(widgets::panel(self.border).title(title)),
            popup,
        );
    }
}

/// At most `room` of `lines`, the last of them saying how many are missing.
fn cap_lines(
    mut lines: Vec<ratatui::text::Line<'static>>,
    room: usize,
    indent: &str,
) -> Vec<ratatui::text::Line<'static>> {
    if lines.len() > room {
        let shown = room.saturating_sub(1);
        let hidden = lines.len() - shown;
        lines.truncate(shown);
        if room > 0 {
            let more = format!("{indent}… and {hidden} more");
            lines.push(ratatui::text::Line::styled(
                more,
                theme::multi_select_marker(),
            ));
        }
    }
    lines
}

/// The key hints of a confirm dialog.
fn confirm_footer(
    yes: &'static str,
    color: ratatui::style::Color,
    no: &'static str,
) -> ratatui::text::Line<'static> {
    use ratatui::{
        style::{Modifier, Style},
        text::{Line, Span},
    };
    Line::from(vec![
        Span::raw("  "),
        Span::styled(yes, Style::default().fg(color).add_modifier(Modifier::BOLD)),
        Span::raw("   "),
        Span::styled(no, theme::dim()),
    ])
}

/// The start of a lock id, enough to recognise it by. Backends make up their
/// own ids, so this counts characters, not bytes.
fn short_lock_id(id: &str) -> String {
    match id.char_indices().nth(8) {
        Some((end, _)) => format!("{}…", &id[..end]),
        None => id.to_string(),
    }
}

/// What a plan changes, in the words of `format_counts`. The one number that
/// can't be taken back stands out.
fn change_spans(counts: Option<&ResourceCounts>) -> Vec<ratatui::text::Span<'static>> {
    use ratatui::text::Span;

    let text = crate::format_counts(counts);
    if text.is_empty() {
        return vec![Span::styled("changes unknown", theme::title())];
    }
    let destroy = counts.map(|c| c.destroy).filter(|&n| n > 0);
    let destroy = destroy.map(|n| format!("-{n}")).unwrap_or_default();
    match text.split_once(&destroy) {
        Some((before, after)) if !destroy.is_empty() => vec![
            Span::styled(before.to_string(), theme::title()),
            Span::styled(destroy.clone(), theme::title().fg(theme::COUNT_DESTROY)),
            Span::styled(after.to_string(), theme::title()),
        ],
        _ => vec![Span::styled(text, theme::title())],
    }
}

/// `Run APPLY on 3 modules: +2 ~0 -1`, the counts being what their plans add
/// up to. The list below can be cut short, and this can't.
fn confirm_header(confirm: &PendingConfirm, width: usize) -> ratatui::text::Line<'static> {
    use ratatui::text::Line;

    let label = confirm.kind.label();
    let n = confirm.targets.len();
    let noun = if n == 1 { "module" } else { "modules" };
    let header = match confirm.without_lock + confirm.held_locks {
        0 => format!("Run {label} on {n} {noun}:"),
        others => format!("Run {label} on {n} of {} modules:", n + others),
    };
    let changes = || {
        confirm
            .targets
            .iter()
            .filter_map(|t| t.plan_changes.as_ref())
    };
    let total = ResourceCounts::total(changes()).filter(|_| n > 1);
    let Some(total) = total else {
        return header.into();
    };

    let mut counts = vec![" ".into()];
    counts.extend(change_spans(Some(&total)));
    let unknown = n - changes().count();
    if unknown > 0 {
        counts.push(format!(", {unknown} unknown").into());
    }
    let mut line = Line::from(header);
    line.spans.extend(counts.clone());
    if line.width() > width {
        // The title names the command too.
        line = Line::from(format!("{n} {noun}:"));
        line.spans.extend(counts);
    }
    line
}

fn render_confirm(f: &mut ratatui::Frame, area: ratatui::layout::Rect, confirm: &PendingConfirm) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let label = confirm.kind.label();
    let warn = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
    // The plan may have run a while ago, or for an agent while nobody watched,
    // so what it would change is part of what is approved. So is what holds a
    // lock, and since when. The name gives way to it, down to what it takes to
    // tell modules apart.
    let changes: Vec<Line> = confirm
        .targets
        .iter()
        .map(|t| {
            if let Some(lock) = &t.lock {
                let held = lock.held_for(SystemTime::now());
                return match held.as_str() {
                    "" => Line::default(),
                    held => Line::styled(format!("  {held}"), theme::title()),
                };
            }
            let Some(id) = t.plan_task else {
                return Line::default();
            };
            let plan = match confirm.request {
                Some(_) => format!("  plan {id}  "),
                None => "  ".to_string(),
            };
            let mut line = Line::from(Span::styled(plan, theme::title()));
            line.spans.extend(change_spans(t.plan_changes.as_ref()));
            line
        })
        .collect();
    let changes_width = changes.iter().map(Line::width).max().unwrap_or(0);
    // The widest popup's inside, less the bullet.
    let inside = (area.width as usize).saturating_sub(4);
    let name_room = inside.saturating_sub(6 + changes_width).max(8);
    let names: Vec<String> = confirm
        .targets
        .iter()
        .map(|t| widgets::path_tail(&t.module_name, name_room))
        .collect();
    let name_width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);

    let items = confirm
        .targets
        .iter()
        .zip(names.iter().zip(changes))
        .map(|(target, (name, changes))| {
            let (note, color) = match &confirm.kind {
                ConfirmKind::Apply => match &target.plan_age {
                    Some(age) if !target.plan_targets.is_empty() => (
                        format!(" · TARGETED ({}) · {age}", target.plan_targets.len()),
                        Color::Yellow,
                    ),
                    Some(age) if confirm.request.is_some() => (format!(" · {age}"), Color::Green),
                    Some(age) => (format!(" · plan {age}"), Color::Green),
                    None => ("  no prior plan".to_string(), Color::Yellow),
                },
                ConfirmKind::ForceUnlock => {
                    let note = target.lock.as_ref().map(|lock| {
                        let holder = match lock.who.as_str() {
                            "" => "holder unknown".to_string(),
                            who => format!("by {who}"),
                        };
                        format!("  {holder}  lock {}", short_lock_id(&lock.id))
                    });
                    (note.unwrap_or_default(), Color::Yellow)
                }
                ConfirmKind::Destroy | ConfirmKind::InitUpgrade => (String::new(), Color::Reset),
            };
            let bullet = if target.files_changed {
                Span::styled("    \u{26a0} ", warn)
            } else {
                Span::raw("    • ")
            };
            let mut line = Line::from(vec![bullet, format!("{name:<name_width$}").into()]);
            line.spans.extend(changes.spans);
            line.spans
                .push(Span::styled(note, Style::default().fg(color)));
            line
        })
        .collect();

    let mut warnings = Vec::new();
    if confirm.kind == ConfirmKind::ForceUnlock {
        warnings.push(Line::styled(
            "  \u{26a0} Force-removes the state lock",
            Style::default().fg(Color::Red),
        ));
    }
    if confirm.without_lock > 0 {
        warnings.push(Line::styled(
            match confirm.held_locks {
                0 => format!("  No lock seen on the other {}", confirm.without_lock),
                _ => format!("  No lock seen on {}", confirm.without_lock),
            },
            theme::multi_select_marker(),
        ));
    }
    if confirm.held_locks > 0 {
        warnings.push(Line::styled(
            format!("  Left out {} it can't unlock", confirm.held_locks),
            theme::multi_select_marker(),
        ));
    }
    if confirm.plans_changed {
        warnings.push(Line::styled(
            "  \u{26a0} Plans changed — review again",
            warn,
        ));
    }
    let edited = confirm.targets.iter().filter(|t| t.files_changed).count();
    if edited > 0 {
        let mut text = match (confirm.targets.len(), edited) {
            (1, _) => "  \u{26a0} Files changed since this plan".to_string(),
            (_, 1) => "  \u{26a0} Files changed since 1 plan".to_string(),
            _ => format!("  \u{26a0} Files changed since {edited} plans"),
        };
        let consequence = " — not part of this apply";
        if text.chars().count() + consequence.chars().count() <= inside {
            text.push_str(consequence);
        }
        warnings.push(Line::styled(text, warn));
    }
    // Union of `-target=` addresses across all Apply targets whose cached plan
    // is targeted (deduped, order-preserving): the apply will only touch those.
    let mut targeted: Vec<&String> = Vec::new();
    if confirm.kind == ConfirmKind::Apply {
        for addr in confirm.targets.iter().flat_map(|t| &t.plan_targets) {
            if !targeted.contains(&addr) {
                targeted.push(addr);
            }
        }
    }
    if !targeted.is_empty() {
        warnings.push(Line::styled(
            "  \u{26a0} Cached plan is TARGETED — apply covers ONLY:",
            warn,
        ));
    }

    // The request's id and where it came from are in the title because that is
    // the one row that is there at every size.
    let (title, footer) = match confirm.request {
        Some(id) => (
            format!(" {label} · r{id} from rug ctl "),
            Line::from(vec![
                Span::styled("  [y] Run", warn.fg(Color::Green)),
                Span::styled("  [n] Decline", warn),
                Span::styled("  [any] Later", theme::dim()),
            ]),
        ),
        None => (
            format!(" Confirm {label} "),
            confirm_footer("[y] Confirm", Color::Green, "[any] Cancel"),
        ),
    };

    ConfirmDialog {
        title,
        border: theme::overlay_border_danger(),
        header: confirm_header(confirm, inside.saturating_sub(2)),
        items,
        warnings,
        details: targeted
            .iter()
            .map(|addr| Line::styled(format!("      • {addr}"), warn))
            .collect(),
        footer,
    }
    .render(f, area);
}

/// Tell the user that the request they turned to is over and did nothing.
fn render_request_ended(f: &mut ratatui::Frame, area: ratatui::layout::Rect, request: &Request) {
    use ratatui::text::Line;

    let RequestState::Ended(end) = &request.state else {
        return;
    };
    // Short enough for the narrowest terminal.
    let (why, module) = match end {
        RequestEnd::PlanChanged(module) => ("Its plan has changed since.", Some(module)),
        RequestEnd::LockChanged(module) => ("Its lock is gone or has changed.", Some(module)),
        RequestEnd::ModuleGone(module) => ("The module is gone.", Some(module)),
        RequestEnd::Withdrawn => ("Taken back through rug ctl.", None),
        RequestEnd::Reset => ("The session was reset.", None),
        RequestEnd::Quit => ("rug is closing.", None),
    };
    let modules: Vec<&String> = match module {
        Some(module) => vec![module],
        None => request.targets.iter().map(|t| &t.name).collect(),
    };
    let name_room = (area.width as usize).saturating_sub(4 + 6);
    ConfirmDialog {
        title: format!(" {} · r{} from rug ctl ", request.kind.label(), request.id),
        border: theme::overlay_border_warn(),
        header: "Request ended. Nothing was run.".into(),
        items: modules
            .into_iter()
            .map(|name| Line::from(format!("    • {}", widgets::path_tail(name, name_room))))
            .collect(),
        warnings: vec![Line::styled(
            format!("  {why}"),
            theme::multi_select_marker(),
        )],
        details: Vec::new(),
        footer: Line::styled("  [any] Close", theme::dim()),
    }
    .render(f, area);
}

/// Tell the user that `U` found nothing to unlock. rug learns of a remote lock
/// only from a task that failed on it, so this must not read as "not locked".
/// But a local lock that is gone (`local_gone`) is known to be: try again.
fn render_no_lock(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    modules: &[String],
    local_gone: bool,
) {
    use ratatui::text::Line;

    // Short enough for the narrowest terminal.
    let (header, advice) = if local_gone {
        (
            "No lock to clear. Nothing was run.",
            [
                "  A local lock ends with its holder.",
                "  Run the command again.",
            ],
        )
    } else {
        (
            "No lock seen. Nothing was run.",
            [
                "  rug may not know of a lock yet:",
                "  a plan that fails on it shows it.",
            ],
        )
    };

    let name_room = (area.width as usize).saturating_sub(4 + 6);
    ConfirmDialog {
        title: format!(" {} ", ConfirmKind::ForceUnlock.label()),
        border: theme::overlay_border_warn(),
        header: header.into(),
        items: modules
            .iter()
            .map(|name| Line::from(format!("    • {}", widgets::path_tail(name, name_room))))
            .collect(),
        warnings: advice
            .map(|l| Line::styled(l, theme::multi_select_marker()))
            .to_vec(),
        details: Vec::new(),
        footer: Line::styled("  [any] Close", theme::dim()),
    }
    .render(f, area);
}

/// Tell the user who holds the locks `U` found, as far as that is known. There
/// is no `y` here: `force-unlock` can't remove any of these.
fn render_held_lock(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    held: &[(String, HeldLock)],
    without_lock: usize,
) {
    use ratatui::text::{Line, Span};

    let holders: Vec<String> = held
        .iter()
        .map(|(_, lock)| match lock {
            HeldLock::Local(lock) => format!("  {}", lock.held_for(SystemTime::now())),
            HeldLock::Postgres => "  Postgres lock".to_string(),
        })
        .collect();
    let width = holders.iter().map(|h| h.chars().count()).max().unwrap_or(0);
    let name_room = (area.width as usize).saturating_sub(4 + 6 + width).max(8);
    // Short enough for the narrowest terminal.
    let mut warnings = vec![
        "  It ends when that process exits;".to_string(),
        "  force-unlock can't remove it.".to_string(),
    ];
    if without_lock > 0 {
        warnings.push(format!("  No lock seen on the other {without_lock}"));
    }
    ConfirmDialog {
        title: format!(" {} ", ConfirmKind::ForceUnlock.label()),
        border: theme::overlay_border_warn(),
        header: match held.iter().all(|(_, l)| matches!(l, HeldLock::Local(_))) {
            true => "Local state lock. Nothing was run.".into(),
            false => "Can't be unlocked. Nothing was run.".into(),
        },
        items: held
            .iter()
            .zip(holders)
            .map(|((name, lock), holder)| {
                let mut line = Line::from(vec![
                    format!("    • {}", widgets::path_tail(name, name_room)).into(),
                    Span::styled(holder, theme::title()),
                ]);
                match lock {
                    HeldLock::Local(lock) if lock.who.is_empty() => {}
                    HeldLock::Local(lock) => line.push_span(format!("  by {}", lock.who)),
                    HeldLock::Postgres => line.push_span("  holder unknown"),
                }
                line
            })
            .collect(),
        warnings: warnings
            .into_iter()
            .map(|l| Line::styled(l, theme::multi_select_marker()))
            .collect(),
        details: Vec::new(),
        footer: Line::styled("  [any] Close", theme::dim()),
    }
    .render(f, area);
}

/// Confirm the next cancel level for `ids`: the interrupt, or with `kill` the
/// SIGKILL for tasks that have already had theirs.
fn render_cancel_task_confirm(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    app: &App,
    ids: &[usize],
    kill: bool,
) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let tasks: Vec<_> = ids.iter().filter_map(|&id| app.engine.task(id)).collect();
    let n = tasks.len();
    let noun = if n == 1 { "task" } else { "tasks" };
    let name_width = tasks
        .iter()
        .map(|t| t.module_name.chars().count())
        .max()
        .unwrap_or(0);
    let items = tasks
        .iter()
        .map(|t| {
            let queued = app.engine.queued_task(&t.module_path);
            let queued = queued.is_some_and(|q| q.id == t.id);
            Line::from(vec![
                Span::raw(format!("    • {:<name_width$}  ", t.module_name)),
                Span::styled(t.command.clone(), Style::default().fg(Color::Blue)),
                Span::styled(if queued { "  queued" } else { "" }, theme::dim()),
            ])
        })
        .collect();

    let dialog = if kill {
        let warn = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        ConfirmDialog {
            title: format!(" Kill {n} Task(s) "),
            border: theme::overlay_border_danger(),
            header: format!("Still shutting down {n} {noun}:").into(),
            items,
            warnings: vec![
                Line::styled("  \u{26a0} Kills now, without cleanup.", warn),
                Line::styled("    Can leave a state lock behind.", warn),
            ],
            details: Vec::new(),
            footer: confirm_footer("[y] Kill now", Color::Red, "[any] Keep waiting"),
        }
    } else {
        ConfirmDialog {
            title: format!(" Cancel {n} Task(s) "),
            border: theme::overlay_border_warn(),
            header: format!("Cancel {n} {noun}:").into(),
            items,
            warnings: Vec::new(),
            details: Vec::new(),
            footer: confirm_footer(
                "[y] Cancel task(s)",
                Color::Yellow,
                // The whole of it is 2 columns wider than the narrowest dialog.
                if area.width < 46 {
                    "[any] Keep"
                } else {
                    "[any] Keep running"
                },
            ),
        }
    };
    dialog.render(f, area);
}

fn render_clear_tasks_confirm(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    completed: usize,
    active: usize,
) {
    use ratatui::{
        layout::Alignment,
        style::{Color, Modifier, Style},
        text::{Line, Span},
        widgets::{Clear, Paragraph},
    };

    let completed_noun = if completed == 1 { "task" } else { "tasks" };
    let active_noun = if active == 1 { "task" } else { "tasks" };
    let active_line = if active > 0 {
        format!("  Keeps {active} active {active_noun}.")
    } else {
        "  Task list will be empty afterward.".to_string()
    };

    let lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  Clear {completed} completed {completed_noun}?"),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(active_line, theme::dim())),
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "[y] Clear",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled("[any] Keep", theme::dim()),
        ]),
    ];

    let content_w = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.len())
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0)
        .max(28);
    let height = (lines.len() + 2).min(area.height as usize) as u16;
    let width = (content_w + 2).min(area.width as usize) as u16;
    let popup = layout::popup_rect(width, height, area);

    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines)
            .block(widgets::panel(theme::overlay_border_warn()).title(" Clear Completed Tasks "))
            .alignment(Alignment::Left),
        popup,
    );
}

fn render_reset_confirm(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    plans: usize,
    queued: usize,
    finished: usize,
    requests: usize,
) {
    use ratatui::{style::Color, text::Line};

    let plan_noun = if plans == 1 { "plan" } else { "plans" };
    let queued_noun = if queued == 1 { "task" } else { "tasks" };
    let finished_noun = if finished == 1 { "task" } else { "tasks" };

    let bullet = |text: String| Line::styled(format!("  • {text}"), theme::dim());

    let mut items = vec![
        bullet(format!("Drop {plans} cached {plan_noun}")),
        bullet(format!("Cancel {queued} queued {queued_noun}")),
        bullet(format!("Drop {finished} finished {finished_noun}")),
        bullet("Clear filter, selection, depth limit".to_string()),
    ];
    if requests > 0 {
        let noun = if requests == 1 { "request" } else { "requests" };
        items.insert(0, bullet(format!("End {requests} open rug ctl {noun}")));
    }

    ConfirmDialog {
        title: " Reset Session ".to_string(),
        border: theme::overlay_border_warn(),
        header: "Reset session?".into(),
        items,
        warnings: vec![Line::styled("  Running tasks continue.", theme::dim())],
        details: Vec::new(),
        footer: confirm_footer("[y] Reset", Color::Yellow, "[any] Cancel"),
    }
    .render(f, area);
}

/// The notice about open requests over a view that takes the whole window, in
/// its top border. `o` does nothing there: the view has the keys.
fn render_notice_over_takeover(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    let border = ratatui::layout::Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(2),
        height: 1,
        ..area
    };
    widgets::request_notice(f, border, app.open_requests().count(), false);
}

/// The Quit modal over a view that takes the whole window (fullscreen output,
/// state explorer). It is the one modal that can be up there: Ctrl-C and a
/// termination signal raise it from anywhere, and a shutdown that is waiting
/// on tasks must say so whatever was on screen.
fn render_quit_over_takeover(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    if matches!(app.modal, Some(Modal::Quit)) {
        render_quit_wait(f, area, app);
    }
}

/// The Quit modal. Three faces, following `App::quit_step`: a confirmation
/// while tasks are still running untouched, the list of tasks rug is waiting
/// on once they have been interrupted, and a plain "quit?" if they all
/// finished while the confirmation was up.
fn render_quit_wait(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let active = app.active_tasks();
    let all_done = active.is_empty();
    let shutting_down = app.engine.is_shutting_down();

    let header = if all_done {
        "All tasks finished — quit?"
    } else if shutting_down {
        "Interrupted — waiting for tasks"
    } else {
        "Tasks still running — quit?"
    };

    let bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
    let mut footer = vec![Span::raw("  ")];
    footer.extend(if all_done {
        vec![
            Span::styled("[q] Quit", bold(Color::Green)),
            Span::raw("   "),
            Span::styled("[Esc] Cancel", bold(Color::Green)),
        ]
    } else if shutting_down {
        // No way back: the tasks have their interrupt already.
        vec![
            Span::styled("[q] Kill now", bold(Color::Red)),
            Span::styled(" (can leave locks)", theme::dim()),
        ]
    } else {
        vec![
            Span::styled("[q] Cancel & quit", bold(Color::Yellow)),
            Span::raw("   "),
            Span::styled("[Esc] Stay", bold(Color::Green)),
        ]
    });

    let name_width = active
        .iter()
        .map(|t| t.module_name.chars().count())
        .max()
        .unwrap_or(0);
    let items = active
        .iter()
        .map(|task| {
            Line::from(vec![
                Span::raw(format!("  {} ", theme::status_icon(&task.status))),
                Span::styled(
                    format!("{:<name_width$} ", task.module_name),
                    Style::default().fg(Color::Cyan),
                ),
                Span::raw(task.command.clone()),
            ])
        })
        .collect();

    let title = if all_done {
        " Quit? ".to_string()
    } else if shutting_down {
        format!(" Quitting — {} task(s) remaining ", active.len())
    } else {
        format!(" Quit? — {} task(s) running ", active.len())
    };

    ConfirmDialog {
        title,
        border: theme::overlay_border_warn(),
        header: header.into(),
        items,
        warnings: Vec::new(),
        details: Vec::new(),
        footer: Line::from(footer),
    }
    .render(f, area);
}

/// Whether the explorer list says how many resources match: when a filter is on
/// and there is height to spare for it.
fn shows_match_counter(explorer: &crate::app::StateExplorer, height: u16) -> bool {
    !explorer.filter.is_empty() && height >= 15
}

/// Rows of the explorer list in a window `height` high. Everything around the
/// list is accounted for, so the cursor row and the "more" markers never push
/// the key hints out: 2 border + 1 blank top + 2 markers + 1 blank before the
/// hints + 1 hints, and 2 for the match counter.
fn explorer_list_rows(explorer: &crate::app::StateExplorer, height: u16) -> usize {
    let reserved = if shows_match_counter(explorer, height) {
        9
    } else {
        7
    };
    height.saturating_sub(reserved).max(1) as usize
}

/// JSON lines of the resource detail in a window `height` high. Reserved: 2
/// border + 1 blank + 1 address + 1 separator + 2 markers + 1 blank + 1 hint.
fn detail_rows(height: u16) -> usize {
    height.saturating_sub(9).max(1) as usize
}

/// How far `PgUp` / `PgDn` move in the state explorer: the rows on screen, by
/// the same count the draw pass uses, so that no row is passed over unseen.
fn explorer_page(app: &App) -> i32 {
    let height = app.viewport.explorer;
    app.state_explorer.as_ref().map_or(1, |explorer| {
        if explorer.detail_view.is_some() {
            detail_rows(height) as i32
        } else {
            explorer_list_rows(explorer, height) as i32
        }
    })
}

fn render_state_explorer(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    explorer: &crate::app::StateExplorer,
    spinner: &str,
) {
    // If the user has drilled into a resource, show that view instead.
    if let Some(detail) = &explorer.detail_view {
        render_resource_detail(f, area, &explorer.module_name, detail);
        return;
    }

    use crate::state::StateContent;
    use ratatui::{
        layout::{Constraint, Layout},
        style::{Color, Modifier, Style},
        text::{Line, Span},
        widgets::Paragraph,
    };

    let show_counter = shows_match_counter(explorer, area.height);
    let max_resource_rows = explorer_list_rows(explorer, area.height);
    // Inner width of the bordered block — `theme::cursor_row` pads to this so the
    // selected row's bar spans the popup instead of stopping at the text.
    let inner_width = area.width.saturating_sub(2);

    let mut lines: Vec<Line> = vec![Line::from("")];

    match &explorer.content {
        StateContent::Loading => {
            lines.push(Line::from(Span::styled(
                format!("  {spinner} Loading state…"),
                theme::dim(),
            )));
        }
        StateContent::Error(msg) => {
            lines.push(Line::from(Span::styled(
                "  Failed to load state",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
            // The binary's stderr: several lines, coloured.
            lines.extend(msg.lines().map(|line| {
                let text = crate::util::strip_ansi(line);
                Line::styled(format!("  {text}"), theme::dim())
            }));
        }
        StateContent::NotInitialized => {
            lines.push(Line::from(Span::styled(
                "  Not initialized",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                "  Run `i` to initialize this module.",
                theme::dim(),
            )));
        }
        StateContent::NoState => {
            lines.push(Line::from(Span::styled(
                "  No state",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                "  Module is initialized but has no resources in state.",
                theme::dim(),
            )));
        }
        StateContent::Resources(resources) => {
            use crate::app::ExplorerRow;
            let filter_lower = explorer.filter.to_lowercase();
            let rows = explorer.rows();

            let total = resources.len();
            let visible_count = rows.len();
            // The "N / M" counter counts resource rows only (headers excluded).
            let visible_resource_count = rows
                .iter()
                .filter(|r| matches!(r, ExplorerRow::Resource { .. }))
                .count();

            if rows.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("  No resources match \"{}\"", explorer.filter),
                    theme::dim(),
                )));
            } else {
                // Scroll window: keep selected visible at bottom of window.
                let scroll_start = explorer
                    .selected
                    .saturating_sub(max_resource_rows.saturating_sub(1))
                    .min(visible_count.saturating_sub(max_resource_rows));

                if scroll_start > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("  ↑ {} more above", scroll_start),
                        theme::dim(),
                    )));
                }

                for (vi, row) in rows
                    .iter()
                    .enumerate()
                    .skip(scroll_start)
                    .take(max_resource_rows)
                {
                    let is_selected = vi == explorer.selected;
                    match row {
                        ExplorerRow::ModuleHeader { prefix, count } => {
                            let marked = explorer.module_select.contains(prefix);
                            let (marker, marker_style) = if marked {
                                (" ● ", theme::multi_select_marker())
                            } else {
                                ("   ", theme::title())
                            };
                            let line = Line::from(vec![
                                Span::styled(marker.to_string(), marker_style),
                                Span::styled(format!("▸ {} ({})", prefix, count), theme::title()),
                            ]);
                            lines.push(if is_selected {
                                theme::cursor_row(line, inner_width)
                            } else {
                                line
                            });
                        }
                        ExplorerRow::Resource { res_idx, indent } => {
                            let resource = &resources[*res_idx];
                            let indent_str = if *indent { "  " } else { "" };
                            let is_multi = explorer.multi_select.contains(res_idx);
                            let covered = !is_multi
                                && explorer
                                    .module_select
                                    .iter()
                                    .any(|p| crate::state::is_covered_by(&resource.address, p));
                            // Build the row once, then let `cursor_row` highlight
                            // it: the marker, the filter match and the taint tag
                            // keep their colours on the selected row.
                            let (marker, marker_style) = if is_multi {
                                (" ● ", theme::multi_select_marker())
                            } else if covered {
                                (" ● ", theme::covered_marker())
                            } else {
                                ("   ", Style::default())
                            };
                            let addr = format!("{}{}", indent_str, resource.address);
                            let mut spans = vec![Span::styled(marker.to_string(), marker_style)];
                            if explorer.filter.is_empty() {
                                spans.push(Span::raw(addr));
                            } else {
                                spans.extend(highlight_filter_match(addr, &filter_lower).spans);
                            }
                            if resource.is_tainted() {
                                spans.push(Span::styled(
                                    " [tainted]".to_string(),
                                    Style::default().fg(Color::Red),
                                ));
                            }
                            let line = Line::from(spans);
                            lines.push(if is_selected {
                                theme::cursor_row(line, inner_width)
                            } else {
                                line
                            });
                        }
                    }
                }

                let shown_end = scroll_start + max_resource_rows;
                if shown_end < visible_count {
                    lines.push(Line::from(Span::styled(
                        format!("  ↓ {} more below", visible_count - shown_end),
                        theme::dim(),
                    )));
                }
            }

            if show_counter {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("  {} / {} resources", visible_resource_count, total),
                    theme::dim(),
                )));
            }
        }
    }

    // Filter bar (always present for resources; shows hint or active input).
    let filter_line = if explorer.filter_active {
        Line::from(vec![
            Span::styled(
                "  /",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                widgets::path_tail(&explorer.filter, inner_width.saturating_sub(4) as usize),
                Style::default().fg(Color::White),
            ),
            Span::styled("█", Style::default().fg(Color::Cyan)),
        ])
    } else if !explorer.filter.is_empty() {
        // 19 = the slash and the shorter hint.
        let room = inner_width.saturating_sub(19) as usize;
        let mut line = Line::from(vec![
            Span::styled("  /", theme::dim()),
            Span::styled(
                widgets::path_tail(&explorer.filter, room),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]);
        let hints = ["  (Esc to clear)  [?] Help", "  (Esc to clear)"];
        let hint = keybar::first_fit(&hints, line.width(), inner_width as usize);
        line.push_span(Span::styled(hint, theme::dim()));
        line
    } else {
        bracket_hints(
            &[
                (11, "[j/k] Nav"),
                (3, "[Space] Select"),
                (8, "[t] Taint"),
                (9, "[D] Rm state"),
                (2, "[p] Plan"),
                (6, "[a] Apply"),
                (7, "[d] Destroy"),
                (4, "[Enter] Inspect"),
                (5, "[/] Filter"),
                (10, "[r] Refresh"),
                (0, "[Esc] Close"),
                (1, "[?] Help"),
            ],
            2,
            inner_width,
        )
    };

    // Title: show resource count and selection count.
    let title_suffix = if let StateContent::Resources(r) = &explorer.content {
        let n = r.len();
        let sel = explorer.multi_select.len() + explorer.module_select.len();
        if sel > 0 {
            format!(
                " — {} resource{} ({} selected)",
                n,
                if n == 1 { "" } else { "s" },
                sel
            )
        } else {
            format!(" — {} resource{}", n, if n == 1 { "" } else { "s" })
        }
    } else {
        String::new()
    };

    let border_style = if explorer.filter_active {
        theme::overlay_border_accent()
    } else {
        theme::overlay_border_explorer()
    };

    let block = widgets::panel(border_style)
        .title(format!(" State: {}{} ", explorer.module_name, title_suffix));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [body, _, bar] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(lines), body);
    f.render_widget(filter_line, bar);
}

/// The `[key] Label` hints that fit into a row `width` wide, after its indent.
fn bracket_hints(
    hints: &[(u8, &'static str)],
    gap: usize,
    width: u16,
) -> ratatui::text::Line<'static> {
    let room = (width as usize).saturating_sub(2);
    let kept = keybar::fit(hints, gap, room, |h| h.chars().count());
    let text = format!("  {}", kept.join(&" ".repeat(gap)));
    ratatui::text::Line::styled(text, theme::dim())
}

fn render_resource_detail(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    module_name: &str,
    detail: &crate::app::ResourceDetail,
) {
    use ratatui::{
        layout::Alignment,
        style::{Color, Modifier, Style},
        text::{Line, Span},
        widgets::Paragraph,
    };

    let max_body_rows = detail_rows(area.height);
    // Separator fills the inner width (area minus 2 for borders, minus 2 for padding).
    let sep_width = (area.width as usize).saturating_sub(4);

    let total_lines = detail.lines.len();
    let scroll = detail.scroll.min(total_lines.saturating_sub(1));

    let mut lines: Vec<Line> = Vec::new();

    // Address header, with the mask state beside it whenever there is
    // anything sensitive, so a revealed view is never mistaken for a masked one.
    lines.push(Line::from(""));
    let mut header = vec![
        Span::raw("  "),
        Span::styled(
            detail.address.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if detail.revealed {
        header.push(Span::raw("   "));
        header.push(Span::styled(
            "SENSITIVE VALUES SHOWN",
            Style::default().fg(theme::ERR).add_modifier(Modifier::BOLD),
        ));
    } else if detail.sensitive_count > 0 {
        header.push(Span::raw("   "));
        header.push(Span::styled(
            format!("{} sensitive hidden", detail.sensitive_count),
            theme::dim(),
        ));
    }
    lines.push(Line::from(header));
    // Separator spanning the full inner width.
    lines.push(Line::from(Span::styled(
        "  ".to_string() + &"─".repeat(sep_width),
        theme::dim(),
    )));

    // Scroll-up indicator.
    if scroll > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ↑ {} lines above", scroll),
            theme::dim(),
        )));
    }

    // JSON body lines.
    for raw_line in detail.lines.iter().skip(scroll).take(max_body_rows) {
        lines.push(style_json_line(raw_line));
    }

    // Scroll-down indicator.
    let shown_end = scroll + max_body_rows;
    if shown_end < total_lines {
        lines.push(Line::from(Span::styled(
            format!("  ↓ {} lines below", total_lines - shown_end),
            theme::dim(),
        )));
    }

    // Footer hint.
    lines.push(Line::from(""));
    let mut hints = vec![
        (3, "[j/k] Scroll"),
        (0, "[Esc] Back to list"),
        (1, "[?] Help"),
    ];
    if detail.sensitive_count > 0 {
        let reveal = if detail.revealed {
            "[v] Hide sensitive"
        } else {
            "[v] Show sensitive"
        };
        hints.insert(1, (2, reveal));
    }
    lines.push(bracket_hints(&hints, 3, area.width.saturating_sub(2)));

    let border = if detail.revealed {
        theme::overlay_border_danger()
    } else {
        theme::overlay_border_explorer()
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(widgets::panel(border).title(format!(" State: {} ", module_name)))
            .alignment(Alignment::Left),
        area,
    );
}

/// Syntax-highlight a single line from `serde_json::to_string_pretty` output.
fn style_json_line(line: &str) -> ratatui::text::Line<'static> {
    use ratatui::{
        style::{Color, Style},
        text::{Line, Span},
    };

    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let indent = line[..indent_len].to_string();
    let trimmed_no_comma = trimmed.trim_end_matches(',');
    let trailing_comma = if trimmed.ends_with(',') { "," } else { "" };

    // Pure structure tokens.
    if matches!(trimmed_no_comma, "{" | "}" | "[" | "]") {
        return Line::from(Span::styled(
            line.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }

    // Key-value line: `"key": value`.
    if trimmed.starts_with('"') {
        if let Some(key_end) = json_string_end(trimmed, 0) {
            let after_key = trimmed[key_end..].trim_start();
            if let Some(rest) = after_key.strip_prefix(':') {
                let key = trimmed[..key_end].to_string();
                let value_raw = rest.trim_start();
                let value_body = value_raw.trim_end_matches(',');
                let value_comma = if value_raw.ends_with(',') { "," } else { "" };
                return Line::from(vec![
                    Span::raw(indent),
                    Span::styled(key, Style::default().fg(Color::Yellow)),
                    Span::raw(": ".to_string()),
                    json_value_span(value_body),
                    Span::raw(value_comma.to_string()),
                ]);
            }
        }
    }

    // Bare value (inside an array).
    Line::from(vec![
        Span::raw(indent),
        json_value_span(trimmed_no_comma),
        Span::raw(trailing_comma.to_string()),
    ])
}

/// Return a styled `Span` for a JSON value token.
fn json_value_span(v: &str) -> ratatui::text::Span<'static> {
    use ratatui::{
        style::{Color, Style},
        text::Span,
    };
    match v {
        "true" | "false" => Span::styled(v.to_string(), Style::default().fg(Color::Magenta)),
        "null" => Span::styled(v.to_string(), Style::default().fg(Color::DarkGray)),
        "{" | "[" | "}" | "]" => Span::styled(v.to_string(), Style::default().fg(Color::DarkGray)),
        // The mask placeholder reads as a marker, not as a string value.
        _ if v.strip_prefix('"').and_then(|v| v.strip_suffix('"'))
            == Some(crate::state::SENSITIVE_PLACEHOLDER) =>
        {
            Span::styled(
                v.to_string(),
                theme::dim().add_modifier(ratatui::style::Modifier::ITALIC),
            )
        }
        _ if v.starts_with('"') => Span::styled(v.to_string(), Style::default().fg(Color::Green)),
        _ => Span::styled(v.to_string(), Style::default().fg(Color::Cyan)),
    }
}

/// Find the byte index just past the closing `"` of a JSON string in `s`
/// starting at `start` (which must point at the opening `"`).
/// Returns `None` if the string is not well-formed.
fn json_string_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
            } // escaped character — skip both bytes
            b'"' => {
                return Some(i + 1);
            }
            _ => {
                i += 1;
            }
        }
    }
    None
}

fn render_plan_queued_notice(f: &mut ratatui::Frame, area: ratatui::layout::Rect) {
    use ratatui::{
        layout::Alignment,
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::{Clear, Paragraph},
    };

    let lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(Span::styled(
            "  Targeted plan queued.",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "  Its output is on the Run screen.",
            theme::dim(),
        )),
        Line::from(""),
        Line::from(Span::styled("  [any key] Dismiss", theme::dim())),
    ];

    let height = (lines.len() + 2) as u16;
    let width = 46u16.min(area.width);
    let popup = layout::popup_rect(width, height, area);

    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines)
            .block(widgets::panel(theme::overlay_border_success()).title(" Plan Queued "))
            .alignment(Alignment::Left),
        popup,
    );
}

fn render_op_confirm(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    kind: ExplorerOpKind,
    explorer: &crate::app::StateExplorer,
) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Line,
    };

    // A module address stands for everything under it, so count that, not the
    // one address.
    let targets: Vec<(&String, Option<usize>)> = explorer
        .op_targets
        .iter()
        .map(|addr| (addr, explorer.module_coverage(addr)))
        .collect();
    let plural = |n: usize| if n == 1 { "resource" } else { "resources" };
    let n: usize = targets
        .iter()
        .map(|(_, covered)| covered.unwrap_or(1))
        .sum();
    let items = targets
        .iter()
        .map(|(addr, covered)| {
            let scope = covered.map_or(String::new(), |c| {
                format!(" (whole module, {c} {})", plural(c))
            });
            Line::styled(
                format!("    • {addr}{scope}"),
                Style::default().fg(Color::Yellow),
            )
        })
        .collect();

    let warning = match kind {
        ExplorerOpKind::TargetedDestroy => Some("  ⚠  This will DESTROY real infrastructure."),
        ExplorerOpKind::TargetedApply => {
            Some("  ⚠  This will APPLY changes to real infrastructure.")
        }
        ExplorerOpKind::Taint | ExplorerOpKind::StateRm => None,
    };
    let warn = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);

    ConfirmDialog {
        title: kind.confirm_title().to_string(),
        border: theme::overlay_border_danger(),
        header: format!("{} {n} {}:", kind.confirm_verb(), plural(n)).into(),
        items,
        warnings: warning.map(|w| Line::styled(w, warn)).into_iter().collect(),
        details: Vec::new(),
        footer: confirm_footer("[y] Confirm", Color::Red, "[any] Cancel"),
    }
    .render(f, area);
}

/// The box over the explorer while an operation runs. `waiting`: its task has
/// not started, because another one has to end first.
fn render_op_progress(
    f: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    pt: &PendingOp,
    waiting: bool,
) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let state = if pt.stopped {
        "Stopping after this one"
    } else if waiting {
        "Waiting for another task"
    } else {
        "Running"
    };
    let left = if pt.stopped { "not done" } else { "to go" };
    let mut header = vec![state.to_string()];
    header.extend(op_counts(&pt.done, pt.queue.len(), left));

    let running = Line::from(vec![
        Span::styled("  ⋯ ", Style::default().fg(Color::Yellow)),
        Span::raw(pt.running.1.clone()),
    ]);
    let queued = pt.queue.iter().map(|addr| {
        if pt.stopped {
            op_row(addr, &OpOutcome::NotDone, area)
        } else {
            vec![Line::styled(format!("  · {addr}"), theme::dim())]
        }
    });
    let (failed, done): (Vec<_>, Vec<_>) = pt
        .done
        .iter()
        .partition(|(_, outcome)| *outcome != OpOutcome::Done);
    let finished = |entries: Vec<&(String, OpOutcome)>| {
        let rows = entries.into_iter();
        rows.map(|(addr, outcome)| op_row(addr, outcome, area))
            .collect::<Vec<_>>()
    };
    let mut rows = vec![vec![running]];
    rows.extend(finished(failed));
    rows.extend(queued);
    rows.extend(finished(done));

    let mut keys = Vec::new();
    let stoppable = waiting || !pt.queue.is_empty() || !pt.done.is_empty();
    if pt.kind.is_sequential() && !pt.stopped && stoppable {
        keys.push("[C] Stop");
    }
    if pt.can_leave() {
        keys.extend(["[Tab] Watch", "[Esc] Leave"]);
    }
    let bold = Style::default().add_modifier(Modifier::BOLD);

    ConfirmDialog {
        title: pt.kind.progress_title().to_string(),
        border: theme::overlay_border_warn(),
        header: header.join(" · ").into(),
        items: cap_op_rows(rows, area),
        warnings: Vec::new(),
        details: Vec::new(),
        footer: Line::styled(format!("  {}", keys.join("  ")), bold),
    }
    .render(f, area);
}

/// `1 failed, 2 done, 3 to go`, without the parts that are none.
fn op_counts(done: &[(String, OpOutcome)], left: usize, left_label: &str) -> Option<String> {
    let count = |matches: fn(&OpOutcome) -> bool| done.iter().filter(|(_, o)| matches(o)).count();
    let parts = [
        (count(|o| matches!(o, OpOutcome::Failed(_))), "failed"),
        (count(|o| *o == OpOutcome::Done), "done"),
        (left + count(|o| *o == OpOutcome::NotDone), left_label),
    ];
    let parts = parts.iter().filter(|(n, _)| *n > 0);
    let text = parts
        .map(|(n, label)| format!("{n} {label}"))
        .collect::<Vec<_>>()
        .join(", ");
    (!text.is_empty()).then_some(text)
}

fn render_op_result(f: &mut ratatui::Frame, area: ratatui::layout::Rect, result: &OpResult) {
    use ratatui::text::Line;

    let all_ok = result.entries.iter().all(|(_, o)| *o == OpOutcome::Done);
    let header = if result.entries.len() == 1 {
        String::new()
    } else {
        op_counts(&result.entries, 0, "not done").unwrap_or_default()
    };

    // What went well goes last: the box may not have room for everything.
    let mut entries: Vec<_> = result.entries.iter().collect();
    entries.sort_by_key(|(_, outcome)| match outcome {
        OpOutcome::Failed(_) => 0,
        OpOutcome::NotDone => 1,
        OpOutcome::Done => 2,
    });
    let rows = entries
        .into_iter()
        .map(|(addr, outcome)| op_row(addr, outcome, area))
        .collect();

    ConfirmDialog {
        title: result.kind.result_title(all_ok).to_string(),
        border: if all_ok {
            theme::overlay_border_success()
        } else {
            theme::overlay_border_danger()
        },
        header: header.into(),
        items: cap_op_rows(rows, area),
        warnings: Vec::new(),
        details: Vec::new(),
        footer: Line::styled("  [any key] Dismiss", theme::dim()),
    }
    .render(f, area);
}

/// How an operation went for one address, with the reason if it failed.
fn op_row(
    addr: &str,
    outcome: &OpOutcome,
    area: ratatui::layout::Rect,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let (icon, color, reason) = match outcome {
        OpOutcome::Done => ("✓", Color::Green, None),
        OpOutcome::Failed(reason) => ("✗", Color::Red, reason.as_deref()),
        OpOutcome::NotDone => ("–", Color::Yellow, None),
    };
    let icon_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let mut lines = vec![Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("{icon} "), icon_style),
        Span::raw(addr.to_string()),
        Span::raw(if *outcome == OpOutcome::NotDone {
            " (not done)"
        } else {
            ""
        }),
    ])];
    // The popup's margin and borders, the indent, and a column to spare.
    let width = area.width.saturating_sub(4 + 4 + 1) as usize;
    let reason = reason.map(|r| wrap_cells(r, width)).unwrap_or_default();
    // Enough for what a backend answers, and one error can't fill the box.
    let reason = reason.into_iter().take(3);
    lines.extend(reason.map(|row| Line::styled(format!("    {row}"), Style::default().fg(color))));
    lines
}

/// As many of `rows` as a `ConfirmDialog` with no warnings has room for, and
/// how many are missing: `cap_lines` for addresses that take several lines.
fn cap_op_rows(
    rows: Vec<Vec<ratatui::text::Line<'static>>>,
    area: ratatui::layout::Rect,
) -> Vec<ratatui::text::Line<'static>> {
    let room = ConfirmDialog::room(area, 0);
    if rows.iter().map(Vec::len).sum::<usize>() <= room {
        return rows.concat();
    }
    let total = rows.len();
    let mut lines = Vec::new();
    let mut shown = 0;
    for mut row in rows {
        // The last line is for the count.
        let left = room.saturating_sub(1 + lines.len());
        if shown == 0 {
            row.truncate(left);
        } else if row.len() > left {
            break;
        }
        lines.extend(row);
        shown += 1;
    }
    lines.push(ratatui::text::Line::styled(
        format!("    … and {} more", total - shown),
        theme::multi_select_marker(),
    ));
    lines
}

/// Break `text` into rows of at most `width` cells.
fn wrap_cells(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let cells = output::cell_width(ch, used);
        if used + cells > width && used > 0 {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push(ch);
        used += cells;
    }
    rows.push(row);
    rows
}

/// Render an address line with the filter match portion highlighted in bold yellow.
/// `text` includes the leading "  " padding; `filter_lower` is already lowercased.
fn highlight_filter_match(text: String, filter_lower: &str) -> ratatui::text::Line<'static> {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
    };

    let text_lower = text.to_lowercase();
    if let Some(pos) = text_lower.find(filter_lower) {
        let end = pos + filter_lower.len();
        // pos/end are byte offsets from the lowercased string; valid for ASCII
        // filter strings (the common case). Fall back to plain for non-ASCII.
        if text.is_char_boundary(pos) && text.is_char_boundary(end) {
            return Line::from(vec![
                Span::raw(text[..pos].to_string()),
                Span::styled(
                    text[pos..end].to_string(),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(text[end..].to_string()),
            ]);
        }
    }
    Line::from(Span::raw(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{OutputSelection, RunSession, SelPos, SessionModule};
    use crate::config::Config;
    use crate::module::{Module, ModuleKind};
    use crate::task::Origin;
    use crate::task::{Task, TaskStatus};
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;
    use std::time::Instant;

    /// Sizes spanning every width/height tier plus the two responsiveness-pass
    /// checkpoints (45×12, 40×10) and the mockup targets (120×35, 80×24).
    const SIZES: &[(u16, u16)] = &[(120, 35), (80, 24), (60, 18), (45, 12), (40, 10)];

    fn demo_app(n: usize) -> App {
        let root = PathBuf::from("/tmp/rug-ui-test");
        let modules: Vec<Module> = (0..n)
            .map(|i| Module {
                path: root.join(format!("mod{i}")),
                display_name: format!("infra/network/mod{i}"),
                kind: ModuleKind::Root,
            })
            .collect();
        let config = Config {
            binary: "terraform".to_string(),
            parallelism: 2,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        App::new(config, root, modules)
    }

    fn make_session(app: &mut App) {
        let mods: Vec<SessionModule> = app
            .modules
            .iter()
            .enumerate()
            .map(|(i, m)| SessionModule {
                module_idx: i,
                path: m.path.clone(),
                name: m.display_name.clone(),
                guest: false,
            })
            .collect();
        app.session = Some(RunSession::new(mods));
        app.screen = Screen::Run;
    }

    /// `n` output lines of `len` chars each; the LAST line ends with `marker`
    /// (padded with `a` to `len` total) so tail-visibility assertions have a
    /// unique needle regardless of wrap/scroll math.
    fn make_output_lines(n: usize, len: usize, marker: &str) -> Vec<String> {
        (0..n)
            .map(|i| {
                if i + 1 == n {
                    let pad = len.saturating_sub(marker.len());
                    format!("{}{}", "a".repeat(pad), marker)
                } else {
                    "b".repeat(len)
                }
            })
            .collect()
    }

    /// Attach `lines` as a running task's output for the session's (single)
    /// module, and record it as that module's latest/display task.
    fn attach_output(app: &mut App, lines: Vec<String>) {
        let path = app.modules[0].path.clone();
        let id = app.engine.tasks.len();
        app.engine.tasks.push(Task {
            id,
            module_path: path.clone(),
            module_name: "mod0".to_string(),
            command: "apply".to_string(),
            status: TaskStatus::Running,
            output_lines: lines,
            started_at: Some(Instant::now()),
            finished_at: None,
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
        app.session.as_mut().unwrap().first_task.insert(path, id);
    }

    fn draw_at(app: &mut App, w: u16, h: u16) {
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
    }

    /// Draw and return the back buffer, for tests that inspect cell styling
    /// (e.g. the selection's REVERSED overlay) rather than just symbols.
    fn draw_buffer(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        term.backend().buffer().clone()
    }

    /// A left-button mouse event at `(column, row)`, no modifiers.
    fn left_mouse(kind: MouseEventKind, column: u16, row: u16) -> event::MouseEvent {
        event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Render and flatten the back buffer to a per-row string for substring
    /// assertions (mockup-fidelity checks).
    fn render_to_string(app: &mut App, w: u16, h: u16) -> String {
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buffer = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn select_mockup_fidelity() {
        let mut app = demo_app(6);
        for &(w, h) in &[(120u16, 30u16), (80, 24)] {
            let s = render_to_string(&mut app, w, h);
            // Header content: app title + binary/module count line.
            assert!(s.contains("rug"), "select header missing title at {w}×{h}");
            assert!(
                s.contains("terraform · 6 modules"),
                "select header missing binary/count at {w}×{h}"
            );
            // A module row is present.
            assert!(
                s.contains("infra/network/mod0"),
                "select missing module row at {w}×{h}"
            );
            // Keybar present.
            assert!(
                s.contains("j/k") && s.contains("move"),
                "select keybar missing at {w}×{h}"
            );
        }
    }

    #[test]
    fn run_mockup_fidelity() {
        let mut app = demo_app(6);
        make_session(&mut app);
        for &(w, h) in &[(120u16, 30u16), (80, 24)] {
            let s = render_to_string(&mut app, w, h);
            // Header content.
            assert!(
                s.contains("Run") && s.contains("6 modules"),
                "run header missing at {w}×{h}"
            );
            // Column header (STATUS shows at every width tier ≥ W4).
            assert!(s.contains("STATUS"), "run col header missing at {w}×{h}");
            // Board row shape: cursor bar + name + idle status glyph.
            assert!(
                s.contains(theme::CURSOR_BAR),
                "run cursor bar missing at {w}×{h}"
            );
            assert!(
                s.contains("infra/network/mod0"),
                "run board row missing at {w}×{h}"
            );
            // Keybar present.
            assert!(s.contains("plan"), "run keybar missing at {w}×{h}");
        }
    }

    /// The row says what waits behind the running task, at every size, and the
    /// columns after it stay aligned. The cancel dialog lists both.
    #[cfg(unix)]
    #[tokio::test]
    async fn board_shows_what_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = demo_app(2);
        for (module, name) in app.modules.iter_mut().zip(["a", "b"]) {
            module.path = dir.path().join(name);
            std::fs::create_dir(&module.path).unwrap();
        }
        app.engine = crate::engine::TaskEngine::new("sleep".to_string(), 2);
        make_session(&mut app);
        let ids = app.enqueue_command("5", vec![], &[0, 1], Origin::User);
        app.record_session_tasks(&ids);
        let ids = app.enqueue_command("plan", vec![], &[0], Origin::Ctl);
        app.record_ctl_tasks(&ids);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            let row = |name: &str| s.lines().find(|l| l.contains(name)).unwrap().to_string();
            let (busy, other) = (row("mod0"), row("mod1"));
            assert_eq!(busy.contains("5 +plan·ctl"), w >= 80, "{w}×{h}: {busy}");
            assert!(busy.contains('+') && !other.contains('+'), "{w}×{h}");
            let status = |l: &str| l.chars().position(|c| c == '○');
            assert_eq!(status(&busy), status(&other), "{w}×{h}");
        }
        app.request_cancel_run_scope(&[0]);
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("Cancel 2 tasks") && s.contains("plan  queued"));
        app.cancel_staged_tasks();
    }

    /// An earlier failure is on the row at every size and counts as failed, and
    /// the pane's title says how to turn to its output and back.
    #[test]
    fn board_shows_an_earlier_failure() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec!["boom".to_string()]);
        attach_output(&mut app, vec!["planned".to_string()]);
        for (task, command) in app.engine.tasks.iter_mut().zip(["destroy", "plan"]) {
            task.command = command.to_string();
        }
        app.engine.tasks[0].status = TaskStatus::Failed;
        let path = app.modules[0].path.clone();
        app.session.as_mut().unwrap().first_task.insert(path, 0);

        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("✗destroy") && s.contains("✗1"), "{w}×{h}");
        }
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("e failed destroy") && s.contains("planned"));
        app.run_toggle_failed_output();
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("e back to plan") && s.contains("boom"));
        app.session.as_mut().unwrap().fullscreen = true;
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("· destroy · e back to plan"));
    }

    /// A targeted task's `·T{n}` chip is drawn on the board row both while the
    /// task is Running and after it finishes (Success).
    #[test]
    fn board_shows_target_chip_running_and_finished() {
        for status in [TaskStatus::Running, TaskStatus::Success] {
            let mut app = demo_app(1);
            make_session(&mut app);
            let path = app.modules[0].path.clone();
            let terminal = status.is_terminal();
            app.engine.tasks.push(Task {
                id: 0,
                module_path: path.clone(),
                module_name: "mod0".to_string(),
                command: "apply".to_string(),
                status,
                output_lines: Vec::new(),
                started_at: Some(Instant::now()),
                finished_at: terminal.then(Instant::now),
                plan_output: None,
                targets: vec!["null_resource.a".to_string(), "null_resource.b".to_string()],
                apply_plan: None,
                resource_counts: None,
                cancel_handle: None,
                origin: Origin::User,
            });
            app.session.as_mut().unwrap().first_task.insert(path, 0);

            let s = render_to_string(&mut app, 120, 30);
            assert!(s.contains("apply"), "command missing (terminal={terminal})");
            assert!(
                s.contains("·T2"),
                "target chip missing (terminal={terminal})"
            );
        }
    }

    /// Build a session whose modules have clearly different name lengths and
    /// tasks in different states, for the column-alignment tests below.
    /// Module 0 ("db") has a finished, targeted task; module 1
    /// ("networking-long-name") has a failed one; module 2 ("queue") has no
    /// task at all, exercising the idle "—"/blank padding.
    fn demo_app_with_varied_modules() -> App {
        let root = PathBuf::from("/tmp/rug-ui-test-align");
        let names = ["db", "networking-long-name", "queue"];
        let modules: Vec<Module> = names
            .iter()
            .enumerate()
            .map(|(i, n)| Module {
                path: root.join(format!("mod{i}")),
                display_name: n.to_string(),
                kind: ModuleKind::Root,
            })
            .collect();
        let config = Config {
            binary: "terraform".to_string(),
            parallelism: 2,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        let mut app = App::new(config, root, modules);
        make_session(&mut app);

        let path0 = app.modules[0].path.clone();
        app.engine.tasks.push(Task {
            id: 0,
            module_path: path0.clone(),
            module_name: "db".to_string(),
            command: "apply".to_string(),
            status: TaskStatus::Success,
            output_lines: Vec::new(),
            started_at: Some(Instant::now()),
            finished_at: Some(Instant::now()),
            plan_output: None,
            targets: vec!["null_resource.a".to_string(), "null_resource.b".to_string()],
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
        app.session.as_mut().unwrap().first_task.insert(path0, 0);

        let path1 = app.modules[1].path.clone();
        app.engine.tasks.push(Task {
            id: 1,
            module_path: path1.clone(),
            module_name: "networking-long-name".to_string(),
            command: "plan".to_string(),
            status: TaskStatus::Failed,
            output_lines: Vec::new(),
            started_at: Some(Instant::now()),
            finished_at: Some(Instant::now()),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
        app.session.as_mut().unwrap().first_task.insert(path1, 1);
        // Module 2 ("queue") intentionally has no task.

        app
    }

    /// Regression test for GH #3: the column header's titles must sit at
    /// exactly the x-offset where each row's own content for that column
    /// begins — on every row, regardless of module-name length or task
    /// state — at both W1 (command word shown) and W2 (icon-only status)
    /// widths.
    #[test]
    fn run_column_header_aligns_with_row_content() {
        let mut app = demo_app_with_varied_modules();

        for &(w, h) in &[(120u16, 30u16), (90u16, 30u16)] {
            let s = render_to_string(&mut app, w, h);
            let lines: Vec<&str> = s.lines().collect();
            let header = *lines
                .iter()
                .find(|l| l.contains("MODULE"))
                .unwrap_or_else(|| panic!("no column header at {w}x{h}"));
            assert!(
                header.starts_with("   "),
                "header should start with a 3-space prefix at {w}x{h}: {header:?}"
            );
            assert!(header.contains("COMMAND"), "missing COMMAND at {w}x{h}");
            assert!(header.contains("STATUS"), "missing STATUS at {w}x{h}");
            assert!(header.contains("TIME"), "missing TIME at {w}x{h}");

            let module_off = char_offset(header, "MODULE");
            let command_off = char_offset(header, "COMMAND");
            let status_off = char_offset(header, "STATUS");
            let time_off = char_offset(header, "TIME");

            let row_db = *lines
                .iter()
                .find(|l| l.contains("db") && l.contains("apply"))
                .unwrap_or_else(|| panic!("no db row at {w}x{h}"));
            let row_net = *lines
                .iter()
                .find(|l| l.contains("networking-long-name"))
                .unwrap_or_else(|| panic!("no networking row at {w}x{h}"));
            let row_queue = *lines
                .iter()
                .find(|l| l.contains("queue"))
                .unwrap_or_else(|| panic!("no queue row at {w}x{h}"));

            // MODULE: every row's name starts at the same x as the header.
            assert_eq!(
                char_offset(row_db, "db"),
                module_off,
                "MODULE x-offset mismatch (db row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_net, "networking-long-name"),
                module_off,
                "MODULE x-offset mismatch (networking row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_queue, "queue"),
                module_off,
                "MODULE x-offset mismatch (queue row) at {w}x{h}"
            );

            // COMMAND: shown at both W1 and W2. The idle row still pads out
            // to the column width, so its "—" lands at the same offset.
            assert_eq!(
                char_offset(row_db, "apply"),
                command_off,
                "COMMAND x-offset mismatch (db row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_net, "plan"),
                command_off,
                "COMMAND x-offset mismatch (networking row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_queue, "—"),
                command_off,
                "COMMAND x-offset mismatch (queue/idle row) at {w}x{h}"
            );

            // STATUS: the icon is drawn at every tier (only the word is
            // W1-only), so use the fixed Success/Failed glyphs to locate it.
            assert_eq!(
                char_offset(row_db, "✓"),
                status_off,
                "STATUS x-offset mismatch (db row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_net, "✗"),
                status_off,
                "STATUS x-offset mismatch (networking row) at {w}x{h}"
            );

            // TIME: both tasks finished instantly, so elapsed_str() is "0s".
            assert_eq!(
                char_offset(row_db, "0s"),
                time_off,
                "TIME x-offset mismatch (db row) at {w}x{h}"
            );
            assert_eq!(
                char_offset(row_net, "0s"),
                time_off,
                "TIME x-offset mismatch (networking row) at {w}x{h}"
            );
        }
    }

    /// Character (not byte) offset of `needle`'s first occurrence in `s` —
    /// rows can carry multi-byte glyphs (the cursor bar, status icons) before
    /// a column, so a raw `str::find` byte offset would misalign against the
    /// header's plain-ASCII prefix.
    fn char_offset(s: &str, needle: &str) -> usize {
        let byte_idx = s
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found in {s:?}"));
        s[..byte_idx].chars().count()
    }

    /// A module name longer than the tier's cap is truncated with a leading
    /// '…' so it still occupies exactly `name_w` cells — later columns must
    /// not shift because of an oversized name.
    #[test]
    fn run_board_truncates_long_module_name() {
        let root = PathBuf::from("/tmp/rug-ui-test-truncate");
        let long_name = format!("{}/data", "a".repeat(45)); // longer than every tier's name cap
        let modules = vec![Module {
            path: root.join("mod0"),
            display_name: long_name,
            kind: ModuleKind::Root,
        }];
        let config = Config {
            binary: "terraform".to_string(),
            parallelism: 2,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        let mut app = App::new(config, root, modules);
        make_session(&mut app);

        // W1 caps MODULE at 36 cells; a 50-char name must be truncated.
        let s = render_to_string(&mut app, 120, 30);
        let row = s
            .lines()
            .find(|l| l.contains('…'))
            .unwrap_or_else(|| panic!("expected a truncated module name row"));
        let name_field: String = row.chars().skip(3).take(36).collect();
        assert_eq!(name_field.chars().count(), 36);
        assert_eq!(name_field, format!("…{}/data", "a".repeat(30)));
    }

    #[test]
    fn hidden_marks_and_scope_stay_visible_at_every_size() {
        let mut app = demo_app(3);
        app.multi_select = vec![0, 1];
        app.filter = "mod1".into();
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("● infra/network/mod1"));
            assert!(s.contains("2 selected · 1 hidden"));
            assert!(s.contains("? help"));
        }
        app.enter_run();
        app.session.as_mut().unwrap().selected.push(0);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("1/2 selected"));
            assert!(s.contains("? help"));
            assert!(s.contains("esc back"));
            if h >= 15 {
                assert!(s.contains("p plan selected"));
            }
        }
    }

    #[test]
    fn compact_header_preserves_results_and_wide_names_keep_columns_aligned() {
        let mut app = demo_app_with_varied_modules();
        let compact = render_to_string(&mut app, 40, 10);
        let header = compact.lines().next().unwrap();
        assert!(header.contains("✗1") && header.contains("✓1"), "{header}");
        app.session.as_mut().unwrap().modules[0].name = "地域/データ".into();
        let screen = render_to_string(&mut app, 80, 24);
        // The flattened buffer includes a spacer cell after each wide glyph.
        let column = |label: &str| {
            screen
                .lines()
                .find_map(|line| line.split_once(label))
                .unwrap()
                .0
                .chars()
                .count()
        };
        assert_eq!(column("COMMAND"), column("apply"));
    }

    #[test]
    fn empty_discovery_and_empty_search_offer_different_recovery() {
        assert!(render_to_string(&mut demo_app(0), 40, 10).contains("rescan"));
        let mut app = demo_app(2);
        app.filter = "missing".into();
        assert!(render_to_string(&mut app, 40, 10).contains("clear filter"));
    }

    #[test]
    fn help_is_screen_aware() {
        // Select help mentions Select-only keys (filter/depth); Run help
        // mentions Run-only keys (subset/back) and not depth.
        let mut app = demo_app(3);
        app.modal = Some(Modal::Help(0));
        let select_help = render_to_string(&mut app, 120, 30);
        assert!(
            select_help.contains("filter"),
            "select help should list filter"
        );

        let mut app = demo_app(3);
        make_session(&mut app);
        app.modal = Some(Modal::Help(0));
        let run_help = render_to_string(&mut app, 120, 30);
        assert!(run_help.contains("back"), "run help should list esc back");
    }

    #[test]
    fn select_renders_at_all_sizes() {
        let mut app = demo_app(6);
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    /// The header, cursor and keybar each have their own fill. Plain task
    /// output must still inherit the terminal background.
    #[test]
    fn screen_styling_stays_out_of_task_output() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec!["plain output".into()]);
        for (w, h) in [(80, 24), (120, 30)] {
            let buf = draw_buffer(&mut app, w, h);
            let top = app.viewport.output_top;
            assert_eq!(Some(buf[(0, 0)].bg), theme::badge().bg);
            assert_eq!(Some(buf[(w - 1, 0)].bg), theme::bar().bg);
            assert_eq!(buf[(w - 1, app.viewport.board_top)].bg, theme::CURSOR_BG);
            assert_eq!(Some(buf[(0, top - 1)].bg), theme::badge().bg);
            assert_eq!(buf[(0, top)].symbol(), "p");
            assert_eq!(buf[(0, top)].bg, ratatui::style::Color::Reset);
            assert_eq!(Some(buf[(0, h - 1)].bg), theme::bar().bg);
        }
    }

    /// The invariant checked is `lift_color(fg) == fg`: every fg on the bar must
    /// already be a lifted colour. That is stricter than `fg != bg` — it also
    /// rejects merely-dark foregrounds such as plain `Blue` — and it needs no
    /// hand-maintained list of styles, so any span later drawn on the bar by any
    /// producer is covered automatically.
    ///
    /// Reports every offending cell at once: the first one is usually the cursor
    /// bar glyph, which would otherwise mask the columns further right.
    fn assert_cursor_bar_is_lifted(buffer: &ratatui::buffer::Buffer, w: u16, h: u16, ctx: &str) {
        let mut bad: Vec<String> = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let cell = &buffer[(x, y)];
                if cell.bg != theme::CURSOR_BG || cell.symbol().trim().is_empty() {
                    continue;
                }
                if theme::lift_color(cell.fg) != cell.fg {
                    bad.push(format!(
                        "({x},{y}) {:?} fg {:?} should be {:?}",
                        cell.symbol(),
                        cell.fg,
                        theme::lift_color(cell.fg)
                    ));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "{ctx} at {w}x{h}: {} cell(s) on the cursor bar carry an unlifted fg:\n  {}",
            bad.len(),
            bad.join("\n  ")
        );
    }

    /// Give module 0 a finished task with every optional column populated, and
    /// modules 1/2 the two MUTED-styled statuses (queued, cancelled).
    fn attach_board_tasks(app: &mut App) {
        let counts = ResourceCounts {
            add: 2,
            change: 1,
            destroy: 1,
            import: 1,
            forget: 1, // COUNT_FORGET is DarkGray — invisible on the bar before the fix
            no_changes: false,
            outputs_only: false,
            has_summary: true,
            applied: false,
        };
        let statuses = [
            (TaskStatus::Success, Some(counts)),
            (TaskStatus::Pending, None),   // status_style() -> MUTED
            (TaskStatus::Cancelled, None), // status_style() -> MUTED
        ];
        for (i, (status, resource_counts)) in statuses.into_iter().enumerate() {
            let path = app.modules[i].path.clone();
            let id = app.engine.tasks.len();
            app.engine.tasks.push(Task {
                id,
                module_path: path.clone(),
                module_name: format!("mod{i}"),
                command: "apply".to_string(), // command_text()
                status,
                output_lines: Vec::new(),
                started_at: Some(Instant::now()), // drives elapsed_str() -> dim()
                finished_at: None,
                plan_output: None,
                targets: Vec::new(),
                apply_plan: None,
                resource_counts,
                cancel_handle: None,
                origin: Origin::User,
            });
            app.session.as_mut().unwrap().first_task.insert(path, id);
        }
    }

    #[test]
    fn run_board_cursor_row_stays_legible() {
        let mut app = demo_app(3);
        make_session(&mut app);
        attach_board_tasks(&mut app);

        // Walk the cursor over every row: each carries a different status, and
        // only the highlighted one is drawn on the bar.
        for cursor in 0..3 {
            app.session.as_mut().unwrap().cursor = cursor;
            for &(w, h) in SIZES {
                let buffer = draw_buffer(&mut app, w, h);
                assert_cursor_bar_is_lifted(&buffer, w, h, &format!("run board row {cursor}"));
            }
        }
    }

    /// A guest row and a `rug ctl` task say so on the board, legibly under
    /// the cursor too, and the header counts only what a lowercase key
    /// reaches.
    #[test]
    fn run_board_marks_guest_rows_and_ctl_tasks() {
        let mut app = demo_app(3);
        make_session(&mut app);
        attach_board_tasks(&mut app);
        app.session.as_mut().unwrap().modules[2].guest = true;
        app.engine.tasks[1].origin = crate::task::Origin::Ctl;
        app.session.as_mut().unwrap().cursor = 1;

        let screen = render_to_string(&mut app, 120, 30);
        let row = |name: &str| {
            let rows = screen.lines();
            rows.into_iter()
                .find(|l| l.contains(name))
                .unwrap()
                .to_string()
        };
        assert!(screen.lines().next().unwrap().contains("2 modules +1"));
        assert!(row("network/mod2").contains("+ infra/network/mod2"));
        assert!(row("network/mod1").contains("apply·ctl"));
        assert!(!row("network/mod0").contains("·ctl"));
        // The output's title names it too, at a width with no command column.
        let narrow = render_to_string(&mut app, 60, 18);
        assert!(narrow.contains("apply·ctl"));

        // Marked, a guest looks like any other marked row.
        app.session.as_mut().unwrap().selected = vec![2];
        let screen = render_to_string(&mut app, 120, 30);
        assert!(screen.contains("● infra/network/mod2"));

        app.session.as_mut().unwrap().selected.clear();
        for cursor in 0..3 {
            app.session.as_mut().unwrap().cursor = cursor;
            for &(w, h) in SIZES {
                let buffer = draw_buffer(&mut app, w, h);
                assert_cursor_bar_is_lifted(&buffer, w, h, &format!("guest board row {cursor}"));
            }
        }
    }

    #[test]
    fn select_cursor_row_stays_legible() {
        let mut app = demo_app(3);
        make_session(&mut app);
        attach_board_tasks(&mut app);
        app.screen = Screen::Select;

        for selected in 0..3 {
            app.selected_module = selected;
            for &(w, h) in SIZES {
                let buffer = draw_buffer(&mut app, w, h);
                assert_cursor_bar_is_lifted(&buffer, w, h, &format!("select row {selected}"));
            }
        }
    }

    #[test]
    fn run_board_and_output_render_at_all_sizes() {
        let mut app = demo_app(6);
        make_session(&mut app);
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    #[test]
    fn run_fullscreen_renders_at_all_sizes() {
        let mut app = demo_app(4);
        make_session(&mut app);
        if let Some(s) = app.session.as_mut() {
            s.fullscreen = true;
        }
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    #[test]
    fn help_modal_renders_one_and_two_column() {
        let mut app = demo_app(3);
        app.modal = Some(Modal::Help(0));
        // 120/80 → two-column; 60/45/40 → single-column. None may panic.
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    /// The help overlay is the only place that says why `rug ctl` can't reach
    /// this rug, so it has to fit at every size.
    #[test]
    fn help_shows_agent_control_status() {
        let mut app = demo_app(3);
        app.modal = Some(Modal::Help(0));
        for (status, shown) in [
            (ControlStatus::On, "rug ctl: on"),
            (ControlStatus::Off("why".into()), "rug ctl: off (why)"),
        ] {
            app.control_status = status;
            for &(w, h) in SIZES {
                let screen = render_to_string(&mut app, w, h);
                assert!(screen.contains(shown), "{shown} at {w}x{h}");
            }
        }
    }

    /// Every key of every view can be read in full at every size, scrolling if
    /// need be, and the overlay says when there is more and how to close it.
    #[test]
    fn every_help_line_can_be_reached_at_every_size() {
        let mut select = demo_app(3);
        select.modal = Some(Modal::Help(0));
        let mut run = demo_app(3);
        make_session(&mut run);
        run.modal = Some(Modal::Help(0));
        let mut explorer = demo_explorer_app();
        explorer.modal = Some(Modal::Help(0));
        for (mut app, entries) in [
            (select, SELECT_HELP),
            (run, RUN_HELP),
            (explorer, EXPLORER_HELP),
        ] {
            for &(w, h) in SIZES {
                app.modal = Some(Modal::Help(0));
                let first = render_to_string(&mut app, w, h);
                let scrolls = app.viewport.help_max > 0;
                assert_eq!(first.contains("any key to close"), !scrolls, "{w}×{h}");
                let mut seen = first;
                for _ in 0..app.viewport.help_max {
                    assert!(app.scroll_help(1));
                    let s = render_to_string(&mut app, w, h);
                    for needle in ["more", "j/k scroll", "esc close"] {
                        assert!(s.contains(needle), "{needle} at {w}×{h}\n{s}");
                    }
                    seen.push_str(&s);
                }
                for (key, text) in entries {
                    let shown = seen
                        .lines()
                        .any(|l| l.contains(key) && l.contains(&format!("  {text} ")));
                    // The longest text can end at the border.
                    let shown = shown || seen.contains(&format!("  {text}│"));
                    assert!(shown, "{key}: {text} at {w}×{h}\n{seen}");
                }
            }
        }
    }

    /// The end stops the scrolling, also when a resize moved it, and the wheel
    /// works. With everything on screen a key is left to close the overlay.
    #[test]
    fn help_scrolling_stops_at_its_ends() {
        let mut app = demo_app(3);
        app.modal = Some(Modal::Help(0));
        let scroll = |app: &App| match app.modal {
            Some(Modal::Help(scroll)) => scroll,
            _ => panic!("no help"),
        };
        draw_at(&mut app, 40, 10);
        let max = app.viewport.help_max;
        app.scroll_help(1000);
        assert_eq!(scroll(&app), max);
        draw_at(&mut app, 40, 15);
        app.scroll_help(-1);
        assert_eq!(scroll(&app), app.viewport.help_max - 1);
        handle_mouse(&mut app, left_mouse(MouseEventKind::ScrollUp, 5, 5));
        assert_eq!(scroll(&app), app.viewport.help_max - 2);
        draw_at(&mut app, 120, 35);
        assert!(!app.scroll_help(1));
    }

    /// However narrow the terminal and however much else is in the row, the
    /// hints for leaving and for help are there in full.
    #[test]
    fn hints_say_how_to_leave_at_every_width() {
        fn check(app: &mut App, needles: &[&str], view: &str) {
            for w in 40..=170 {
                let s = render_to_string(app, w, 15);
                for needle in needles {
                    assert!(s.contains(needle), "{view}: {needle} at {w}\n{s}");
                }
            }
        }
        let mut app = demo_app(3);
        check(&mut app, &["q quit", "? help"], "select");
        app.filter_active = true;
        app.filter = "x".repeat(200);
        check(&mut app, &["x▌", "esc clear"], "filter");

        let mut app = demo_app(3);
        make_session(&mut app);
        app.session.as_mut().unwrap().selected = vec![0, 1];
        check(&mut app, &["esc back", "p plan", "? help"], "run");
        // A header too full for its own hint leaves it to the keybar.
        request_apply(&mut app);
        check(&mut app, &["· o", "esc back", "p plan", "? help"], "notice");
        attach_output(&mut app, vec!["y".to_string()]);
        app.run_search_open();
        app.run_search_edit(|q| q.push_str(&"y".repeat(200)));
        check(&mut app, &["y▌", "esc clear"], "search field");
        app.run_search_keep();
        check(&mut app, &["esc clear", "? help"], "search");
        app.session.as_mut().unwrap().fullscreen = true;
        check(&mut app, &["esc clear"], "fullscreen search");

        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, Vec::new());
        app.modal = Some(Modal::CancelTasks(vec![0]));
        check(&mut app, &["[y] Cancel task(s)", "[any] Keep"], "cancel");

        let mut app = demo_explorer_app();
        check(&mut app, &["[Esc] Close", "[?] Help"], "explorer");
        app.state_explorer.as_mut().unwrap().filter = "z".repeat(200);
        check(&mut app, &["(Esc to clear)"], "explorer filter");
    }

    #[test]
    fn run_help_shows_drag_copy_hint() {
        let mut app = demo_app(3);
        app.screen = Screen::Run;
        app.enter_run();
        app.modal = Some(Modal::Help(0));
        let s = render_to_string(&mut app, 120u16, 35u16);
        // Check that the drag/copy help text is rendered.
        assert!(
            s.contains("drag / y") || s.contains("drag/y"),
            "Run help missing drag/y key hint"
        );
        assert!(
            s.contains("select / copy"),
            "Run help missing select/copy description"
        );
        // Check that the Y (copy all) help text is rendered.
        assert!(s.contains("Y"), "Run help missing Y key hint");
        assert!(
            s.contains("copy all output"),
            "Run help missing copy all output description"
        );
    }

    #[test]
    fn too_small_guard_never_panics() {
        let mut app = demo_app(3);
        for &(w, h) in &[(38u16, 9u16), (20, 8), (2, 2), (1, 1)] {
            draw_at(&mut app, w, h);
        }
    }

    /// App with an open state explorer holding a `module.net` group (2 members)
    /// and a root resource.
    fn demo_explorer_app() -> App {
        use crate::state::{StateContent, StateResource};
        let mut app = demo_app(1);
        let resources = [
            "aws_vpc.main",
            "module.net.null_resource.a",
            "module.net.null_resource.b",
        ]
        .iter()
        .map(|a| StateResource {
            address: a.to_string(),
            instance: serde_json::json!({}),
        })
        .collect();
        app.state_explorer = Some(crate::app::StateExplorer {
            module_idx: 0,
            module_name: "mod0".to_string(),
            content: StateContent::Resources(resources),
            selected: 0,
            filter: String::new(),
            filter_active: false,
            detail_view: None,
            multi_select: Vec::new(),
            module_select: Vec::new(),
            op_confirm: None,
            op_targets: Vec::new(),
            pending_op: None,
            op_result: None,
            plan_queued_notice: false,
            load_rx: None,
        });
        app
    }

    #[test]
    fn explorer_renders_module_header_and_indented_member() {
        let mut app = demo_explorer_app();
        for &(w, h) in &[(120u16, 35u16), (80, 24)] {
            let s = render_to_string(&mut app, w, h);
            assert!(
                s.contains("▸ module.net (2)"),
                "explorer header missing at {w}×{h}"
            );
            // Indented member row: 2-space group indent before the address.
            assert!(
                s.contains("  module.net.null_resource.a"),
                "indented member missing at {w}×{h}"
            );
        }
    }

    /// The explorer's selected row used to be one flat Black-on-Cyan span. Now it
    /// shares the boards' bar, so it has to hold the same invariant — including
    /// for `covered_marker()`, which is MUTED and only ever reaches the bar via
    /// this screen.
    #[test]
    fn explorer_selected_row_stays_legible() {
        let mut app = demo_explorer_app();
        {
            let ex = app.state_explorer.as_mut().unwrap();
            ex.multi_select = vec![0];
            ex.module_select = vec!["module.net".to_string()]; // -> covered_marker() on members
        }
        // Rows: module header, its 2 members, the root resource.
        for selected in 0..4 {
            app.state_explorer.as_mut().unwrap().selected = selected;
            for &(w, h) in SIZES {
                let buffer = draw_buffer(&mut app, w, h);
                assert_cursor_bar_is_lifted(&buffer, w, h, &format!("explorer row {selected}"));
            }
        }
    }

    /// A tainted resource keeps its red tag and a marked one its yellow marker on
    /// the selected row — both were flattened to black by the old Cyan highlight.
    #[test]
    fn explorer_selected_row_keeps_column_colours() {
        use crate::state::{StateContent, StateResource};
        let mut app = demo_explorer_app();
        {
            let ex = app.state_explorer.as_mut().unwrap();
            ex.content = StateContent::Resources(vec![StateResource {
                address: "aws_vpc.main".to_string(),
                instance: serde_json::json!({ "status": "tainted" }),
            }]);
            ex.multi_select = vec![0];
            ex.selected = 0;
        }
        let buffer = draw_buffer(&mut app, 120, 35);
        let on_bar = |want: ratatui::style::Color| {
            (0..35).any(|y| {
                (0..120u16).any(|x| {
                    let c = &buffer[(x, y)];
                    c.bg == theme::CURSOR_BG && c.fg == want
                })
            })
        };
        assert!(
            on_bar(ratatui::style::Color::LightRed),
            "the [tainted] tag should stay red on the selected row"
        );
        assert!(
            on_bar(ratatui::style::Color::LightYellow),
            "the multi-select marker should stay yellow on the selected row"
        );
    }

    #[test]
    fn explorer_renders_at_all_sizes() {
        let mut app = demo_explorer_app();
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    /// The detail view shows the placeholder and a hidden count by default,
    /// and says loudly when values are revealed; both render at every size.
    #[test]
    fn resource_detail_masks_and_flags_reveal() {
        let mut app = demo_explorer_app();
        {
            let ex = app.state_explorer.as_mut().unwrap();
            ex.content = crate::state::StateContent::Resources(vec![crate::state::StateResource {
                address: "random_password.pw".to_string(),
                instance: serde_json::json!({
                    "attributes": {"result": "s3cret", "length": 16},
                    "sensitive_attributes": [[{"type": "get_attr", "value": "result"}]]
                }),
            }]);
            ex.selected = 0;
        }
        app.open_resource_detail();

        let s = render_to_string(&mut app, 120, 35);
        assert!(s.contains("(sensitive)"), "placeholder missing");
        assert!(!s.contains("s3cret"), "secret rendered while masked");
        assert!(s.contains("1 sensitive hidden"), "hidden count missing");
        assert!(s.contains("[v] Show sensitive"), "reveal hint missing");
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }

        app.resource_detail_toggle_reveal();
        let s = render_to_string(&mut app, 120, 35);
        assert!(s.contains("s3cret"), "secret missing once revealed");
        assert!(
            s.contains("SENSITIVE VALUES SHOWN"),
            "reveal warning missing"
        );
        assert!(s.contains("[v] Hide sensitive"), "hide hint missing");
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    #[test]
    fn explorer_targeted_apply_confirm_renders() {
        let mut app = demo_explorer_app();
        {
            let ex = app.state_explorer.as_mut().unwrap();
            ex.op_confirm = Some(ExplorerOpKind::TargetedApply);
            ex.op_targets = vec![
                "module.net".to_string(),
                "null_resource.standalone".to_string(),
            ];
        }
        for &(w, h) in &[(120u16, 35u16), (80, 24)] {
            let s = render_to_string(&mut app, w, h);
            assert!(
                s.contains("Targeted Apply"),
                "confirm title missing at {w}×{h}"
            );
            assert!(
                s.contains("This will APPLY changes to real infrastructure."),
                "apply danger warning missing at {w}×{h}"
            );
            assert!(
                s.contains("module.net"),
                "module.net target missing at {w}×{h}"
            );
            assert!(
                s.contains("null_resource.standalone"),
                "null_resource.standalone target missing at {w}×{h}"
            );
        }
        // Panic safety across every tier, including sizes too small to fit
        // the popup content comfortably.
        for &(w, h) in SIZES {
            draw_at(&mut app, w, h);
        }
    }

    #[test]
    fn run_board_shows_targeted_plan_badge() {
        let mut app = demo_app(3);
        make_session(&mut app);
        let module_path = app.modules[0].path.clone();
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path,
            handle,
            1,
            vec!["module.net".to_string()],
            Origin::User,
            None,
        );

        // The `P:{age}·T{n}` badge is a wide-tier-only extra (`show_extras`).
        let s = render_to_string(&mut app, 120, 35);
        assert!(
            s.contains("\u{b7}T1"),
            "run board missing targeted plan badge"
        );
    }

    #[test]
    fn select_list_shows_targeted_plan_badge() {
        let mut app = demo_app(3);
        let module_path = app.modules[0].path.clone();
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path,
            handle,
            1,
            vec!["module.net".to_string()],
            Origin::User,
            None,
        );

        // The `P:{age}·T{n}` badge only renders once the list is wide enough
        // (`show_age`, width ≥ 80); use 120×35 to be safely inside that tier.
        let s = render_to_string(&mut app, 120, 35);
        assert!(
            s.contains("\u{b7}T1"),
            "select list missing targeted plan badge"
        );
    }

    #[test]
    fn apply_confirm_shows_targeted_warning() {
        let mut app = demo_app(3);
        let module_path = app.modules[0].path.clone();
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path,
            handle,
            1,
            vec!["module.net".to_string(), "null_resource.a".to_string()],
            Origin::User,
            None,
        );

        app.request_apply_confirm(&[0]);
        let s = render_to_string(&mut app, 120, 35);
        assert!(
            s.contains("TARGETED"),
            "apply confirm missing TARGETED warning"
        );
    }

    // ── Output pane: wrap + resize scroll math (WP3) ─────────────────────────

    /// With wrap on, the tail of the last output line must be visible at
    /// `output_scroll == 0` (tail-follow). Regression test for the bug where
    /// `auto_bottom` was computed from the unwrapped source-line count instead
    /// of the layout's wrapped display-row count, pinning the view above the
    /// real tail whenever wrapping expanded the content past the pane height.
    #[test]
    fn wrap_tail_visible_after_draw() {
        let mut app = demo_app(1);
        make_session(&mut app);
        let marker = "TAILMARK9182";
        attach_output(&mut app, make_output_lines(30, 100, marker));
        {
            let s = app.session.as_mut().unwrap();
            s.output_wrap = true;
            s.output_scroll = 0;
        }

        let s = render_to_string(&mut app, 40, 24);
        assert!(
            s.contains(marker),
            "tail marker not visible at scroll=0 with wrap on"
        );
    }

    /// Growing the terminal after scrolling up must reclamp `output_scroll`
    /// to the new (smaller) max — not leave it pinned at a stale value that
    /// now points above the top of the content.
    #[test]
    fn resize_grow_reclamps_scroll() {
        let mut app = demo_app(1);
        make_session(&mut app);
        let marker = "TAILRESIZE42";
        attach_output(&mut app, make_output_lines(50, 20, marker));

        // Small draw: H3 tier (40x16) still renders a real output pane —
        // H4 (height < 15) drops it entirely for a one-line status tail.
        draw_at(&mut app, 40, 16);
        app.run_scroll_output(i32::MAX);
        let scrolled_small = app.session.as_ref().unwrap().output_scroll;
        assert!(scrolled_small > 0, "scroll should have moved off the tail");

        // Grow the terminal: the output pane gets much taller, so max_scroll
        // shrinks well below the stale `scrolled_small` value.
        draw_at(&mut app, 40, 30);
        let total = app.output_layout.total_rows();
        let new_viewport = app.viewport.output as usize;
        let max_scroll = total.saturating_sub(new_viewport);
        let after = app.session.as_ref().unwrap().output_scroll;
        assert!(
            after <= max_scroll,
            "resize should reclamp output_scroll ({after}) to the new max ({max_scroll}); \
             old code left it at the stale small-viewport value ({scrolled_small})"
        );

        // Scrolled back to the tail, the marker line is visible again.
        app.run_scroll_to_bottom();
        let s = render_to_string(&mut app, 40, 30);
        assert!(
            s.contains(marker),
            "tail marker not visible after resize+follow"
        );
    }

    /// `run_scroll_output`'s upper clamp is `total_rows - viewport height`,
    /// not the raw output-line count.
    #[test]
    fn scroll_clamp_bound() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, make_output_lines(50, 20, "END"));

        draw_at(&mut app, 40, 30);
        let total = app.output_layout.total_rows();
        let viewport = app.viewport.output as usize;
        assert!(viewport > 0, "expected a real output pane at 40x30");

        app.run_scroll_output(i32::MAX);
        let scroll = app.session.as_ref().unwrap().output_scroll;
        assert_eq!(scroll, total.saturating_sub(viewport));
        assert_ne!(
            scroll, 50,
            "clamp must use display rows minus viewport height, not the raw line count"
        );
    }

    /// Same tail-visibility guarantee as `wrap_tail_visible_after_draw`, in
    /// the fullscreen renderer — geometry is measured off the bordered
    /// block's inner rect, so this also exercises the border inset.
    #[test]
    fn fullscreen_wrap_tail_visible() {
        let mut app = demo_app(1);
        make_session(&mut app);
        let marker = "FSTAILMARK77";
        attach_output(&mut app, make_output_lines(30, 100, marker));
        {
            let s = app.session.as_mut().unwrap();
            s.fullscreen = true;
            s.output_wrap = true;
            s.output_scroll = 0;
        }

        let s = render_to_string(&mut app, 40, 24);
        assert!(
            s.contains(marker),
            "tail marker not visible in fullscreen wrap mode"
        );
    }

    /// Direct unit test of `visible_lines`' selection overlay: a multi-line
    /// selection reverses exactly the intersection of each row with the
    /// (start, end) span — partial on the first and last lines, whole on any
    /// line strictly between them.
    #[test]
    fn visible_lines_selection_overlay_multiline() {
        use crate::app::SelPos;
        use crate::ui::output_layout::{visible_lines, OutputLayout};
        use ratatui::style::Modifier;

        let lines = vec![
            "hello world".to_string(),
            "middle line".to_string(),
            "goodbye all".to_string(),
        ];
        let mut layout = OutputLayout::default();
        layout.sync(Some(0), &lines, 80, false);

        // line 0 char 6 → line 2 char 7: tail of line 0 ("world"), all of
        // line 1, head of line 2 ("goodbye").
        let sel = Some((SelPos { line: 0, ch: 6 }, SelPos { line: 2, ch: 7 }));
        let rows = visible_lines(&lines, &layout, 0, 3, sel, None);
        assert_eq!(rows.len(), 3);

        let reversed_text = |spans: &[ratatui::text::Span]| -> String {
            spans
                .iter()
                .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
                .map(|s| s.content.as_ref())
                .collect()
        };
        let plain_text = |spans: &[ratatui::text::Span]| -> String {
            spans
                .iter()
                .filter(|s| !s.style.add_modifier.contains(Modifier::REVERSED))
                .map(|s| s.content.as_ref())
                .collect()
        };

        assert_eq!(plain_text(&rows[0].spans), "hello ");
        assert_eq!(reversed_text(&rows[0].spans), "world");

        assert_eq!(plain_text(&rows[1].spans), "");
        assert_eq!(reversed_text(&rows[1].spans), "middle line");

        assert_eq!(plain_text(&rows[2].spans), " all");
        assert_eq!(reversed_text(&rows[2].spans), "goodbye");
    }

    // ── Mouse-driven output selection (WP4) ──────────────────────────────────

    /// Press-drag over the output pane records the anchor/head content
    /// coordinates and the subsequent render reverses exactly the selected
    /// cells (and nothing outside them).
    #[test]
    fn mouse_drag_selects_and_renders_reversed() {
        use ratatui::style::Modifier;

        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec![
                "hello world".to_string(),
                "second row here".to_string(),
                "third row texts".to_string(),
            ],
        );
        draw_at(&mut app, 80, 30);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;
        assert_ne!(top, u16::MAX, "expected a real output pane at 80x30");

        // Press at line 0, char 6 ('w' of "world").
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left + 6, top),
        );
        // Drag down two rows to line 2, char 5 (the space before "row").
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left + 5, top + 2),
        );

        let sel = app
            .session
            .as_ref()
            .unwrap()
            .selection
            .expect("selection should exist after a drag");
        assert_eq!(sel.anchor, SelPos { line: 0, ch: 6 });
        assert_eq!(sel.head, SelPos { line: 2, ch: 5 });

        let buffer = draw_buffer(&mut app, 80, 30);
        assert!(
            buffer[(left + 6, top)]
                .modifier
                .contains(Modifier::REVERSED),
            "expected the selected cell ('w' of world) to be reversed"
        );
        assert!(
            !buffer[(left, top)].modifier.contains(Modifier::REVERSED),
            "expected a cell outside the selection ('h' of hello) to not be reversed"
        );
    }

    /// `run_selected_text` slices by CHAR index, not byte index — a wide char
    /// on the first line must not corrupt the offset — and joins a
    /// partial-first/whole-middle/partial-last selection with '\n'.
    #[test]
    fn selected_text_multiline() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec![
                "abc日def".to_string(),
                "whole middle line".to_string(),
                "xyz last END".to_string(),
            ],
        );

        let task = app.run_display_task_id();
        app.session.as_mut().unwrap().selection = Some(OutputSelection {
            task,
            anchor: SelPos { line: 0, ch: 3 },
            head: SelPos { line: 2, ch: 3 },
            dragging: false,
        });

        let text = app.run_selected_text().expect("expected selected text");
        assert_eq!(text, "日def\nwhole middle line\nxyz");
    }

    /// `run_all_output_text` strips ANSI codes from all lines and joins them
    /// with '\n'. Returns None when there are no output lines.
    #[test]
    fn run_all_output_text_strips_ansi_and_joins() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec![
                "\x1b[32mgreen text\x1b[0m".to_string(),
                "plain line".to_string(),
                "\x1b[1mbold日unicode\x1b[0m".to_string(),
            ],
        );

        let text = app.run_all_output_text().expect("expected all output text");
        assert_eq!(text, "green text\nplain line\nbold日unicode");
    }

    /// `run_all_output_text` returns None when there are no output lines.
    #[test]
    fn run_all_output_text_empty() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec![]);

        let text = app.run_all_output_text();
        assert_eq!(text, None);
    }

    /// With wrap on, clicking display row 2 of a single long wrapped line must
    /// resolve to the char offset of THAT row, not the row-0 offset (i.e. the
    /// hit-test must walk through `layout.locate`, not just index the line).
    #[test]
    fn drag_maps_through_wrapped_rows() {
        let mut app = demo_app(1);
        make_session(&mut app);
        if let Some(s) = app.session.as_mut() {
            s.output_wrap = true;
        }
        // Draw once (empty output) purely to learn the pane's content width.
        draw_at(&mut app, 60, 30);
        let width = app.viewport.output_width as usize;
        assert!(width > 0, "expected a real output pane at 60x30");

        // 3 full rows + 1 char into a 4th, so display row 2 is a full middle row.
        let long_line = "x".repeat(width * 3 + 1);
        attach_output(&mut app, vec![long_line]);
        draw_at(&mut app, 60, 30);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;

        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left + 4, top + 2),
        );
        // A plain press only arms a pending anchor; a drag materializes it.
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left + 4, top + 2),
        );

        let sel = app
            .session
            .as_ref()
            .unwrap()
            .selection
            .expect("selection should exist");
        assert_eq!(
            sel.anchor,
            SelPos {
                line: 0,
                ch: width * 2 + 4
            },
            "expected the wrapped row-2 offset, not the row-0 offset"
        );
    }

    /// H4 (collapsed layout, e.g. 40×10) drops the output pane entirely — a
    /// click anywhere must not create a selection.
    #[test]
    fn h4_collapsed_no_selection() {
        let mut app = demo_app(3);
        make_session(&mut app);
        draw_at(&mut app, 40, 10);
        assert_eq!(
            app.viewport.output_top,
            u16::MAX,
            "expected the collapsed H4 layout to have no output pane"
        );

        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), 5, 5),
        );

        assert!(app.session.as_ref().unwrap().selection.is_none());
    }

    /// Fullscreen output is measured off the bordered block's inner rect —
    /// a click at the recorded `(output_left, output_top)` must map to the
    /// very first visible char, one cell in from the window edge.
    #[test]
    fn fullscreen_selection_border_offset() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec!["ABCDEFGH".to_string(), "second line".to_string()],
        );
        if let Some(s) = app.session.as_mut() {
            s.fullscreen = true;
        }
        draw_at(&mut app, 40, 20);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;
        assert_eq!(top, 1, "fullscreen pane should be inset by the top border");
        assert_eq!(
            left, 1,
            "fullscreen pane should be inset by the left border"
        );

        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left, top),
        );
        // A plain press only arms a pending anchor; a drag materializes it.
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left, top),
        );

        let sel = app
            .session
            .as_ref()
            .unwrap()
            .selection
            .expect("selection should exist");
        assert_eq!(sel.anchor, SelPos { line: 0, ch: 0 });
    }

    /// Moving the board cursor (even via keyboard, not just clicking a
    /// different row) drops any in-progress or completed selection, since it
    /// no longer refers to the now-displayed task's content.
    #[test]
    fn cursor_move_clears_selection() {
        let mut app = demo_app(2);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec!["one line".to_string(), "two line".to_string()],
        );
        draw_at(&mut app, 80, 30);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left + 1, top),
        );
        // A plain press only arms a pending anchor; a drag materializes it.
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left + 1, top),
        );
        assert!(
            app.session.as_ref().unwrap().selection.is_some(),
            "expected a selection after the drag"
        );

        app.run_move_cursor(1);
        assert!(
            app.session.as_ref().unwrap().selection.is_none(),
            "moving the board cursor should clear the selection"
        );
    }

    /// A selection's content coordinates are anchored to line/char indices,
    /// not screen position, so streamed output appended after the selection
    /// was made (tail-follow, scroll == 0) must not disturb it.
    #[test]
    fn selection_survives_append() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(
            &mut app,
            vec!["hello world".to_string(), "second line".to_string()],
        );
        draw_at(&mut app, 80, 30);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;

        // Select "world" (chars 6..11) on line 0.
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left + 6, top),
        );
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left + 11, top),
        );
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Up(MouseButton::Left), left + 11, top),
        );

        let before = app.run_selected_text();
        assert_eq!(before.as_deref(), Some("world"));

        // Append more lines directly to the same still-running task.
        let path = app.modules[0].path.clone();
        if let Some(task) = app.engine.tasks.iter_mut().find(|t| t.module_path == path) {
            task.output_lines.push("third line".to_string());
            task.output_lines.push("fourth line".to_string());
        }
        draw_at(&mut app, 80, 30);

        assert_eq!(
            app.session
                .as_ref()
                .unwrap()
                .selection
                .map(|s| (s.anchor, s.head)),
            Some((SelPos { line: 0, ch: 6 }, SelPos { line: 0, ch: 11 })),
            "selection coordinates should survive an append"
        );
        assert_eq!(app.run_selected_text().as_deref(), before.as_deref());
    }

    /// Dragging above the top of the output pane auto-scrolls up (toward
    /// older content) and the drag head clamps to the new topmost visible row.
    #[test]
    fn drag_above_pane_autoscrolls() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, make_output_lines(50, 20, "TAILEND"));
        draw_at(&mut app, 40, 20);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;
        assert_eq!(app.session.as_ref().unwrap().output_scroll, 0);

        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left, top),
        );
        // A plain press only arms a pending anchor — no selection yet.
        assert!(app.session.as_ref().unwrap().selection.is_none());
        assert!(app.session.as_ref().unwrap().pending_sel.is_some());

        // Drag one row above the pane's top edge. Even though this is the
        // first drag event and it already left the content area, it must
        // still promote the pending anchor into a selection anchored at the
        // press point, then extend to the clamped position.
        handle_mouse(
            &mut app,
            left_mouse(
                MouseEventKind::Drag(MouseButton::Left),
                left,
                top.saturating_sub(1),
            ),
        );

        let scroll_after = app.session.as_ref().unwrap().output_scroll;
        assert!(scroll_after > 0, "dragging above the pane should scroll up");

        let total = app.output_layout.total_rows();
        let viewport_h = app.viewport.output as usize;
        let max_scroll = total.saturating_sub(viewport_h);
        let expected_first_row = max_scroll.saturating_sub(scroll_after);

        let head = app.session.as_ref().unwrap().selection.unwrap().head;
        assert_eq!(
            head.line, expected_first_row,
            "head should clamp to the new top visible row"
        );
        assert_eq!(
            head.ch, 0,
            "clamped column should map to the row's first char"
        );
    }

    /// Esc while fullscreen clears a selection before it exits fullscreen —
    /// only a second Esc (with nothing left to clear) leaves fullscreen.
    #[test]
    fn esc_clears_selection_before_exiting_fullscreen() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec!["hello world".to_string()]);
        if let Some(s) = app.session.as_mut() {
            s.fullscreen = true;
        }
        draw_at(&mut app, 40, 20);

        let top = app.viewport.output_top;
        let left = app.viewport.output_left;
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Down(MouseButton::Left), left, top),
        );
        // A plain press only arms a pending anchor; a drag materializes it.
        handle_mouse(
            &mut app,
            left_mouse(MouseEventKind::Drag(MouseButton::Left), left, top),
        );
        assert!(app.session.as_ref().unwrap().selection.is_some());
        assert!(app.session.as_ref().unwrap().fullscreen);

        fullscreen_esc(&mut app);
        assert!(
            app.session.as_ref().unwrap().selection.is_none(),
            "first Esc should clear the selection"
        );
        assert!(
            app.session.as_ref().unwrap().fullscreen,
            "first Esc should not exit fullscreen yet"
        );

        fullscreen_esc(&mut app);
        assert!(
            !app.session.as_ref().unwrap().fullscreen,
            "second Esc should exit fullscreen"
        );
    }

    // ── Quit modal ─────────────────────────────────────────────────────────

    /// A Run session with one fake running task (no process behind it).
    fn quit_demo_app() -> App {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec!["working".to_string()]);
        app
    }

    /// Each face of the Quit modal draws at every size, down to the 40×10
    /// floor, with its action label intact: the confirmation, the wait after
    /// the tasks have been interrupted, and "all finished".
    #[test]
    fn quit_modal_renders_at_all_sizes() {
        for &(w, h) in SIZES {
            let mut app = quit_demo_app();
            assert!(!app.quit_step());
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("Tasks still running"), "confirm at {w}×{h}");
            assert!(s.contains("[q] Cancel & quit"), "confirm keys at {w}×{h}");
            assert!(s.contains("[Esc] Stay"), "confirm keys at {w}×{h}");
            assert!(s.contains("mod0 apply"), "task row at {w}×{h}");

            assert!(!app.quit_step());
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("waiting for tasks"), "shutdown at {w}×{h}");
            assert!(s.contains("[q] Kill now"), "shutdown keys at {w}×{h}");
            assert!(s.contains("1 task(s) remaining"), "title at {w}×{h}");
            // The tasks are already interrupted: there is nothing to go back to.
            assert!(!s.contains("[Esc]"), "no way back at {w}×{h}");

            let mut app = quit_demo_app();
            assert!(!app.quit_step());
            app.engine.tasks[0].status = TaskStatus::Success;
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("All tasks finished"), "done at {w}×{h}");
            assert!(s.contains("[q] Quit"), "done keys at {w}×{h}");
        }
    }

    /// The Quit modal shows over the views that take the whole window, since
    /// Ctrl-C and a termination signal can raise it there.
    #[test]
    fn quit_modal_shows_over_fullscreen_and_explorer() {
        let mut app = quit_demo_app();
        app.session.as_mut().unwrap().fullscreen = true;
        app.begin_shutdown(Instant::now());
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("[q] Kill now"), "over fullscreen at {w}×{h}");
        }

        let mut app = demo_explorer_app();
        app.modal = Some(Modal::Quit);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("[q] Quit"), "over explorer at {w}×{h}");
        }
    }

    /// `app` in the Run screen with `echo` as its binary, plus one event-loop
    /// pass over whatever has been sent to the returned channel.
    struct Loop {
        app: App,
        term: ratatui::Terminal<TestBackend>,
        tx: std::sync::mpsc::Sender<input::Input>,
        input: input::InputReader,
        guard: ConfirmGuard,
    }

    impl Loop {
        fn new() -> Self {
            let (tx, events) = std::sync::mpsc::channel();
            let mut app = demo_app(2);
            make_session(&mut app);
            Self {
                app,
                term: ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap(),
                tx,
                input: input::InputReader::from_events(events),
                guard: ConfirmGuard::default(),
            }
        }

        fn send(&self, code: KeyCode, modifiers: KeyModifiers) {
            let key = Event::Key(event::KeyEvent::new(code, modifiers));
            self.tx.send(input::Input::Event(key)).unwrap();
        }

        fn type_burst(&self, keys: &str) {
            for c in keys.chars() {
                self.send(KeyCode::Char(c), KeyModifiers::NONE);
            }
        }

        fn pass(&mut self) -> Result<ScreenAction> {
            draw_and_read(&mut self.term, &mut self.app, &self.input, &mut self.guard)
        }

        fn confirming(&self) -> bool {
            matches!(self.app.modal, Some(Modal::Confirm(_)))
        }
    }

    /// A `y` that arrives with the key that opened the dialog, or right after
    /// the dialog is drawn, answers nothing: the user can't have read it yet.
    /// Nor does the rest of the burst act on anything else.
    #[test]
    fn a_burst_cannot_answer_the_dialog_it_opens() {
        let mut l = Loop::new();
        l.type_burst("dypq");
        l.pass().unwrap();
        assert!(l.confirming());

        // The tail of the same burst, a moment late.
        l.type_burst("yy");
        l.pass().unwrap();
        assert!(l.confirming());
        assert!(l.app.engine.tasks.is_empty());

        // Backing out always works, and the rest of that burst is still dropped.
        l.type_burst("d");
        l.send(KeyCode::Esc, KeyModifiers::NONE);
        l.type_burst("p");
        l.pass().unwrap();
        assert!(l.app.modal.is_none());
        assert!(l.app.engine.tasks.is_empty());
    }

    /// Dropping a burst must not lose the terminal closing in the middle of
    /// it: that is what starts the shutdown.
    #[test]
    fn a_dropped_burst_still_reports_a_closed_terminal() {
        let mut l = Loop::new();
        l.type_burst("dyy");
        l.tx.send(input::Input::Closed).unwrap();
        assert!(l.pass().is_err());
    }

    /// Pasted text runs no command.
    #[test]
    fn a_paste_is_not_a_run_of_keys() {
        let mut l = Loop::new();
        let paste = Event::Paste("dy\rpq".to_string());
        l.tx.send(input::Input::Event(paste)).unwrap();
        assert!(matches!(l.pass(), Ok(ScreenAction::None)));
        assert!(l.app.modal.is_none() && l.app.engine.tasks.is_empty());
    }

    /// Once the input has paused, a plain `y` confirms, while `Enter` and
    /// Ctrl-Y are the "any" key that cancels.
    #[test]
    fn only_a_plain_y_confirms() {
        for (code, modifiers, yes) in [
            (KeyCode::Char('y'), KeyModifiers::NONE, true),
            (KeyCode::Char('Y'), KeyModifiers::SHIFT, true),
            (KeyCode::Char('y'), KeyModifiers::CONTROL, false),
            (KeyCode::Char('y'), KeyModifiers::ALT, false),
            (KeyCode::Enter, KeyModifiers::NONE, false),
        ] {
            assert_eq!(is_yes(&event::KeyEvent::new(code, modifiers)), yes);

            let mut l = Loop::new();
            // A dialog whose answer needs no runtime to check: `y` clears the
            // finished task, anything else keeps it.
            attach_output(&mut l.app, vec!["done".to_string()]);
            l.app.engine.tasks[0].status = TaskStatus::Success;
            l.app.request_clear_tasks_confirm();
            l.send(code, modifiers);
            l.pass().unwrap();
            assert!(l.app.modal.is_none());
            assert_eq!(l.app.engine.tasks.is_empty(), yes, "{code:?}");
        }
    }

    /// The guard's clock: closed until drawn, then until input pauses.
    #[test]
    fn confirm_guard_waits_for_a_pause() {
        let y = event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        let ctrl_c = event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);

        let mut guard = ConfirmGuard::Unseen;
        assert!(guard.drops(&y, ms(10_000)), "never drawn, never answered");
        guard.drawn(t0);
        assert!(guard.drops(&y, ms(100)));
        assert!(
            guard.drops(&y, ms(200)),
            "the first drop restarts the pause"
        );
        assert!(!guard.drops(&ctrl_c, ms(210)));
        assert!(!guard.drops(&y, ms(400)));
        // A later frame doesn't close it again.
        guard.drawn(ms(400));
        assert!(!guard.drops(&y, ms(401)));
    }

    /// Text rug doesn't control must not reach the terminal as anything but
    /// text. A cell is printed as it is, so no cell may hold a control.
    #[test]
    fn no_surface_passes_a_control_character_through() {
        const EVIL: &str = "\x1b]52;c;UFdORUQ=\x07\u{9b}2J\t\r";
        fn check(app: &mut App, surface: &str) {
            for &(w, h) in SIZES {
                let buffer = draw_buffer(app, w, h);
                for cell in buffer.content() {
                    let symbol = cell.symbol();
                    assert!(
                        !symbol.contains(char::is_control),
                        "{surface} at {w}×{h}: {symbol:?}"
                    );
                }
            }
        }

        let mut app = demo_app(1);
        app.modules[0].display_name = format!("m{EVIL}");
        app.root = PathBuf::from(format!("/r{EVIL}"));
        check(&mut app, "select");
        app.request_destroy_confirm(&[0]);
        check(&mut app, "confirm");
        app.modal = None;
        make_session(&mut app);
        attach_output(&mut app, vec![format!("x{EVIL}y")]);
        check(&mut app, "run");
        app.request_cancel_run_scope(&[0]);
        check(&mut app, "cancel");
        app.session.as_mut().unwrap().fullscreen = true;
        app.modal = Some(Modal::Quit);
        check(&mut app, "fullscreen + quit");

        let mut app = demo_app(1);
        app.modal = Some(Modal::Confirm(force_unlock_confirm(
            &format!("i{EVIL}"),
            &format!("w{EVIL}"),
        )));
        check(&mut app, "force-unlock");

        let mut app = demo_explorer_app();
        let address = format!("module.net[\"{EVIL}\"].null_resource.a");
        let explorer = app.state_explorer.as_mut().unwrap();
        explorer.content =
            crate::state::StateContent::Resources(vec![crate::state::StateResource {
                address: address.clone(),
                instance: serde_json::json!({"attributes": {"k": EVIL}}),
            }]);
        explorer.selected = 1;
        check(&mut app, "explorer");
        app.request_op_confirm(ExplorerOpKind::StateRm);
        check(&mut app, "explorer confirm");
        app.cancel_op_confirm();
        app.open_resource_detail();
        check(&mut app, "resource detail");
        let explorer = app.state_explorer.as_mut().unwrap();
        explorer.detail_view = None;
        explorer.content = crate::state::StateContent::Error(format!("e{EVIL}"));
        check(&mut app, "explorer error");
    }

    /// What `y` copies is text only, with tabs intact.
    #[test]
    fn copied_output_is_clean() {
        let mut app = demo_app(1);
        make_session(&mut app);
        let line = "\x1b[32ma\x1b]0;t\x07\tb\x1b(B\r".to_string();
        attach_output(&mut app, vec![line.clone(), line]);
        assert_eq!(app.run_all_output_text().unwrap(), "a\tb\na\tb");
        let task = app.run_display_task_id();
        app.session.as_mut().unwrap().selection = Some(OutputSelection {
            task,
            anchor: SelPos { line: 0, ch: 1 },
            head: SelPos { line: 1, ch: 3 },
            dragging: false,
        });
        assert_eq!(app.run_selected_text().unwrap(), "\tb\na\tb");
    }

    fn force_unlock_confirm(id: &str, who: &str) -> PendingConfirm {
        PendingConfirm {
            kind: ConfirmKind::ForceUnlock,
            targets: vec![crate::app::ConfirmTarget {
                module_idx: 0,
                module_name: "mod0".to_string(),
                plan_age: None,
                plan_task: None,
                plan_targets: Vec::new(),
                plan_changes: None,
                files_changed: false,
                lock: Some(crate::lock::LockInfo {
                    id: id.to_string(),
                    who: who.to_string(),
                    operation: "OperationTypeApply".to_string(),
                    created: "2026-01-01T00:00:00Z".to_string(),
                }),
            }],
            without_lock: 0,
            held_locks: 0,
            plans_changed: false,
            request: None,
        }
    }

    /// A backend makes up its own lock ids; one with a multi-byte character
    /// across the eighth byte used to panic the draw.
    #[test]
    fn lock_ids_are_shortened_by_character() {
        assert_eq!(short_lock_id("1234567é-lock"), "1234567é…");
        assert_eq!(short_lock_id("éééééééé"), "éééééééé");
        assert_eq!(short_lock_id(""), "");
        let mut app = demo_app(1);
        app.modal = Some(Modal::Confirm(force_unlock_confirm("1234567é-lock", "me")));
        assert!(render_to_string(&mut app, 80, 24).contains("by me  lock 1234567é…"));
        app.modal = Some(Modal::Confirm(force_unlock_confirm("1", "")));
        assert!(render_to_string(&mut app, 80, 24).contains("holder unknown  lock 1"));
    }

    /// A list that a refresh left empty says why, if the modules are there but
    /// none of them is a root module.
    #[test]
    fn an_empty_module_list_explains_library_modules() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["a", "b"] {
            std::fs::create_dir(tmp.path().join(dir)).unwrap();
            std::fs::write(tmp.path().join(dir).join("main.tf"), "").unwrap();
        }
        let mut app = demo_app(1);
        app.root = tmp.path().to_path_buf();
        app.refresh_modules().unwrap();
        assert!(app.modules.is_empty());
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            // The text wraps where the width says.
            let words = s.split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in ["Press r to rescan", "2 library modules", "backend block"] {
                assert!(words.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
        let s = render_to_string(&mut app, 100, 24);
        assert!(s.contains("--show-library"), "{s}");
    }

    /// What holds a lock and since when decides whether to remove it, so a long
    /// module name doesn't push it out, and the modules left out are counted.
    #[test]
    fn unlock_dialogs_say_what_they_know_at_all_sizes() {
        let mut app = demo_app(1);
        let mut confirm = force_unlock_confirm("1", "me");
        confirm.targets[0].module_name = "a/long/path/to/some/module/of/the/network".to_string();
        confirm.without_lock = 2;
        let lock = confirm.targets[0].lock.clone().unwrap();
        let mut mixed = confirm.clone();
        mixed.held_locks = 1;
        let names: Vec<String> = (0..30).map(|i| format!("mod{i}")).collect();
        let dialogs = [
            (
                Modal::Confirm(confirm),
                ["1 of 3", "  apply ", "h ago", "seen on the other 2", "[y]"],
            ),
            (
                Modal::Confirm(mixed),
                [
                    "1 of 4",
                    "  apply ",
                    "seen on 2",
                    "Left out 1 it can't",
                    "[y]",
                ],
            ),
            (
                Modal::HeldLock {
                    held: vec![(
                        "a/long/path/to/some/module/of/the/network".to_string(),
                        HeldLock::Local(lock),
                    )],
                    without_lock: 1,
                },
                [
                    "Local state lock",
                    "  apply ",
                    "process exits;",
                    "the other 1",
                    "[any]",
                ],
            ),
            (
                Modal::HeldLock {
                    held: vec![(
                        "a/long/path/to/some/module/of/the/network".to_string(),
                        HeldLock::Postgres,
                    )],
                    without_lock: 1,
                },
                [
                    "Can't be unlocked",
                    "  Postgres lock",
                    "process exits;",
                    "the other 1",
                    "[any]",
                ],
            ),
            (
                Modal::NoLock {
                    modules: names.clone(),
                    local_gone: true,
                },
                [
                    "No lock to clear. Nothing was run.",
                    "more",
                    "ends with its holder.",
                    "Run the command again.",
                    "[any]",
                ],
            ),
            (
                Modal::NoLock {
                    modules: names,
                    local_gone: false,
                },
                [
                    "No lock seen",
                    "more",
                    "not know of",
                    "fails on it shows it.",
                    "[any]",
                ],
            ),
        ];
        for (modal, needles) in dialogs {
            app.modal = Some(modal);
            for &(w, h) in SIZES {
                let s = render_to_string(&mut app, w, h);
                for needle in needles {
                    assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
                }
            }
        }
    }

    /// Put up the apply dialog for modules whose plans change this.
    fn apply_dialog(app: &mut App, changes: &[Option<ResourceCounts>]) {
        for (i, changes) in changes.iter().enumerate() {
            app.engine.plan_cache.register(
                app.modules[i].path.clone(),
                crate::plan_cache::PlanHandle::anonymous().unwrap(),
                i,
                Vec::new(),
                Origin::User,
                changes.clone(),
            );
        }
        let all: Vec<usize> = (0..app.modules.len()).collect();
        app.request_apply_confirm(&all);
    }

    fn plan_counts(summary: &str) -> Option<ResourceCounts> {
        crate::task::parse_counts_from_line(summary)
    }

    /// The dialog says what each plan changes, and what they come to, at every
    /// size and under any name. What gets destroyed is red.
    #[test]
    fn apply_dialog_shows_what_the_plans_change() {
        let mut app = demo_app(5);
        app.modules[0].display_name = format!("{}/leaf", "deep/".repeat(12));
        let changes = [
            plan_counts("Plan: 1 to import, 1 to add, 0 to change, 2 to destroy, 3 to forget."),
            plan_counts("You can apply this plan to save these new output values"),
            plan_counts("No changes."),
            None,
        ];
        apply_dialog(&mut app, &changes);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("5 modules: +1 ~0 -2, 1 import"), "{w}×{h}\n{s}");
            assert!(s.contains("/leaf  +1 ~0 -2"), "{w}×{h}\n{s}");
        }
        let s = render_to_string(&mut app, 80, 24);
        for needle in [
            "Run APPLY on 5 modules: +1 ~0 -2, 1 import, 3 forget, 2 unknown",
            "/leaf  +1 ~0 -2, 1 import, 3 forget",
            "outputs only · plan",
            "no changes · plan",
            "changes unknown",
            "no prior plan",
        ] {
            assert!(s.contains(needle), "{needle:?} missing\n{s}");
        }
        assert!(!s.contains("Files changed"));

        let buf = draw_buffer(&mut app, 80, 24);
        let red: String = buf.content().iter().fold(String::new(), |mut red, cell| {
            if cell.fg == crate::ui::theme::COUNT_DESTROY && cell.symbol() != " " {
                red.push_str(cell.symbol());
            }
            red
        });
        assert_eq!(red.matches("-2").count(), 2, "{red}");
    }

    /// The module is marked too, as the warning may be about one of many. A
    /// single module needs no total: its own row says it.
    #[test]
    fn apply_dialog_warns_about_changed_files_at_every_size() {
        let mut app = demo_app(1);
        app.modules[0].display_name = "mod0".to_string();
        apply_dialog(
            &mut app,
            &[plan_counts("Plan: 1 to add, 0 to change, 2 to destroy.")],
        );
        let Some(Modal::Confirm(confirm)) = &mut app.modal else {
            panic!("apply confirm not staged");
        };
        confirm.targets[0].files_changed = true;
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in [
                "Run APPLY on 1 module: ",
                "\u{26a0} mod0  +1 ~0 -2 · plan",
                "\u{26a0} Files changed since this plan",
                "[y] Confirm",
            ] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
    }

    /// However many modules or addresses a dialog lists, its warnings and key
    /// hints stay on screen, and it says how many it left out.
    #[test]
    fn long_confirm_dialogs_keep_warnings_and_footer() {
        let mut app = demo_app(60);
        make_session(&mut app);
        for (i, m) in app.modules.iter().enumerate() {
            let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
            let targets = (0..8).map(|t| format!("null_resource.r{t}")).collect();
            app.engine
                .plan_cache
                .register(m.path.clone(), handle, i, targets, Origin::User, None);
        }
        let all: Vec<usize> = (0..60).collect();
        app.request_apply_confirm(&all);
        let Some(Modal::Confirm(confirm)) = &mut app.modal else {
            panic!("apply confirm not staged");
        };
        confirm.plans_changed = true;
        for target in &mut confirm.targets[..12] {
            target.files_changed = true;
        }
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in [
                "Run APPLY on 60 modules:",
                "Plans changed",
                "Files changed since 12 plans",
                "Cached plan is TARGETED",
                "[y] Confirm",
                "more",
            ] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
        // 80×24: 20 popup rows less header, footer, 3 warnings, 3 spacers and
        // 5 rows of addresses leave 7 for modules, the last being the count.
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("mod5 ") && !s.contains("mod6 "), "{s}");
        assert!(s.contains("… and 54 more"), "{s}");
        assert!(s.contains("null_resource.r3") && s.contains("… and 4 more"));

        let mut app = demo_explorer_app();
        let explorer = app.state_explorer.as_mut().unwrap();
        explorer.op_confirm = Some(ExplorerOpKind::TargetedDestroy);
        explorer.op_targets = (0..50).map(|i| format!("a.b[{i}]")).collect();
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in ["50 resources:", "This will DESTROY", "[y] Confirm", "more"] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
    }

    /// The kill dialog says what it does and what that can cost.
    #[test]
    fn kill_dialog_is_plain_about_the_risk() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, Vec::new());
        app.engine.tasks[0].status = TaskStatus::Cancelling;
        app.request_cancel_run_scope(&[0]);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in ["Kills now", "leave a state lock behind", "[y] Kill now"] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
        app.modal = Some(Modal::Reset);
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("[y] Reset"), "reset footer missing at {w}×{h}");
        }
    }

    /// An operation on a module header says how much it reaches, whatever the
    /// filter leaves on screen.
    #[test]
    fn module_confirm_counts_what_the_filter_hides() {
        let mut app = demo_explorer_app();
        app.state_explorer.as_mut().unwrap().filter = "null_resource.a".to_string();
        app.request_op_confirm(ExplorerOpKind::TargetedDestroy);
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("DESTROY (targeted) 2 resources:"), "{s}");
        assert!(
            s.contains("• module.net (whole module, 2 resources)"),
            "{s}"
        );
    }

    /// The box after an operation names what failed and why, however little
    /// room there is and however much went well.
    #[test]
    fn op_result_says_why_an_address_failed() {
        let mut app = demo_explorer_app();
        let explorer = app.state_explorer.as_mut().unwrap();
        let mut entries: Vec<_> = (0..50)
            .map(|i| (format!("a.b[{i}]"), OpOutcome::Done))
            .collect();
        let reason = format!("Error: No such {}instance", "very long ".repeat(9));
        entries[30].1 = OpOutcome::Failed(Some(reason));
        entries[31].1 = OpOutcome::Failed(None);
        explorer.op_result = Some(OpResult {
            kind: ExplorerOpKind::Taint,
            entries,
        });
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in [
                "Not All Done",
                "2 failed, 48 done",
                "✗ a.b[30]",
                "Error: No such",
                "more",
                "[any key] Dismiss",
            ] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
        // 80×24: 16 rows, of which 3 for the first address, 1 for the second
        // and the last for the count.
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("instance") && s.contains("✗ a.b[31]"), "{s}");
        assert!(
            s.contains("✓ a.b[10]") && s.contains("… and 37 more"),
            "{s}"
        );
    }

    /// While an operation runs, the box says what the keys do, and only offers
    /// to leave when that loses nothing.
    #[test]
    fn op_progress_offers_what_is_safe() {
        let mut app = demo_explorer_app();
        let shown = |app: &mut App, op: PendingOp, present: &[&str], absent: &[&str]| {
            app.state_explorer.as_mut().unwrap().pending_op = Some(op);
            for &(w, h) in SIZES {
                let s = render_to_string(app, w, h);
                for needle in present {
                    assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
                }
                for needle in absent {
                    assert!(!s.contains(needle), "{needle:?} shown at {w}×{h}\n{s}");
                }
            }
        };
        let op = |kind, queued: usize, done: Vec<(String, OpOutcome)>, stopped| PendingOp {
            kind,
            queue: (0..queued).map(|i| format!("a.q[{i}]")).collect(),
            running: (0, "a.now".to_string()),
            done,
            stopped,
        };
        let leave = ["[Tab] Watch", "[Esc] Leave"];

        let batch = op(ExplorerOpKind::TargetedDestroy, 0, Vec::new(), false);
        shown(&mut app, batch, &["⋯ a.now", leave[0], leave[1]], &["[C]"]);

        let failed = vec![(
            "a.bad".to_string(),
            OpOutcome::Failed(Some("Error: no".to_string())),
        )];
        let many = op(ExplorerOpKind::Taint, 40, failed.clone(), false);
        let present = ["⋯ a.now", "✗ a.bad", "Error: no", "more", "[C] Stop"];
        shown(&mut app, many, &present, &leave);

        let stopped = op(ExplorerOpKind::StateRm, 40, failed, true);
        let present = ["Stopping after this one", "⋯ a.now", leave[0], leave[1]];
        shown(&mut app, stopped, &present, &["[C]"]);
        let s = render_to_string(&mut app, 80, 24);
        assert!(s.contains("1 failed, 40 not done"), "{s}");
        assert!(s.contains("– a.q[0] (not done)"), "{s}");
    }

    /// A load error is the binary's stderr: every line of it, uncoloured.
    #[test]
    fn explorer_error_keeps_its_lines() {
        let mut app = demo_explorer_app();
        app.state_explorer.as_mut().unwrap().content = crate::state::StateContent::Error(
            "\u{2577}\n\u{2502} \x1b[31mError: \x1b[0mno backend\n\u{2502} run init".to_string(),
        );
        let s = render_to_string(&mut app, 80, 24);
        let row = |needle: &str| s.lines().position(|l| l.contains(needle));
        let error = row("\u{2502} Error: no backend").expect("error line missing");
        assert_eq!(row("\u{2502} run init"), Some(error + 1), "{s}");
    }

    /// Scrolled to the middle of a long list, with both "more" markers up, the
    /// cursor row and the bar under the list are still there.
    #[test]
    fn explorer_bar_stays_on_screen_mid_scroll() {
        let mut app = demo_explorer_app();
        let explorer = app.state_explorer.as_mut().unwrap();
        explorer.content = crate::state::StateContent::Resources(
            (0..100)
                .map(|i| crate::state::StateResource {
                    address: format!("null_resource.r{i}"),
                    instance: serde_json::json!({}),
                })
                .collect(),
        );
        explorer.selected = 50;
        for &(w, h) in SIZES {
            app.state_explorer.as_mut().unwrap().filter.clear();
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("null_resource.r50"), "cursor at {w}×{h}\n{s}");
            assert!(s.contains("[Esc] Close"), "hints missing at {w}×{h}\n{s}");
            app.state_explorer.as_mut().unwrap().filter = "null".to_string();
            let s = render_to_string(&mut app, w, h);
            assert!(s.contains("null_resource.r50"), "cursor at {w}×{h}\n{s}");
            assert!(s.contains("/null"), "filter missing at {w}×{h}\n{s}");
        }
    }

    /// Paging through the explorer from end to end puts every row on screen, in
    /// the list, the filtered list and a resource's attributes, both ways and at
    /// every size. A page used to be longer than what the last two show.
    #[test]
    fn explorer_pages_skip_no_row() {
        const ROWS: usize = 100;
        fn unseen(app: &mut App, page: KeyCode, needle: &str, w: u16, h: u16) -> Vec<usize> {
            let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut seen = String::new();
            // One row a page at the smallest size, and the JSON has a few lines of
            // its own around the rows.
            for _ in 0..ROWS + 10 {
                term.draw(|f| draw(f, app)).unwrap();
                for (i, cell) in term.backend().buffer().content.iter().enumerate() {
                    if i % w as usize == 0 {
                        seen.push('\n');
                    }
                    seen.push_str(cell.symbol());
                }
                handle_key_event(&term, app, event::KeyEvent::new(page, KeyModifiers::NONE));
            }
            (0..ROWS)
                .filter(|i| !seen.contains(&format!("{needle}{i:03}")))
                .collect()
        }

        let mut app = demo_explorer_app();
        app.state_explorer.as_mut().unwrap().content = crate::state::StateContent::Resources(
            (0..ROWS)
                .map(|i| crate::state::StateResource {
                    address: format!("null_resource.r{i:03}"),
                    instance: serde_json::json!({
                        "attributes": (0..ROWS)
                            .map(|n| (format!("line{n:03}"), n.into()))
                            .collect::<serde_json::Map<_, _>>()
                    }),
                })
                .collect(),
        );
        let sizes = (layout::MIN_H..=17).map(|h| (layout::MIN_W, h));
        for (w, h) in sizes.chain(SIZES.iter().copied()) {
            for filter in ["", "null"] {
                app.state_explorer.as_mut().unwrap().filter = filter.to_string();
                app.state_explorer_go_first();
                for page in [KeyCode::PageDown, KeyCode::PageUp] {
                    let unseen = unseen(&mut app, page, "null_resource.r", w, h);
                    assert!(
                        unseen.is_empty(),
                        "{page} in the list, filter {filter:?}, at {w}×{h} skips {unseen:?}"
                    );
                }
            }
            app.open_resource_detail();
            for page in [KeyCode::PageDown, KeyCode::PageUp] {
                let unseen = unseen(&mut app, page, "line", w, h);
                assert!(
                    unseen.is_empty(),
                    "{page} in the attributes at {w}×{h} skips {unseen:?}"
                );
            }
            app.close_resource_detail();
        }
    }

    // ── Requests from `rug ctl` ──────────────────────────────────────────────

    /// Cache plan 7 for module 0, changing +2 ~0 -1, and ask to apply it.
    fn request_apply(app: &mut App) {
        let counts = ResourceCounts {
            add: 2,
            destroy: 1,
            has_summary: true,
            ..Default::default()
        };
        app.engine.plan_cache.register(
            app.modules[0].path.clone(),
            crate::plan_cache::PlanHandle::anonymous().unwrap(),
            7,
            Vec::new(),
            Origin::Ctl,
            Some(counts),
        );
        let target = app.request_target(&ConfirmKind::Apply, 0).unwrap();
        app.add_request(ConfirmKind::Apply, vec![target]);
    }

    /// The notice is on every screen at every size, whatever else is in the
    /// header, and names `o` only where `o` works.
    #[test]
    fn open_requests_are_announced_on_every_screen() {
        let mut app = demo_app(3);
        make_session(&mut app);
        attach_board_tasks(&mut app);
        request_apply(&mut app);
        for screen in [Screen::Select, Screen::Run] {
            app.screen = screen;
            for &(w, h) in SIZES {
                let s = render_to_string(&mut app, w, h);
                let header = s.lines().next().unwrap();
                assert!(
                    header.contains(" 1 request · o"),
                    "{screen:?} {w}×{h}: {header}"
                );
                assert_eq!(header.contains("o to review"), w >= 78, "{header}");
            }
        }
        app.session.as_mut().unwrap().fullscreen = true;
        let mut explorer = demo_explorer_app();
        request_apply(&mut explorer);
        for app in [&mut app, &mut explorer] {
            for &(w, h) in SIZES {
                let s = render_to_string(app, w, h);
                assert!(s.lines().next().unwrap().contains(" 1 request waiting "));
            }
        }
        app.end_open_requests(RequestEnd::Reset);
        assert!(!render_to_string(&mut app, 120, 35).contains("request"));
    }

    /// Whoever presses `y` has to see where the request came from, which plan
    /// it is and what that would change, at every size and under any name.
    #[test]
    fn a_request_dialog_shows_what_is_approved() {
        let mut app = demo_app(1);
        app.modules[0].display_name = format!("{}/leaf", "deep/".repeat(12));
        request_apply(&mut app);
        app.open_oldest_request();
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in [
                "APPLY · r1 from rug ctl",
                "leaf",
                "plan 7  +2 ~0 -1",
                "[y] Run",
                "[n] Decline",
                "[any] Later",
            ] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
        // A dialog of the user's own is as it was.
        app.request_apply_confirm(&[0]);
        let s = render_to_string(&mut app, 80, 24);
        assert!(
            s.contains("Confirm APPLY") && s.contains("[any] Cancel"),
            "{s}"
        );
    }

    #[test]
    fn an_ended_request_says_so_at_all_sizes() {
        let mut app = demo_app(1);
        request_apply(&mut app);
        app.engine.plan_cache.clear();
        app.open_oldest_request();
        for &(w, h) in SIZES {
            let s = render_to_string(&mut app, w, h);
            for needle in [
                "Nothing was run.",
                "mod0",
                "Its plan has changed",
                "[any] Close",
            ] {
                assert!(s.contains(needle), "{needle:?} missing at {w}×{h}\n{s}");
            }
        }
    }

    /// `n` declines and `y` runs. Any other key puts the request back, and
    /// neither answers it in the burst that opened it.
    #[tokio::test]
    async fn only_y_and_n_answer_a_request() {
        let open = |l: &Loop| l.app.open_requests().count() == 1;
        let ctrl = KeyModifiers::CONTROL;
        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Char('o'), KeyModifiers::NONE),
            (KeyCode::Char('x'), KeyModifiers::NONE),
            (KeyCode::Char('y'), ctrl),
            (KeyCode::Char('n'), ctrl),
            (KeyCode::Char('n'), KeyModifiers::NONE),
            (KeyCode::Char('y'), KeyModifiers::NONE),
        ] {
            let mut l = Loop::new();
            request_apply(&mut l.app);
            l.type_burst("onyn");
            l.pass().unwrap();
            assert!(l.confirming() && open(&l), "the burst answered it");
            // Drawn, and then left alone for long enough.
            l.pass().unwrap();
            std::thread::sleep(CONFIRM_SETTLE);

            l.send(code, modifiers);
            l.pass().unwrap();
            assert!(l.app.modal.is_none(), "{code:?}");
            let state = &l.app.requests[0].state;
            match (code, modifiers.is_empty()) {
                (KeyCode::Char('y'), true) => assert_eq!(*state, RequestState::Approved(vec![0])),
                (KeyCode::Char('n'), true) => assert_eq!(*state, RequestState::Declined),
                _ => assert!(open(&l), "{code:?} answered the request"),
            }
            assert_eq!(
                l.app.engine.tasks.is_empty(),
                *state != RequestState::Approved(vec![0])
            );
        }
    }

    /// `n` on a dialog the user staged is just another key.
    #[test]
    fn n_still_cancels_the_users_own_dialog() {
        let mut l = Loop::new();
        request_apply(&mut l.app);
        l.app.request_destroy_confirm(&[1]);
        l.type_burst("n");
        l.pass().unwrap();
        assert!(l.app.modal.is_none());
        assert_eq!(l.app.open_requests().count(), 1);
    }

    /// Where `o` does nothing, it opens nothing behind the view either.
    #[test]
    fn o_does_nothing_under_fullscreen_output() {
        let mut l = Loop::new();
        request_apply(&mut l.app);
        l.app.session.as_mut().unwrap().fullscreen = true;
        l.type_burst("o");
        l.pass().unwrap();
        assert!(l.app.modal.is_none());
    }

    // ── Holding the output still ─────────────────────────────────────────────

    /// A running task with output `row 0`, `row 1`, …, each wide enough to wrap
    /// at 80 columns, drawn once.
    fn streaming_app(wrap: bool, fullscreen: bool) -> App {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, Vec::new());
        let s = app.session.as_mut().unwrap();
        (s.output_wrap, s.fullscreen) = (wrap, fullscreen);
        stream(&mut app, 100);
        draw_at(&mut app, 80, 24);
        app
    }

    fn stream(app: &mut App, n: usize) {
        let output = &mut app.engine.tasks.last_mut().unwrap().output_lines;
        let from = output.len();
        output.extend((from..from + n).map(|i| format!("row {i} {}", "x".repeat(90))));
    }

    /// The output pane's rows as drawn now.
    fn pane(app: &mut App) -> Vec<String> {
        let screen = render_to_string(app, 80, 24);
        let vp = app.viewport;
        let rows = screen.lines().skip(vp.output_top as usize);
        rows.take(vp.output as usize).map(String::from).collect()
    }

    fn follows(app: &mut App) -> bool {
        stream(app, 1);
        let newest = app.engine.tasks.last().unwrap().output_lines.len() - 1;
        pane(app).concat().contains(&format!("row {newest} "))
    }

    /// Text the user scrolled up to must not slide away under them, however
    /// they got there, until they scroll back to the end.
    #[test]
    fn a_scrolled_pane_stays_put_while_output_streams() {
        for (wrap, fullscreen) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut app = streaming_app(wrap, fullscreen);
            assert!(follows(&mut app));
            let scrolls: [fn(&mut App); 4] = [
                |app| assert!(app.run_scroll_output(1)),
                |app| assert!(app.run_scroll_output(app.viewport.output as i32)),
                |app| {
                    let y = app.viewport.output_top + 1;
                    handle_mouse(app, left_mouse(MouseEventKind::ScrollUp, 5, y));
                },
                App::run_scroll_to_top,
            ];
            for (i, scroll) in scrolls.into_iter().enumerate() {
                scroll(&mut app);
                let shown = pane(&mut app);
                for _ in 0..3 {
                    stream(&mut app, 25);
                    assert_eq!(pane(&mut app), shown, "{i} wrap {wrap} full {fullscreen}");
                }
            }
            app.run_scroll_output(-100_000);
            assert!(follows(&mut app));
        }
    }

    /// A new task in the row, and another row, start at the tail.
    #[test]
    fn a_new_task_is_followed_after_scrolling() {
        let mut app = streaming_app(false, false);
        app.run_scroll_to_top();
        draw_at(&mut app, 80, 24);
        attach_output(&mut app, Vec::new());
        stream(&mut app, 50);
        assert!(follows(&mut app));
    }

    /// Text being selected stays under the mouse while output arrives, also at
    /// the tail, and the pane follows again when the selection goes. A click
    /// that selects nothing leaves it following.
    #[test]
    fn selecting_holds_the_pane_still() {
        for scrolled in [false, true] {
            let mut app = streaming_app(false, false);
            if scrolled {
                app.run_scroll_output(5);
            }
            let shown = pane(&mut app);
            let y = app.viewport.output_top + 2;
            let mouse = |app: &mut App, kind: fn(MouseButton) -> MouseEventKind, x| {
                handle_mouse(app, left_mouse(kind(MouseButton::Left), x, y));
                stream(app, 10);
                assert_eq!(pane(app), shown);
            };
            mouse(&mut app, MouseEventKind::Down, 0);
            mouse(&mut app, MouseEventKind::Drag, 3);
            mouse(&mut app, MouseEventKind::Drag, 6);
            mouse(&mut app, MouseEventKind::Up, 6);
            let text = app.run_selected_text().unwrap();
            assert_eq!(text, shown[2][..6]);

            app.run_clear_selection();
            assert_eq!(follows(&mut app), !scrolled);
            app.run_scroll_to_bottom();
            draw_at(&mut app, 80, 24);
            for kind in [MouseEventKind::Down, MouseEventKind::Up] {
                handle_mouse(&mut app, left_mouse(kind(MouseButton::Left), 1, y));
            }
            assert!(follows(&mut app));
        }
    }

    // ── Output search ────────────────────────────────────────────────────────

    /// Type `query` into a new search and keep it.
    fn search(app: &mut App, query: &str) {
        app.run_search_open();
        app.run_search_edit(|q| q.push_str(query));
        app.run_search_keep();
    }

    fn search_count(app: &App) -> (Option<usize>, usize) {
        let search = app.session.as_ref().unwrap().search.as_ref();
        search.unwrap().count()
    }

    /// Screen text on the cells styled as the current match, or as another.
    fn highlighted(buffer: &ratatui::buffer::Buffer, current: bool) -> String {
        let style = if current {
            theme::search_current()
        } else {
            theme::search_match()
        };
        let area = buffer.area;
        // The keybar and header have badges of their own; look at the pane.
        let cells = buffer.content.iter().skip(area.width as usize);
        cells
            .filter(|c| Some(c.bg) == style.bg && Some(c.fg) == style.fg)
            .map(|c| c.symbol())
            .collect()
    }

    /// Screen row of the first line containing `needle`.
    fn row_showing(app: &mut App, needle: &str) -> Option<usize> {
        let screen = render_to_string(app, 80, 24);
        screen.lines().position(|l| l.contains(needle))
    }

    /// The point of the pin: a match stays where it was drawn while output
    /// pours in, also one in the last screenful, where the pane was at the tail
    /// and would have followed. The count keeps up, and scrolling down to the
    /// end follows again.
    #[test]
    fn a_match_stays_put_while_output_streams() {
        for hit in [50usize, 198] {
            let mut app = demo_app(1);
            make_session(&mut app);
            let mut lines: Vec<String> = (0..200).map(|i| format!("line {i}")).collect();
            lines[hit].push_str(" Needle");
            attach_output(&mut app, lines);
            draw_at(&mut app, 80, 24);

            search(&mut app, "nEEdle");
            let at = row_showing(&mut app, "Needle").expect("jumped to the match");
            assert_eq!(search_count(&app), (Some(1), 1));
            for burst in 0..5 {
                let more = (0..40).map(|i| format!("more {burst} {i}"));
                let output = &mut app.engine.tasks[0].output_lines;
                output.extend(more);
                output.push("a second needle".into());
                assert_eq!(row_showing(&mut app, " Needle"), Some(at), "line {hit}");
                assert_eq!(search_count(&app), (Some(1), burst + 2));
            }

            // A manual scroll is held in place too.
            app.run_scroll_output(1);
            assert_eq!(row_showing(&mut app, " Needle"), Some(at + 1));
            app.engine.tasks[0].output_lines.push("one more".into());
            assert_eq!(row_showing(&mut app, " Needle"), Some(at + 1));

            app.run_scroll_output(-10_000);
            app.engine.tasks[0].output_lines.push("the tail".into());
            assert!(row_showing(&mut app, "the tail").is_some());
        }
    }

    /// `Esc` out of the field puts the pane back; a kept search is cleared
    /// before `Esc` does anything else, and leaves the pane where it is.
    #[test]
    fn esc_clears_the_search_first() {
        let mut l = Loop::new();
        let lines = (0..100).map(|i| format!("line {i}.")).collect();
        attach_output(&mut l.app, lines);
        l.pass().unwrap();
        let shows = |app: &mut App, text: &str| render_to_string(app, 80, 24).contains(text);

        l.type_burst("/line 7.");
        l.pass().unwrap();
        assert!(shows(&mut l.app, "line 7."));
        l.send(KeyCode::Esc, KeyModifiers::NONE);
        l.pass().unwrap();
        assert!(l.app.session.as_ref().unwrap().search.is_none());
        assert!(shows(&mut l.app, "line 99."), "following the output again");

        l.type_burst("/line 7.");
        l.send(KeyCode::Enter, KeyModifiers::NONE);
        l.send(KeyCode::Enter, KeyModifiers::NONE);
        l.pass().unwrap();
        for (search, fullscreen, screen) in [
            (false, true, Screen::Run),
            (false, false, Screen::Run),
            (false, false, Screen::Select),
        ] {
            l.send(KeyCode::Esc, KeyModifiers::NONE);
            l.pass().unwrap();
            let s = l.app.session.as_ref().unwrap();
            assert_eq!(s.search.is_some(), search);
            assert_eq!(s.fullscreen, fullscreen);
            assert_eq!(l.app.screen, screen);
            if screen == Screen::Run {
                assert!(shows(&mut l.app, "line 7."));
            }
        }
    }

    /// The field takes every key, so nothing typed into it can start, quit or
    /// answer anything; and `n` still declines a request while a query is kept.
    #[test]
    fn search_keys_do_not_collide() {
        let mut l = Loop::new();
        l.type_burst("/qpad?nN*");
        l.pass().unwrap();
        let s = l.app.session.as_ref().unwrap();
        assert_eq!(s.search.as_ref().unwrap().query, "qpad?nN*");
        assert!(s.selected.is_empty() && l.app.modal.is_none());
        assert!(l.app.engine.tasks.is_empty());
        l.send(KeyCode::Enter, KeyModifiers::NONE);
        l.pass().unwrap();

        request_apply(&mut l.app);
        l.type_burst("o");
        l.pass().unwrap();
        assert!(l.confirming());
        l.pass().unwrap();
        std::thread::sleep(CONFIRM_SETTLE);
        l.type_burst("n");
        l.pass().unwrap();
        assert_eq!(l.app.requests[0].state, RequestState::Declined);
        assert!(l.app.session.as_ref().unwrap().search.is_some());
    }

    /// Without wrap a match can sit past the right edge: its line is shown from
    /// further on, the others stay, and the mouse still lands on what it shows.
    #[test]
    fn a_match_past_the_right_edge_is_brought_into_view() {
        let mut app = demo_app(1);
        make_session(&mut app);
        let long = format!("{}\x1b[31m日 nee\x1b[1mdle\x1b[0m!", "x".repeat(300));
        attach_output(&mut app, vec!["context".into(), long, "needle".into()]);
        let all = app.run_all_output_text();
        draw_at(&mut app, 80, 24);
        search(&mut app, "needle");

        for (wrap, fullscreen) in [(false, false), (true, false), (false, true)] {
            let s = app.session.as_mut().unwrap();
            (s.output_wrap, s.fullscreen) = (wrap, fullscreen);
            let buffer = draw_buffer(&mut app, 80, 24);
            assert_eq!(highlighted(&buffer, true), "needle", "wrap {wrap}");
            assert_eq!(highlighted(&buffer, false), "needle");
            assert!(render_to_string(&mut app, 80, 24).contains("context"));
        }

        app.session.as_mut().unwrap().fullscreen = false;
        let buffer = draw_buffer(&mut app, 80, 24);
        let y = app.viewport.output_top + 1;
        let row: Vec<&str> = (0..80).map(|x| buffer[(x, y)].symbol()).collect();
        let x = row.iter().position(|s| *s == "n").unwrap() as u16;
        let press = MouseEventKind::Down(MouseButton::Left);
        let drag = MouseEventKind::Drag(MouseButton::Left);
        handle_mouse(&mut app, left_mouse(press, x, y));
        handle_mouse(&mut app, left_mouse(drag, x + 6, y));
        assert_eq!(app.run_selected_text().as_deref(), Some("needle"));
        // Selected and matched are both visible, and copying sees neither.
        let cell = draw_buffer(&mut app, 80, 24)[(x, y)].clone();
        assert!(cell.modifier.contains(ratatui::style::Modifier::REVERSED));
        assert_eq!(Some(cell.bg), theme::search_current().bg);
        assert_eq!(app.run_all_output_text(), all);
    }

    /// A match broken over two wrapped rows is marked on both.
    #[test]
    fn a_wrapped_match_is_highlighted_on_every_row() {
        let mut app = demo_app(1);
        make_session(&mut app);
        attach_output(&mut app, vec![format!("{}日本needle", "x".repeat(73))]);
        app.session.as_mut().unwrap().output_wrap = true;
        search(&mut app, "本needle");
        let buffer = draw_buffer(&mut app, 80, 24);
        // The second cell of a wide char is a blank of the same style.
        assert_eq!(highlighted(&buffer, true).replace(' ', ""), "本needle");
        let y = app.viewport.output_top;
        assert_eq!(buffer[(0, y + 1)].symbol(), "d");
    }

    /// The query stays when the cursor moves to another module, which then
    /// shows its tail until `n` or `N` picks a match from there.
    #[test]
    fn a_kept_query_searches_the_next_module() {
        let mut app = demo_app(2);
        make_session(&mut app);
        attach_output(&mut app, vec!["needle".into()]);
        let lines = (0..100).map(|i| format!("needle {i}.")).collect();
        attach_output(&mut app, lines);
        let path = app.modules[1].path.clone();
        app.engine.tasks[1].module_path = path.clone();
        let latest = &mut app.session.as_mut().unwrap().first_task;
        latest.insert(app.modules[0].path.clone(), 0);
        latest.insert(path, 1);

        draw_at(&mut app, 80, 24);
        search(&mut app, "needle");
        assert_eq!(search_count(&app), (Some(1), 1));
        app.run_move_cursor(1);
        let screen = render_to_string(&mut app, 80, 24);
        assert!(screen.contains("needle 99.") && screen.contains("/needle  –/100"));
        app.run_search_step(true);
        assert_eq!(search_count(&app), (Some(100), 100));
        app.run_search_step(false);
        assert_eq!(search_count(&app), (Some(1), 100), "wraps around");
        app.run_search_step(true);
        assert_eq!(search_count(&app), (Some(100), 100));
        assert!(render_to_string(&mut app, 80, 24).contains("needle 99."));

        // Back on a row, and on one whose task was cleared, nothing is stale.
        app.run_move_cursor(-1);
        draw_at(&mut app, 80, 24);
        assert_eq!(search_count(&app), (None, 1));
        app.engine.tasks.clear();
        assert!(render_to_string(&mut app, 80, 24).contains("no matches"));
        app.run_search_step(false);
    }

    /// The query's end and the count are visible at every size, in both views.
    #[test]
    fn search_renders_at_all_sizes() {
        for &(w, h) in SIZES {
            for fullscreen in [false, true] {
                let mut app = demo_app(3);
                make_session(&mut app);
                app.session.as_mut().unwrap().fullscreen = fullscreen;
                let line = "a long resource address to look for, THE END";
                attach_output(&mut app, vec![line.into(); 3]);
                draw_at(&mut app, w, h);
                app.run_search_open();
                draw_at(&mut app, w, h);
                app.run_search_edit(|q| q.push_str(line));
                for typing in [true, false] {
                    let s = render_to_string(&mut app, w, h);
                    let ctx = format!("{w}x{h} fullscreen {fullscreen} typing {typing}\n{s}");
                    let field = s.lines().last().unwrap();
                    assert!(field.contains("/3"), "{ctx}");
                    assert!(field.contains("THE END"), "{ctx}");
                    assert_eq!(field.contains('▌'), typing, "{ctx}");
                    app.run_search_keep();
                }
            }
        }
    }

    /// Below 15 rows the board has no output pane, so searching goes fullscreen.
    #[test]
    fn search_opens_fullscreen_where_there_is_no_pane() {
        let mut l = Loop::new();
        l.term = ratatui::Terminal::new(TestBackend::new(40, 10)).unwrap();
        attach_output(&mut l.app, make_output_lines(50, 20, "END"));
        l.pass().unwrap();
        l.type_burst("n");
        l.pass().unwrap();
        assert!(!l.app.session.as_ref().unwrap().fullscreen, "no search yet");
        l.type_burst("/end");
        l.pass().unwrap();
        assert!(l.app.session.as_ref().unwrap().fullscreen);
        let s = render_to_string(&mut l.app, 40, 10);
        assert!(s.contains("aEND") && s.contains("/end▌  1/1"), "{s}");
    }
}
