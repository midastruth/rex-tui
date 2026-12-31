//! What Rex's terminal does and `alacritty_terminal` does not: left and right
//! margins (DECLRMM and DECSLRM), clusters of characters (mode 2027), and images
//! (see `graphics`).
//!
//! Rex's terminfo offers these margins, and Neovim uses them to scroll one of
//! several side-by-side windows. `alacritty_terminal` scrolls whole lines only,
//! which would take the neighbouring windows along. While the margins are
//! narrower than the screen, `Screen` does the affected operations itself;
//! everything else goes to the terminal unchanged.
//!
//! Rex draws a cluster such as an emoji with a skin tone in one cell or two, and
//! programs that ask it so place the cursor accordingly. It does so by default.

use std::collections::VecDeque;
use std::time::Instant;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{
    Attr, CharsetIndex, ClearMode, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys, NamedMode, NamedPrivateMode,
    PrivateMode, Processor, Rgb, ScpCharPath, ScpUpdateMode, StandardCharset, TabulationClearMode,
};
use unicode_width::UnicodeWidthChar;

use crate::clusters::{self, Join};
use crate::graphics::{Command, Graphics, Part, Spot, Stamp};

const MARGIN_MODE: u16 = 69;
const CLUSTER_MODE: u16 = 2027;

// The parser drops the numbers of `CSI left ; right s`, and calling the screen
// directly would overtake output the parser holds back during a synchronized
// update. So the sequence is passed through the parser as private modes with
// numbers that no program uses.
const BARE_S: u16 = 19_999;
const LEFT_BASE: u16 = 20_000;
const RIGHT_BASE: u16 = 40_000;
const MAX_COLUMN: u16 = 19_999;
/// Stands for the next graphics command, which the parser would skip.
const GRAPHICS: u16 = 60_000;
/// Longer commands are dropped. Programs split images into much smaller ones.
const MAX_COMMAND: usize = 64 << 20;

/// Blank characters that programs hardly use.
const NARROW_STAND_IN: char = '\u{2007}';
const WIDE_STAND_IN: char = '\u{3000}';

/// Parses output into a terminal, keeping track of the margins.
#[derive(Default)]
pub struct Emulator {
    parser: Processor,
    sequence: Sequence,
    margins: Margins,
    clusters: Clusters,
    pub graphics: Graphics,
}

/// Whether characters join into clusters.
struct Clusters(bool);

impl Default for Clusters {
    fn default() -> Self {
        Self(true)
    }
}

impl Emulator {
    pub fn advance<T: EventListener>(&mut self, term: &mut Term<T>, bytes: &[u8]) {
        let bytes = self.sequence.rewrite(bytes, &mut self.graphics.queue);
        let mut screen = Screen {
            term,
            margins: &mut self.margins,
            clusters: &mut self.clusters,
            graphics: &mut self.graphics,
        };
        self.parser.advance(&mut screen, &bytes);
    }

    /// Start over with a snapshot in an empty terminal, keeping the images.
    pub fn restart<T: EventListener>(&mut self, term: &mut Term<T>, snapshot: &str) {
        let old = std::mem::take(self);
        self.advance(term, snapshot.as_bytes());
        self.graphics = old.graphics;
        // The parser that would have reached these is gone.
        self.graphics.queue.clear();
        // An image can arrive slowly: the rest of it must not show up as text.
        if matches!(old.sequence, Sequence::Apc(_) | Sequence::ApcEscape(_)) {
            self.sequence = old.sequence;
        }
    }

    /// The terminal was resized, which resets its scrolling region.
    pub fn resized(&mut self) {
        self.margins.region = Region::default();
    }

    /// When a synchronized update that has not ended should be shown anyway.
    pub fn update_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    pub fn stop_update<T: EventListener>(&mut self, term: &mut Term<T>) {
        let mut screen = Screen {
            term,
            margins: &mut self.margins,
            clusters: &mut self.clusters,
            graphics: &mut self.graphics,
        };
        self.parser.stop_sync(&mut screen);
    }
}

/// Finds `CSI … s` and graphics commands in the output, also when they are split
/// between two reads.
#[derive(Default)]
enum Sequence {
    #[default]
    Text,
    Escape,
    /// The parameters so far, or none once this cannot be `CSI … s`.
    Csi(Option<Vec<u8>>),
    /// An APC sequence so far, or none if it is too long.
    Apc(Option<Vec<u8>>),
    /// The same after an escape character, which should end it.
    ApcEscape(Option<Vec<u8>>),
}

impl Sequence {
    fn rewrite(&mut self, bytes: &[u8], commands: &mut VecDeque<Command>) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            match (&mut *self, byte) {
                (Self::Apc(sequence), 0x1b) => {
                    *self = Self::ApcEscape(sequence.take());
                    continue;
                }
                (Self::Apc(_), 0x18 | 0x1a) => {
                    *self = Self::Text;
                    continue;
                }
                (Self::Apc(sequence), _) => {
                    match sequence {
                        Some(seen) if seen.len() < MAX_COMMAND => seen.push(byte),
                        _ => *sequence = None,
                    }
                    continue;
                }
                (Self::ApcEscape(sequence), b'\\') => {
                    let sequence = sequence.take();
                    *self = Self::Text;
                    if let Some(command) = sequence.as_deref().and_then(|s| s.strip_prefix(b"G")) {
                        commands.push_back(Command::parse(command));
                        output.extend(format!("\x1b[?{GRAPHICS}h").bytes());
                    }
                    continue;
                }
                (Self::ApcEscape(_), 0x1b) => continue,
                (Self::ApcEscape(_), _) => {
                    // Another sequence starts here instead.
                    output.push(0x1b);
                    *self = match byte {
                        b'[' => Self::Csi(Some(Vec::new())),
                        _ => Self::Text,
                    };
                }
                (Self::Escape, b'_') => {
                    // The parser would drop the sequence: keep it from starting.
                    output.push(0x18);
                    *self = Self::Apc(Some(Vec::new()));
                    continue;
                }
                (_, 0x1b) => *self = Self::Escape,
                (_, 0x18 | 0x1a) => *self = Self::Text,
                // Other control characters and DEL do not end a sequence.
                (Self::Text, _) | (_, 0x00..=0x1f | 0x7f) => {}
                (Self::Escape, b'[') => *self = Self::Csi(Some(Vec::new())),
                (Self::Escape, _) => *self = Self::Text,
                (Self::Csi(parameters), 0x20..=0x3f) => match parameters {
                    Some(seen) if seen.len() < 32 && matches!(byte, b'0'..=b'9' | b';') => {
                        seen.push(byte);
                    }
                    _ => *parameters = None,
                },
                (Self::Csi(parameters), _) => {
                    let parameters = parameters.take().filter(|_| byte == b's');
                    *self = Self::Text;
                    if let Some(parameters) = parameters {
                        // The start is already on its way to the parser: cancel it.
                        output.push(0x18);
                        output.extend(margin_modes(&parameters).bytes());
                        continue;
                    }
                }
            }
            output.push(byte);
        }
        output
    }
}

fn margin_modes(parameters: &[u8]) -> String {
    if parameters.is_empty() {
        return format!("\x1b[?{BARE_S}h");
    }
    let mut numbers = parameters.split(|byte| *byte == b';').map(|digits| {
        digits.iter().fold(0u16, |number, digit| {
            number
                .saturating_mul(10)
                .saturating_add(u16::from(digit - b'0'))
                .min(MAX_COLUMN)
        })
    });
    let left = LEFT_BASE + numbers.next().unwrap_or(0);
    let right = RIGHT_BASE + numbers.next().unwrap_or(0);
    format!("\x1b[?{left};{right}h")
}

/// Zero-based and inclusive; no value means the edge of the screen.
#[derive(Default)]
struct Region {
    top: usize,
    bottom: Option<usize>,
    left: usize,
    right: Option<usize>,
}

#[derive(Default)]
struct Margins {
    enabled: bool,
    requested_left: usize,
    region: Region,
}

struct Screen<'a, T: EventListener> {
    term: &'a mut Term<T>,
    margins: &'a mut Margins,
    clusters: &'a mut Clusters,
    graphics: &'a mut Graphics,
}

impl<T: EventListener> Screen<'_, T> {
    fn last_column(&self) -> usize {
        self.term.columns() - 1
    }

    fn left(&self) -> usize {
        self.margins.region.left
    }

    fn right(&self) -> usize {
        self.margins.region.right.unwrap_or(self.last_column())
    }

    fn top(&self) -> usize {
        self.margins.region.top
    }

    fn bottom(&self) -> usize {
        let last = self.term.screen_lines() - 1;
        self.margins.region.bottom.unwrap_or(last)
    }

    /// Whether the margins are narrower than the screen.
    fn narrow(&self) -> bool {
        self.left() > 0 || self.right() < self.last_column()
    }

    fn cursor(&self) -> (usize, usize) {
        let point = self.term.grid().cursor.point;
        (point.line.0 as usize, point.column.0)
    }

    fn set_column(&mut self, column: usize) {
        let cursor = &mut self.term.grid_mut().cursor;
        cursor.point.column = Column(column);
        cursor.input_needs_wrap = false;
    }

    fn set_line(&mut self, line: usize) {
        let cursor = &mut self.term.grid_mut().cursor;
        cursor.point.line = Line(line as i32);
        cursor.input_needs_wrap = false;
    }

    fn between_margins(&self) -> bool {
        (self.left()..=self.right()).contains(&self.cursor().1)
    }

    fn in_region(&self) -> bool {
        self.between_margins() && (self.top()..=self.bottom()).contains(&self.cursor().0)
    }

    fn set_margins(&mut self, left: usize, right: usize) {
        if !self.margins.enabled {
            return;
        }
        let columns = self.term.columns();
        let left = left.max(1);
        let right = if right == 0 { columns } else { right }.min(columns);
        if left < right {
            self.margins.region.left = left - 1;
            self.margins.region.right = (right < columns).then_some(right - 1);
            self.goto(0, 0);
        }
    }

    fn blank(&self) -> Cell {
        self.term.grid().cursor.template.bg.into()
    }

    /// A wide character cannot survive half of it moving.
    fn split_wide(&mut self, line: usize, column: usize) {
        if column == 0 || column > self.last_column() {
            return;
        }
        let row = &mut self.term.grid_mut()[Line(line as i32)];
        if row[Column(column)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            for column in [column - 1, column] {
                let cell = &mut row[Column(column)];
                cell.c = ' ';
                cell.flags
                    .remove(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER);
            }
        }
    }

    /// Move the lines from `top` to the bottom margin, between the margins only.
    fn shift_lines(&mut self, top: usize, count: usize, up: bool) {
        let (left, right, bottom) = (self.left(), self.right(), self.bottom());
        if top > bottom {
            return;
        }
        for line in top..=bottom {
            self.split_wide(line, left);
            self.split_wide(line, right + 1);
        }
        let blank = self.blank();
        let height = bottom - top + 1;
        let count = count.min(height);
        let grid = self.term.grid_mut();
        for step in 0..height {
            let line = if up { top + step } else { bottom - step };
            let source = (step + count < height).then(|| {
                let source = if up { line + count } else { line - count };
                Line(source as i32)
            });
            for column in (left..=right).map(Column) {
                let cell = source.map_or_else(|| blank.clone(), |from| grid[from][column].clone());
                grid[Line(line as i32)][column] = cell;
            }
        }
        // Selected text may have moved or gone.
        self.term.selection = None;
    }

    /// Move the cells from the cursor to the right margin along the line.
    fn shift_cells(&mut self, count: usize, insert: bool) {
        self.term.grid_mut().cursor.input_needs_wrap = false;
        if !self.between_margins() {
            return;
        }
        let (line, start) = self.cursor();
        let end = self.right() + 1;
        let count = count.min(end - start);
        self.split_wide(line, start);
        self.split_wide(line, end);
        self.split_wide(line, if insert { end - count } else { start + count });
        let blank = self.blank();
        let row = &mut self.term.grid_mut()[Line(line as i32)][Column(start)..Column(end)];
        if insert {
            row.rotate_right(count);
            row[..count].fill(blank);
        } else {
            row.rotate_left(count);
            let kept = row.len() - count;
            row[kept..].fill(blank);
        }
    }

    /// Rex, like xterm, goes to the first column after inserting or deleting
    /// lines.
    fn leave_column(&mut self) {
        let (line, _) = self.cursor();
        if (self.top()..=self.bottom()).contains(&line) {
            self.set_column(0);
        }
    }

    fn wrap(&mut self) {
        self.linefeed();
        let left = self.left();
        self.set_column(left);
    }

    fn input_between(&mut self, c: char, width: usize) {
        let wraps = self.term.mode().contains(TermMode::LINE_WRAP);
        if self.term.grid().cursor.input_needs_wrap {
            if wraps {
                self.wrap();
            }
            self.term.grid_mut().cursor.input_needs_wrap = false;
        }
        let end = |screen: &Self| {
            if screen.cursor().1 > screen.right() {
                screen.term.columns()
            } else {
                screen.right() + 1
            }
        };
        let mut limit = end(self);
        let inserts = self.term.mode().contains(TermMode::INSERT);
        // Like Rex, do not insert a wide character that has to wrap first.
        let room = self.cursor().1 + width <= limit;
        if !room && !wraps {
            self.term.grid_mut().cursor.input_needs_wrap = true;
            return;
        }
        if inserts {
            if room {
                self.shift_cells(width, true);
            }
            // The terminal would shift the whole line.
            self.term.unset_mode(Mode::Named(NamedMode::Insert));
        }
        if !room {
            let column = self.cursor().1;
            self.term.input(' ');
            self.set_column(column);
            self.wrap();
            limit = end(self);
        }
        let column = self.cursor().1;
        if column + width <= limit {
            self.write(c, width);
        }
        if inserts {
            self.term.set_mode(Mode::Named(NamedMode::Insert));
        }
        if column + width >= limit {
            self.set_column(limit - 1);
            self.term.grid_mut().cursor.input_needs_wrap = true;
        }
    }
}

impl<T: EventListener> Screen<'_, T> {
    /// Write a character that takes `width` columns. The terminal has its own
    /// idea of a few widths, so those go in under a stand-in.
    fn write(&mut self, c: char, width: usize) {
        if c.width() == Some(width) {
            return self.term.input(c);
        }
        let stand_in = if width == 1 {
            NARROW_STAND_IN
        } else {
            WIDE_STAND_IN
        };
        self.term.input(stand_in);
        if let Some((line, column)) = self.previous_cell() {
            let cell = &mut self.term.grid_mut()[Line(line as i32)][Column(column)];
            if cell.c == stand_in {
                cell.c = c;
            }
        }
    }

    /// Where the character before the cursor starts.
    fn previous_cell(&self) -> Option<(usize, usize)> {
        let (line, column) = self.cursor();
        let column = if self.term.grid().cursor.input_needs_wrap {
            column
        } else {
            column.checked_sub(1)?
        };
        let cell = &self.term.grid()[Line(line as i32)][Column(column)];
        let spacer = cell.flags.contains(Flags::WIDE_CHAR_SPACER);
        Some((line, column.saturating_sub(usize::from(spacer))))
    }

    fn append(&mut self, c: char) {
        if let Some((line, column)) = self.previous_cell() {
            self.term.grid_mut()[Line(line as i32)][Column(column)].push_zerowidth(c);
        }
    }

    /// Whether there is a character before the cursor. The terminal cannot tell
    /// a space from a cell that was never written.
    fn follows_text(&self) -> bool {
        self.previous_cell().is_some_and(|(line, column)| {
            self.term.grid()[Line(line as i32)][Column(column)].c != ' '
        })
    }

    /// Add a character to the cluster before the cursor, if it belongs there.
    fn join(&mut self, c: char) -> bool {
        let Some((line, column)) = self.previous_cell().filter(|_| self.follows_text()) else {
            return false;
        };
        let cell = &self.term.grid()[Line(line as i32)][Column(column)];
        let is_wide = cell.flags.contains(Flags::WIDE_CHAR);
        let fits = match clusters::join(cell.c, cell.zerowidth().unwrap_or_default(), c) {
            Join::No => return false,
            Join::Dropped => return true,
            Join::Wide if !is_wide => self.widen(line, column),
            Join::Narrow if is_wide => {
                self.make_narrow(line, column);
                true
            }
            Join::Same | Join::Wide | Join::Narrow => true,
        };
        if fits {
            self.append(c);
        }
        true
    }

    /// Write the cluster in a cell again with two columns, on the next line if
    /// this one is full.
    fn widen(&mut self, line: usize, column: usize) -> bool {
        let at_end = column == self.right() || column == self.last_column();
        if at_end && !self.term.mode().contains(TermMode::LINE_WRAP) {
            return false;
        }
        let cell = &self.term.grid()[Line(line as i32)][Column(column)];
        let (c, rest) = (cell.c, cell.zerowidth().unwrap_or_default().to_vec());
        self.set_column(column);
        let inserts = self.term.mode().contains(TermMode::INSERT);
        self.term.unset_mode(Mode::Named(NamedMode::Insert));
        if self.narrow() {
            self.input_between(WIDE_STAND_IN, 2);
        } else {
            self.term.input(WIDE_STAND_IN);
        }
        if inserts {
            self.term.set_mode(Mode::Named(NamedMode::Insert));
        }
        if let Some((line, column)) = self.previous_cell() {
            let cell = &mut self.term.grid_mut()[Line(line as i32)][Column(column)];
            cell.c = c;
            for c in rest {
                cell.push_zerowidth(c);
            }
        }
        true
    }

    fn make_narrow(&mut self, line: usize, column: usize) {
        let row = &mut self.term.grid_mut()[Line(line as i32)];
        row[Column(column)].flags.remove(Flags::WIDE_CHAR);
        row[Column(column + 1)]
            .flags
            .remove(Flags::WIDE_CHAR_SPACER);
        let cursor = &mut self.term.grid_mut().cursor;
        if cursor.input_needs_wrap {
            // The cursor is still on the column that just became free.
            cursor.input_needs_wrap = false;
        } else {
            let (_, column) = self.cursor();
            self.set_column(column - 1);
        }
    }
}

impl<T: EventListener> Screen<'_, T> {
    fn run_graphics(&mut self) {
        let Some(command) = self.graphics.queue.pop_front() else {
            return;
        };
        if command.deletes() {
            let spots = self.image_spots();
            self.graphics.delete(&command, self.cursor(), &spots);
        } else if let Some(stamp) = self.graphics.run(command) {
            self.stamp(&stamp);
            if self.graphics.wants_collection() {
                let cells = self.term.grid();
                let (top, bottom) = (self.term.topmost_line(), self.term.bottommost_line());
                let parts = (top.0..=bottom.0)
                    .flat_map(|line| &cells[Line(line)])
                    .filter_map(Part::of);
                let on_grid = parts.map(|part| part.key).collect();
                self.graphics.collect(&on_grid);
            }
        }
    }

    /// Where images are on the screen.
    fn image_spots(&self) -> Vec<Spot> {
        let mut spots = Vec::new();
        for line in 0..self.term.screen_lines() {
            let row = &self.term.grid()[Line(line as i32)];
            for column in 0..self.term.columns() {
                if let Some(part) = Part::of(&row[Column(column)]) {
                    let key = part.key;
                    spots.push(Spot { key, line, column });
                }
            }
        }
        spots
    }

    /// Mark the cells an image lies on, from the cursor on. Unless the program
    /// asked otherwise, the cursor goes along, and the screen scrolls with it.
    fn stamp(&mut self, stamp: &Stamp) {
        let (mut line, start) = self.cursor();
        let last_line = self.term.screen_lines() - 1;
        let columns = self.term.columns();
        let end = (start + stamp.columns).min(columns);
        // Rex scrolls no further than this; what is below the screen is lost.
        let rows = stamp.rows.min(2 * (last_line + 1));
        for row in 0..rows {
            let cells = &mut self.term.grid_mut()[Line(line as i32)];
            for column in start..end {
                let part = Part {
                    key: stamp.key,
                    row,
                    column: column - start,
                };
                part.mark(&mut cells[Column(column)]);
            }
            if row + 1 == rows {
                break;
            }
            if stamp.moves_cursor {
                let scrolls = line == self.bottom() && (!self.narrow() || self.between_margins());
                self.linefeed();
                if line == self.cursor().0 && !scrolls {
                    break;
                }
                line = self.cursor().0;
            } else if line == last_line {
                break;
            } else {
                line += 1;
            }
        }
        if stamp.moves_cursor {
            if start + stamp.columns < columns {
                self.set_column(start + stamp.columns);
            } else {
                self.linefeed();
                self.set_column(0);
            }
        }
    }
}

/// Handler methods that margins do not change.
macro_rules! forward {
    ($($name:ident($($argument:ident: $kind:ty),*);)*) => {
        $(fn $name(&mut self, $($argument: $kind),*) {
            self.term.$name($($argument),*);
        })*
    };
}

impl<T: EventListener> Handler for Screen<'_, T> {
    fn input(&mut self, c: char) {
        let Some(width) = clusters::width(c) else {
            return;
        };
        if self.clusters.0 && !c.is_ascii() && self.join(c) {
            return;
        }
        match width {
            0 if self.clusters.0 && self.follows_text() => {}
            0 => self.append(c),
            _ if self.narrow() => self.input_between(c, width),
            _ => self.write(c, width),
        }
    }

    fn goto(&mut self, line: i32, column: usize) {
        if self.narrow() && self.term.mode().contains(TermMode::ORIGIN) {
            let column = column.saturating_add(self.left()).min(self.right());
            self.term.goto(line, column);
        } else {
            self.term.goto(line, column);
        }
    }

    fn goto_col(&mut self, column: usize) {
        if self.narrow() && self.term.mode().contains(TermMode::ORIGIN) {
            let column = column.saturating_add(self.left()).min(self.right());
            self.set_column(column);
        } else {
            self.term.goto_col(column);
        }
    }

    fn move_forward(&mut self, columns: usize) {
        let (_, column) = self.cursor();
        if self.narrow() && column <= self.right() {
            self.set_column(column.saturating_add(columns).min(self.right()));
        } else {
            self.term.move_forward(columns);
        }
    }

    // The terminal lets these two leave the scrolling region, and misplaces them
    // in origin mode.
    fn move_up(&mut self, lines: usize) {
        let (line, _) = self.cursor();
        let limit = if line >= self.top() { self.top() } else { 0 };
        self.set_line(line.saturating_sub(lines).max(limit));
    }

    fn move_down(&mut self, lines: usize) {
        let (line, _) = self.cursor();
        let limit = if line <= self.bottom() {
            self.bottom()
        } else {
            self.term.screen_lines() - 1
        };
        self.set_line(line.saturating_add(lines).min(limit));
    }

    fn move_backward(&mut self, columns: usize) {
        let (_, column) = self.cursor();
        if self.narrow() && column >= self.left() {
            self.set_column(column.saturating_sub(columns).max(self.left()));
        } else {
            self.term.move_backward(columns);
        }
    }

    fn backspace(&mut self) {
        if self.narrow() {
            self.move_backward(1);
        } else {
            self.term.backspace();
        }
    }

    fn move_down_and_cr(&mut self, lines: usize) {
        self.move_down(lines);
        self.carriage_return();
    }

    fn move_up_and_cr(&mut self, lines: usize) {
        self.move_up(lines);
        self.carriage_return();
    }

    fn carriage_return(&mut self) {
        let left = self.left();
        let origin = self.term.mode().contains(TermMode::ORIGIN);
        if self.narrow() && (origin || self.cursor().1 >= left) {
            self.set_column(left);
        } else {
            self.term.carriage_return();
        }
    }

    fn put_tab(&mut self, count: u16) {
        if self.narrow() {
            self.move_forward_tabs(count);
        } else {
            self.term.put_tab(count);
        }
    }

    fn move_forward_tabs(&mut self, count: u16) {
        if !self.narrow() {
            return self.term.move_forward_tabs(count);
        }
        let right = self.right();
        // From the margin on, a tab stays where it is.
        if self.cursor().1 < right {
            self.term.move_forward_tabs(count);
            let column = self.cursor().1.min(right);
            self.set_column(column);
        }
    }

    fn linefeed(&mut self) {
        if !self.narrow() {
            self.term.linefeed();
            self.term.grid_mut().cursor.input_needs_wrap = false;
            return;
        }
        let (line, _) = self.cursor();
        if line == self.bottom() {
            if self.between_margins() {
                self.shift_lines(self.top(), 1, true);
            }
        } else if line + 1 < self.term.screen_lines() {
            self.set_line(line + 1);
        }
        self.term.grid_mut().cursor.input_needs_wrap = false;
    }

    fn newline(&mut self) {
        self.linefeed();
        if self.term.mode().contains(TermMode::LINE_FEED_NEW_LINE) {
            self.carriage_return();
        }
    }

    fn reverse_index(&mut self) {
        if !self.narrow() {
            return self.term.reverse_index();
        }
        let (line, _) = self.cursor();
        if line == self.top() {
            if self.between_margins() {
                self.shift_lines(line, 1, false);
            }
        } else {
            self.set_line(line.saturating_sub(1));
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        if self.narrow() {
            self.shift_lines(self.top(), lines, true);
        } else {
            self.term.scroll_up(lines);
        }
    }

    fn scroll_down(&mut self, lines: usize) {
        if self.narrow() {
            self.shift_lines(self.top(), lines, false);
        } else {
            self.term.scroll_down(lines);
        }
    }

    fn insert_blank_lines(&mut self, lines: usize) {
        if !self.narrow() {
            self.term.insert_blank_lines(lines);
            self.leave_column();
        } else if self.in_region() {
            self.shift_lines(self.cursor().0, lines, false);
            self.set_column(self.left());
        }
    }

    fn delete_lines(&mut self, lines: usize) {
        if !self.narrow() {
            self.term.delete_lines(lines);
            self.leave_column();
        } else if self.in_region() {
            self.shift_lines(self.cursor().0, lines, true);
            self.set_column(self.left());
        }
    }

    fn insert_blank(&mut self, count: usize) {
        if self.narrow() {
            self.shift_cells(count, true);
        } else {
            self.term.insert_blank(count);
        }
    }

    fn delete_chars(&mut self, count: usize) {
        if self.narrow() {
            self.shift_cells(count, false);
        } else {
            self.term.delete_chars(count);
        }
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let lines = self.term.screen_lines();
        let last = bottom.unwrap_or(lines);
        if top < last {
            self.margins.region.top = (top - 1).min(lines - 1);
            self.margins.region.bottom = (last < lines).then(|| last - 1);
        }
        self.term.set_scrolling_region(top, bottom);
        if top < last && self.narrow() {
            self.goto(0, 0);
        }
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Unknown(MARGIN_MODE) => self.margins.enabled = true,
            PrivateMode::Unknown(CLUSTER_MODE) => self.clusters.0 = true,
            // Without parameters this resets the margins, or saves the cursor
            // for a program that does not use margins.
            PrivateMode::Unknown(BARE_S) if self.margins.enabled => self.set_margins(0, 0),
            PrivateMode::Unknown(BARE_S) => self.term.save_cursor_position(),
            PrivateMode::Unknown(GRAPHICS) => self.run_graphics(),
            PrivateMode::Unknown(number @ RIGHT_BASE..GRAPHICS) => {
                let left = self.margins.requested_left;
                self.set_margins(left, usize::from(number - RIGHT_BASE));
            }
            PrivateMode::Unknown(number @ LEFT_BASE..RIGHT_BASE) => {
                self.margins.requested_left = usize::from(number - LEFT_BASE);
            }
            mode => {
                self.term.set_private_mode(mode);
                self.after_private_mode(mode);
            }
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        if mode == PrivateMode::Unknown(MARGIN_MODE) {
            self.margins.enabled = false;
            self.margins.region.left = 0;
            self.margins.region.right = None;
        } else if mode == PrivateMode::Unknown(CLUSTER_MODE) {
            self.clusters.0 = false;
        } else {
            self.term.unset_private_mode(mode);
            self.after_private_mode(mode);
        }
    }

    fn reset_state(&mut self) {
        *self.margins = Margins::default();
        *self.clusters = Clusters::default();
        self.graphics.clear();
        self.term.reset_state();
    }

    forward! {
        set_title(title: Option<String>);
        set_cursor_style(style: Option<CursorStyle>);
        set_cursor_shape(shape: CursorShape);
        goto_line(line: i32);
        identify_terminal(intermediate: Option<char>);
        device_status(kind: usize);
        bell();
        substitute();
        set_horizontal_tabstop();
        erase_chars(count: usize);
        move_backward_tabs(count: u16);
        save_cursor_position();
        restore_cursor_position();
        clear_line(mode: LineClearMode);
        clear_screen(mode: ClearMode);
        clear_tabs(mode: TabulationClearMode);
        set_tabs(interval: u16);
        terminal_attribute(attribute: Attr);
        set_mode(mode: Mode);
        unset_mode(mode: Mode);
        report_mode(mode: Mode);
        report_private_mode(mode: PrivateMode);
        set_keypad_application_mode();
        unset_keypad_application_mode();
        set_active_charset(index: CharsetIndex);
        configure_charset(index: CharsetIndex, charset: StandardCharset);
        set_color(index: usize, color: Rgb);
        dynamic_color_sequence(prefix: String, index: usize, terminator: &str);
        reset_color(index: usize);
        clipboard_store(clipboard: u8, content: &[u8]);
        clipboard_load(clipboard: u8, terminator: &str);
        decaln();
        push_title();
        pop_title();
        text_area_size_pixels();
        text_area_size_chars();
        set_hyperlink(link: Option<Hyperlink>);
        set_mouse_cursor_icon(icon: alacritty_terminal::vte::ansi::cursor_icon::CursorIcon);
        report_keyboard_mode();
        push_keyboard_mode(mode: KeyboardModes);
        pop_keyboard_modes(count: u16);
        set_keyboard_mode(mode: KeyboardModes, behavior: KeyboardModesApplyBehavior);
        set_modify_other_keys(mode: ModifyOtherKeys);
        report_modify_other_keys();
        set_scp(path: ScpCharPath, update: ScpUpdateMode);
    }
}

impl<T: EventListener> Screen<'_, T> {
    fn after_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(NamedPrivateMode::ColumnMode) => {
                // The terminal just reset its scrolling region.
                self.margins.region = Region::default();
            }
            PrivateMode::Named(NamedPrivateMode::Origin) if self.narrow() => self.goto(0, 0),
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;

    use super::*;

    const SCREEN: &str = "abc|123\r\ndef|456\r\nghi|789\r\njkl|000";
    /// Margins around the three columns on the right, as Neovim sets them.
    const RIGHT: &str = "\x1b[?69h\x1b[5;7s";

    /// The screen after each output, on a terminal of 7 columns and 4 lines.
    fn screen(outputs: &[&str]) -> Vec<String> {
        let mut term = Term::new(Config::default(), &TermSize::new(7, 4), VoidListener);
        let mut emulator = Emulator::default();
        for output in outputs {
            emulator.advance(&mut term, output.as_bytes());
        }
        (0..4)
            .map(|line| {
                let row = &term.grid()[Line(line)];
                let text: String = (0..7).map(|column| row[Column(column)].c).collect();
                text.trim_end().to_string()
            })
            .collect()
    }

    #[test]
    fn scrolling_between_margins_leaves_the_neighbour_alone() {
        let up = ["abc|456", "def|789", "ghi|000", "jkl|"];
        for scroll in ["\x1b[M", "\x1b[S", "\x1b[4;5H\n", "\x1b[4;5H\x1bD"] {
            assert_eq!(screen(&[SCREEN, RIGHT, "\x1b[1;5H", scroll]), up);
        }
        let down = ["abc|", "def|123", "ghi|456", "jkl|789"];
        for scroll in ["\x1b[L", "\x1b[T", "\x1bM"] {
            assert_eq!(screen(&[SCREEN, RIGHT, "\x1b[1;5H", scroll]), down);
        }
        assert_eq!(
            screen(&[SCREEN, RIGHT, "\x1b[2;3r\x1b[S"]),
            ["abc|123", "def|789", "ghi|", "jkl|000"]
        );
    }

    #[test]
    fn margins_survive_split_reads_and_synchronized_updates() {
        let output = format!("{SCREEN}\x1b[?2026h{RIGHT}\x1b[S\x1b[?69l\x1b[?2026l");
        let bytes: Vec<String> = output.chars().map(String::from).collect();
        let bytes: Vec<&str> = bytes.iter().map(String::as_str).collect();
        assert_eq!(screen(&bytes), ["abc|456", "def|789", "ghi|000", "jkl|"]);
        assert_eq!(screen(&[&output]), screen(&bytes));
    }

    #[test]
    fn text_wraps_and_shifts_between_the_margins() {
        assert_eq!(
            screen(&[SCREEN, RIGHT, "\x1b[1;5HABCD"]),
            ["abc|ABC", "def|D56", "ghi|789", "jkl|000"]
        );
        let left = "\x1b[?69h\x1b[1;3s\x1b[1;1H";
        assert_eq!(screen(&[SCREEN, left, "\x1b[@"])[0], " ab|123");
        assert_eq!(screen(&[SCREEN, left, "\x1b[P"])[0], "bc |123");
    }

    #[test]
    fn clusters_take_the_columns_rex_gives_them() {
        // The screen shows only the first character of each cell; the letter
        // after a cluster shows how wide it is.
        for (text, line) in [
            ("⚠\u{fe0f}a", "⚠ a"),
            ("👨\u{200d}💻a", "👨 a"),
            ("⌚\u{fe0e}a", "⌚a"),
            ("🇫🇷a", "🇫 a"),
            ("\x1b[?2027l⚠\u{fe0f}a", "⚠a"),
            ("\x1b[?2027l👨\u{200d}💻a", "👨 💻 a"),
            ("\x1b[?2027l\x1bc👨\u{200d}💻a", "👨 a"),
        ] {
            assert_eq!(screen(&[text])[0], line, "{text:?}");
        }
        // Near the end of a line, where the cursor may or may not wait to wrap.
        assert_eq!(screen(&["\x1b[1;5H⌚\u{fe0e}|A"])[..2], ["    ⌚|A", ""]);
        assert_eq!(screen(&["\x1b[1;6H⌚\u{fe0e}|A"])[..2], ["     ⌚|", "A"]);
        let output = [SCREEN, "\x1b[?69h\x1b[1;3s\x1b[1;1H⌚\u{fe0e}xy"];
        assert_eq!(screen(&output)[0], "⌚xy|123");
        // No room for the second column, on the screen or between margins.
        assert_eq!(screen(&["\x1b[1;7H⚠\u{fe0f}a"])[..2], ["", "⚠ a"]);
        let output = [SCREEN, "\x1b[?69h\x1b[5;6s\x1b[1;6H⚠\u{fe0f}"];
        assert_eq!(screen(&output)[..2], ["abc|1 3", "def|⚠ 6"]);
    }

    #[test]
    fn whole_lines_scroll_again_after_the_margins_are_reset() {
        for reset in ["\x1b[?69l", "\x1b[s", "\x1bc"] {
            let screen = screen(&[RIGHT, reset, SCREEN, "\x1b[S"]);
            assert_eq!(screen, ["def|456", "ghi|789", "jkl|000", ""]);
        }
    }

    #[test]
    fn without_margins_the_sequence_saves_the_cursor() {
        assert_eq!(screen(&["ab\x1b[s\x1b[3;3Hx\x1b[uc"])[0], "abc");
    }
}
