//! Writes frames to the outer terminal. ratatui's own backend knows one kind of
//! underline, and trusts the terminal to agree with it about the width of emoji.

use std::io::{self, Write};

use alacritty_terminal::term::cell::Flags;
use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::Print;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};

/// Kinds of underline, kept in bits that `Modifier` leaves unused so that they
/// travel through ratatui's buffers. They come on top of `UNDERLINED`.
const UNDERLINE_KINDS: [(Flags, Modifier, &str); 4] = [
    (
        Flags::DOUBLE_UNDERLINE,
        Modifier::from_bits_retain(1 << 12),
        ";4:2",
    ),
    (
        Flags::UNDERCURL,
        Modifier::from_bits_retain(1 << 13),
        ";4:3",
    ),
    (
        Flags::DOTTED_UNDERLINE,
        Modifier::from_bits_retain(1 << 14),
        ";4:4",
    ),
    (
        Flags::DASHED_UNDERLINE,
        Modifier::from_bits_retain(1 << 15),
        ";4:5",
    ),
];

/// The modifier for a cell's underline, whatever its kind.
pub fn underline(flags: Flags) -> Modifier {
    if !flags.intersects(Flags::ALL_UNDERLINES) {
        return Modifier::empty();
    }
    let kind = UNDERLINE_KINDS
        .iter()
        .find(|(flag, ..)| flags.contains(*flag));
    kind.map_or(Modifier::UNDERLINED, |(_, kind, _)| {
        Modifier::UNDERLINED | *kind
    })
}

/// The complete style of a cell as one escape sequence.
fn sgr(cell: &Cell) -> String {
    let mut codes = String::from("\x1b[0");
    for (modifier, code) in [
        (Modifier::BOLD, ";1"),
        (Modifier::DIM, ";2"),
        (Modifier::ITALIC, ";3"),
        (Modifier::SLOW_BLINK, ";5"),
        (Modifier::RAPID_BLINK, ";6"),
        (Modifier::REVERSED, ";7"),
        (Modifier::HIDDEN, ";8"),
        (Modifier::CROSSED_OUT, ";9"),
    ] {
        if cell.modifier.contains(modifier) {
            codes.push_str(code);
        }
    }
    if cell.modifier.contains(Modifier::UNDERLINED) {
        let kind = UNDERLINE_KINDS
            .iter()
            .find(|(_, kind, _)| cell.modifier.contains(*kind));
        codes.push_str(kind.map_or(";4", |(_, _, code)| code));
        // Only programs that use coloured underlines get this newer form.
        match cell.underline_color {
            Color::Rgb(red, green, blue) => {
                codes.push_str(&format!(";58:2::{red}:{green}:{blue}"));
            }
            Color::Indexed(index) => codes.push_str(&format!(";58:5:{index}")),
            _ => {}
        }
    }
    for (color, base) in [(cell.fg, 38), (cell.bg, 48)] {
        match color {
            Color::Rgb(red, green, blue) => {
                codes.push_str(&format!(";{base};2;{red};{green};{blue}"));
            }
            Color::Indexed(index) => codes.push_str(&format!(";{base};5;{index}")),
            // Everything drawn here uses the forms above or the default.
            _ => {}
        }
    }
    codes.push('m');
    codes
}

pub struct Outer<W: Write> {
    inner: CrosstermBackend<W>,
}

impl<W: Write> Outer<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
        }
    }
}

impl<W: Write> Backend for Outer<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let writer = &mut self.inner;
        let mut next = None;
        let mut style = None;
        let mut covered = None;
        for (x, y, cell) in content {
            let symbol = cell.symbol();
            // ratatui blanks the second half of some emoji after drawing them,
            // which in many terminals erases the emoji.
            if covered == Some((x, y)) && symbol == " " {
                continue;
            }
            if next != Some((x, y)) {
                queue!(writer, MoveTo(x, y))?;
            }
            let wanted = (cell.fg, cell.bg, cell.underline_color, cell.modifier);
            if style != Some(wanted) {
                queue!(writer, Print(sgr(cell)))?;
                style = Some(wanted);
            }
            let is_cluster = symbol.chars().nth(1).is_some();
            covered = (cell.cell_width() == 2).then_some((x + 1, y));
            if is_cluster && covered.is_some() {
                // Some terminals draw it in one column and leave the old text in
                // the other, so that has to go first.
                queue!(writer, Print("  "), MoveTo(x, y))?;
            }
            queue!(writer, Print(symbol))?;
            // Terminals disagree on how far a cluster moves the cursor, and on
            // the width of new emoji, but not on Chinese, Japanese or Korean.
            let is_text = covered.is_none() || symbol.chars().all(char::is_alphabetic);
            let certain = !is_cluster && is_text && cell.diff_option == CellDiffOption::None;
            next = certain.then_some((x + cell.cell_width(), y));
        }
        queue!(writer, Print("\x1b[0m"))
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    use super::*;

    fn written(buffer: &Buffer) -> String {
        let mut bytes = Vec::new();
        let empty = Buffer::empty(buffer.area);
        Outer::new(&mut bytes)
            .draw(empty.diff(buffer).into_iter())
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn underlines_keep_their_kind_and_colour() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let curl = Style::new()
            .add_modifier(underline(Flags::UNDERCURL))
            .underline_color(Color::Rgb(255, 80, 80));
        buffer[(0, 0)].set_char('a').set_style(curl);
        let double = Style::new()
            .add_modifier(underline(Flags::DOUBLE_UNDERLINE))
            .underline_color(Color::Indexed(3));
        buffer[(1, 0)].set_char('b').set_style(double);
        let plain = Style::new().add_modifier(underline(Flags::UNDERLINE));
        buffer[(2, 0)].set_char('c').set_style(plain);
        assert_eq!(
            written(&buffer),
            "\x1b[1;1H\x1b[0;4:3;58:2::255:80:80ma\x1b[0;4:2;58:5:3mb\x1b[0;4mc\x1b[0m"
        );
    }

    #[test]
    fn nothing_is_written_over_the_second_half_of_an_emoji() {
        for emoji in ["⚠\u{fe0f}", "❤\u{fe0f}", "👨\u{200d}💻"] {
            let mut before = Buffer::empty(Rect::new(0, 0, 5, 1));
            before.set_string(0, 0, "hello", Style::new());
            let mut after = before.clone();
            after.set_string(0, 0, format!("{emoji}|"), Style::new());
            let mut bytes = Vec::new();
            Outer::new(&mut bytes)
                .draw(before.diff(&after).into_iter())
                .unwrap();
            assert_eq!(
                String::from_utf8(bytes).unwrap(),
                format!("\x1b[1;1H\x1b[0m  \x1b[1;1H{emoji}\x1b[1;3H|\x1b[0m")
            );
        }
    }

    #[test]
    fn the_cursor_is_known_after_wide_text() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        buffer.set_string(0, 0, "中文a🚀b", Style::new());
        assert_eq!(written(&buffer), "\x1b[1;1H\x1b[0m中文a🚀\x1b[1;8Hb\x1b[0m");
    }

    #[test]
    fn the_cursor_is_placed_again_after_a_cluster() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer[(0, 0)].set_symbol("👨\u{200d}💻");
        buffer[(2, 0)].set_char('a');
        buffer[(3, 0)].set_char('b');
        assert_eq!(
            written(&buffer),
            "\x1b[1;1H\x1b[0m  \x1b[1;1H👨\u{200d}💻\x1b[1;3Hab\x1b[0m"
        );
    }
}
