//! Drawing. Colours and formats follow `theme.conf` and `statusline.conf` of
//! omarchy-tmux-config, using the terminal's own 16 colours, so an Omarchy theme
//! change applies here too.

use std::collections::BTreeSet;
use std::num::NonZeroU16;
use std::ops::Range;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode, point_to_viewport};
use alacritty_terminal::vte::ansi::{Color as TermColor, CursorShape, NamedColor};
use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::agents::{self, LAUNCHABLE, State};
use crate::app::{App, Hit, ViewState};
use crate::graphics::{Graphics, PLACEHOLDER, Part, PlaceholderReader};
use crate::keys::{self, Action, BINDINGS, COPY_MODE_HELP, Mode, PREFIX};
use crate::layout::{PlacedLayer, centered, inner};
use crate::outer::underline;
use crate::overlay::{AgentMenu, Help, Overlay, Picker, PickerKind, SESSION_MENU, SessionMenu};
use crate::pane::Pane;

const BACKGROUND: Color = Color::Indexed(0);
const RED: Color = Color::Indexed(1);
const GREEN: Color = Color::Indexed(2);
const YELLOW: Color = Color::Indexed(3);
const ACCENT: Color = Color::Indexed(4);
const FOREGROUND: Color = Color::Indexed(7);
const MUTED: Color = Color::Indexed(8);
const BRIGHT: Color = Color::Indexed(15);

const ARROW_RIGHT: &str = "\u{e0b0}";
const ARROW_RIGHT_THIN: &str = "\u{e0b1}";
const ARROW_LEFT: &str = "\u{e0b2}";
const LAUNCH_ICON: &str = " \u{f067} ";
const CLOSE_ICON: &str = " \u{ea76}  ";
const DIVIDER: &str = "\u{4e28}";

fn style(foreground: Color, background: Color) -> Style {
    Style::new().fg(foreground).bg(background)
}

/// `message-style`, `mode-style` and `menu-selected-style` share these colours.
fn highlight() -> Style {
    style(BACKGROUND, ACCENT)
}

fn popup_style() -> Style {
    style(FOREGROUND, BACKGROUND)
}

pub struct Drawn {
    /// Also where a hidden cursor is, as input methods open their window there.
    pub cursor: Option<(Position, CursorShape)>,
    pub hits: Vec<(Rect, Hit)>,
    /// The blocks and placements of the images on the screen.
    pub images: BTreeSet<(String, u32)>,
}

pub fn draw(app: &App, buffer: &mut Buffer) -> Drawn {
    let mut drawn = Drawn {
        cursor: None,
        hits: Vec::new(),
        images: BTreeSet::new(),
    };
    let last = app.views.len().saturating_sub(1);
    for (index, view) in app.views.iter().enumerate() {
        let base = match view.frame {
            Some(frame) => {
                draw_box(buffer, frame, "", style(ACCENT, BACKGROUND), popup_style());
                popup_style()
            }
            None => Style::new().fg(Color::Reset).bg(Color::Reset),
        };
        let cursor = draw_session(app, view, base, buffer, &mut drawn.images);
        if index == last {
            drawn.cursor = cursor;
            drawn.hits.clear();
        }
        draw_status_line(app, view, buffer, &mut drawn.hits);
    }
    match &app.overlay {
        Some(Overlay::LaunchMenu(menu)) => {
            draw_launch_menu(menu.selected, app.area, buffer, &mut drawn);
        }
        Some(Overlay::SessionMenu(menu)) => {
            draw_session_menu(menu, app.area, buffer, &mut drawn);
        }
        Some(Overlay::AgentMenu(menu)) => draw_agent_menu(menu, app.area, buffer, &mut drawn),
        Some(Overlay::Picker(picker)) => draw_picker(picker, app.area, buffer, &mut drawn),
        Some(Overlay::Help(help)) => draw_help(help, app.area, buffer, &mut drawn),
        None if app.shows_hints => draw_hints(app, buffer, &mut drawn),
        None => {
            if let Some(mode) = app.mode {
                draw_mode(mode, app.area, buffer, &mut drawn);
            }
        }
    }
    draw_message_line(app, buffer, &mut drawn);
    drawn
}

/// Prompts, questions and messages replace the status line, as in tmux.
fn draw_message_line(app: &App, buffer: &mut Buffer, drawn: &mut Drawn) {
    let line = Rect {
        y: app.area.bottom().saturating_sub(1),
        height: 1,
        ..app.area
    };
    if line.is_empty() {
        return;
    }
    if let Some(confirm) = &app.confirm {
        fill(buffer, line, highlight());
        let end = put(buffer, line, 0, &confirm.question, highlight());
        drawn.cursor = Some((Position::new(line.x + end, line.y), CursorShape::Block));
    } else if let Some(prompt) = &app.prompt {
        fill(buffer, line, highlight());
        let start = put(buffer, line, 0, &prompt.label, highlight());
        let text: String = prompt.text.iter().collect();
        put(buffer, line, start, &text, highlight());
        let before: String = prompt.text[..prompt.cursor].iter().collect();
        let column = (start + before.width() as u16).min(line.width - 1);
        drawn.cursor = Some((Position::new(line.x + column, line.y), CursorShape::Block));
    } else if let Some((message, _)) = &app.message {
        fill(buffer, line, highlight());
        put_cut(buffer, line, 0, message, highlight());
    }
}

fn draw_session(
    app: &App,
    view: &ViewState,
    base: Style,
    buffer: &mut Buffer,
    images: &mut BTreeSet<(String, u32)>,
) -> Option<(Position, CursorShape)> {
    let focused = view.session.focused_block();
    let mut cursor = None;
    for layer in &view.placed {
        if let Some(frame) = layer.frame {
            draw_box(buffer, frame, "", style(ACCENT, BACKGROUND), popup_style());
        }
        let base = if layer.frame.is_some() {
            popup_style()
        } else {
            base
        };
        for (block, area) in &layer.panes {
            fill(buffer, *area, base);
            // A later layer can cover an earlier one, so only the focused pane
            // may set the cursor.
            let Some(pane) = app.panes.get(block) else {
                continue;
            };
            let mut keys = BTreeSet::new();
            let shows_images = app.outer.shows_images;
            let pane_cursor =
                draw_pane(pane, *area, base, buffer, shows_images.then_some(&mut keys));
            images.extend(keys.into_iter().map(|key| (block.clone(), key)));
            if focused == Some(block) {
                cursor = pane_cursor;
            }
        }
        draw_borders(layer, focused, base, buffer);
    }
    cursor
}

fn draw_pane(
    pane: &Pane,
    area: Rect,
    base: Style,
    buffer: &mut Buffer,
    images: Option<&mut BTreeSet<u32>>,
) -> Option<(Position, CursorShape)> {
    // Another client can own the block and make it taller than this pane. Then
    // follow the cursor, so that typing stays in view.
    let below = (pane.term.grid().cursor.point.line.0 + 1 - i32::from(area.height)).max(0);
    let skip_rows = if pane.in_copy_mode() {
        0
    } else {
        below as usize
    };
    let images = images.map(|keys| (pane.graphics(), keys));
    let cursor = draw_term(&pane.term, area, skip_rows, base, buffer, images);
    if pane.in_copy_mode() {
        let (offset, total) = pane.copy_position();
        let text = format!("[{offset}/{total}]");
        let start = area.width.saturating_sub(text.len() as u16);
        put(
            buffer,
            Rect {
                height: area.height.min(1),
                ..area
            },
            start,
            &text,
            highlight(),
        );
    }
    cursor
}

/// Draw a terminal's visible lines, leaving out the first `skip_rows`. Images are
/// drawn if there is a set to put their keys in.
fn draw_term(
    term: &Term<VoidListener>,
    area: Rect,
    skip_rows: usize,
    base: Style,
    buffer: &mut Buffer,
    mut images: Option<(&Graphics, &mut BTreeSet<u32>)>,
) -> Option<(Position, CursorShape)> {
    let mut placeholders = PlaceholderReader::default();
    let content = term.renderable_content();
    let offset = content.display_offset;
    let selection = content.selection;
    let place = |row: usize, column: usize| {
        let row = row.checked_sub(skip_rows)?;
        let inside = row < usize::from(area.height) && column < usize::from(area.width);
        inside.then(|| Position::new(area.x + column as u16, area.y + row as u16))
    };
    for indexed in content.display_iter {
        let (point, cell) = (indexed.point, indexed.cell);
        let is_placeholder = cell.c == PLACEHOLDER;
        let part = images.as_mut().and_then(|(graphics, keys)| {
            let part = if is_placeholder {
                let at = (point.line.0 as usize, point.column.0);
                placeholders.read(graphics, cell, at)
            } else {
                Part::of(cell).filter(|part| graphics.has(part.key))
            }?;
            let symbol = part.symbol()?;
            keys.insert(part.key);
            Some((part, symbol))
        });
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && part.is_none() {
            continue;
        }
        let row = (point.line.0 + offset as i32) as usize;
        let Some(position) = place(row, point.column.0) else {
            continue;
        };
        let mut cell_style = base;
        if let Some(color) = convert_color(cell.fg) {
            cell_style = cell_style.fg(color);
        }
        if let Some(color) = convert_color(cell.bg) {
            cell_style = cell_style.bg(color);
        }
        for (flag, modifier) in [
            (Flags::BOLD, Modifier::BOLD),
            (Flags::DIM, Modifier::DIM),
            (Flags::ITALIC, Modifier::ITALIC),
            (Flags::INVERSE, Modifier::REVERSED),
            (Flags::STRIKEOUT, Modifier::CROSSED_OUT),
            (Flags::HIDDEN, Modifier::HIDDEN),
        ] {
            if cell.flags.intersects(flag) {
                cell_style = cell_style.add_modifier(modifier);
            }
        }
        cell_style = cell_style.add_modifier(underline(cell.flags));
        if let Some(color) = cell.underline_color().and_then(convert_color) {
            cell_style = cell_style.underline_color(color);
        }
        if selection.is_some_and(|range| range.contains(point)) {
            cell_style = highlight();
        }
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let target = &mut buffer[position];
        if let Some((part, symbol)) = part {
            let (red, green, blue) = part.color();
            let background = cell_style.bg.unwrap_or(Color::Reset);
            target
                .set_symbol(&symbol)
                .set_style(style(Color::Rgb(red, green, blue), background))
                .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            continue;
        }
        target.set_style(cell_style);
        if is_placeholder || wide && position.x + 1 >= area.right() || cell.c.is_control() {
            target.set_symbol(" ");
            continue;
        }
        match cell.zerowidth() {
            None => {
                target.set_char(cell.c);
            }
            Some(combining) => {
                let mut symbol: String = std::iter::once(cell.c)
                    .chain(combining.iter().copied())
                    .collect();
                if !wide {
                    // Without clusters Rex keeps these apart; the outer terminal
                    // would show a wide emoji, or join it to the next one.
                    symbol.retain(|c| !matches!(c, '\u{fe0f}' | '\u{200d}'));
                }
                target.set_symbol(&symbol);
            }
        }
        let columns = 1 + u16::from(wide);
        if target.symbol().width() != usize::from(columns) {
            // Rex decides how much room the text has, not ratatui.
            let columns = NonZeroU16::new(columns).unwrap_or(NonZeroU16::MIN);
            target.set_diff_option(CellDiffOption::ForcedWidth(columns));
        }
        if wide {
            buffer[(position.x + 1, position.y)].reset();
        }
    }
    let mut shape = content.cursor.shape;
    if shape == CursorShape::Hidden && term.mode().contains(TermMode::VI) {
        shape = CursorShape::Block;
    }
    let point = point_to_viewport(offset, content.cursor.point)?;
    if point.line >= term.screen_lines() {
        return None;
    }
    Some((place(point.line, point.column.0)?, shape))
}

/// `None` keeps the pane's default colour.
fn convert_color(color: TermColor) -> Option<Color> {
    match color {
        TermColor::Spec(rgb) => Some(Color::Rgb(rgb.r, rgb.g, rgb.b)),
        TermColor::Indexed(index) => Some(Color::Indexed(index)),
        TermColor::Named(name) => match name {
            NamedColor::DimBlack => Some(Color::Indexed(0)),
            NamedColor::DimRed => Some(Color::Indexed(1)),
            NamedColor::DimGreen => Some(Color::Indexed(2)),
            NamedColor::DimYellow => Some(Color::Indexed(3)),
            NamedColor::DimBlue => Some(Color::Indexed(4)),
            NamedColor::DimMagenta => Some(Color::Indexed(5)),
            NamedColor::DimCyan => Some(Color::Indexed(6)),
            NamedColor::DimWhite => Some(Color::Indexed(7)),
            name if (name as usize) < 16 => Some(Color::Indexed(name as u8)),
            _ => None,
        },
    }
}

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

fn draw_borders(layer: &PlacedLayer, focused: Option<&str>, base: Style, buffer: &mut Buffer) {
    let on_border = |x: i32, y: i32| {
        layer.borders.iter().any(|border| {
            let line = border.line;
            (i32::from(line.x)..i32::from(line.right())).contains(&x)
                && (i32::from(line.y)..i32::from(line.bottom())).contains(&y)
        })
    };
    let active = layer
        .panes
        .iter()
        .find(|(block, _)| Some(block.as_str()) == focused);
    // A border belongs to the active pane where it touches it, corners included.
    let near_active = |position: Position| {
        active.is_some_and(|(_, area)| {
            let grown = Rect {
                x: area.x.saturating_sub(1),
                y: area.y.saturating_sub(1),
                width: area.width + 1 + area.x.min(1),
                height: area.height + 1 + area.y.min(1),
            };
            grown.contains(position)
        })
    };
    for border in &layer.borders {
        for position in border.line.positions() {
            let (x, y) = (i32::from(position.x), i32::from(position.y));
            let mut arms = if border.direction == "vertical" {
                LEFT | RIGHT
            } else {
                UP | DOWN
            };
            for (dx, dy, arm) in [(0, -1, UP), (0, 1, DOWN), (-1, 0, LEFT), (1, 0, RIGHT)] {
                if on_border(x + dx, y + dy) {
                    arms |= arm;
                }
            }
            let symbol = match arms {
                arms if arms == LEFT | RIGHT => "─",
                arms if arms == UP | DOWN => "│",
                arms if arms == LEFT | RIGHT | UP => "┴",
                arms if arms == LEFT | RIGHT | DOWN => "┬",
                arms if arms == UP | DOWN | LEFT => "┤",
                arms if arms == UP | DOWN | RIGHT => "├",
                _ => "┼",
            };
            let color = if near_active(position) { ACCENT } else { MUTED };
            buffer[position]
                .set_symbol(symbol)
                .set_style(base.fg(color));
        }
    }
}

// ── Status line ─────────────────────────────────────────────────────────────

struct Segment {
    text: String,
    style: Style,
    hit: Option<Hit>,
}

fn segment(text: impl Into<String>, style: Style) -> Segment {
    Segment {
        text: text.into(),
        style,
        hit: None,
    }
}

fn segments_width(segments: &[Segment]) -> u16 {
    segments
        .iter()
        .map(|segment| segment.text.width() as u16)
        .sum()
}

fn put_segments(
    buffer: &mut Buffer,
    line: Rect,
    start: u16,
    segments: Vec<Segment>,
    hits: &mut Vec<(Rect, Hit)>,
) -> u16 {
    let mut column = start;
    for segment in segments {
        let end = put(buffer, line, column, &segment.text, segment.style);
        if let Some(hit) = segment.hit {
            hits.push((
                Rect {
                    x: line.x + column,
                    width: end - column,
                    ..line
                },
                hit,
            ));
        }
        column = end;
    }
    column
}

fn draw_status_line(app: &App, view: &ViewState, buffer: &mut Buffer, hits: &mut Vec<(Rect, Hit)>) {
    let line = view.status_line;
    if line.is_empty() {
        return;
    }
    fill(buffer, line, style(FOREGROUND, Color::Reset));
    let tabs: Vec<Vec<Segment>> = (0..view.session.windows.len())
        .map(|index| tab(app, view, index))
        .collect();
    let widths: Vec<u16> = tabs.iter().map(|tab| segments_width(tab)).collect();
    let active = view.session.active_index().unwrap_or(0);

    // On a narrow terminal the active tab matters more than the user and the badges.
    let mut left = status_left(app, view, true);
    let mut right = status_right(app, view);
    let tab_width = widths.get(active).copied().unwrap_or(0) + 2 * MORE_WIDTH;
    let is_full = |left: &[Segment], right: &[Segment]| {
        segments_width(left) + segments_width(right) + tab_width > line.width
    };
    if is_full(&left, &right) {
        left = status_left(app, view, false);
        if is_full(&left, &right) {
            right.clear();
        }
    }
    let right_width = segments_width(&right).min(line.width);
    let left_end = put_segments(buffer, line, 0, left, hits);

    let room = line.width.saturating_sub(left_end + right_width);
    let tab_line = Rect {
        width: left_end + room,
        ..line
    };
    let shown = visible_tabs(&widths, active, room);
    let hidden = |range: Range<usize>, text: String| {
        let hit = Some(Hit::MoreWindows);
        let text = if range.is_empty() {
            String::new()
        } else {
            text
        };
        let mut windows = view.session.windows[range].iter();
        let rings = windows.any(|window| app.bells.contains(&window.window_id));
        let color = if rings { RED } else { ACCENT };
        vec![Segment {
            hit,
            ..segment(text, style(color, Color::Reset))
        }]
    };
    let before = hidden(0..shown.start, format!(" ‹{} ", shown.start));
    let after = shown.end..tabs.len();
    let after = hidden(after.clone(), format!(" {}› ", after.len()));
    let mut column = put_segments(buffer, tab_line, left_end, before, hits);
    for tab in tabs.into_iter().take(shown.end).skip(shown.start) {
        column = put_segments(buffer, tab_line, column, tab, hits);
    }
    put_segments(buffer, tab_line, column, after, hits);
    put_segments(buffer, line, line.width - right_width, right, hits);
}

/// Room for the count of tabs that don't fit, on one side.
const MORE_WIDTH: u16 = 4;

/// The tabs to show: all if they fit, or else as many as fit around the active one.
fn visible_tabs(widths: &[u16], active: usize, room: u16) -> Range<usize> {
    let total = |range: Range<usize>| widths[range].iter().map(|w| u32::from(*w)).sum::<u32>();
    if active >= widths.len() || total(0..widths.len()) <= u32::from(room) {
        return 0..widths.len();
    }
    let room = u32::from(room.saturating_sub(2 * MORE_WIDTH));
    let mut shown = active..active + 1;
    while shown.start > 0 && total(shown.start - 1..shown.end) <= room {
        shown.start -= 1;
    }
    while shown.end < widths.len() && total(shown.start..shown.end + 1) <= room {
        shown.end += 1;
    }
    shown
}

fn status_left(app: &App, view: &ViewState, with_identity: bool) -> Vec<Segment> {
    let window = view.session.active_index().unwrap_or(0);
    let pane = view
        .session
        .active_window()
        .and_then(|window| {
            let focused = window.focused_block_id.as_ref()?;
            window.blocks().position(|block| &block.block_id == focused)
        })
        .unwrap_or(0);
    let zoomed = view.session.active_window().is_some_and(|window| {
        window.zoomed_block_id.is_some() || window.tiled_zoomed_block_id.is_some()
    });
    let zoom = if zoomed { "Z " } else { "" };
    let bold = Modifier::BOLD;
    let session = Segment {
        hit: Some(Hit::Session),
        ..segment(
            format!(" {}:{window}.{} {zoom}", view.session.label, pane + 1),
            style(BACKGROUND, FOREGROUND).add_modifier(bold),
        )
    };
    if !with_identity {
        return vec![
            session,
            segment(ARROW_RIGHT, style(FOREGROUND, Color::Reset)),
        ];
    }
    vec![
        session,
        segment(ARROW_RIGHT, style(FOREGROUND, MUTED)),
        Segment {
            hit: Some(Hit::Server),
            ..segment(
                format!(" {} ", app.identity()),
                style(FOREGROUND, MUTED).add_modifier(bold),
            )
        },
        segment(ARROW_RIGHT, style(MUTED, Color::Reset)),
    ]
}

fn status_right(app: &App, view: &ViewState) -> Vec<Segment> {
    let text = style(BACKGROUND, BRIGHT).add_modifier(Modifier::BOLD);
    let mut segments = vec![
        segment(ARROW_LEFT, style(MUTED, Color::Reset)),
        segment(ARROW_LEFT, style(FOREGROUND, MUTED)),
        segment(ARROW_LEFT, style(BRIGHT, FOREGROUND)),
    ];
    let managed = agents::is_managed(&view.session.label);
    if !managed {
        segments.push(Segment {
            hit: Some(Hit::AgentLauncher),
            ..segment(LAUNCH_ICON, text)
        });
        segments.push(segment(DIVIDER, text));
    }
    segments.push(segment(" ", text));
    let summary = app.agents.summary(app.animation_frame);
    let summary = if summary.is_empty() {
        app.link.host.clone()
    } else {
        summary
    };
    segments.push(Segment {
        hit: Some(Hit::AgentPicker),
        ..segment(summary, text)
    });
    segments.push(segment(" ", text));
    if managed {
        segments.push(segment(DIVIDER, text));
        segments.push(Segment {
            hit: Some(Hit::Detach),
            ..segment(CLOSE_ICON, text)
        });
    }
    segments
}

fn tab(app: &App, view: &ViewState, index: usize) -> Vec<Segment> {
    let window = &view.session.windows[index];
    let name = app.window_name(window);
    let active = Some(&window.window_id) == view.session.active_window_id.as_ref();
    let mut segments = if active {
        vec![
            segment(ARROW_RIGHT, style(BACKGROUND, ACCENT)),
            segment(
                format!(" {index} "),
                style(BACKGROUND, ACCENT).add_modifier(Modifier::BOLD),
            ),
            segment(ARROW_RIGHT, style(ACCENT, YELLOW)),
            segment(format!(" {name} "), style(BACKGROUND, YELLOW)),
            segment(ARROW_RIGHT, style(YELLOW, Color::Reset)),
        ]
    } else if app.bells.contains(&window.window_id) {
        let bell = style(BACKGROUND, RED).add_modifier(Modifier::BOLD);
        vec![segment(
            format!("  {index} {ARROW_RIGHT_THIN} {name}  "),
            bell,
        )]
    } else {
        vec![
            segment(ARROW_RIGHT, style(BACKGROUND, Color::Reset)),
            segment(
                format!(" {index} {ARROW_RIGHT_THIN} {name}  "),
                style(MUTED, Color::Reset),
            ),
        ]
    };
    for segment in &mut segments {
        segment.hit = Some(Hit::Window(window.window_id.clone()));
    }
    segments
}

// ── Overlays ────────────────────────────────────────────────────────────────

fn draw_launch_menu(selected: usize, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let title = " Launch agent ";
    let rows: Vec<String> = LAUNCHABLE
        .iter()
        .enumerate()
        .map(|(index, tool)| format!(" {tool:<8} ({})", index + 1))
        .collect();
    let width = title.len() as u16 + 2;
    let height = rows.len() as u16 + 2;
    let frame = centered_box(area, width, height);
    draw_menu(frame, title, &rows, selected, buffer, drawn);
}

fn draw_agent_menu(menu: &AgentMenu, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let title = format!(" {} ", menu.title);
    let widths = menu.rows.iter().map(|(label, ..)| label.width());
    let widest = widths
        .max()
        .unwrap_or(0)
        .max(title.width().saturating_sub(6));
    let rows: Vec<String> = menu
        .rows
        .iter()
        .map(|(label, key, _)| {
            let gap = " ".repeat(widest - label.width());
            format!(" {label}{gap}  ({key}) ")
        })
        .collect();
    let frame = centered_box(area, widest as u16 + 9, rows.len() as u16 + 2);
    draw_menu(frame, &title, &rows, menu.selected, buffer, drawn);
}

fn centered_box(area: Rect, width: u16, height: u16) -> Rect {
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
    .intersection(area)
}

/// Opens upwards from the status line, where the click was.
fn draw_session_menu(menu: &SessionMenu, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let rows = SESSION_MENU.map(|(label, key, _)| format!(" {label:<15} ({key}) "));
    let width = rows[0].len() as u16 + 2;
    let height = rows.len() as u16 + 2;
    let frame = Rect {
        x: menu.column.min(area.right().saturating_sub(width)),
        y: area.bottom().saturating_sub(height + 1),
        width,
        height,
    }
    .intersection(area);
    draw_menu(frame, "", &rows, menu.selected, buffer, drawn);
}

fn draw_menu(
    frame: Rect,
    title: &str,
    rows: &[String],
    selected: usize,
    buffer: &mut Buffer,
    drawn: &mut Drawn,
) {
    draw_box(
        buffer,
        frame,
        title,
        style(MUTED, BACKGROUND),
        popup_style(),
    );
    let content = inner(frame);
    for (index, row) in rows.iter().enumerate().take(usize::from(content.height)) {
        let line = Rect {
            y: content.y + index as u16,
            height: 1,
            ..content
        };
        let row_style = if index == selected {
            highlight().add_modifier(Modifier::BOLD)
        } else {
            popup_style()
        };
        fill(buffer, line, row_style);
        put(buffer, line, 0, row, row_style);
        drawn.hits.push((line, Hit::Row(index)));
    }
    drawn.cursor = None;
}

const MIN_PREVIEW_WIDTH: u16 = 80;

/// The usual width of a column of hints, the least, and the space before each.
/// The look follows which-key.nvim as cosmos-nvim sets it up.
const HINT_WIDTH: u16 = 27;
const MIN_HINT_WIDTH: u16 = 20;
const HINT_SPACING: u16 = 3;

/// The keys that can follow the prefix, above the status line.
fn draw_hints(app: &App, buffer: &mut Buffer, drawn: &mut Drawn) {
    let label = app.views.last().map_or("", |view| &view.session.label);
    let hints = keys::hints(app.views.len() > 1, agents::is_managed(label));
    let area = app.area;
    let rows_in = |columns| (hints.len() as u16).div_ceil(columns);
    // An empty line above, the footer with one above it, and the status line.
    let room = area.height.saturating_sub(4);
    let mut columns = (area.width / (HINT_WIDTH + HINT_SPACING)).max(1);
    // On a small terminal, rather cut the notes than leave out keys.
    while rows_in(columns) > room && area.width / (columns + 1) >= MIN_HINT_WIDTH {
        columns += 1;
    }
    let column_width = area.width / columns;
    let rows = rows_in(columns);
    let height = rows.min(room) + 3;
    let frame = Rect {
        y: area.bottom().saturating_sub(height + 1),
        height,
        ..area
    };
    if room == 0 {
        return;
    }
    drawn.cursor = None;
    fill(buffer, frame, popup_style());
    // Many themes have a `MUTED` too close to the background to read.
    let muted = popup_style().add_modifier(Modifier::DIM);
    let shown = height - 3;
    for (index, column) in hints.chunks(usize::from(rows)).enumerate() {
        let key_width = column.iter().map(|hint| hint.key.width()).max();
        let key_width = key_width.unwrap_or(0) as u16;
        for (row, hint) in column.iter().take(usize::from(shown)).enumerate() {
            let line = Rect {
                x: frame.x + index as u16 * column_width,
                y: frame.y + 1 + row as u16,
                width: column_width,
                height: 1,
            };
            let start = HINT_SPACING + key_width - hint.key.width() as u16;
            let end = put(buffer, line, start, hint.key, popup_style().fg(ACCENT));
            let end = put(buffer, line, end + 1, "➜", muted);
            put_cut(buffer, line, end + 1, hint.note, popup_style().fg(RED));
        }
    }
    let footer = Rect {
        y: frame.bottom() - 1,
        height: 1,
        ..frame
    };
    put(buffer, footer, 1, PREFIX, popup_style().fg(GREEN));
    let keys = [("esc", "close"), ("?", "all keys")];
    let column = footer.width.saturating_sub(short_hints_width(&keys)) / 2;
    put_short_hints(buffer, footer, column, &keys);
}

/// Keys and what they do on one line, each with two spaces after it.
fn put_short_hints(buffer: &mut Buffer, line: Rect, mut column: u16, hints: &[(&str, &str)]) {
    let muted = popup_style().add_modifier(Modifier::DIM);
    for (key, what) in hints {
        column = put(buffer, line, column, key, popup_style().fg(ACCENT));
        column = put(buffer, line, column + 1, what, muted) + 2;
    }
}

fn short_hints_width(hints: &[(&str, &str)]) -> u16 {
    let width = |(key, what): &(&str, &str)| (key.width() + 1 + what.width() + 2) as u16;
    hints.iter().map(width).sum::<u16>().saturating_sub(2)
}

/// The mode that is on and its keys, on the line above the status line. It says
/// how to leave first, as a narrow terminal has no room for every key.
fn draw_mode(mode: Mode, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let line = Rect {
        y: area.bottom().saturating_sub(2),
        height: 1,
        ..area
    }
    .intersection(area);
    if line.is_empty() {
        return;
    }
    // Typing doesn't reach the pane now.
    drawn.cursor = None;
    fill(buffer, line, popup_style());
    let name = format!(" {} ", mode.name());
    let end = put(
        buffer,
        line,
        0,
        &name,
        highlight().add_modifier(Modifier::BOLD),
    ) + 2;
    let general = [("esc", "leave"), ("?", "all keys")];
    put_short_hints(buffer, line, end, &general);
    let start = end + short_hints_width(&general) + 2;
    let room = line.width.saturating_sub(start);
    let keys = mode.keys();
    let fits = |count: &usize| short_hints_width(&keys[..*count]) <= room;
    let count = (0..=keys.len()).rev().find(fits).unwrap_or(0);
    put_short_hints(buffer, line, start, &keys[..count]);
    drawn.hits.push((line, Hit::Mode));
}

/// Where telescope.nvim's `ivy` theme, which cosmos-nvim uses, puts its lists.
/// The status line stays visible.
fn bottom_panel(area: Rect) -> Rect {
    let room = area.height.saturating_sub(1);
    let height = (area.height * 2 / 3)
        .clamp(12, BOTTOM_PANEL_HEIGHT)
        .min(room);
    Rect {
        y: area.y + room - height,
        height,
        ..area
    }
}

/// The picker's box, its list, and its preview; also used to size previews.
pub fn picker_areas(kind: PickerKind, area: Rect) -> (Rect, Rect, Rect) {
    let (frame, preview_percent) = match kind {
        PickerKind::AllSessions => (bottom_panel(area), 50),
        _ => (centered(area, 90, 90), 62),
    };
    let content = inner(frame);
    // A narrow terminal has room for the list only.
    let preview_width = if content.width < MIN_PREVIEW_WIDTH {
        0
    } else {
        (u32::from(content.width) * preview_percent / 100) as u16
    };
    let list = Rect {
        width: content.width - preview_width,
        ..content
    };
    let preview = Rect {
        x: list.right(),
        width: preview_width,
        ..content
    };
    (frame, list, preview)
}

const BOTTOM_PANEL_HEIGHT: u16 = 25;

const SERVER_HELP: [&str; 7] = [
    "Type an address to connect to it:",
    "  ssh://user@host",
    "  ssh://user@host:2222",
    "",
    "Put a name first to save it as well:",
    "  build ssh://user@host",
    "Saved servers are shared with `rex hosts`.",
];

fn draw_picker(picker: &Picker, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let (frame, list, preview) = picker_areas(picker.kind, area);
    let title = match picker.kind {
        PickerKind::Agents => " Agent sessions ",
        PickerKind::Destinations => " Move agent to ",
        PickerKind::Sessions => " Sessions ",
        PickerKind::AllSessions => " All sessions ",
        PickerKind::Windows => " Windows ",
        PickerKind::Servers => " Rex servers ",
    };
    draw_box(
        buffer,
        frame,
        title,
        style(ACCENT, BACKGROUND),
        popup_style(),
    );
    drawn.cursor = None;
    if list.height < 4 {
        return;
    }
    let row = |index: u16| Rect {
        y: list.y + index,
        height: 1,
        ..list
    };
    let muted = popup_style().fg(MUTED);
    let matches = picker.matches();
    let count = format!("{}/{}", matches.len(), picker.rows.len());
    let count_start = list.width.saturating_sub(count.width() as u16 + 1);
    put(buffer, row(0), count_start, &count, muted);
    // The count stays readable next to a long query.
    let search = Rect {
        width: count_start.saturating_sub(1),
        ..row(0)
    };
    let prompt_style = popup_style().fg(ACCENT).add_modifier(Modifier::BOLD);
    let prompt_end = put(buffer, search, 1, "> ", prompt_style);
    let query: String = picker.query.text.iter().collect();
    put(buffer, search, prompt_end, &query, popup_style());
    let before: String = picker.query.text[..picker.query.cursor].iter().collect();
    let column = (prompt_end + before.width() as u16).min(search.width.saturating_sub(1));
    drawn.cursor = Some((Position::new(list.x + column, list.y), CursorShape::Block));
    let content = inner(frame);
    for x in content.x..content.right() {
        buffer[(x, content.y + 1)].set_symbol("─").set_style(muted);
    }

    let new_session = picker.new_session();
    let keys: &[(&str, &str)] = match picker.kind {
        PickerKind::Sessions if new_session.is_some() => &[("enter", "create")],
        PickerKind::Agents => &[
            ("enter", "go"),
            ("M-←↓↑→", "pull here"),
            ("^b", "back"),
            ("^o", "more"),
            ("^x", "kill"),
            ("^r", "kill all idle"),
        ],
        PickerKind::Destinations => &[("enter", "move here")],
        PickerKind::Servers => &[("enter", "connect"), ("ssh://…", "add")],
        _ => &[("enter", "switch"), ("^x", "kill")],
    };
    // Agents have more keys than fit in a line.
    let key_lines: Vec<_> = keys.chunks(3).collect();
    let key_height = key_lines.len() as u16;
    for (index, keys) in key_lines.into_iter().enumerate() {
        let line = row((list.height - key_height) + index as u16);
        let mut column = 1;
        for (key, what) in keys {
            column = put(buffer, line, column, key, popup_style());
            column = put(buffer, line, column + 1, what, muted) + 2;
        }
    }

    // Not the accent colour, which would hide the colours of the states.
    let selected_style = style(FOREGROUND, MUTED).add_modifier(Modifier::BOLD);
    if let Some(name) = new_session {
        let line = row(2);
        fill(buffer, line, selected_style);
        put(buffer, line, 0, "▌", selected_style.fg(ACCENT));
        let text = format!("New session \"{name}\"");
        put_cut(buffer, line, 2, &text, selected_style);
        drawn.hits.push((line, Hit::Row(0)));
    } else if matches.is_empty() {
        let text = match picker.kind {
            _ if !picker.rows.is_empty() => "No matches",
            PickerKind::Agents => "No agents running. M-A launches one.",
            _ => "",
        };
        put(buffer, row(3), 3, text, popup_style());
    }
    let words = picker.words();
    let text_width = matches.iter().map(|row| row.text.width()).max();
    let text_width = text_width.unwrap_or(0) as u16;
    let notes = picker.notes.len().min(usize::from(list.height / 3));
    // Many themes have a `MUTED` too close to the background to read.
    let note_style = popup_style().add_modifier(Modifier::DIM);
    for (index, note) in picker.notes.iter().take(notes).enumerate() {
        let line = row(list.height - key_height - (notes - index) as u16);
        put_cut(buffer, line, 2, note, note_style);
    }
    // A line stays free above the keys, or above the notes.
    let visible = usize::from(list.height.saturating_sub(3 + key_height)).saturating_sub(notes);
    let visible = visible.max(1);
    let first = (picker.selected + 1).saturating_sub(visible);
    for (index, entry) in matches.iter().enumerate().skip(first).take(visible) {
        let line = row(2 + (index - first) as u16);
        let selected = index == picker.selected;
        let row_style = if selected {
            selected_style
        } else {
            popup_style()
        };
        fill(buffer, line, row_style);
        if selected {
            put(buffer, line, 0, "▌", row_style.fg(ACCENT));
        }
        if picker.kind == PickerKind::Agents {
            // The state first, and how long it has lasted at the right edge.
            let age = line.width.saturating_sub(entry.detail.width() as u16 + 1);
            put(buffer, line, age, &entry.detail, row_style);
            let line = Rect {
                width: age.saturating_sub(1),
                ..line
            };
            if let Some(state) = entry.state {
                put_state(buffer, line, 2, state, state.label(), row_style);
                mark_words(buffer, line, 4, state.label(), &words);
            }
            put_cut(buffer, line, 13, &entry.text, row_style);
            mark_words(buffer, line, 13, &entry.text, &words);
        } else {
            let end = put_cut(buffer, line, 2, &entry.text, row_style);
            mark_words(buffer, line, 2, &entry.text, &words);
            let start = end.max(2 + text_width) + 2;
            put_cut(buffer, line, start, &entry.detail, row_style);
            if let Some(state) = entry.state {
                // Wide enough for "10 windows".
                let start = start + 12;
                put_state(buffer, line, start, state, state.label(), row_style);
                mark_words(buffer, line, start + 2, state.label(), &words);
            }
        }
        drawn.hits.push((line, Hit::Row(index)));
    }

    let mut screen = Rect {
        x: preview.x + 1,
        width: preview.width.saturating_sub(1),
        ..preview
    };
    if preview.width > 0 {
        for y in preview.y..preview.bottom() {
            let symbol = if y == preview.y + 1 { "┼" } else { "│" };
            buffer[(preview.x, y)].set_symbol(symbol).set_style(muted);
        }
        let mut line = Rect {
            height: 1,
            ..screen
        };
        let current = picker.current();
        if let (PickerKind::Agents, Some(state)) = (picker.kind, current.and_then(|r| r.state)) {
            let text = state.description();
            let start = line.width.saturating_sub(text.width() as u16 + 3);
            put_state(buffer, line, start, state, text, popup_style());
            line.width = start.saturating_sub(1);
        }
        let heading = current.map_or("", |row| row.heading.as_str());
        put_cut(buffer, line, 1, heading, popup_style().fg(ACCENT));
        mark_words(buffer, line, 1, heading, &words);
        screen.y += 2;
        screen.height -= 2;
    }
    if picker.kind == PickerKind::Servers {
        for (y, line) in SERVER_HELP.iter().enumerate() {
            if y < usize::from(screen.height) {
                let line_area = Rect {
                    y: screen.y + y as u16,
                    height: 1,
                    ..screen
                };
                put(buffer, line_area, 1, line, popup_style());
            }
        }
    } else if let Some((_, term)) = &picker.preview {
        // Show the part of the screen that is in use, from the bottom up.
        let used = term.grid().cursor.point.line.0.max(last_used_row(term)) as usize + 1;
        let skip = used.saturating_sub(usize::from(screen.height));
        draw_term(term, screen, skip, popup_style(), buffer, None);
    }
}

fn last_used_row(term: &Term<VoidListener>) -> i32 {
    term.grid()
        .display_iter()
        .filter(|indexed| indexed.cell.c != ' ')
        .map(|indexed| indexed.point.line.0)
        .last()
        .unwrap_or(0)
}

/// Keys and what they do.
struct HelpEntry {
    keys: String,
    note: String,
    section: &'static str,
}

const HELP_KEYS_WIDTH: usize = 32;

/// Every key once: keys that do the same share a line.
fn help_entries() -> Vec<HelpEntry> {
    // For each note: its section, its keys after the prefix, and its other keys.
    let mut entries: Vec<(&str, &str, Vec<&str>, Vec<&str>)> = Vec::new();
    for binding in BINDINGS {
        let (note, key) = match binding.action {
            Action::SelectWindow(0) if binding.needs_prefix => ("Switch to window 0 to 9", "0…9"),
            Action::SelectWindow(0) => ("Switch to window 0 to 9", "M-0…9"),
            Action::SelectWindow(_) => continue,
            _ => (binding.note, binding.key),
        };
        let index = entries.iter().position(|entry| entry.1 == note);
        let index = index.unwrap_or_else(|| {
            entries.push((binding.action.section(), note, Vec::new(), Vec::new()));
            entries.len() - 1
        });
        if binding.needs_prefix {
            entries[index].2.push(key);
        } else {
            entries[index].3.push(key);
        }
    }
    let mut sections: Vec<&str> = Vec::new();
    for entry in &entries {
        if !sections.contains(&entry.0) {
            sections.push(entry.0);
        }
    }
    let position = |section| sections.iter().position(|other| *other == section);
    entries.sort_by_key(|entry| position(entry.0));
    let mut lines: Vec<HelpEntry> = entries
        .into_iter()
        .map(|(section, note, after_prefix, direct)| {
            let mut keys = direct;
            let prefixed = format!("{PREFIX} {}", after_prefix.join(" "));
            if !after_prefix.is_empty() {
                keys.push(&prefixed);
            }
            HelpEntry {
                keys: keys.join(", "),
                note: note.to_string(),
                section,
            }
        })
        .collect();
    lines.extend(COPY_MODE_HELP.iter().map(|(keys, note)| HelpEntry {
        keys: keys.to_string(),
        note: note.to_string(),
        section: "In copy mode",
    }));
    let layout_mode = Mode::Layout.keys().iter().chain(&[("Escape", "leave")]);
    lines.extend(layout_mode.map(|(keys, note)| HelpEntry {
        keys: keys.to_string(),
        note: note[..1].to_uppercase() + &note[1..],
        section: "In layout mode",
    }));
    lines
}

enum HelpLine {
    Blank,
    Heading(&'static str),
    Keys(HelpEntry),
}

/// The entries that hold every word, below their headings.
fn help_found(words: &[String]) -> Vec<HelpLine> {
    let mut lines = Vec::new();
    let mut section = "";
    for entry in help_entries() {
        let text = format!("{} {} {}", entry.keys, entry.note, entry.section).to_lowercase();
        if !words.iter().all(|word| text.contains(word)) {
            continue;
        }
        if entry.section != section {
            if !lines.is_empty() {
                lines.push(HelpLine::Blank);
            }
            section = entry.section;
            lines.push(HelpLine::Heading(section));
        }
        lines.push(HelpLine::Keys(entry));
    }
    lines
}

/// The key list as text, for `rex-tui keys`.
pub fn help_lines() -> Vec<String> {
    let text = |line| match line {
        HelpLine::Blank => String::new(),
        HelpLine::Heading(section) => section.to_string(),
        HelpLine::Keys(entry) => format!("  {:<HELP_KEYS_WIDTH$}{}", entry.keys, entry.note),
    };
    help_found(&[]).into_iter().map(text).collect()
}

fn help_area(area: Rect) -> (Rect, Rect) {
    let width = if area.width < 100 { 96 } else { 80 };
    let frame = centered(area, width, 70);
    let content = inner(frame);
    let height = content.height.saturating_sub(1);
    (frame, Rect { height, ..content })
}

/// How many lines the key list shows, and how far it can scroll.
pub fn help_scroll(help: &Help, area: Rect) -> (usize, usize) {
    let page = usize::from(help_area(area).1.height);
    let count = help_found(&help.words()).len();
    (page, count.saturating_sub(page))
}

fn draw_help(help: &Help, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let (frame, content) = help_area(area);
    let border = style(ACCENT, BACKGROUND);
    draw_box(buffer, frame, " Rex keybindings ", border, popup_style());
    drawn.cursor = None;
    if content.is_empty() {
        return;
    }
    let words = help.words();
    let lines = help_found(&words);
    let count = lines.len();
    let accent = popup_style().fg(ACCENT);
    for (entry, y) in lines
        .into_iter()
        .skip(help.scroll)
        .zip(content.y..content.bottom())
    {
        let line = Rect {
            y,
            height: 1,
            ..content
        };
        match entry {
            HelpLine::Blank => {}
            HelpLine::Heading(section) => {
                let heading = accent.add_modifier(Modifier::BOLD);
                put(buffer, line, 1, section, heading);
            }
            HelpLine::Keys(entry) => {
                let end = put(buffer, line, 3, &entry.keys, popup_style().fg(YELLOW));
                let column = end.max(3 + HELP_KEYS_WIDTH as u16 - 2) + 2;
                put_cut(buffer, line, column, &entry.note, popup_style());
            }
        }
    }
    let muted = popup_style().fg(MUTED);
    if count == 0 {
        put(buffer, content, 3, "No matches", popup_style());
    }
    let footer = Rect {
        y: content.bottom(),
        height: 1,
        ..content
    };
    let query: String = help.query.text.iter().collect();
    if help.typing || !query.is_empty() {
        let end = put(buffer, footer, 1, "/", accent);
        put(buffer, footer, end, &query, popup_style());
        if help.typing {
            let before: String = help.query.text[..help.query.cursor].iter().collect();
            let column = (end + before.width() as u16).min(footer.width - 1);
            let position = Position::new(footer.x + column, footer.y);
            drawn.cursor = Some((position, CursorShape::Block));
        }
    } else {
        put(buffer, footer, 1, "/ search · j k scroll · q close", muted);
    }
    let last = (help.scroll + usize::from(content.height)).min(count);
    if count > usize::from(content.height) {
        let position = format!("{last}/{count} ");
        let start = footer.width.saturating_sub(position.len() as u16);
        put(buffer, footer, start, &position, muted);
    }
}

/// A dot in the state's colour, and text about it.
fn put_state(buffer: &mut Buffer, line: Rect, column: u16, state: State, text: &str, base: Style) {
    let color = match state {
        State::Blocked => RED,
        State::Done => ACCENT,
        State::Idle => GREEN,
        State::Working => YELLOW,
        State::Unknown => FOREGROUND,
    };
    let dot = if state == State::Unknown {
        "○"
    } else {
        "●"
    };
    let end = put(buffer, line, column, dot, base.fg(color));
    put(buffer, line, end + 1, text, base.fg(color));
}

/// Highlight the words of a query in text that was put at `column`.
fn mark_words(buffer: &mut Buffer, line: Rect, column: u16, text: &str, words: &[String]) {
    let characters: Vec<char> = text.chars().collect();
    let lower: Vec<char> = characters
        .iter()
        .map(|character| character.to_lowercase().next().unwrap_or(*character))
        .collect();
    for word in words {
        let word: Vec<char> = word.chars().collect();
        for start in 0..lower.len() {
            if !lower[start..].starts_with(&word) {
                continue;
            }
            let width = |part: &[char]| part.iter().collect::<String>().width() as u16;
            let from = column + width(&characters[..start]);
            let to = from + width(&characters[start..start + word.len()]);
            for x in from..to.min(line.width) {
                let mark = Style::new()
                    .fg(YELLOW)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                buffer[(line.x + x, line.y)].set_style(mark);
            }
        }
    }
}

// ── Primitives ──────────────────────────────────────────────────────────────

/// Write text on one line, cut at its end. Returns the column after the text.
fn put(buffer: &mut Buffer, line: Rect, column: u16, text: &str, style: Style) -> u16 {
    if column >= line.width || line.height == 0 {
        return line.width.min(column);
    }
    let room = usize::from(line.width - column);
    let start = line.x + column;
    let (end, _) = buffer.set_stringn(start, line.y, text, room, style);
    for x in start..end {
        // What was here may have had a width of its own.
        buffer[(x, line.y)].set_diff_option(CellDiffOption::None);
    }
    if start < end {
        cut_wide(buffer, start, line.y);
    }
    end - line.x
}

/// Blank a wide character that ends in this column, which something else took.
/// ratatui would draw the character and leave out what is in this column.
fn cut_wide(buffer: &mut Buffer, x: u16, y: u16) {
    let before = x.checked_sub(1).filter(|before| *before >= buffer.area.x);
    if let Some(cell) = before.and_then(|before| buffer.cell_mut((before, y)))
        && cell.cell_width() > 1
    {
        cell.set_symbol(" ").set_diff_option(CellDiffOption::None);
    }
}

/// Like `put`, with an ellipsis where the text is cut.
fn put_cut(buffer: &mut Buffer, line: Rect, column: u16, text: &str, style: Style) -> u16 {
    if column >= line.width || usize::from(line.width - column) >= text.width() {
        return put(buffer, line, column, text, style);
    }
    let shorter = Rect {
        width: line.width - 1,
        ..line
    };
    let end = put(buffer, shorter, column, text, style);
    put(buffer, line, end, "…", style);
    line.width
}

fn fill(buffer: &mut Buffer, area: Rect, style: Style) {
    let area = area.intersection(buffer.area);
    if !area.is_empty() {
        for y in area.y..area.bottom() {
            cut_wide(buffer, area.x, y);
        }
    }
    for position in area.positions() {
        let cell = &mut buffer[position];
        cell.reset();
        cell.set_style(style);
    }
}

fn draw_box(buffer: &mut Buffer, frame: Rect, title: &str, border: Style, content: Style) {
    fill(buffer, frame, content);
    if frame.width < 2 || frame.height < 2 {
        return;
    }
    let (right, bottom) = (frame.right() - 1, frame.bottom() - 1);
    for x in frame.x + 1..right {
        buffer[(x, frame.y)].set_symbol("─").set_style(border);
        buffer[(x, bottom)].set_symbol("─").set_style(border);
    }
    for y in frame.y + 1..bottom {
        buffer[(frame.x, y)].set_symbol("│").set_style(border);
        buffer[(right, y)].set_symbol("│").set_style(border);
    }
    let corners = [
        (frame.x, frame.y, "┌"),
        (right, frame.y, "┐"),
        (frame.x, bottom, "└"),
        (right, bottom, "┘"),
    ];
    for (x, y, symbol) in corners {
        buffer[(x, y)].set_symbol(symbol).set_style(border);
    }
    put(
        buffer,
        Rect {
            height: 1,
            width: frame.width - 1,
            ..frame
        },
        1,
        title,
        border,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_tab_stays_in_view() {
        let widths = [10; 6];
        assert_eq!(visible_tabs(&widths, 5, 60), 0..6);
        assert_eq!(visible_tabs(&widths, 0, 40), 0..3);
        assert_eq!(visible_tabs(&widths, 3, 40), 1..4);
        assert_eq!(visible_tabs(&widths, 5, 5), 5..6);
        assert_eq!(visible_tabs(&[], 0, 5), 0..0);
    }

    /// What a terminal shows after the buffer is drawn on an empty screen.
    fn shown(buffer: &Buffer) -> String {
        let mut screen = vec![String::from(" "); usize::from(buffer.area.width)];
        for (x, _, cell) in Buffer::empty(buffer.area).diff(buffer) {
            screen[usize::from(x)] = cell.symbol().to_string();
            if cell.cell_width() == 2 {
                screen[usize::from(x) + 1].clear();
            }
        }
        screen.concat()
    }

    #[test]
    fn a_cut_text_ends_with_an_ellipsis() {
        for (text, expected) in [
            ("abcdef", "abcdef"),
            ("abcdefg", "abcde…"),
            ("中文字", "中文字"),
            // The last character that fits would leave no room for it.
            ("中文字体", "中文… "),
            ("a中文字", "a中文…"),
        ] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
            let end = put_cut(&mut buffer, Rect::new(0, 0, 6, 1), 0, text, Style::new());
            assert_eq!((shown(&buffer).as_str(), end), (expected, 6));
        }
    }

    #[test]
    fn what_covers_half_a_wide_character_shows() {
        let line = Rect::new(0, 0, 8, 1);
        for emoji in ["字", "👨\u{200d}💻"] {
            let mut buffer = Buffer::empty(line);
            put(&mut buffer, line, 0, "a中字字|", Style::new());
            // Rex decides the width of some characters.
            buffer[(3, 0)]
                .set_symbol(emoji)
                .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()));
            let mut second_half = buffer.clone();
            fill(&mut second_half, Rect::new(4, 0, 2, 1), Style::new());
            put(&mut second_half, line, 4, "│", Style::new());
            assert_eq!(shown(&second_half), "a中 │  |");
            put(&mut buffer, line, 3, "xy", Style::new());
            assert_eq!(shown(&buffer), "a中xy字|");
        }
    }

    #[test]
    fn help_lists_every_key_once() {
        let lines = help_lines();
        for note in BINDINGS.iter().map(|binding| binding.note) {
            let count = lines.iter().filter(|line| line.ends_with(note)).count();
            let is_window = note.starts_with("Switch to window ");
            assert_eq!(count, usize::from(!is_window), "{note}");
        }
        assert!(lines.contains(&format!(
            "  {:<HELP_KEYS_WIDTH$}Split pane horizontally",
            "M-S-Enter, C-Space | %"
        )));
        // A heading and a line, for the prefix and for layout mode, and a blank line.
        assert_eq!(help_found(&["zoom".to_string()]).len(), 5);
    }
}
