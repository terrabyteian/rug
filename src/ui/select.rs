//! Select screen: the full-window module picker. `/` search, Space multi-select,
//! Enter launches the Run screen for the current targets.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::Style,
    text::{Line, Span, Text},
    widgets::{List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

use crate::app::{App, Modal, Screen};
use crate::discovery::library_hint;
use crate::ui::keybar::{first_fit, render_keybar, FIELD_HINTS, FIELD_HINT_MIN};
use crate::ui::theme;
use crate::ui::widgets::{count_spans, module_spans, path_tail, request_notice, screen_title};
use crate::ui::ScreenAction;

/// Render the Select screen into `area`, recording the list viewport height for
/// page navigation.
pub fn render(f: &mut Frame, area: Rect, app: &mut App) {
    let show_spacer = area.height >= 20;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                               // header line 1
            Constraint::Length(1),                               // header line 2
            Constraint::Length(if show_spacer { 1 } else { 0 }), // spacer
            Constraint::Min(0),                                  // module list
            Constraint::Length(1),                               // status line
            Constraint::Length(1),                               // keybar
        ])
        .split(area);
    let header1 = chunks[0];
    let header2 = chunks[1];
    let list_area = chunks[3];
    let status_area = chunks[4];
    let keybar_area = chunks[5];

    render_header(f, header1, header2, app);

    // Column width tiers (§2): ≥100 all, 80–99 drop command word, 60–79 drop
    // age, <60 name + spinner only.
    let w = area.width;
    let full = w >= 100;
    let show_age = w >= 80;
    let minimal = w < 60;

    let visible = app.visible_module_indices();
    let visible_count = visible.len();

    let mut hidden = app.multi_select.len();
    if visible.is_empty() {
        let message = if app.modules.is_empty() {
            "No root modules. Press r to rescan."
        } else if app.max_depth.is_some() {
            "No matches. Check depth and filter."
        } else {
            "No matches. Press Esc to clear filter."
        };
        let mut text = Text::styled(message, theme::dim());
        if app.modules.is_empty() && app.library_modules > 0 {
            let hint = library_hint(app.library_modules, &app.config.binary);
            text.extend(Text::styled(hint, theme::dim()));
        }
        f.render_widget(
            Paragraph::new(text).wrap(Wrap { trim: true }).centered(),
            list_area,
        );
    } else {
        let items: Vec<ListItem> = visible
            .iter()
            .enumerate()
            .map(|(pos, &real_idx)| {
                let module = &app.modules[real_idx];
                let is_cursor = pos == app.selected_module;
                let is_multi = app.multi_select.contains(&real_idx);

                if is_multi {
                    hidden -= 1;
                }
                let mut spans = module_spans(
                    &module.display_name,
                    w.saturating_sub(3) as usize,
                    is_cursor,
                    is_multi,
                );
                // Running activity indicator.
                if let Some((glyph, command)) = app.module_activity(&module.path) {
                    spans.push(Span::styled(
                        format!("  {glyph}"),
                        Style::default().fg(theme::MARK),
                    ));
                    if full {
                        spans.push(Span::styled(
                            format!(" {command}"),
                            Style::default().fg(theme::MARK),
                        ));
                    }
                }
                // Cached-plan age (with a targeted marker for partial plans).
                if show_age {
                    if let Some(entry) = app.engine.plan_cache.get(&module.path) {
                        let age = entry.age_str();
                        if entry.is_targeted() {
                            spans.push(Span::styled(
                                format!("  P:{age}·T{}", entry.targets.len()),
                                theme::plan_marker_targeted(),
                            ));
                        } else {
                            spans.push(Span::styled(format!("  P:{age}"), theme::plan_marker()));
                        }
                    }
                }
                // Last-plan resource counts.
                if !minimal {
                    if let Some(counts) = app.ready_plan_counts(&module.path) {
                        spans.extend(count_spans(counts));
                    }
                }

                let line = Line::from(spans);
                if is_cursor {
                    ListItem::new(theme::lift_fg(line)).style(theme::row_cursor())
                } else {
                    ListItem::new(line)
                }
            })
            .collect();

        let mut state = ListState::default();
        state.select(Some(
            app.selected_module.min(visible_count.saturating_sub(1)),
        ));
        f.render_stateful_widget(List::new(items), list_area, &mut state);
        app.viewport.list_offset = state.offset() as u16;
    }

    // Filtering and folding preserve marks, including ones outside this list.
    let mut status = Vec::new();
    if !app.multi_select.is_empty() {
        status.push(Span::styled(
            format!(" ● {} selected", app.multi_select.len()),
            theme::multi_select_marker(),
        ));
        if hidden > 0 {
            status.push(Span::styled(
                format!(" · {hidden} hidden"),
                theme::multi_select_item(),
            ));
        }
    } else if visible_count > 0 {
        status.push(Span::styled(
            format!(" {visible_count} visible"),
            theme::dim(),
        ));
    }
    let position = format!(
        "{} / {visible_count} ",
        (app.selected_module + 1).min(visible_count)
    );
    if status.iter().map(Span::width).sum::<usize>() + position.len() < w as usize {
        f.render_widget(
            Paragraph::new(Span::styled(position, theme::dim())).right_aligned(),
            status_area,
        );
    }
    f.render_widget(Line::from(status), status_area);

    // Keybar (or inline filter input).
    if app.filter_active {
        f.buffer_mut().set_style(keybar_area, theme::bar());
        let room = keybar_area.width.saturating_sub(2 + FIELD_HINT_MIN);
        let mut line = Line::from(vec![
            Span::styled("/", Style::default().fg(theme::ACCENT)),
            Span::raw(path_tail(&app.filter, room as usize)),
            Span::styled("▌", Style::default().fg(theme::ACCENT)),
        ]);
        let hint = first_fit(FIELD_HINTS, line.width(), keybar_area.width as usize);
        line.push_span(Span::styled(hint, theme::bar_detail()));
        f.render_widget(Paragraph::new(line), keybar_area);
    } else {
        render_keybar(
            f,
            keybar_area,
            &[
                (5, "j/k", "move"),
                (2, "space", "mark"),
                (1, "enter", "run"),
                (3, "/", "filter"),
                (7, "*", "all"),
                (4, "i/p/a/d", "act"),
                (6, "s", "state"),
                (0, "q", "quit"),
            ],
        );
    }

    app.viewport.list = list_area.height;
    app.viewport.list_top = list_area.y;
}

fn render_header(f: &mut Frame, header1: Rect, header2: Rect, app: &App) {
    let header1 = request_notice(f, header1, app.open_requests().count(), true);
    f.buffer_mut().set_style(header1, theme::bar());
    let mut title = screen_title("Select");
    let mut width =
        (header1.width as usize).saturating_sub(title.iter().map(Span::width).sum::<usize>());
    if let Some((n, running)) = app.session_indicator() {
        let label = if running > 0 {
            format!(" {running}/{n} active ")
        } else {
            format!(" {n} module{} ", if n == 1 { "" } else { "s" })
        };
        let mut resume = Line::from(vec![
            Span::styled("tab", theme::bar_key()),
            Span::raw(" resume"),
        ]);
        if resume.width() + label.len() <= width {
            let style = if running > 0 {
                theme::multi_select_marker()
            } else {
                theme::bar_detail()
            };
            resume.push_span(Span::styled(label, style));
        }
        if resume.width() <= width {
            width = width.saturating_sub(resume.width() + 1);
            f.render_widget(resume.right_aligned(), header1);
        }
    }
    title.push(Span::styled(
        path_tail(&app.root.to_string_lossy(), width),
        theme::bar_detail(),
    ));
    f.render_widget(Line::from(title), header1);

    let n = app.modules.len();
    let mut details = vec![
        Span::styled(format!(" {}", app.config.binary), theme::command_text()),
        Span::styled(" · ", theme::dim()),
        Span::raw(format!("{n} module{}", if n == 1 { "" } else { "s" })),
    ];
    if let Some(d) = app.max_depth {
        details.push(Span::styled(format!(" · [depth:{d}]"), theme::app_title()));
    }
    if !app.filter.is_empty() {
        details.push(Span::styled(
            format!(" · [/{}]", app.filter),
            theme::app_title(),
        ));
    }
    f.render_widget(Line::from(details), header2);
}

/// Handle a key on the Select screen. Filter input is handled internally.
pub fn handle_key(app: &mut App, key: KeyEvent) -> ScreenAction {
    // Inline filter input mode.
    if app.filter_active {
        match key.code {
            KeyCode::Esc => {
                app.filter_active = false;
                app.filter.clear();
                app.clamp_module_selection();
            }
            KeyCode::Enter => {
                app.filter_active = false;
            }
            KeyCode::Backspace => {
                app.filter.pop();
                app.clamp_module_selection();
            }
            KeyCode::Char(c) => {
                app.filter.push(c);
                app.clamp_module_selection();
            }
            _ => {}
        }
        return ScreenAction::None;
    }

    match key.code {
        KeyCode::Char('q') => return ScreenAction::Quit,
        KeyCode::Char('?') => app.modal = Some(Modal::Help(0)),

        // Navigation.
        KeyCode::Char('j') | KeyCode::Down => {
            app.move_module_selection(1);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.move_module_selection(-1);
        }
        KeyCode::PageDown => {
            app.move_module_selection(app.viewport.list.max(1) as i32);
        }
        KeyCode::PageUp => {
            app.move_module_selection(-(app.viewport.list.max(1) as i32));
        }
        KeyCode::Char('g') => {
            app.selected_module = 0;
        }
        KeyCode::Char('G') => {
            let count = app.visible_module_indices().len();
            if count > 0 {
                app.selected_module = count - 1;
            }
        }

        // Selection.
        KeyCode::Char(' ') => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.range_select();
            } else {
                app.toggle_multi_select();
            }
        }
        KeyCode::Char('*') => app.toggle_select_all_visible(),
        KeyCode::Char('c') => {
            app.multi_select.clear();
            app.max_depth = None;
        }

        // Filter.
        KeyCode::Char('/') => {
            app.filter_active = true;
            app.filter.clear();
        }
        KeyCode::Esc => {
            app.filter.clear();
            app.clamp_module_selection();
        }

        // Depth limiter.
        KeyCode::Char('[') => app.decrease_depth(),
        KeyCode::Char(']') => app.increase_depth(),

        // Refresh / reset.
        KeyCode::Char('r') => {
            // Best effort: the old list stays if it fails.
            let _ = app.refresh_modules();
        }
        KeyCode::Char('R') => app.request_reset_confirm(),

        // Review what `rug ctl` asked for.
        KeyCode::Char('o') => app.open_oldest_request(),

        // State explorer for the highlighted module.
        KeyCode::Char('s') => {
            if let Some(&idx) = app.visible_module_indices().get(app.selected_module) {
                app.open_state_explorer(idx);
            }
        }

        // Enter → Run for the current targets.
        KeyCode::Enter => app.enter_run(),
        // Tab → resume the existing session (no-op if none).
        KeyCode::Tab => {
            if app.session.is_some() {
                app.screen = Screen::Run;
            }
        }

        // Action shortcuts: enter Run for the current targets, then trigger the
        // action all-scope by delegating the same key to the Run handler.
        KeyCode::Char('i')
        | KeyCode::Char('u')
        | KeyCode::Char('p')
        | KeyCode::Char('a')
        | KeyCode::Char('d')
        | KeyCode::Char('U') => {
            app.enter_run();
            if app.screen == Screen::Run {
                return crate::ui::run::handle_key(app, key);
            }
        }

        _ => {}
    }

    ScreenAction::None
}
