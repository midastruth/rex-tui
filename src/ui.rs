//! Drawing. Colours and formats follow `theme.conf` and `statusline.conf` of
//! omarchy-tmux-config, using the terminal's own 16 colours, so an Omarchy theme
//! change applies here too.

use std::collections::BTreeSet;
use std::num::NonZeroU16;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode, point_to_viewport};
use alacritty_terminal::vte::ansi::{Color as TermColor, CursorShape, NamedColor};
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::agents::{LAUNCHABLE, SESSION_PREFIX};
use crate::app::{App, Hit, ViewState};
use crate::graphics::{Graphics, PLACEHOLDER, Part, PlaceholderReader};
use crate::keys::{BINDINGS, COPY_MODE_HELP, PREFIX};
use crate::layout::{PlacedLayer, centered, inner};
use crate::outer::underline;
use crate::overlay::{Overlay, Picker, PickerKind, SESSION_MENU, SessionMenu};
use crate::pane::Pane;

const BACKGROUND: Color = Color::Indexed(0);
const RED: Color = Color::Indexed(1);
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
        Some(Overlay::Picker(picker)) => draw_picker(picker, app.area, buffer, &mut drawn),
        Some(Overlay::Help { scroll }) => draw_help(*scroll, app.area, buffer, &mut drawn),
        None => {}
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
        put(buffer, line, 0, message, highlight());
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
    let shape = content.cursor.shape;
    let hidden = shape == CursorShape::Hidden && !term.mode().contains(TermMode::VI);
    let point = point_to_viewport(offset, content.cursor.point)?;
    if hidden || point.line >= term.screen_lines() {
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
    let left = status_left(app, view);
    let right = status_right(app, view);
    let right_width = segments_width(&right).min(line.width);
    let left_end = put_segments(buffer, line, 0, left, hits);

    // Keep the active tab in view when there are more tabs than room.
    let tabs: Vec<Vec<Segment>> = (0..view.session.windows.len())
        .map(|index| tab(app, view, index))
        .collect();
    let widths: Vec<u16> = tabs.iter().map(|tab| segments_width(tab)).collect();
    let room = line.width.saturating_sub(left_end + right_width);
    let active = view.session.active_index().unwrap_or(0);
    let mut first = 0;
    while first < active && widths[first..=active].iter().sum::<u16>() > room {
        first += 1;
    }
    let tab_line = Rect {
        width: left_end + room,
        ..line
    };
    let mut column = left_end;
    for tab in tabs.into_iter().skip(first) {
        column = put_segments(buffer, tab_line, column, tab, hits);
    }
    put_segments(buffer, line, line.width - right_width, right, hits);
}

fn status_left(app: &App, view: &ViewState) -> Vec<Segment> {
    let window = view.session.active_index().unwrap_or(0);
    let pane = view
        .session
        .active_window()
        .and_then(|window| {
            let focused = window.focused_block_id.as_ref()?;
            window.blocks().position(|block| &block.block_id == focused)
        })
        .unwrap_or(0);
    let bold = Modifier::BOLD;
    vec![
        Segment {
            hit: Some(Hit::Session),
            ..segment(
                format!(" {}:{window}.{} ", view.session.label, pane + 1),
                style(BACKGROUND, FOREGROUND).add_modifier(bold),
            )
        },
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
    let managed = view.session.label.starts_with(SESSION_PREFIX);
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
    let frame = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
    .intersection(area);
    draw_menu(frame, title, &rows, selected, buffer, drawn);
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

/// The picker's box, its list, and its preview; also used to size previews.
pub fn picker_areas(area: Rect) -> (Rect, Rect, Rect) {
    let frame = centered(area, 90, 90);
    let content = inner(frame);
    let preview_width = (u32::from(content.width) * 62 / 100) as u16;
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
    let (frame, list, preview) = picker_areas(area);
    let title = match picker.kind {
        PickerKind::Agents => " Agent sessions ",
        PickerKind::Sessions => " Sessions ",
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
    let prompt_end = put(buffer, row(0), 0, "> ", popup_style().fg(ACCENT));
    let query: String = picker.query.text.iter().collect();
    put(buffer, row(0), prompt_end, &query, popup_style());
    let before: String = picker.query.text[..picker.query.cursor].iter().collect();
    let column = (prompt_end + before.width() as u16).min(list.width.saturating_sub(1));
    drawn.cursor = Some((Position::new(list.x + column, list.y), CursorShape::Block));

    let matches = picker.matches();
    let muted = popup_style().fg(MUTED);
    put(
        buffer,
        row(1),
        0,
        &format!("  {}/{}", matches.len(), picker.rows.len()),
        muted,
    );
    let help = match picker.kind {
        PickerKind::Agents => "enter open · ^x kill · ^r kill all idle",
        PickerKind::Servers => "enter connect",
        _ => "enter switch · ^x kill",
    };
    put(buffer, row(list.height - 1), 0, help, muted);

    let visible = usize::from(list.height - 3);
    let first = (picker.selected + 1).saturating_sub(visible);
    for (index, entry) in matches.iter().enumerate().skip(first).take(visible) {
        let line = row(2 + (index - first) as u16);
        let selected = index == picker.selected;
        let row_style = if selected {
            highlight().add_modifier(Modifier::BOLD)
        } else {
            popup_style()
        };
        fill(buffer, line, row_style);
        put(
            buffer,
            line,
            0,
            if selected { "▌ " } else { "  " },
            row_style,
        );
        put(buffer, line, 2, &entry.text, row_style);
        drawn.hits.push((line, Hit::Row(index)));
    }

    for y in preview.y..preview.bottom() {
        if preview.width > 0 {
            buffer[(preview.x, y)].set_symbol("│").set_style(muted);
        }
    }
    let screen = Rect {
        x: preview.x + 1,
        width: preview.width.saturating_sub(1),
        ..preview
    };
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

pub fn help_lines() -> Vec<String> {
    let mut lines: Vec<String> = BINDINGS
        .iter()
        .map(|binding| {
            let prefix = if binding.needs_prefix { PREFIX } else { "" };
            format!("{prefix:<9}{:<15}{}", binding.key, binding.note)
        })
        .collect();
    lines.push(String::new());
    lines.push("Copy mode".to_string());
    lines.extend(
        COPY_MODE_HELP
            .iter()
            .map(|(keys, note)| format!("         {keys:<21}{note}")),
    );
    lines
}

fn draw_help(scroll: usize, area: Rect, buffer: &mut Buffer, drawn: &mut Drawn) {
    let frame = centered(area, 80, 70);
    draw_box(
        buffer,
        frame,
        "Rex keybindings",
        style(ACCENT, BACKGROUND),
        popup_style(),
    );
    let content = inner(frame);
    for (line, y) in help_lines()
        .iter()
        .skip(scroll)
        .zip(content.y..content.bottom())
    {
        put(
            buffer,
            Rect {
                y,
                height: 1,
                ..content
            },
            0,
            line,
            popup_style(),
        );
    }
    drawn.cursor = None;
}

// ── Primitives ──────────────────────────────────────────────────────────────

/// Write text on one line, cut at its end. Returns the column after the text.
fn put(buffer: &mut Buffer, line: Rect, column: u16, text: &str, style: Style) -> u16 {
    if column >= line.width || line.height == 0 {
        return line.width.min(column);
    }
    let room = usize::from(line.width - column);
    let (end, _) = buffer.set_stringn(line.x + column, line.y, text, room, style);
    end - line.x
}

fn fill(buffer: &mut Buffer, area: Rect, style: Style) {
    for position in area.intersection(buffer.area).positions() {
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
