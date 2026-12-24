//! Run screen: a status board of the session's modules over a live output pane
//! for the highlighted module. Actions run on the whole session (or a board
//! subset); Esc returns to Select while tasks keep running.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
    Frame,
};

use crate::app::App;
use crate::output_search::OutputSearch;
use crate::task::{Origin, Task, TaskStatus};
use crate::ui::keybar::{first_fit, render_keybar, FIELD_HINTS, FIELD_HINT_MIN};
use crate::ui::layout::{Breakpoints, HeightTier, WidthTier};
use crate::ui::output_layout;
use crate::ui::theme;
use crate::ui::widgets::{count_spans, module_spans, path_tail, request_notice, screen_title};
use crate::ui::ScreenAction;
use unicode_width::UnicodeWidthStr;

/// Render the Run screen (non-fullscreen).
pub fn render(f: &mut Frame, area: Rect, app: &mut App) {
    let bp = Breakpoints::of(area);
    let Some(session) = app.session.as_ref() else {
        return;
    };
    let n = session.modules.len() as u16;

    let show_col_header = matches!(bp.h, HeightTier::H1 | HeightTier::H2);
    let drop_output = matches!(bp.h, HeightTier::H4);

    if drop_output {
        render_collapsed(f, area, app, bp);
        return;
    }

    let col_h: u16 = if show_col_header { 1 } else { 0 };
    let avail = area.height.saturating_sub(3); // header, separator, keybar
    let board_budget = match bp.h {
        HeightTier::H1 => avail.saturating_mul(2).saturating_div(5).max(5),
        HeightTier::H2 => (avail / 3).max(4),
        HeightTier::H3 => 5,
        HeightTier::H4 => avail,
    };
    let mut board_section = (n + col_h)
        .min(board_budget)
        .max(col_h + 1)
        .min(avail.max(1));
    // H2 (20–29 rows): keep the output pane at least 6 rows tall.
    if matches!(bp.h, HeightTier::H2) {
        board_section = board_section
            .min(avail.saturating_sub(6))
            .max(col_h + 1)
            .min(avail.max(1));
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),             // header
            Constraint::Length(board_section), // col header + board list
            Constraint::Length(1),             // separator
            Constraint::Min(0),                // output pane
            Constraint::Length(1),             // keybar
        ])
        .split(area);
    let header_area = chunks[0];
    let board_area = chunks[1];
    let sep_area = chunks[2];
    let output_area = chunks[3];
    let keybar_area = chunks[4];

    let back_shown = render_header(f, header_area, app);

    // Split the board section into optional column header + list.
    let (col_area, list_area) = if show_col_header {
        let bc = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(board_area);
        (Some(bc[0]), bc[1])
    } else {
        (None, board_area)
    };
    // Computed once per frame so the column header and every board row draw
    // their columns from the same x-positions (see `BoardLayout`).
    let layout = BoardLayout::compute(app, session, bp.w);
    if let Some(col_area) = col_area {
        render_col_header(f, col_area, bp.w, &layout);
    }
    let board_offset = render_board(f, list_area, app, bp.w, &layout);

    render_separator(f, sep_area, app);
    render_output(f, output_area, app);
    render_run_keybar(f, keybar_area, app, back_shown);

    // Record viewport heights + regions for page scrolling and mouse hit-testing.
    app.viewport.output = output_area.height;
    app.viewport.board = list_area.height;
    app.viewport.board_top = list_area.y;
    app.viewport.board_offset = board_offset;
    app.viewport.output_top = output_area.y;
    app.viewport.output_left = output_area.x;
    app.viewport.output_width = output_area.width;
}

/// H4 layout: no output pane; board fills the space with a one-line status
/// tail for the cursor module.
fn render_collapsed(f: &mut Frame, area: Rect, app: &mut App, bp: Breakpoints) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(0),    // board list
            Constraint::Length(1), // status tail
            Constraint::Length(1), // keybar
        ])
        .split(area);

    let back_shown = render_header(f, chunks[0], app);
    // `render_collapsed` is only reached once the caller has confirmed a
    // session exists; the `unwrap_or_default` is just a defensive fallback.
    let layout = app
        .session
        .as_ref()
        .map(|s| BoardLayout::compute(app, s, bp.w))
        .unwrap_or_default();
    let board_offset = render_board(f, chunks[1], app, bp.w, &layout);

    // No pane to lay out, but the keybar shows the match count.
    let wrap = app.session.as_ref().is_some_and(|s| s.output_wrap);
    app.sync_output_layout(area.width, wrap);

    // Status tail: last output line of the cursor module.
    let last = app
        .run_output_lines()
        .last()
        .map(|l| crate::util::strip_ansi(l))
        .unwrap_or_default();
    let tail = Line::from(vec![
        Span::styled(
            format!(
                "{} ",
                truncate(&last, area.width.saturating_sub(12) as usize)
            ),
            theme::dim(),
        ),
        Span::styled("⏎ output", theme::dim()),
    ]);
    f.render_widget(Paragraph::new(tail), chunks[2]);
    render_run_keybar(f, chunks[3], app, back_shown);

    app.viewport.board = chunks[1].height;
    app.viewport.output = 1;
    app.viewport.board_top = chunks[1].y;
    app.viewport.board_offset = board_offset;
    // No scrollable output pane in the collapsed layout: keep wheel events on
    // the board by placing the output region past the bottom of the screen.
    app.viewport.output_top = u16::MAX;
    app.viewport.output_width = 0;
}

/// Returns whether there was room to say how to leave.
fn render_header(f: &mut Frame, area: Rect, app: &App) -> bool {
    let Some(session) = app.session.as_ref() else {
        return false;
    };
    let n = session.modules.len();

    // Tally display-task states across the session. A row with an earlier
    // failure counts as failed besides.
    let mut running = 0usize;
    let mut ok = 0usize;
    let failed = app.run_failed_rows().len();
    for m in &session.modules {
        if let Some((t, _)) = app.display_task_for(&m.path) {
            match t.status {
                TaskStatus::Running | TaskStatus::Pending | TaskStatus::Cancelling => running += 1,
                TaskStatus::Success => ok += 1,
                TaskStatus::Failed | TaskStatus::Cancelled => {}
            }
        }
    }

    let area = request_notice(f, area, app.open_requests().count(), true);
    f.buffer_mut().set_style(area, theme::bar());
    let mut header = screen_title("Run");
    let marked = session.selected.len();
    if marked > 0 {
        header.push(Span::styled(
            format!("{marked}/{n} selected"),
            theme::multi_select_marker(),
        ));
    } else {
        // What a lowercase key would reach, then the rows it passes by.
        let guests = session.modules.iter().filter(|m| m.guest).count();
        let own = n - guests;
        header.push(Span::raw(format!(
            "{own} module{}",
            if own == 1 { "" } else { "s" }
        )));
        if guests > 0 {
            header.push(Span::styled(format!(" +{guests}"), theme::dim()));
        }
    }
    let wide = area.width >= 60;
    for (count, icon, label, color) in [
        (failed, "✗", "failed", theme::ERR),
        (running, "◐", "active", theme::MARK),
        (ok, "✓", "done", theme::OK),
    ] {
        if count > 0 {
            let suffix = if wide {
                format!(" {label}")
            } else {
                String::new()
            };
            header.push(Span::styled(
                format!("  {icon}{count}{suffix}"),
                theme::title().fg(theme::lift_color(color)),
            ));
        }
    }
    let header = Line::from(header);
    let free = (area.width as usize).saturating_sub(header.width());
    let mut right = Vec::new();
    if free >= 18 {
        let secs = session.created_at.elapsed().as_secs();
        right.push(Span::styled(
            format!("{:02}:{:02}  ", secs / 60, secs % 60),
            theme::bar_detail(),
        ));
    }
    let back_shown = free >= 10;
    if back_shown {
        right.extend(theme::key_hint("esc", "back"));
    }
    f.render_widget(header, area);
    f.render_widget(Line::from(right).right_aligned(), area);
    back_shown
}

/// Fixed width of the padded TIME/elapsed column (rows and header agree).
const ELAPSED_W: usize = 6;

/// Column widths shared by `render_col_header` and `board_row`, computed once
/// per frame so every x-position comes from this one source of truth instead
/// of each function guessing its own padding.
///
/// Each width floors at its header word's length (`MODULE`/`COMMAND`/`STATUS`)
/// so a short column's title never overflows into the next column.
#[derive(Debug, Clone, Copy, Default)]
struct BoardLayout {
    /// MODULE column: longest module name in the session, clamped to a
    /// per-tier cap; names longer than the cap are truncated with '…'.
    name_w: usize,
    /// COMMAND column (command + optional `·T{n}` chip). Meaningful on
    /// W1/W2 only — 0 elsewhere, where the column isn't shown.
    cmd_w: usize,
    /// STATUS column: icon + space + longest status word on W1; on W2-W4
    /// the row only shows the icon, so this is just wide enough for the
    /// "STATUS" header word.
    status_w: usize,
}

impl BoardLayout {
    const NAME_MIN: usize = 6; // len("MODULE")
    const CMD_MIN: usize = 7; // len("COMMAND")
    const STATUS_MIN: usize = 6; // len("STATUS")

    fn compute(app: &App, session: &crate::app::RunSession, w: WidthTier) -> Self {
        let name_cap: usize = match w {
            WidthTier::W1 => 36,
            WidthTier::W2 => 28,
            WidthTier::W3 => 24,
            WidthTier::W4 => 16,
        };
        let name_w = session
            .modules
            .iter()
            .map(|m| m.name.width())
            .max()
            .unwrap_or(0)
            .clamp(Self::NAME_MIN, name_cap);

        let show_command = matches!(w, WidthTier::W1 | WidthTier::W2);
        let cmd_w = if show_command {
            session
                .modules
                .iter()
                .map(|m| {
                    let shown = app.display_task_for(&m.path);
                    let shown = shown.map_or(1, |(t, _)| command_group_len(t));
                    let queued = app.engine.queued_task(&m.path);
                    shown + queued.map_or(0, |t| queued_label(t).chars().count())
                })
                .max()
                .unwrap_or(0)
                .max(Self::CMD_MIN)
        } else {
            0
        };

        let status_w = if matches!(w, WidthTier::W1) {
            (2 + status_word_max_len()).max(Self::STATUS_MIN)
        } else {
            Self::STATUS_MIN
        };

        Self {
            name_w,
            cmd_w,
            status_w,
        }
    }
}

/// Cell width of a task's command group: the command string plus its
/// `·T{n}` chip when the task has targets and its `·ctl` tag when `rug ctl`
/// started it. Shared by `BoardLayout::compute` (sizing) and `board_row`
/// (padding).
fn command_group_len(t: &Task) -> usize {
    let mut n = t.command.chars().count();
    if !t.targets.is_empty() {
        n += format!("\u{b7}T{}", t.targets.len()).chars().count();
    }
    n + CTL_TAG.chars().count() * usize::from(t.origin == Origin::Ctl)
}

/// ` +plan`: what runs in the module after the task its row shows.
fn queued_label(t: &Task) -> String {
    format!(" +{}", cmd_label(t))
}

/// Marks a task `rug ctl` started, after its command.
const CTL_TAG: &str = "\u{b7}ctl";

fn render_col_header(f: &mut Frame, area: Rect, w: WidthTier, layout: &BoardLayout) {
    // 3-space prefix mirrors the row's cursor bar (1 cell) + multi-select
    // mark (2 cells); each title then sits over the column `board_row` pads
    // to the same width.
    let mut text = format!("   {:<name_w$}", "MODULE", name_w = layout.name_w);
    match w {
        WidthTier::W1 | WidthTier::W2 => text.push_str(&format!(
            "  {:<cmd_w$}  {:<status_w$}  {:<time_w$}  CHANGES",
            "COMMAND",
            "STATUS",
            "TIME",
            cmd_w = layout.cmd_w,
            status_w = layout.status_w,
            time_w = ELAPSED_W,
        )),
        WidthTier::W3 => text.push_str(&format!(
            "  {:<status_w$}  TIME",
            "STATUS",
            status_w = layout.status_w,
        )),
        WidthTier::W4 => text.push_str("  STATUS"),
    }
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(text, theme::col_header()))),
        area,
    );
}

/// Render the board list and return its scroll offset (for mouse hit-testing).
fn render_board(f: &mut Frame, area: Rect, app: &App, w: WidthTier, layout: &BoardLayout) -> u16 {
    let Some(session) = app.session.as_ref() else {
        return 0;
    };

    let items: Vec<ListItem> = session
        .modules
        .iter()
        .enumerate()
        .map(|(pos, sm)| {
            let is_cursor = pos == session.cursor;
            let is_multi = session.selected.contains(&pos);
            let display = app.display_task_for(&sm.path);
            let line = board_row(app, sm, is_cursor, is_multi, display, w, layout);
            if is_cursor {
                ListItem::new(theme::lift_fg(line)).style(theme::row_cursor())
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    let mut state = ListState::default();
    if !session.modules.is_empty() {
        state.select(Some(session.cursor));
    }
    f.render_stateful_widget(List::new(items), area, &mut state);
    state.offset() as u16
}

fn board_row(
    app: &App,
    sm: &crate::app::SessionModule,
    is_cursor: bool,
    is_multi: bool,
    display: Option<(&Task, bool)>,
    w: WidthTier,
    layout: &BoardLayout,
) -> Line<'static> {
    let mut spans = module_spans(&sm.name, layout.name_w, is_cursor, is_multi);
    // A guest row shows that lowercase keys pass it by, until it is marked.
    if sm.guest && !is_multi {
        spans[1] = Span::styled("+ ", theme::dim());
        if let Some(leaf) = spans.last_mut() {
            leaf.style = theme::muted();
        }
    }
    let used = spans.iter().map(Span::width).sum::<usize>();
    spans.push(Span::raw(
        " ".repeat((3 + layout.name_w).saturating_sub(used)),
    ));

    let task = display.map(|(t, _)| t);
    let is_prev = display.map(|(_, p)| p).unwrap_or(false);
    let queued = app.engine.queued_task(&sm.path);

    let show_command = matches!(w, WidthTier::W1 | WidthTier::W2);
    let show_word = matches!(w, WidthTier::W1);
    let show_elapsed = !matches!(w, WidthTier::W4);
    let show_counts = matches!(w, WidthTier::W1 | WidthTier::W2);
    let show_extras = matches!(w, WidthTier::W1); // P:{age}, ·prev

    // Command (+ target chip: describes the task itself, shown while running
    // and in the finished result row — distinct from the CACHED-PLAN P:{age}·T
    // badge below, which describes the plan-cache entry). Padded as a group
    // to `cmd_w` so the STATUS column starts at the same x on every row.
    if show_command {
        let cmd = task
            .map(|t| t.command.clone())
            .unwrap_or_else(|| "—".to_string());
        let mut content_w = task.map(command_group_len).unwrap_or(cmd.chars().count());
        spans.push(Span::styled(format!("  {cmd}"), theme::command_text()));
        if let Some(t) = task {
            if !t.targets.is_empty() {
                spans.push(Span::styled(
                    format!("·T{}", t.targets.len()),
                    theme::plan_marker_targeted(),
                ));
            }
            if t.origin == Origin::Ctl {
                spans.push(Span::styled(CTL_TAG, theme::dim()));
            }
        }
        if let Some(label) = queued.map(queued_label) {
            content_w += label.chars().count();
            spans.push(Span::styled(label, theme::dim()));
        }
        let pad = layout.cmd_w.saturating_sub(content_w);
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
    }

    // Status icon (+ word), padded as a group to `status_w`.
    let (icon, word, style) = status_parts(app, task);
    spans.push(Span::styled(format!("  {icon}"), style));
    let mut status_content_w = icon.chars().count();
    if show_word {
        spans.push(Span::styled(format!(" {word}"), style));
        status_content_w += 1 + word.chars().count();
    }
    // Where there is no room for the command.
    if queued.is_some() && !show_command {
        spans.push(Span::styled("+", theme::dim()));
        status_content_w += 1;
    }
    let pad = layout.status_w.saturating_sub(status_content_w);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }

    // Elapsed, padded to a fixed width — empty when there's no elapsed time
    // yet, so counts/badges after it still line up on every row.
    if show_elapsed {
        let e = task.map(|t| t.elapsed_str()).unwrap_or_default();
        let pad = " ".repeat(ELAPSED_W.saturating_sub(e.chars().count()));
        spans.push(Span::styled(format!("  {e}{pad}"), theme::dim()));
    }

    // Before the counts, which are cut off first on a narrow row.
    if let Some(failed) = app.earlier_failure(&sm.path) {
        spans.push(Span::styled(
            format!("  ✗{}", cmd_label(failed)),
            theme::status_style(&failed.status),
        ));
    }

    // Resource counts.
    if show_counts {
        if let Some(t) = task {
            if let Some(counts) = &t.resource_counts {
                spans.extend(count_spans(counts));
            }
        }
    }

    // Cached-plan age + prev tag.
    if show_extras {
        if let Some(entry) = app.engine.plan_cache.get(&sm.path) {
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
        if is_prev {
            spans.push(Span::styled("  ·prev", theme::dim()));
        }
    }

    Line::from(spans)
}

/// (icon, word, style) for a board row's display task.
fn status_parts(app: &App, task: Option<&Task>) -> (String, &'static str, Style) {
    let Some(t) = task else {
        return ("·".to_string(), status_word(None), theme::dim());
    };
    let style = theme::status_style(&t.status);
    let icon = match t.status {
        TaskStatus::Pending => "○".to_string(),
        TaskStatus::Running | TaskStatus::Cancelling => {
            theme::spinner(app.spinner_tick).to_string()
        }
        TaskStatus::Success => "✓".to_string(),
        TaskStatus::Failed => "✗".to_string(),
        TaskStatus::Cancelled => "⊘".to_string(),
    };
    (icon, status_word(Some(&t.status)), style)
}

/// The status word `status_parts` shows for a task's status (or "—" when
/// idle) — pulled out so `BoardLayout::compute` can size the STATUS column
/// from the same source instead of duplicating the word list.
fn status_word(status: Option<&TaskStatus>) -> &'static str {
    match status {
        None => "—",
        Some(TaskStatus::Pending) => "queued",
        Some(TaskStatus::Running) => "running",
        Some(TaskStatus::Cancelling) => "cancelling",
        Some(TaskStatus::Success) => "done",
        Some(TaskStatus::Failed) => "failed",
        Some(TaskStatus::Cancelled) => "cancelled",
    }
}

/// Longest word `status_word` can produce, across every status plus the
/// idle "—" case — used to size the STATUS column on W1.
fn status_word_max_len() -> usize {
    [
        None,
        Some(TaskStatus::Pending),
        Some(TaskStatus::Running),
        Some(TaskStatus::Cancelling),
        Some(TaskStatus::Success),
        Some(TaskStatus::Failed),
        Some(TaskStatus::Cancelled),
    ]
    .iter()
    .map(|s| status_word(s.as_ref()).chars().count())
    .max()
    .unwrap_or(0)
}

fn render_separator(f: &mut Frame, area: Rect, app: &App) {
    let Some(module) = app.session.as_ref().and_then(|s| s.modules.get(s.cursor)) else {
        return;
    };
    let mut title = vec![
        Span::styled(" Output ", theme::badge()),
        Span::styled(format!(" {} ", module.name), theme::title()),
    ];
    if let Some(task) = app.run_output_task() {
        title.push(Span::styled(
            format!(" {} ", cmd_label(task)),
            theme::command_text(),
        ));
        title.push(Span::styled(
            format!("{} ", status_word(Some(&task.status))),
            theme::status_style(&task.status),
        ));
    }
    if let Some(label) = failed_output_hint(app) {
        let mut hint = vec![Span::raw(" ")];
        hint.extend(theme::key_hint("e", &format!("{label} ")));
        let width = title.iter().chain(&hint).map(Span::width).sum::<usize>();
        if width <= area.width as usize {
            title.extend(hint);
        }
    }
    f.render_widget(
        Block::default()
            .borders(Borders::TOP)
            .border_style(theme::dim())
            .title(Line::from(title)),
        area,
    );
}

/// What `e` turns the output pane to: `failed destroy`, then `back to plan`.
fn failed_output_hint(app: &App) -> Option<String> {
    let path = app.run_cursor_path()?;
    let failed = app.earlier_failure(&path)?;
    if app.run_display_task_id() == Some(failed.id) {
        let (task, _) = app.display_task_for(&path)?;
        Some(format!("back to {}", cmd_label(task)))
    } else {
        Some(format!("failed {}", cmd_label(failed)))
    }
}

/// A task's command with its target-count suffix and `·ctl` tag
/// (`apply·T2`, `plan·ctl`), for the plain (unstyled) titles in the
/// separator and fullscreen headers.
fn cmd_label(t: &Task) -> String {
    let mut label = t.command.clone();
    if !t.targets.is_empty() {
        label.push_str(&format!("·T{}", t.targets.len()));
    }
    if t.origin == Origin::Ctl {
        label.push_str(CTL_TAG);
    }
    label
}

/// Render the output pane: exactly the rows the viewport can show, built by
/// `output_layout::visible_lines` (no `Paragraph::scroll`/`wrap` — the layout
/// cache already accounts for wrapped display rows, not source lines).
///
/// Content shorter than the pane stays top-anchored (`max_scroll == 0` forces
/// `first_row == 0` regardless of a stale `scroll`).
fn render_output(f: &mut Frame, area: Rect, app: &mut App) {
    let first_row = app.place_output(area.width, area.height);

    if app.output_layout.total_rows() == 0 && app.run_display_task_id().is_none() {
        let scope = if app.session.as_ref().is_some_and(|s| !s.selected.is_empty()) {
            "plan selected"
        } else {
            "plan all"
        };
        let mut hint = theme::key_hint("p", scope);
        hint.push(Span::raw("    "));
        hint.extend(theme::key_hint("P", "plan highlighted"));
        f.render_widget(
            Line::from(hint).centered(),
            Rect {
                y: area.y + area.height / 2,
                height: 1,
                ..area
            },
        );
        return;
    }

    f.render_widget(
        Paragraph::new(output_rows(app, first_row, area.height)),
        area,
    );
}

/// The rows of a pane `height` rows tall, from the display row
/// `App::place_output` returned.
fn output_rows(app: &App, first_row: usize, height: u16) -> Vec<Line<'static>> {
    output_layout::visible_lines(
        app.run_output_lines(),
        &app.output_layout,
        first_row,
        height as usize,
        run_selection_arg(app),
        run_search(app),
    )
}

fn run_search(app: &App) -> Option<&OutputSearch> {
    app.session.as_ref().and_then(|s| s.search.as_ref())
}

/// The search field or the kept query, then `3/17`. A query too long for
/// `width` loses its start, so the end being typed and the count stay visible.
fn search_line(search: &OutputSearch, width: u16) -> Line<'static> {
    let count = match search.count() {
        _ if search.query.is_empty() => String::new(),
        (_, 0) => "  no matches".to_string(),
        (None, n) => format!("  –/{n}"),
        (Some(i), n) => format!("  {i}/{n}"),
    };
    let cursor = if search.typing { "▌" } else { "" };
    let room = (width as usize).saturating_sub(1 + cursor.width() + count.width());
    let accent = Style::default().fg(theme::ACCENT);
    Line::from(vec![
        Span::styled("/", accent),
        Span::raw(path_tail(&search.query, room)),
        Span::styled(cursor, accent),
        Span::styled(count, theme::title()),
    ])
}

/// The current selection, validated for `visible_lines`: `None` unless it's
/// non-empty and still anchored to the module's current display task.
fn run_selection_arg(app: &App) -> Option<(crate::app::SelPos, crate::app::SelPos)> {
    let display_task = app.run_display_task_id();
    app.session
        .as_ref()
        .and_then(|s| s.selection)
        .filter(|sel| !sel.is_empty() && sel.task == display_task)
        .map(|sel| sel.ordered())
}

/// Fullscreen output for the highlighted module. Same row-building approach
/// as `render_output`; geometry is measured against the bordered block's
/// inner rect.
pub fn render_fullscreen_output(f: &mut Frame, area: Rect, app: &mut App) {
    let block = crate::ui::widgets::panel(theme::overlay_border_accent());
    let inner = block.inner(area);
    let title = app
        .run_cursor_path()
        .and_then(|p| {
            let name = app
                .session
                .as_ref()
                .and_then(|s| s.modules.iter().find(|m| m.path == p))
                .map(|m| m.name.clone());
            let cmd = app.run_output_task().map(cmd_label);
            let hint = failed_output_hint(app).map(|h| format!("· e {h} "));
            name.map(|n| {
                let cmd = cmd.unwrap_or_else(|| "—".to_string());
                let title = format!(" {n} · {cmd} ");
                let hint = hint.filter(|h| title.width() + h.width() <= inner.width as usize);
                title + &hint.unwrap_or_default()
            })
        })
        .unwrap_or_else(|| " output ".to_string());

    let first_row = app.place_output(inner.width, inner.height);
    let rows = output_rows(app, first_row, inner.height);

    let scrolled = app.session.as_ref().is_some_and(|s| s.output_scroll > 0);
    let scroll_tag = if scrolled { " [↑ scrolled]" } else { "" };
    let mut block = block.title(format!("{title}{scroll_tag}"));
    // There is no keybar here, so the search goes in the bottom border.
    if let Some(search) = run_search(app) {
        let width = inner.width.saturating_sub(2);
        let mut line = search_line(search, width.saturating_sub(FIELD_HINT_MIN));
        let hints = if search.typing {
            FIELD_HINTS
        } else {
            &["  n/N next/prev · esc clear", "  esc clear"]
        };
        let hint = first_fit(hints, line.width(), width as usize);
        line.spans.insert(0, Span::raw(" "));
        line.push_span(Span::raw(format!("{hint} ")));
        block = block.title_bottom(line);
    }
    f.render_widget(Paragraph::new(rows).block(block), area);

    app.viewport.output = inner.height;
    app.viewport.output_top = inner.y;
    app.viewport.output_left = inner.x;
    app.viewport.output_width = inner.width;
}

/// The Run keybar. An open search field replaces it, and a kept search sits in
/// front of the hints. `back_shown`: the header says already how to leave.
fn render_run_keybar(f: &mut Frame, area: Rect, app: &App, back_shown: bool) {
    let mut hints = Vec::new();
    let mut hint_area = area;
    if let Some(search) = run_search(app) {
        f.buffer_mut().set_style(area, theme::bar());
        if search.typing {
            let mut line = search_line(search, area.width.saturating_sub(FIELD_HINT_MIN));
            let hint = first_fit(FIELD_HINTS, line.width(), area.width as usize);
            line.push_span(Span::styled(hint, theme::bar_detail()));
            f.render_widget(line, area);
            return;
        }
        // 19 = `esc clear` and the help hint, each after a gap.
        let line = search_line(search, area.width.saturating_sub(19));
        hint_area.x += line.width() as u16 + 2;
        hint_area.width = hint_area.width.saturating_sub(line.width() as u16 + 2);
        f.render_widget(line, area);
        hints.extend([(1, "n/N", "next/prev"), (0, "esc", "clear")]);
    } else if !back_shown {
        hints.push((0, "esc", "back"));
    }
    hints.extend([
        (2, "p", "plan"),
        (3, "a", "apply"),
        (7, "i", "init"),
        (8, "d", "destroy"),
    ]);
    if !app.run_failed_rows().is_empty() {
        hints.push((6, "f/F", "failed"));
    }
    hints.extend([
        (9, "space", "subset"),
        (5, "C", "cancel"),
        (4, "enter", "output"),
        (10, "/", "search"),
        (11, "P/A", "one"),
        (12, "y/Y", "copy"),
        (13, "s", "state"),
    ]);
    render_keybar(f, hint_area, &hints);
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Handle a key in the open search field, which takes all of them.
pub fn handle_search_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => {
            app.run_search_clear();
        }
        KeyCode::Enter => app.run_search_keep(),
        KeyCode::Backspace => app.run_search_edit(|query| {
            query.pop();
        }),
        KeyCode::Char(c) => app.run_search_edit(|query| query.push(c)),
        _ => {}
    }
}

/// The search keys the board view and fullscreen output share. Returns whether
/// `key` was one: `Esc` is only while there is a search to clear.
pub fn handle_search_key(app: &mut App, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('/') => app.run_search_open(),
        KeyCode::Char('n') => app.run_search_step(false),
        KeyCode::Char('N') => app.run_search_step(true),
        KeyCode::Esc => return app.run_search_clear(),
        _ => return false,
    }
    // A terminal too short for the output pane shows matches in fullscreen.
    let no_pane = app.viewport.output_top == u16::MAX;
    if let Some(s) = app.session.as_mut() {
        s.fullscreen |= no_pane && s.search.is_some();
    }
    true
}

/// Handle a key on the Run screen.
///
/// Scope rule for all lowercase action keys: the board multi-selected subset if
/// non-empty, else ALL session modules. The Shift variant (I/P/A/D) targets the
/// highlighted row only.
pub fn handle_key(app: &mut App, key: KeyEvent) -> ScreenAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    if handle_search_key(app, key) {
        return ScreenAction::None;
    }

    match key.code {
        KeyCode::Char('q') => return ScreenAction::Quit,
        KeyCode::Char('?') => app.modal = Some(crate::app::Modal::Help(0)),
        KeyCode::Esc => {
            if app.session.as_ref().is_some_and(|s| s.selection.is_some()) {
                app.run_clear_selection();
            } else {
                app.screen = crate::app::Screen::Select;
            }
        }

        // Board cursor.
        KeyCode::Char('j') | KeyCode::Down => {
            app.run_move_cursor(1);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.run_move_cursor(-1);
        }
        KeyCode::Char('g') => {
            let n = session_len(app);
            app.run_move_cursor(-n);
        }
        KeyCode::Char('G') => {
            let n = session_len(app);
            app.run_move_cursor(n);
        }

        KeyCode::Char('f') => app.run_move_to_failed(false),
        KeyCode::Char('F') => app.run_move_to_failed(true),
        KeyCode::Char('e') => app.run_toggle_failed_output(),

        // Output scroll.
        KeyCode::PageDown => {
            app.run_scroll_output(-(app.viewport.output.max(1) as i32));
        }
        KeyCode::PageUp => {
            app.run_scroll_output(app.viewport.output.max(1) as i32);
        }

        // Board selection.
        KeyCode::Char(' ') => {
            if ctrl {
                app.run_board_range();
            } else {
                app.run_board_toggle();
            }
        }
        KeyCode::Char('*') => app.run_board_toggle_all(),
        KeyCode::Char('!') => app.run_board_mark_failed(),
        KeyCode::Char('c') => app.run_board_clear(),

        // Fullscreen output.
        KeyCode::Enter => {
            if let Some(s) = app.session.as_mut() {
                s.fullscreen = true;
            }
        }
        // Toggle output wrap.
        KeyCode::Char('w') => {
            if let Some(s) = app.session.as_mut() {
                s.output_wrap = !s.output_wrap;
            }
        }
        // Review what `rug ctl` asked for.
        KeyCode::Char('o') => app.open_oldest_request(),
        // State explorer for the cursor module.
        KeyCode::Char('s') => {
            if let Some(idx) = app.run_highlight_index() {
                app.open_state_explorer(idx);
            }
        }

        // Terraform actions — scope = subset-or-all; Shift = highlighted.
        KeyCode::Char('i') => {
            let t = app.run_scope_indices();
            let ids = app.enqueue_command("init", vec![], &t, Origin::User);
            app.record_session_tasks(&ids);
        }
        KeyCode::Char('I') => {
            let t = highlight(app);
            let ids = app.enqueue_command("init", vec![], &t, Origin::User);
            app.record_session_tasks(&ids);
        }
        KeyCode::Char('p') => {
            let t = app.run_scope_indices();
            let ids = app.enqueue_plan(&t, Origin::User);
            app.record_session_tasks(&ids);
        }
        KeyCode::Char('P') => {
            let t = highlight(app);
            let ids = app.enqueue_plan(&t, Origin::User);
            app.record_session_tasks(&ids);
        }
        KeyCode::Char('a') => {
            let t = app.run_scope_indices();
            app.request_apply_confirm(&t);
        }
        KeyCode::Char('A') => {
            let t = highlight(app);
            app.request_apply_confirm(&t);
        }
        KeyCode::Char('d') => {
            let t = app.run_scope_indices();
            app.request_destroy_confirm(&t);
        }
        KeyCode::Char('D') => {
            let t = highlight(app);
            app.request_destroy_confirm(&t);
        }
        KeyCode::Char('u') => {
            let t = app.run_scope_indices();
            app.request_init_upgrade_confirm(&t);
        }
        KeyCode::Char('U') => {
            let t = app.run_scope_indices();
            app.request_force_unlock_confirm(&t);
        }

        // Cancel active display tasks in scope.
        KeyCode::Char('C') => {
            let t = app.run_cancel_indices();
            app.request_cancel_run_scope(&t);
        }
        // Clear completed history (engine-wide).
        KeyCode::Char('x') => app.request_clear_tasks_confirm(),

        // Copy selected output to clipboard.
        KeyCode::Char('y') => {
            if let Some(text) = app.run_selected_text() {
                let _ = crate::ui::clipboard::copy_to_clipboard(&text);
            }
        }
        // Copy all output to clipboard.
        KeyCode::Char('Y') => {
            if let Some(text) = app.run_all_output_text() {
                let _ = crate::ui::clipboard::copy_to_clipboard(&text);
            }
        }

        _ => {}
    }
    ScreenAction::None
}

fn session_len(app: &App) -> i32 {
    app.session.as_ref().map(|s| s.modules.len()).unwrap_or(0) as i32
}

fn highlight(app: &App) -> Vec<usize> {
    app.run_highlight_index().into_iter().collect()
}
