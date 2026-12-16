//! Workspace-first rendering. Narrow terminals show the current step rather
//! than squeezing three unreadable columns onto the screen.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph,
};

use crate::catalog::workspace;
use crate::model::{LabelSource, Liveness};
use crate::output::reader::{
    Emphasis, LineKind, READING_MEASURE, RenderedLine, cell_width, elide, plural, truncate_cells,
};
use crate::runtime::live::Activity;
use crate::tui::app::{App, Prompt};
use crate::tui::view::{Grouping, Pane, Row};

/// Unified 256-color dark slate, emerald, and amber palette shared across all
/// chrome and transcript rendering.
mod palette {
    use ratatui::style::{Color, Modifier, Style};

    use crate::model::SourceId;

    // Chrome, borders, and surface bands
    pub const ACCENT: Color = Color::Indexed(43);
    pub const ACCENT_SOFT: Color = Color::Indexed(79);
    pub const BORDER_MUTED: Color = Color::Indexed(240);
    pub const HAIRLINE: Color = Color::Indexed(238);
    pub const SELECT_BG: Color = Color::Indexed(236);
    pub const SELECT_BG_UNFOCUSED: Color = Color::Indexed(235);
    pub const PILL_BG: Color = Color::Indexed(237);

    // Neutral slate typography ramp
    pub const TEXT_BRIGHT: Color = Color::Indexed(255);
    pub const TEXT_PRIMARY: Color = Color::Indexed(252);
    pub const TEXT_SECONDARY: Color = Color::Indexed(246);
    pub const TEXT_MUTED: Color = Color::Indexed(243);
    pub const TEXT_DIM: Color = Color::Indexed(240);
    pub const INK_DARK: Color = Color::Indexed(232);

    // Semantic accents
    pub const LIVE: Color = Color::Indexed(78);
    pub const AMBER: Color = Color::Indexed(214);
    pub const COST: Color = Color::Indexed(179);
    pub const ERROR: Color = Color::Indexed(203);
    pub const ERROR_SOFT: Color = Color::Indexed(174);
    pub const HOST: Color = Color::Indexed(116);
    pub const BRANCH: Color = Color::Indexed(146);

    // Reader content tones
    pub const USER_SPEAKER: Color = Color::Indexed(111);
    pub const AGENT_SPEAKER: Color = Color::Indexed(180);
    pub const CODE: Color = Color::Indexed(109);
    pub const LINK: Color = Color::Indexed(117);
    pub const TOOL_OK: Color = Color::Indexed(107);
    pub const TOOL_CALL: Color = Color::Indexed(110);

    pub fn key() -> Style {
        Style::default()
            .fg(ACCENT_SOFT)
            .add_modifier(Modifier::BOLD)
    }

    pub fn verb() -> Style {
        Style::default().fg(TEXT_MUTED)
    }

    pub fn sep() -> Style {
        Style::default().fg(TEXT_DIM)
    }

    pub fn archived() -> Style {
        Style::default().fg(TEXT_MUTED).add_modifier(Modifier::DIM)
    }

    /// Subtle per-agent hue so mixed-agent workspaces scan at a glance.
    pub const fn agent(source: SourceId) -> Color {
        match source {
            SourceId::Omp => Color::Indexed(79),
            SourceId::Claude => Color::Indexed(216),
            SourceId::Codex => Color::Indexed(111),
            SourceId::OpenCode => Color::Indexed(114),
            SourceId::Copilot => Color::Indexed(110),
            SourceId::Kilo => Color::Indexed(147),
            SourceId::Goose => Color::Indexed(180),
            SourceId::Cursor => Color::Indexed(117),
            SourceId::Gemini => Color::Indexed(141),
            SourceId::Agy => Color::Indexed(115),
            SourceId::Hermes => Color::Indexed(210),
            SourceId::OpenClaw => Color::Indexed(175),
        }
    }
}

/// Ordered view switcher items shown in the wide top navigation bar.
const VIEWS: &[Grouping] = &[
    Grouping::Workspace,
    Grouping::Agent,
    Grouping::Branch,
    Grouping::Fleet,
    Grouping::Host,
    Grouping::Timeline,
];

/// Width of the help panel's key column, wide enough for every key and its
/// aliases beside the description.
const KEY_COLUMN: usize = 20;

/// One action per row: a key, or a key with its aliases, then what it does.
/// An empty key starts a section.
const HELP: &[(&str, &str)] = &[
    ("", "Browse"),
    ("j, ↓", "Move down"),
    ("k, ↑", "Move up"),
    ("PgDn, Ctrl-F", "Next page"),
    ("PgUp, Ctrl-B", "Previous page"),
    ("g, Home", "Top"),
    ("G, End", "Bottom"),
    ("Enter", "Open a session or follow a transcript link"),
    ("Tab", "Next pane"),
    ("Shift-Tab", "Previous pane"),
    ("l, →", "Focus right"),
    ("h, ←, Esc, q", "Focus left"),
    ("", "Filter and search"),
    ("/", "Filter titles, paths and agents"),
    ("s", "Search transcript text; run llm-sessions index first"),
    ("x, Ctrl-L", "Clear filters and search"),
    ("e", "Show only sessions with a process attached"),
    ("a", "Show or hide archived sessions"),
    ("", "Views"),
    ("]", "Next view"),
    ("[", "Previous view"),
    ("1", "Workspace view"),
    ("2", "Agent view"),
    ("3", "Branch view"),
    ("4", "Fleet view"),
    ("5", "Host view"),
    ("6", "Timeline view"),
    ("", "Session folds"),
    ("z a", "Toggle the selected session's descendants"),
    ("z c", "Close the selected session's descendants"),
    ("z o", "Open the selected session's descendants"),
    ("z M", "Close every session fold"),
    ("z R", "Open every session fold"),
    ("", "Read"),
    ("t", "Toggle thinking"),
    ("o", "Toggle tool output"),
    ("c", "Toggle changed files"),
    ("f", "Follow new transcript content"),
    (
        "F11, Ctrl-W o",
        "Fullscreen reader; again or Esc returns to the panes",
    ),
    ("", "Copy"),
    (
        "y y",
        "Copy the assistant reply at the cursor; from the lists, the latest",
    ),
    ("y A", "Copy the whole transcript, folded as shown"),
    ("y r", "Copy the selected session's resume command"),
    ("y i", "Copy the selected session's id"),
    ("y p", "Copy the selected session's transcript file path"),
    ("", "Act on sessions"),
    ("r", "Quit and print the resume command"),
    ("i", "Insert: send one message to the selected session"),
    ("J", "Jump to the selected session's tmux pane"),
    ("Space", "Select or unselect the session under the cursor"),
    ("v", "Select every visible session"),
    ("V", "Select the entire group"),
    ("d", "Archive marked sessions; asks first"),
    ("u", "Restore marked sessions; asks first"),
    ("", "Bookmarks"),
    ("m <letter>", "Bookmark the selected session, view and pane"),
    ("' <letter>", "Jump back to a bookmark"),
    ("` <letter>", "Jump back to a bookmark"),
    ("", "Window"),
    (
        "Ctrl-W",
        "Resize mode: the keys below repeat until Enter or Esc",
    ),
    ("Ctrl-W l, Ctrl-W →", "Widen the focused pane"),
    ("Ctrl-W h, Ctrl-W ←", "Narrow the focused pane"),
    ("Ctrl-W =", "Reset pane widths"),
    ("", "General"),
    ("Ctrl-R", "Rescan now; otherwise refreshes automatically"),
    ("?, F1", "Open or close help; Esc also closes"),
    ("Q, Ctrl-C", "Quit"),
    ("", "Session activity"),
    ("● exact", "A process holds the session file open"),
    ("○ inferred", "A process matches the agent and directory"),
    ("· recent", "Recently written; no process attached"),
];

/// The layout of one frame: pane rectangles plus the measurements the
/// reader wraps against.
///
/// Splitting is pure — it reads App state and touches nothing. The event
/// loop calls [`panes`], hands the result to `App::apply_layout`, then
/// calls [`draw`] with it, so drawing never writes back into App.
pub struct Panes {
    pub area: Rect,
    /// Navigation bar row; zero-sized in zen mode.
    pub nav: Rect,
    pub status: Rect,
    pub rects: [Rect; 3],
    pub focused: usize,
    /// Body-column width for the reader; `0` when no reader pane is shown.
    pub transcript_width: usize,
    /// Rows the focused pane shows.
    pub viewport: usize,
    /// Zen fullscreen column; `None` in pane mode.
    pub zen: Option<Rect>,
    /// `(viewport, line_count)` for the help popup, when it is open.
    pub help: Option<(usize, usize)>,
    /// The exact rectangle drawn by the transcript reader.
    transcript: Rect,
    /// Prepared once during measurement, then reused when drawing help.
    help_lines: Option<Vec<Line<'static>>>,
}

/// Split one frame. Pure: no App mutation, no rendering.
pub fn panes(area: Rect, app: &App) -> Panes {
    let help_lines = app.show_help().then(|| {
        help_lines(
            area.width.min(90).saturating_sub(4) as usize,
            app.failures(),
        )
    });
    let help = help_lines
        .as_ref()
        .map(|lines| (area.height.saturating_sub(4) as usize, lines.len()));
    if app.zen() {
        let column = reading_column(area, false);
        let transcript = zen_rows(column)[2];
        return Panes {
            area,
            nav: Rect::default(),
            status: Rect::default(),
            rects: [Rect::default(); 3],
            focused: 2,
            transcript_width: transcript.width as usize,
            viewport: if transcript.width == 0 {
                0
            } else {
                transcript.height as usize
            },
            zen: Some(column),
            help,
            transcript,
            help_lines,
        };
    }
    // One row at the bottom, not two: the keys that act on a pane live on
    // that pane's own border now, so the bar carries state and nothing else.
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);

    let mut split = [Rect::default(); 3];
    let focused = match app.focus() {
        Pane::Groups => 0,
        Pane::Sessions => 1,
        Pane::Transcript => 2,
    };
    if area.width >= 140 {
        let panes = Layout::horizontal(app.widths().map(Constraint::Percentage)).split(rows[1]);
        split.copy_from_slice(&panes);
    } else if area.width >= 100 {
        let reading = app.focus() == Pane::Transcript;
        let panes = Layout::horizontal([
            Constraint::Percentage(if reading { 32 } else { 36 }),
            Constraint::Min(1),
        ])
        .split(rows[1]);
        let first = usize::from(reading);
        split[first] = panes[0];
        split[first + 1] = panes[1];
    } else {
        split[focused] = rows[1];
    }

    let transcript = reading_column(split[2], true);
    let viewport = if focused == 2 {
        if transcript.width == 0 {
            0
        } else {
            transcript.height as usize
        }
    } else {
        split[focused].height.saturating_sub(2) as usize
    };
    Panes {
        area,
        nav: rows[0],
        status: rows[2],
        rects: split,
        focused,
        transcript_width: transcript.width as usize,
        viewport: if focused == 1 { viewport / 2 } else { viewport },
        zen: None,
        help,
        transcript,
        help_lines,
    }
}

pub fn draw(frame: &mut Frame<'_>, app: &App, layout: &Panes) {
    if let Some(column) = layout.zen {
        draw_zen(frame, column, layout.transcript, app);
        // Help is modal and swallows input, so it must be visible wherever it
        // can be opened — otherwise the reader looks frozen.
        if let Some(lines) = &layout.help_lines {
            draw_help(frame, layout.area, app, lines);
        }
        return;
    }
    draw_navigation(frame, layout.nav, app);
    if layout.rects[0].width > 0 {
        draw_groups(frame, layout.rects[0], app);
    }
    if layout.rects[1].width > 0 {
        draw_sessions(frame, layout.rects[1], app);
    }
    if layout.rects[2].width > 0 {
        draw_transcript(frame, layout.rects[2], layout.transcript, app);
    }
    draw_status(frame, layout.status, app);
    if let Some(lines) = &layout.help_lines {
        draw_help(frame, layout.area, app, lines);
    }
}

/// Slice bounds `(start, end)` for a virtualized list of `total` items where
/// each item occupies `item_height` terminal rows inside `viewport_height`.
///
/// Guarantees `selected` stays inside the visible window `[start, end)` while
/// only formatting the rows that can appear on screen.
pub(crate) fn visible_window(
    total: usize,
    selected: usize,
    scroll: usize,
    viewport_height: usize,
    item_height: usize,
) -> (usize, usize) {
    if total == 0 || viewport_height == 0 {
        return (0, 0);
    }
    let item_height = item_height.max(1);
    let capacity = (viewport_height / item_height).max(1);
    let selected = selected.min(total - 1);
    let max_start = total.saturating_sub(capacity);
    let mut start = scroll.min(max_start);
    if selected < start {
        start = selected;
    } else if selected >= start + capacity {
        start = selected + 1 - capacity;
    }
    // Include one trailing item when an odd viewport leaves a partial row for
    // multi-line items, matching Ratatui's List clipping behavior.
    let extra = usize::from(!viewport_height.is_multiple_of(item_height));
    let end = (start + capacity + extra).min(total);
    (start, end)
}

/// Where the reader's body column sits inside `area`.
///
/// A pane fills the width it was given, minus one cell of air on each side
/// of its border: the flush-right timestamps and the full-width date rules
/// both reach the edge of this column, and neither should touch the frame.
/// Fullscreen is the opposite case — there is no frame, so prose is capped
/// at [`READING_MEASURE`] and centred, and the page reads like a page
/// instead of a billboard.
fn reading_column(area: Rect, bordered: bool) -> Rect {
    let inset: u16 = if bordered { 1 } else { 2 };
    let usable = area.width.saturating_sub(inset * 2 + 2);
    let width = if bordered {
        usable
    } else {
        usable.min(u16::try_from(READING_MEASURE).unwrap_or(u16::MAX))
    };
    let x = if bordered {
        area.x.saturating_add((inset + 1).min(area.width))
    } else {
        area.x.saturating_add(area.width.saturating_sub(width) / 2)
    };
    Rect {
        x,
        y: area.y.saturating_add(inset.min(area.height)),
        width,
        height: area.height.saturating_sub(inset * 2),
    }
}

fn zen_rows(column: Rect) -> [Rect; 4] {
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(Rect {
        y: column.y.saturating_add(1.min(column.height)),
        height: column.height.saturating_sub(2),
        ..column
    });
    [rows[0], rows[1], rows[2], rows[3]]
}

fn draw_navigation(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let width = area.width as usize;
    let mut left = vec![
        Span::styled(" ◆ ", Style::default().fg(palette::ACCENT)),
        Span::styled(
            "llm-sessions",
            Style::default()
                .fg(palette::TEXT_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];

    if area.width >= 90 {
        for (index, &view) in VIEWS.iter().enumerate() {
            if index > 0 {
                left.push(Span::raw(" "));
            }
            if view == app.grouping() {
                let pill = Style::default()
                    .bg(palette::PILL_BG)
                    .add_modifier(Modifier::BOLD);
                left.push(Span::styled(
                    format!(" {}", view.key()),
                    pill.fg(palette::ACCENT),
                ));
                left.push(Span::styled(
                    format!(" {} ", view.label()),
                    pill.fg(palette::TEXT_BRIGHT),
                ));
            } else {
                left.push(Span::styled(
                    format!("{}", view.key()),
                    Style::default().fg(palette::TEXT_DIM),
                ));
                left.push(Span::styled(
                    format!(" {}", view.label()),
                    Style::default().fg(palette::TEXT_SECONDARY),
                ));
            }
        }
    } else {
        for (index, (pane, label)) in [
            (Pane::Groups, app.grouping().label()),
            (Pane::Sessions, "sessions"),
            (Pane::Transcript, "transcript"),
        ]
        .into_iter()
        .enumerate()
        {
            if area.width < 65 && app.focus() != pane {
                continue;
            }
            if index > 0 && area.width >= 65 {
                left.push(Span::styled(" › ", palette::sep()));
            }
            left.push(Span::styled(
                label,
                if app.focus() == pane {
                    Style::default()
                        .fg(palette::ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(palette::TEXT_SECONDARY)
                },
            ));
        }
    }

    let mut right: Vec<Span<'static>> = Vec::new();
    let live = app.live_count();
    if live > 0 {
        right.push(Span::styled(
            "● ",
            Style::default()
                .fg(palette::LIVE)
                .add_modifier(Modifier::BOLD),
        ));
        right.push(Span::styled(
            format!("{live} live"),
            Style::default().fg(palette::LIVE),
        ));
    }
    if app.is_read_only() {
        if !right.is_empty() {
            right.push(Span::raw("  "));
        }
        right.push(Span::styled(
            " read-only ",
            Style::default()
                .fg(palette::AMBER)
                .bg(palette::PILL_BG)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !right.is_empty() {
        right.push(Span::raw(" "));
    }

    let left_width: usize = left.iter().map(Span::width).sum();
    let right_width: usize = right.iter().map(Span::width).sum();
    if right_width > 0 && left_width + right_width + 2 <= width {
        let gap = width - left_width - right_width;
        left.push(Span::raw(" ".repeat(gap)));
        left.extend(right);
    } else if app.is_read_only() {
        // Always surface read-only even on narrow widths if it can fit alone.
        let ro = Span::styled(
            " read-only ",
            Style::default()
                .fg(palette::AMBER)
                .bg(palette::PILL_BG)
                .add_modifier(Modifier::BOLD),
        );
        let ro_w = ro.width();
        if left_width + ro_w < width {
            left.push(Span::raw(" ".repeat(width - left_width - ro_w)));
            left.push(ro);
        }
    }

    frame.render_widget(Paragraph::new(Line::from(left)), area);
}

fn pane_block(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused {
            palette::ACCENT
        } else {
            palette::BORDER_MUTED
        }))
        .title(title.into())
}

fn pane_title(name: &str, count: usize, focused: bool) -> Line<'static> {
    let title_style = if focused {
        Style::default()
            .fg(palette::TEXT_BRIGHT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette::TEXT_SECONDARY)
    };
    Line::from(vec![
        Span::styled(format!(" {name}"), title_style),
        Span::styled(" · ", palette::sep()),
        Span::styled(
            format!("{count} "),
            Style::default().fg(palette::TEXT_MUTED),
        ),
    ])
}

/// Format `(key, verb)` pairs with highlighted keys and muted verbs, stopping
/// before `budget` is exceeded so corners stay clean.
fn keycap_hints(chips: &[(&str, &str)], budget: usize) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0;
    for &(key, verb) in chips {
        let chip_w = cell_width(key) + 1 + cell_width(verb);
        let sep_w = if spans.is_empty() { 0 } else { 3 };
        if used + sep_w + chip_w > budget {
            break;
        }
        if spans.is_empty() {
            spans.push(Span::raw(" "));
        } else {
            spans.push(Span::styled(" · ", palette::sep()));
        }
        spans.push(Span::styled(key.to_owned(), palette::key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(verb.to_owned(), palette::verb()));
        used += sep_w + chip_w;
    }
    if !spans.is_empty() {
        spans.push(Span::raw(" "));
    }
    spans
}

/// The keys that act on the focused pane, written on its own border.
///
/// Each pane knows its own verbs, so the hint belongs where the thing it
/// operates on is — not in a global cheat sheet that repeats every key for
/// every pane. `reserved` is width already spent on that border.
fn pane_keys(pane: Pane, focused: bool, width: u16, reserved: usize) -> Vec<Span<'static>> {
    if !focused {
        return Vec::new();
    }
    let chips: &[(&str, &str)] = match pane {
        Pane::Groups => &[("Enter", "sessions"), ("/", "filter"), ("] [", "view")],
        Pane::Sessions => &[
            ("Enter", "read"),
            ("/", "filter"),
            ("z", "fold"),
            ("r", "resume"),
        ],
        Pane::Transcript => &[
            ("C-w o", "zen"),
            ("t", "thinking"),
            ("o", "tools"),
            ("f", "follow"),
            ("y", "yank"),
        ],
    };
    // A border that cannot hold the first key holds none: half a chord is
    // worse than the room it costs. The corners stay legible as corners.
    let budget = (width as usize).saturating_sub(reserved + 8);
    keycap_hints(chips, budget)
}

fn selection_symbol(focused: bool) -> Line<'static> {
    if focused {
        Line::from(Span::styled(
            "▍ ",
            Style::default()
                .fg(palette::ACCENT)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(Span::styled("› ", Style::default().fg(palette::TEXT_MUTED)))
    }
}

fn draw_groups(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let focused = app.focus() == Pane::Groups;
    let groups = app.groups();
    let title = pane_title(app.grouping().label(), groups.len(), focused);
    let mut block = pane_block(title, focused);
    let keys = pane_keys(Pane::Groups, focused, area.width, 0);
    if !keys.is_empty() {
        block = block.title_bottom(Line::from(keys));
    }
    if groups.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_groups(app))
                .style(Style::default().fg(palette::TEXT_SECONDARY))
                .wrap(ratatui::widgets::Wrap { trim: false })
                .block(block.padding(Padding::new(2, 2, 1, 0))),
            area,
        );
        return;
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let selected = app.group_selected();
    let (start, end) = visible_window(groups.len(), selected, app.group_scroll(), inner_height, 1);
    let slice = &groups[start..end];

    let inner = area.width.saturating_sub(4) as usize;
    let count_col = slice
        .iter()
        .map(|group| digit_count(group.count))
        .max()
        .unwrap_or(1);

    let items: Vec<_> = slice
        .iter()
        .enumerate()
        .map(|(offset, group)| {
            let is_selected = focused && start + offset == selected;
            let count_str = format!("{:>count_col$}", group.count);
            let running_digits = if group.running > 0 {
                digit_count(group.running)
            } else {
                0
            };
            // Running badge `● N` separated by 2 spaces from tabular count.
            let right_width = if group.running > 0 {
                2 + running_digits + 2 + count_col
            } else {
                count_col
            };
            // Mark (1) + space (1) on left, minimum 2 cells air before counts.
            let label_budget = inner.saturating_sub(2 + right_width + 2);
            let label = truncate_cells(&group.label, label_budget);
            let label_w = cell_width(&label);
            let padding = inner.saturating_sub(2 + label_w + right_width);

            let label_style = if is_selected {
                Style::default()
                    .fg(palette::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD)
            } else if group.running > 0 {
                Style::default().fg(palette::TEXT_BRIGHT)
            } else {
                Style::default().fg(palette::TEXT_PRIMARY)
            };

            let mut spans = Vec::with_capacity(7);
            spans.push(Span::styled(
                if app.is_group_marked(group) {
                    "▣"
                } else {
                    " "
                },
                Style::default().fg(palette::AMBER),
            ));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(label, label_style));
            if padding > 0 {
                spans.push(Span::raw(" ".repeat(padding)));
            }
            if group.running > 0 {
                spans.push(Span::styled(
                    "● ",
                    Style::default()
                        .fg(palette::LIVE)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!("{}  ", group.running),
                    Style::default().fg(palette::LIVE),
                ));
            }
            spans.push(Span::styled(
                count_str,
                Style::default().fg(palette::TEXT_MUTED),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut state = ListState::default();
    if start < end {
        state.select(Some(selected.saturating_sub(start)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_symbol(selection_symbol(focused))
            .highlight_style(highlight(focused)),
        area,
        &mut state,
    );
}

fn draw_sessions(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let focused = app.focus() == Pane::Sessions;
    let rows = app.rows();
    let title = pane_title("sessions", app.visible_len(), focused);
    let mut block = pane_block(title, focused);
    let keys = pane_keys(Pane::Sessions, focused, area.width, 0);
    if !keys.is_empty() {
        block = block.title_bottom(Line::from(keys));
    }
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(empty_sessions(app))
                .style(Style::default().fg(palette::TEXT_SECONDARY))
                .wrap(ratatui::widgets::Wrap { trim: false })
                .block(block.padding(Padding::new(2, 2, 1, 0))),
            area,
        );
        return;
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let selected = app.session_selected();
    let (start, end) = visible_window(rows.len(), selected, app.session_scroll(), inner_height, 2);

    let width = area.width.saturating_sub(4) as usize;
    // One reading of the clock for the whole visible window, so no two rows
    // in the same frame can disagree about what "today" is.
    let now = crate::clock::at(time::OffsetDateTime::now_utc(), app.offset());
    let items: Vec<_> = rows[start..end]
        .iter()
        .enumerate()
        .map(|(offset, &row)| {
            let is_selected = focused && start + offset == selected;
            session_item(row, app, width, now, is_selected)
        })
        .collect();

    let mut state = ListState::default();
    if start < end {
        state.select(Some(selected.saturating_sub(start)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_symbol(selection_symbol(focused))
            .highlight_style(highlight(focused)),
        area,
        &mut state,
    );
}

/// One segment in the session metadata row.
struct DetailSegment {
    text: String,
    style: Style,
    /// When `true`, drop the whole segment if it does not fit instead of
    /// half-truncating compact pills like `working` or `$0.42`.
    atomic: bool,
}

fn push_detail_segments(spans: &mut Vec<Span<'static>>, segments: &[DetailSegment], budget: usize) {
    let mut remaining = budget;
    let mut emitted = false;
    for seg in segments {
        if remaining == 0 {
            break;
        }
        let seg_w = cell_width(&seg.text);
        if emitted {
            if remaining <= 3 {
                break;
            }
            let after_sep = remaining - 3;
            if seg.atomic && seg_w > after_sep {
                continue;
            }
            spans.push(Span::styled(" · ", palette::sep()));
            remaining = after_sep;
        } else if seg.atomic && seg_w > remaining {
            continue;
        }
        if seg_w <= remaining {
            spans.push(Span::styled(seg.text.clone(), seg.style));
            remaining -= seg_w;
            emitted = true;
        } else {
            let clipped = truncate_cells(&seg.text, remaining);
            spans.push(Span::styled(clipped, seg.style));
            break;
        }
    }
}

fn session_item(
    row: Row,
    app: &App,
    width: usize,
    now: time::OffsetDateTime,
    is_selected: bool,
) -> ListItem<'static> {
    let session = app.session(row);
    let label = app.label_ref(session);
    let indent = if row.depth == 0 {
        String::new()
    } else {
        format!("{}↳ ", "  ".repeat((row.depth as usize - 1).min(width / 8)))
    };
    // A parent says whether its branch is showing; a leaf spends the same
    // two cells on nothing, so every label in the column starts together.
    let (disclosure, disclosure_color) = match (row.children, row.folded) {
        (true, true) => ("▸ ", palette::AMBER),
        (true, false) => ("▾ ", palette::TEXT_MUTED),
        _ => ("  ", palette::TEXT_DIM),
    };
    // The mark keeps its cell whether or not the row is marked: selecting a
    // session must not shunt every title in the list sideways.
    let mark = if app.is_marked(session) { "▣" } else { " " };
    let gutter = 1 + cell_width(&indent) + 2;

    let mut title_style = if session.archived {
        palette::archived()
    } else if label.source == LabelSource::Title {
        Style::default().fg(palette::TEXT_BRIGHT)
    } else {
        Style::default()
            .fg(palette::TEXT_SECONDARY)
            .add_modifier(Modifier::ITALIC)
    };
    if session.archived && label.source != LabelSource::Title {
        title_style = title_style.add_modifier(Modifier::ITALIC);
    }
    if is_selected && !session.archived {
        title_style = title_style.add_modifier(Modifier::BOLD);
    }

    let title = Line::from(vec![
        Span::styled(mark, Style::default().fg(palette::AMBER)),
        Span::styled(indent, Style::default().fg(palette::TEXT_DIM)),
        Span::styled(disclosure, Style::default().fg(disclosure_color)),
        Span::styled(
            truncate_cells(&label.text, width.saturating_sub(gutter)),
            title_style,
        ),
    ]);

    let agent_style = if session.archived {
        palette::archived()
    } else {
        Style::default().fg(palette::agent(session.source))
    };
    let time_style = if session.archived {
        palette::archived()
    } else {
        Style::default().fg(palette::TEXT_SECONDARY)
    };

    let mut segments = Vec::with_capacity(8);
    segments.push(DetailSegment {
        text: session.source.name().to_owned(),
        style: agent_style,
        atomic: false,
    });
    segments.push(DetailSegment {
        text: when(session.updated, now),
        style: time_style,
        atomic: false,
    });
    if let Some((_, activity)) = app.attachment(session) {
        match activity {
            Activity::Working => segments.push(DetailSegment {
                text: "working".to_owned(),
                style: Style::default()
                    .fg(palette::LIVE)
                    .add_modifier(Modifier::BOLD),
                atomic: true,
            }),
            Activity::Waiting => segments.push(DetailSegment {
                text: "waiting".to_owned(),
                style: Style::default()
                    .fg(palette::AMBER)
                    .add_modifier(Modifier::BOLD),
                atomic: true,
            }),
            Activity::Unknown => {}
        }
    }
    if let Some(usage) = session.usage.filter(|u| u.cost >= 0.005) {
        segments.push(DetailSegment {
            text: format!("${:.2}", usage.cost),
            style: if session.archived {
                palette::archived()
            } else {
                Style::default().fg(palette::COST)
            },
            atomic: true,
        });
    }
    // A remote row names its host; a local row shows nothing, and the
    // absence is the "this machine" signal.
    if let Some(origin_label) = &session.origin_label {
        segments.push(DetailSegment {
            text: origin_label.clone(),
            style: if session.archived {
                palette::archived()
            } else {
                Style::default().fg(palette::HOST)
            },
            atomic: false,
        });
    }
    if session.archived {
        segments.push(DetailSegment {
            text: "archived".to_owned(),
            style: palette::archived(),
            atomic: true,
        });
    }
    if let Some(branch) = &session.branch {
        segments.push(DetailSegment {
            text: branch.clone(),
            style: if session.archived {
                palette::archived()
            } else {
                Style::default().fg(palette::BRANCH)
            },
            atomic: false,
        });
    }
    if app.grouping() != Grouping::Workspace
        && let Some(place) = &session.workspace
    {
        segments.push(DetailSegment {
            text: workspace::display(place, app.home()),
            style: Style::default().fg(palette::TEXT_MUTED),
            atomic: false,
        });
    }

    let badge_style = if session.archived {
        palette::archived()
    } else {
        Style::default().fg(liveness_color(session.liveness))
    };
    let mut detail_spans = Vec::with_capacity(segments.len() * 2 + 2);
    detail_spans.push(Span::raw(" ".repeat(gutter - 2)));
    detail_spans.push(Span::styled(
        format!("{} ", session.liveness.badge()),
        badge_style,
    ));
    push_detail_segments(&mut detail_spans, &segments, width.saturating_sub(gutter));

    ListItem::new(vec![title, Line::from(detail_spans)])
}

fn transcript_title(app: &App, area_width: u16, focused: bool) -> Line<'static> {
    let title_style = if focused {
        Style::default()
            .fg(palette::TEXT_BRIGHT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette::TEXT_PRIMARY)
    };
    let Some(session) = app.selected_session() else {
        return Line::from(Span::styled(
            " transcript ",
            if focused {
                title_style
            } else {
                Style::default().fg(palette::TEXT_SECONDARY)
            },
        ));
    };

    let budget = (area_width as usize).saturating_sub(6);
    let label = app.label_ref(session);

    let follow_w = if app.following() { 14 } else { 0 }; // " · ● following"
    let source_name = session.source.name();
    let model_name = session.model.as_deref().filter(|m| !m.is_empty());

    // Prefer showing `source · model` when the pane is wide enough to keep
    // at least 16 cells for the session title; fall back to `source` alone.
    let mut pill_w = 0usize;
    let mut show_source = false;
    let mut show_model = false;
    let full_pill = model_name.map_or(0, |m| 2 + cell_width(source_name) + 3 + cell_width(m));
    let short_pill = 2 + cell_width(source_name);
    if full_pill > 0 && full_pill + follow_w + 16 <= budget {
        pill_w = full_pill;
        show_source = true;
        show_model = true;
    } else if short_pill + follow_w + 12 <= budget {
        pill_w = short_pill;
        show_source = true;
    }

    let title_budget = budget.saturating_sub(pill_w + follow_w);
    let mut spans = Vec::with_capacity(8);
    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        truncate_cells(&label.text, title_budget),
        title_style,
    ));
    if show_source {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            source_name.to_owned(),
            Style::default().fg(palette::agent(session.source)),
        ));
        if show_model && let Some(model) = model_name {
            spans.push(Span::styled(" · ", palette::sep()));
            spans.push(Span::styled(
                model.to_owned(),
                Style::default().fg(palette::TEXT_SECONDARY),
            ));
        }
    }
    if app.following() {
        spans.push(Span::styled(" · ", palette::sep()));
        spans.push(Span::styled(
            "● following",
            Style::default()
                .fg(palette::LIVE)
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

fn draw_transcript(frame: &mut Frame<'_>, area: Rect, body: Rect, app: &App) {
    let focused = app.focus() == Pane::Transcript;
    let title = transcript_title(app, area.width, focused);
    let place = position(app);
    let mut bottom = Vec::new();
    let reserved = if place.is_empty() {
        0
    } else {
        let formatted = format!(" {place} ");
        let len = cell_width(&formatted);
        bottom.push(Span::styled(
            formatted,
            Style::default().fg(palette::TEXT_SECONDARY),
        ));
        len
    };
    bottom.extend(pane_keys(Pane::Transcript, focused, area.width, reserved));
    let mut block = pane_block(title, focused);
    if !bottom.is_empty() {
        block = block.title_bottom(Line::from(bottom));
    }
    if let Some(message) = empty_reader(app) {
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(palette::TEXT_SECONDARY))
                .wrap(ratatui::widgets::Wrap { trim: false })
                .block(block.padding(Padding::new(2, 2, 1, 0))),
            area,
        );
        return;
    }
    frame.render_widget(block, area);
    draw_reader(frame, body, app, focused);
}

/// The reader with the whole terminal: title, hairline, page, footer.
///
/// No pane borders and no navigation breadcrumb — in fullscreen the only
/// thing on screen is the conversation, which is the point of the mode.
fn draw_zen(frame: &mut Frame<'_>, column: Rect, body: Rect, app: &App) {
    let rows = zen_rows(column);

    let width = column.width as usize;
    let (label, detail) = match app.selected_session() {
        Some(session) => (
            app.label_ref(session).text.clone(),
            [
                Some(session.source.to_string()),
                session
                    .workspace
                    .as_ref()
                    .map(|place| workspace::display(place, app.home())),
                app.following().then(|| "● following".to_owned()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
        ),
        None => ("transcript".to_owned(), String::new()),
    };
    frame.render_widget(
        Paragraph::new(flush_right(
            &truncate_cells(&label, width.saturating_sub(cell_width(&detail) + 2)),
            Style::default()
                .fg(palette::TEXT_BRIGHT)
                .add_modifier(Modifier::BOLD),
            &detail,
            if app.following() {
                Style::default().fg(palette::LIVE)
            } else {
                Style::default().fg(palette::TEXT_SECONDARY)
            },
            width,
        )),
        rows[0],
    );
    frame.render_widget(Paragraph::new(hairline("", width)), rows[1]);

    if let Some(message) = empty_reader(app) {
        frame.render_widget(
            Paragraph::new(message)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .style(Style::default().fg(palette::TEXT_SECONDARY)),
            body,
        );
    } else {
        draw_reader(frame, body, app, true);
    }

    // Yank is a reading-mode command, so its prompt and its result have to
    // be visible here; the footer is the only line zen keeps.
    let (thinking, tools) = app.folding();
    let (hint, hint_style) = match (app.prompt(), app.status()) {
        (Prompt::Yank, _) => (
            "yank: y reply at cursor · A whole transcript · r resume command · i id · p path · Esc cancel"
                .to_owned(),
            Style::default().fg(palette::ACCENT),
        ),
        (_, Some(status)) => (status.to_owned(), Style::default().fg(palette::AMBER)),
        _ => (
            format!(
                "C-w o exit · t {} · o {} · f follow · y yank · ? help",
                if thinking { "thinking" } else { "fold" },
                if tools { "tools" } else { "fold" },
            ),
            Style::default().fg(palette::TEXT_MUTED),
        ),
    };
    frame.render_widget(
        Paragraph::new(flush_right(
            &position(app),
            Style::default().fg(palette::TEXT_SECONDARY),
            &hint,
            hint_style,
            width,
        )),
        rows[3],
    );
}

/// Why a list is empty, and the one key that changes it.
///
/// The three panes answer in the same voice: what is missing, then the fix.
/// A hint is offered only when it would actually do something — telling
/// someone to clear a filter they never set is noise.
fn empty_groups(app: &App) -> &'static str {
    if app.total_sessions() == 0 {
        "No sessions found.\n\nRun a supported coding agent, then press Ctrl-R to rescan.\nllm-sessions sources lists every store that was checked."
    } else if filtering(app) {
        "Nothing matches.\n\nx clears the filter.\na includes archived sessions."
    } else {
        "Nothing to show.\n\na includes archived sessions."
    }
}

fn empty_sessions(app: &App) -> &'static str {
    if filtering(app) {
        "Nothing matches.\n\nx clears the filter."
    } else {
        "This group has no sessions left."
    }
}

fn filtering(app: &App) -> bool {
    !app.filter().is_empty() || app.searching() || app.live_only()
}

/// Why the page is blank, when it is.
///
/// A body still crossing an ssh connection is not an unreadable one: the
/// waiting case has to answer before the failure case, or a slow host looks
/// like a broken store.
fn empty_reader(app: &App) -> Option<&'static str> {
    if !app.rendered().is_empty() {
        return None;
    }
    Some(if app.selected_session().is_none() {
        "Choose a session to read its transcript."
    } else if app.fetching() {
        "Reading this transcript from its host.\nOne ssh round trip; the status line names the machine."
    } else if app.transcript().is_none() {
        "Transcript unavailable.\nCtrl-R retries the read."
    } else {
        "This session has no transcript content yet.\nf follows new content."
    })
}

fn draw_reader(frame: &mut Frame<'_>, column: Rect, app: &App, focused: bool) {
    let width = column.width as usize;
    let lines: Vec<_> = app
        .rendered()
        .iter()
        .skip(app.scroll())
        .take(column.height as usize)
        .enumerate()
        .map(|(offset, line)| {
            reader_line(
                line,
                width,
                focused && app.scroll() + offset == app.cursor(),
            )
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), column);
}

/// One drawn row: gutter, body, flush-right detail.
fn reader_line(line: &RenderedLine, width: usize, cursor: bool) -> Line<'static> {
    let mut spans = if line.kind == LineKind::Rule {
        hairline(&line.text, width).spans
    } else {
        let body = width.saturating_sub(line.rail.width());
        let mut spans = Vec::with_capacity(4);
        if line.rail.width() > 0 {
            spans.push(Span::styled(
                line.rail.glyph(line.first),
                rail_style(line.kind),
            ));
        }
        match &line.meta {
            // A header keeps its detail flush right and gives up label
            // width to do it: the timestamp is what the eye returns to.
            Some(meta) => {
                let meta_w = cell_width(meta);
                let reserved = meta_w + 2;
                let text = clip(line, body.saturating_sub(reserved));
                let text_w = cell_width(&text);
                spans.push(Span::styled(text, body_style(line.kind)));
                spans.push(Span::raw(" ".repeat(body.saturating_sub(text_w + meta_w))));
                spans.push(Span::styled(
                    meta.clone(),
                    Style::default().fg(palette::TEXT_MUTED),
                ));
            }
            None if line.accents.is_empty() => {
                spans.push(Span::styled(clip(line, body), body_style(line.kind)));
            }
            // Emphasis is weight and colour, never punctuation the reader
            // has to skip: the markers were dropped when the line was built.
            None => {
                let base = body_style(line.kind);
                let mut used = 0;
                for (run, emphasis) in line.runs() {
                    if used >= body {
                        break;
                    }
                    let run = truncate_cells(run, body - used);
                    used += cell_width(&run);
                    spans.push(Span::styled(
                        run,
                        emphasis.map_or(base, |e| accent(base, e)),
                    ));
                }
            }
        }
        spans
    };
    if cursor {
        // A background band, not a reversed row: reading the highlighted
        // line must stay as easy as reading the ones around it.
        let pad = width.saturating_sub(spans.iter().map(Span::width).sum::<usize>());
        spans.push(Span::raw(" ".repeat(pad)));
        for span in &mut spans {
            span.style = span.style.bg(palette::SELECT_BG);
        }
    }
    Line::from(spans)
}

/// Fit a line's text into `width`.
///
/// A chip is clipped here, not when it was built, because only the renderer
/// knows how wide the column ended up. `read  …/cart/CartItem.vue` keeps the
/// tool name and the end of the path: both halves answer a question.
fn clip(line: &RenderedLine, width: usize) -> String {
    if cell_width(line.text.as_str()) <= width {
        return line.text.clone();
    }
    let Some((head, subject)) = line.text.split_once("  ").filter(|_| line.clip) else {
        return truncate_cells(&line.text, width);
    };
    let room = width.saturating_sub(cell_width(head) + 2);
    format!("{head}  {}", elide(subject, room))
}

/// `──── label ───────` across `width`.
fn hairline(label: &str, width: usize) -> Line<'static> {
    let style = Style::default().fg(palette::HAIRLINE);
    if label.is_empty() {
        return Line::from(Span::styled("─".repeat(width), style));
    }
    let label = truncate_cells(label, width.saturating_sub(8));
    let tail = width.saturating_sub(cell_width(&label) + 6);
    Line::from(vec![
        Span::styled("──── ".to_owned(), style),
        Span::styled(label, Style::default().fg(palette::TEXT_MUTED)),
        Span::styled(format!(" {}", "─".repeat(tail)), style),
    ])
}

/// `left` at the margin, `right` flush against the far edge.
fn flush_right(
    left: &str,
    left_style: Style,
    right: &str,
    right_style: Style,
    width: usize,
) -> Line<'static> {
    let pad = width.saturating_sub(cell_width(left) + cell_width(right));
    Line::from(vec![
        Span::styled(left.to_owned(), left_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(right.to_owned(), right_style),
    ])
}

/// `48 / 512 · 9%` — the cursor's row, total rows, and scroll percentage.
/// Empty when there is nothing to read.
fn position(app: &App) -> String {
    let total = app.rendered().len();
    if total == 0 {
        return String::new();
    }
    let row = app.cursor() + 1;
    let pct = (row * 100) / total;
    format!("{row} / {total} · {pct}%")
}

/// The one bottom row: what is true right now, and the two keys that are
/// true everywhere.
///
/// Colour carries one meaning each. Emerald-teal is a prompt waiting for
/// input, amber is something the user should know about, slate is state.
/// Failed sources collapse to a count — a wall of concatenated error text is
/// unreadable and never stops being displayed — and `?` opens the list.
fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let width = area.width as usize;
    let prompt_label = Style::default()
        .fg(palette::ACCENT)
        .add_modifier(Modifier::BOLD);
    let prompt_value = Style::default().fg(palette::TEXT_BRIGHT);
    let prompt_cursor = Style::default().fg(palette::ACCENT);

    let (left_spans, right_spans, band): (Vec<Span<'static>>, Vec<Span<'static>>, Option<Style>) =
        match app.prompt() {
            Prompt::Filter(query) => (
                vec![
                    Span::raw(" "),
                    Span::styled("Filter: ", prompt_label),
                    Span::styled(query.clone(), prompt_value),
                    Span::styled("_", prompt_cursor),
                ],
                status_hints(&[("Enter", "apply"), ("Esc", "cancel")]),
                None,
            ),
            Prompt::Search(query) => (
                vec![
                    Span::raw(" "),
                    Span::styled("Search text: ", prompt_label),
                    Span::styled(query.clone(), prompt_value),
                    Span::styled("_", prompt_cursor),
                ],
                status_hints(&[("Enter", "search"), ("Esc", "cancel")]),
                None,
            ),
            // The end of the message is where typing happens, so a long one
            // loses its head, not the cursor.
            Prompt::Insert { target, text } => {
                let head = format!("Message to {}: ", target.source);
                let room = width.saturating_sub(cell_width(&head) + 3);
                (
                    vec![
                        Span::raw(" "),
                        Span::styled(head, prompt_label),
                        Span::styled(tail_cells(text, room), prompt_value),
                        Span::styled("_", prompt_cursor),
                    ],
                    status_hints(&[("Enter", "send"), ("Esc", "cancel")]),
                    None,
                )
            }
            Prompt::Bookmark { jump } => (
                vec![
                    Span::raw(" "),
                    Span::styled(
                        if *jump {
                            "Jump to bookmark: "
                        } else {
                            "Save bookmark under: "
                        },
                        prompt_label,
                    ),
                    Span::styled("_", prompt_cursor),
                ],
                vec![
                    Span::styled(
                        bookmark_hint(app, *jump),
                        Style::default().fg(palette::TEXT_SECONDARY),
                    ),
                    Span::raw(" "),
                ],
                None,
            ),
            Prompt::Fold => (
                vec![
                    Span::raw(" "),
                    Span::styled("Fold command: z", prompt_label),
                ],
                status_hints(&[
                    ("a", "toggle"),
                    ("c", "close"),
                    ("o", "open"),
                    ("M", "close all"),
                    ("R", "open all"),
                    ("Esc", "cancel"),
                ]),
                None,
            ),
            Prompt::Yank => (
                vec![Span::raw(" "), Span::styled("Yank: y", prompt_label)],
                status_hints(&[
                    ("y", "reply"),
                    ("A", "whole"),
                    ("r", "resume"),
                    ("i", "id"),
                    ("p", "path"),
                    ("Esc", "cancel"),
                ]),
                None,
            ),
            Prompt::Resize => {
                let [groups, sessions, transcript] = app.widths();
                (
                    vec![
                        Span::raw(" "),
                        Span::styled(
                            format!("Wide layout: {groups} / {sessions} / {transcript}%"),
                            prompt_label,
                        ),
                    ],
                    status_hints(&[
                        ("←/→", "resize"),
                        ("o", "zen"),
                        ("=", "reset"),
                        ("Esc", "done"),
                    ]),
                    None,
                )
            }
            // The one destructive question in the app: it takes the whole row.
            Prompt::ConfirmArchive {
                count,
                groups,
                archive,
            } => {
                let band = Style::default()
                    .fg(palette::INK_DARK)
                    .bg(palette::AMBER)
                    .add_modifier(Modifier::BOLD);
                let text = format!(
                    " {} {}{}?",
                    if *archive { "Archive" } else { "Restore" },
                    plural(*count, "session"),
                    if *groups == 0 {
                        String::new()
                    } else {
                        format!(" in {} marked", plural(*groups, "group"))
                    }
                );
                (
                    vec![Span::styled(truncate_cells(&text, width), band)],
                    vec![Span::styled("y confirm · n / Esc cancel ", band)],
                    Some(band),
                )
            }
            Prompt::None => {
                frame.render_widget(Paragraph::new(idle_line(app, width)), area);
                return;
            }
        };

    let left_w: usize = left_spans.iter().map(Span::width).sum();
    let right_w: usize = right_spans.iter().map(Span::width).sum();
    let mut spans = left_spans;
    // The answer is what matters; its key legend is dropped rather than
    // sheared when the terminal cannot hold both.
    let gap = width.saturating_sub(left_w + right_w);
    if left_w + right_w <= width && gap >= 2 {
        spans.push(match band {
            Some(style) => Span::styled(" ".repeat(gap), style),
            None => Span::raw(" ".repeat(gap)),
        });
        spans.extend(right_spans);
    } else if let Some(style) = band {
        // A confirmation band spans the row whether or not its keys fit.
        spans.push(Span::styled(
            " ".repeat(width.saturating_sub(left_w)),
            style,
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn status_hints(chips: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(chips.len() * 4);
    for (index, &(key, verb)) in chips.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", palette::sep()));
        }
        spans.push(Span::styled(key.to_owned(), palette::key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(verb.to_owned(), palette::verb()));
    }
    spans.push(Span::raw(" "));
    spans
}

/// The last `width` cells of `s`, with `…` standing in for what was cut.
fn tail_cells(s: &str, width: usize) -> String {
    let span = Span::raw(s);
    if span.width() <= width {
        return s.to_owned();
    }
    let graphemes: Vec<_> = span.styled_graphemes(Style::default()).collect();
    let mut used = 1;
    let mut start = graphemes.len();
    while start > 0 {
        let cells = Span::raw(graphemes[start - 1].symbol).width();
        if used + cells > width {
            break;
        }
        used += cells;
        start -= 1;
    }
    std::iter::once("…")
        .chain(graphemes[start..].iter().map(|g| g.symbol))
        .collect()
}

/// The letters that already answer, so nobody has to guess which of the
/// twenty-six slots are taken.
fn bookmark_hint(app: &App, jump: bool) -> String {
    let letters = app.bookmark_letters();
    if letters.is_empty() {
        return if jump {
            "no bookmarks yet — m then a letter saves one  Esc cancel".to_owned()
        } else {
            "a-z choose  Esc cancel".to_owned()
        };
    }
    let list = letters
        .iter()
        .map(char::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    if jump {
        format!("{list}  Esc cancel")
    } else {
        format!("a-z choose  in use: {list}  Esc cancel")
    }
}

/// The idle row: state or selection context on the left, and on the right
/// the two keys that always work, behind a count of anything wrong.
///
/// A failed source is a standing condition, not an event: spelling it out
/// here would occupy the row for the rest of the session and, with two
/// hosts down, run past the edge of the terminal. The count says how many,
/// the colour says it matters, and `?` says the rest.
fn idle_line(app: &App, width: usize) -> Line<'static> {
    let mut right = Vec::new();
    if !app.failures().is_empty() {
        right.push(Span::styled(
            format!("! {}", plural(app.failures().len(), "warning")),
            Style::default()
                .fg(palette::AMBER)
                .add_modifier(Modifier::BOLD),
        ));
        right.push(Span::raw("  "));
    }
    right.extend(status_hints(&[("?", "help"), ("Q", "quit")]));
    let reserved: usize = right.iter().map(Span::width).sum();
    let left_budget = width.saturating_sub(reserved + 3);

    let mut left = vec![Span::raw(" ")];
    if let Some(status) = app.status() {
        left.push(Span::styled(
            truncate_cells(status, left_budget),
            Style::default().fg(palette::AMBER),
        ));
    } else {
        let segments = idle_state(app);
        push_detail_segments(&mut left, &segments, left_budget);
    }

    let left_w: usize = left.iter().map(Span::width).sum();
    let gap = width.saturating_sub(left_w + reserved);
    if left_w + reserved <= width && gap >= 2 {
        left.push(Span::raw(" ".repeat(gap)));
        left.extend(right);
    }
    Line::from(left)
}

fn idle_state(app: &App) -> Vec<DetailSegment> {
    let mut parts = Vec::new();
    if !app.filter().is_empty() {
        parts.push(DetailSegment {
            text: format!("Filter: {}", app.filter()),
            style: Style::default().fg(palette::ACCENT),
            atomic: false,
        });
    }
    if app.searching() {
        parts.push(DetailSegment {
            text: "Text search active".into(),
            style: Style::default().fg(palette::ACCENT),
            atomic: false,
        });
    }
    if app.live_only() {
        parts.push(DetailSegment {
            text: "Live only".into(),
            style: Style::default().fg(palette::LIVE),
            atomic: false,
        });
    }
    if app.showing_archived() {
        parts.push(DetailSegment {
            text: "Including archived".into(),
            style: Style::default().fg(palette::TEXT_SECONDARY),
            atomic: false,
        });
    }
    if app.marked_count() > 0 {
        parts.push(DetailSegment {
            text: format!("{} marked", app.marked_count()),
            style: Style::default().fg(palette::AMBER),
            atomic: false,
        });
    }
    if app.marked_group_count() > 0 {
        parts.push(DetailSegment {
            text: format!("{} marked", plural(app.marked_group_count(), "group")),
            style: Style::default().fg(palette::AMBER),
            atomic: false,
        });
    }
    if app.following() {
        parts.push(DetailSegment {
            text: "● Following".into(),
            style: Style::default().fg(palette::LIVE),
            atomic: false,
        });
    }
    if parts.is_empty() {
        if let Some(session) = app.selected_session() {
            if let Some(place) = &session.workspace {
                parts.push(DetailSegment {
                    text: workspace::display(place, app.home()),
                    style: Style::default().fg(palette::TEXT_SECONDARY),
                    atomic: false,
                });
            }
            if let Some(change) = session.change.filter(|change| !change.is_zero()) {
                parts.push(DetailSegment {
                    text: format!(
                        "{} +{} −{}",
                        plural(change.files as usize, "file"),
                        change.added,
                        change.deleted
                    ),
                    style: Style::default().fg(palette::COST),
                    atomic: false,
                });
            }
            if app
                .attachment(session)
                .is_some_and(|(process, _)| process.pane.is_some())
            {
                parts.push(DetailSegment {
                    text: "J jump to tmux".into(),
                    style: Style::default().fg(palette::ACCENT_SOFT),
                    atomic: false,
                });
            }
        }
    } else if filtering(app) {
        parts.push(DetailSegment {
            text: "x clear".into(),
            style: Style::default().fg(palette::ACCENT_SOFT),
            atomic: false,
        });
    }
    parts
}

fn draw_help(frame: &mut Frame<'_>, area: Rect, app: &App, lines: &[Line<'static>]) {
    // Full width when the terminal is narrower than the panel: a popup two
    // cells inside a bordered pane draws a second frame around the first.
    let width = area.width.min(90);
    let height = area.height.saturating_sub(2);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let end = (app.help_scroll() + height.saturating_sub(2) as usize).min(lines.len());
    let title = Line::from(vec![
        Span::styled(
            " Help",
            Style::default()
                .fg(palette::TEXT_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", palette::sep()),
        Span::styled(
            format!("{}–{end}/{} ", app.help_scroll() + 1, lines.len()),
            Style::default().fg(palette::TEXT_MUTED),
        ),
    ]);
    let bottom = Line::from(keycap_hints(
        &[("↑↓", "scroll"), ("PgUp/PgDn", "page"), ("Esc", "close")],
        width.saturating_sub(4) as usize,
    ));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines.to_vec())
            .scroll((u16::try_from(app.help_scroll()).unwrap_or(u16::MAX), 0))
            .block(
                pane_block(title, true)
                    .padding(Padding::horizontal(1))
                    .title_bottom(bottom),
            ),
        popup,
    );
}

/// The help popup's rows: failures first, then the key table wrapped to the
/// popup's inner width.
fn help_lines(inner_width: usize, failures: &[String]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    // The status bar's warning count points here, so the detail leads: a
    // reader who pressed `?` because of it should not have to scroll.
    if !failures.is_empty() {
        lines.push(Line::styled(
            "Warnings",
            Style::default()
                .fg(palette::AMBER)
                .add_modifier(Modifier::BOLD),
        ));
        for message in failures {
            for row in wrap_words(message, inner_width.saturating_sub(2)) {
                lines.push(Line::styled(
                    format!("  {row}"),
                    Style::default().fg(palette::AMBER),
                ));
            }
        }
    }
    for &(key, description) in HELP {
        if key.is_empty() {
            if !lines.is_empty() {
                lines.push(Line::raw(""));
            }
            lines.push(Line::styled(
                description,
                Style::default()
                    .fg(palette::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ));
            continue;
        }
        // A chord too long for the column takes its own line rather than
        // running into the description it is supposed to explain.
        let columns = inner_width >= 70;
        let inline = columns && cell_width(key) < KEY_COLUMN - 1;
        let indent = if columns { KEY_COLUMN } else { 2 };
        let available = inner_width.saturating_sub(indent).max(1);
        if !inline {
            lines.push(Line::styled(key, palette::key()));
        }
        for (row, text) in wrap_words(description, available).into_iter().enumerate() {
            lines.push(help_line(key, &text, inline && row == 0, indent));
        }
    }
    lines
}

fn help_line(key: &str, description: &str, show_key: bool, indent: usize) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            if show_key {
                format!("{key:<indent$}")
            } else {
                " ".repeat(indent)
            },
            palette::key(),
        ),
        Span::styled(
            description.to_owned(),
            Style::default().fg(palette::TEXT_PRIMARY),
        ),
    ])
}

fn highlight(focused: bool) -> Style {
    if focused {
        Style::default().bg(palette::SELECT_BG)
    } else {
        Style::default().bg(palette::SELECT_BG_UNFOCUSED)
    }
}

fn liveness_color(liveness: Liveness) -> Color {
    match liveness {
        Liveness::Live { .. } => palette::LIVE,
        Liveness::Probably { .. } => palette::AMBER,
        Liveness::Recent => palette::TEXT_MUTED,
        Liveness::Stale => Color::Reset,
    }
}

/// The reader's palette, in one place.
///
/// Prose is the terminal's own foreground; everything else is a step away
/// from it. Machinery (tools, thinking, raw records) is muted slate so it
/// never competes with what was actually said, and only semantic hues carry
/// meaning: the user's bar, a failed result, and a followable link.
fn body_style(kind: LineKind) -> Style {
    match kind {
        LineKind::Rule => Style::default().fg(palette::HAIRLINE),
        LineKind::SpeakerUser => Style::default()
            .fg(palette::USER_SPEAKER)
            .add_modifier(Modifier::BOLD),
        LineKind::SpeakerAgent => Style::default()
            .fg(palette::AGENT_SPEAKER)
            .add_modifier(Modifier::BOLD),
        LineKind::SpeakerSystem => Style::default()
            .fg(palette::TEXT_MUTED)
            .add_modifier(Modifier::BOLD),
        LineKind::Text | LineKind::Bullet | LineKind::Table => Style::default(),
        LineKind::Heading => Style::default()
            .fg(palette::TEXT_BRIGHT)
            .add_modifier(Modifier::BOLD),
        LineKind::Code => Style::default().fg(palette::CODE),
        LineKind::Quote | LineKind::Thinking => Style::default()
            .fg(palette::TEXT_SECONDARY)
            .add_modifier(Modifier::ITALIC),
        LineKind::Tool | LineKind::ToolOk => Style::default().fg(palette::TEXT_SECONDARY),
        LineKind::ToolErr => Style::default().fg(palette::ERROR_SOFT),
        LineKind::Files => Style::default().fg(palette::TEXT_PRIMARY),
        LineKind::Raw | LineKind::Meta => Style::default().fg(palette::TEXT_MUTED),
        LineKind::Link => Style::default()
            .fg(palette::LINK)
            .add_modifier(Modifier::UNDERLINED),
    }
}

/// Inline emphasis, applied on top of the line's own style.
fn accent(base: Style, emphasis: Emphasis) -> Style {
    match emphasis {
        Emphasis::Strong => base.add_modifier(Modifier::BOLD).fg(palette::TEXT_BRIGHT),
        Emphasis::Soft => base.add_modifier(Modifier::ITALIC),
        Emphasis::Code => base.fg(palette::CODE),
    }
}

/// Gutter colour. The glyph carries the status so the body can stay muted.
fn rail_style(kind: LineKind) -> Style {
    match kind {
        LineKind::SpeakerUser
        | LineKind::Text
        | LineKind::Bullet
        | LineKind::Table
        | LineKind::Heading => Style::default().fg(palette::USER_SPEAKER),
        LineKind::ToolOk => Style::default().fg(palette::TOOL_OK),
        LineKind::ToolErr => Style::default().fg(palette::ERROR),
        LineKind::Tool => Style::default().fg(palette::TOOL_CALL),
        LineKind::Files => Style::default().fg(palette::COST),
        LineKind::Link => Style::default().fg(palette::LINK),
        _ => Style::default().fg(palette::HAIRLINE),
    }
}

/// Break `text` on word boundaries into rows of at most `width` cells.
///
/// The help panel and the warning list are the only places the TUI wraps
/// its own copy rather than a transcript, and they wrap it the same way.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut row_w = 0;
    for word in text.split_whitespace() {
        let word_w = cell_width(word);
        let needed = word_w + usize::from(!row.is_empty());
        if !row.is_empty() && row_w + needed > width {
            rows.push(std::mem::take(&mut row));
            row_w = 0;
        }
        if !row.is_empty() {
            row.push(' ');
            row_w += 1;
        }
        row.push_str(word);
        row_w += word_w;
    }
    rows.push(row);
    rows
}

fn digit_count(n: usize) -> usize {
    if n < 10 { 1 } else { (n.ilog10() as usize) + 1 }
}

/// When a session was last written, on the reader's own clock.
///
/// The list is ordered by recency, so its top rows all share today's date
/// and the column says nothing; the clock time does. A weekday carries the
/// week, and anything older is a plain date — the same convention a mail
/// client or `ls -l` uses, for the same reason.
fn when(t: time::OffsetDateTime, now: time::OffsetDateTime) -> String {
    let at = crate::clock::at(t, now.offset());
    let (h, m, _) = at.time().as_hms();
    match (now.date() - at.date()).whole_days() {
        0 => format!("{h:02}:{m:02}"),
        1..=6 => format!("{} {h:02}:{m:02}", &at.weekday().to_string()[..3]),
        _ => at.date().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    /// The column answers "how recent" first: a date nobody can compare at a
    /// glance is kept for rows old enough to need one.
    #[test]
    fn a_row_stamp_gets_shorter_the_more_recent_it_is() {
        let now = datetime!(2026 - 09 - 21 16:05 UTC);
        assert_eq!(when(datetime!(2026 - 09 - 21 09:07 UTC), now), "09:07");
        // Yesterday evening is a weekday, not "0 days ago": the boundary is
        // the date, not 24 hours of elapsed time.
        assert_eq!(when(datetime!(2026 - 09 - 20 23:50 UTC), now), "Sun 23:50");
        assert_eq!(when(datetime!(2026 - 09 - 15 08:00 UTC), now), "Tue 08:00");
        assert_eq!(when(datetime!(2026 - 09 - 14 08:00 UTC), now), "2026-09-14");
    }

    /// A clipped cell must still read as one: the ellipsis replaces a
    /// character rather than being appended past the budget.
    #[test]
    fn truncation_never_exceeds_its_width() {
        assert_eq!(truncate_cells("session", 7), "session");
        assert_eq!(truncate_cells("session", 4), "ses…");
        assert_eq!(truncate_cells("session", 1), "…");
        assert_eq!(truncate_cells("session", 0), "");
    }

    /// One action per row: at the popup's normal width every key sits
    /// beside its description on a single line, never stacked above it.
    #[test]
    fn every_help_row_is_one_line_at_popup_width() {
        let lines = help_lines(86, &[]);
        for &(key, description) in HELP.iter().filter(|(key, _)| !key.is_empty()) {
            assert!(
                Span::raw(key).width() < KEY_COLUMN - 1,
                "key requires its own row: {key}"
            );
            assert!(
                KEY_COLUMN + Span::raw(description).width() <= 86,
                "description wraps: {key}"
            );
            let row = lines
                .iter()
                .find(|line| {
                    line.spans
                        .first()
                        .is_some_and(|span| span.content.trim_end() == key)
                })
                .unwrap_or_else(|| panic!("missing key row: {key}"));
            assert_eq!(
                row.spans[1].content, description,
                "description is not beside {key}"
            );
            assert!(row.width() <= 86, "rendered row exceeds popup width: {key}");
        }
        let rows = HELP.iter().filter(|(key, _)| !key.is_empty()).count();
        let sections = HELP.len() - rows;
        // Each section is a heading plus a blank separator, except the first.
        assert_eq!(lines.len(), rows + sections * 2 - 1);
    }

    #[test]
    fn visible_window_slices_around_selection_for_single_and_double_height_rows() {
        assert_eq!(visible_window(0, 0, 0, 20, 1), (0, 0));
        assert_eq!(visible_window(100, 5, 0, 0, 1), (0, 0));

        // 1-line group rows: 1500 items in 20-row viewport.
        assert_eq!(visible_window(1500, 0, 0, 20, 1), (0, 20));
        assert_eq!(visible_window(1500, 19, 0, 20, 1), (0, 20));
        assert_eq!(visible_window(1500, 20, 0, 20, 1), (1, 21));
        assert_eq!(visible_window(1500, 750, 0, 20, 1), (731, 751));
        // Preserves scroll when selection is already in view.
        assert_eq!(visible_window(1500, 740, 735, 20, 1), (735, 755));
        // Scrolls up cleanly when selection moves above scroll.
        assert_eq!(visible_window(1500, 730, 735, 20, 1), (730, 750));
        // Bottom clamp never overflows total.
        assert_eq!(visible_window(1500, 1499, 1490, 20, 1), (1480, 1500));

        // 2-line session rows: even vs odd viewport height.
        assert_eq!(visible_window(1500, 0, 0, 20, 2), (0, 10));
        assert_eq!(visible_window(1500, 0, 0, 21, 2), (0, 11));
        assert_eq!(visible_window(1500, 500, 0, 20, 2), (491, 501));
        assert_eq!(visible_window(1500, 1499, 1495, 21, 2), (1490, 1500));
    }
}
