//! Writes frames to the outer terminal. ratatui's own backend knows one kind of
//! underline, and trusts the terminal to agree with it about the width of emoji.

use std::io::{self, Write};

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::CursorShape;
use crossterm::cursor::{Hide, MoveTo, SetCursorStyle, Show};
use crossterm::queue;
use crossterm::style::Print;
use crossterm::terminal::EndSynchronizedUpdate;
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

#[derive(Clone, Copy, PartialEq)]
struct Cursor {
    position: Position,
    is_visible: bool,
    shape: CursorShape,
}

/// Collects a frame, and writes it all at once. Kitty leaves out the text that
/// an input method is composing if it draws between the start and the end of a
/// synchronized update, so there must be no time between them.
pub struct Outer<W: Write> {
    writer: W,
    frame: Vec<u8>,
    cursor: Cursor,
    /// The cursor as the terminal has it, once that is known.
    written: Option<Cursor>,
}

impl<W: Write> Outer<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            frame: Vec::new(),
            cursor: Cursor {
                position: Position::ORIGIN,
                is_visible: false,
                shape: CursorShape::Block,
            },
            written: None,
        }
    }

    /// For what goes with the frame besides text. It must not move the cursor.
    pub fn frame(&mut self) -> &mut impl Write {
        &mut self.frame
    }

    /// Where the cursor goes after the frame. `CursorShape::Hidden` hides it.
    pub fn set_cursor(&mut self, position: Position, shape: CursorShape) {
        self.cursor.position = position;
        self.cursor.is_visible = shape != CursorShape::Hidden;
        if self.cursor.is_visible {
            self.cursor.shape = shape;
        }
    }

    /// Write the frame, or nothing if the terminal shows it already.
    pub fn finish(&mut self) -> io::Result<()> {
        let mut frame = std::mem::take(&mut self.frame);
        let draws = !frame.is_empty();
        let (cursor, written) = (self.cursor, self.written);
        if !draws && written == Some(cursor) {
            return Ok(());
        }
        if draws || written.map(|cursor| cursor.position) != Some(cursor.position) {
            queue!(frame, MoveTo(cursor.position.x, cursor.position.y))?;
        }
        if written.map(|cursor| cursor.shape) != Some(cursor.shape) {
            let shape = match cursor.shape {
                CursorShape::Underline => SetCursorStyle::SteadyUnderScore,
                CursorShape::Beam => SetCursorStyle::SteadyBar,
                _ => SetCursorStyle::DefaultUserShape,
            };
            queue!(frame, shape)?;
        }
        if written.map(|cursor| cursor.is_visible) != Some(cursor.is_visible) {
            if cursor.is_visible {
                queue!(frame, Show)?;
            } else {
                queue!(frame, Hide)?;
            }
        }
        if draws {
            // This keeps a half-drawn frame off the screen.
            frame.splice(0..0, *b"\x1b[?2026h");
            queue!(frame, EndSynchronizedUpdate)?;
        }
        self.writer.write_all(&frame)?;
        self.writer.flush()?;
        self.written = Some(cursor);
        Ok(())
    }
}

impl<W: Write> Backend for Outer<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut content = content.peekable();
        if content.peek().is_none() {
            return Ok(());
        }
        let writer = &mut self.frame;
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
        self.cursor.is_visible = false;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor.is_visible = true;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor.position)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor.position = position.into();
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        CrosstermBackend::new(&mut self.frame).clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        CrosstermBackend::new(io::sink()).size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        CrosstermBackend::new(io::sink()).window_size()
    }

    /// ratatui calls this before images are added; `finish` writes the frame.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    use super::*;

    fn difference(before: &Buffer, after: &Buffer) -> String {
        let mut outer = Outer::new(io::sink());
        outer.draw(before.diff(after).into_iter()).unwrap();
        String::from_utf8(outer.frame).unwrap()
    }

    fn written(buffer: &Buffer) -> String {
        difference(&Buffer::empty(buffer.area), buffer)
    }

    /// Keeps what arrives in one call apart.
    #[derive(Default)]
    struct Writes(Vec<String>);

    impl Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.push(String::from_utf8(bytes.to_vec()).unwrap());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_frame_is_one_write_and_an_unchanged_one_is_none() {
        let mut outer = Outer::new(Writes::default());
        let mut frame = |text: &str, x, shape| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
            buffer.set_string(0, 0, text, Style::new());
            let changes = Buffer::empty(buffer.area);
            outer.draw(changes.diff(&buffer).into_iter()).unwrap();
            outer.hide_cursor().unwrap();
            outer.flush().unwrap();
            outer.set_cursor(Position::new(x, 0), shape);
            outer.finish().unwrap();
            std::mem::take(&mut outer.writer.0)
        };
        let (block, beam, hidden) = (CursorShape::Block, CursorShape::Beam, CursorShape::Hidden);
        let start = "\x1b[?2026h\x1b[1;1H\x1b[0m";
        let end = "\x1b[?2026l";
        assert_eq!(
            frame("a", 1, block),
            [format!("{start}a\x1b[0m\x1b[1;2H\x1b[0 q\x1b[?25h{end}")]
        );
        assert!(frame("", 1, block).is_empty());
        assert_eq!(
            frame("b", 1, block),
            [format!("{start}b\x1b[0m\x1b[1;2H{end}")]
        );
        // Nothing is drawn, so there is no half-drawn frame to hide.
        assert_eq!(frame("", 2, beam), ["\x1b[1;3H\x1b[6 q"]);
        assert_eq!(frame("", 2, hidden), ["\x1b[?25l"]);
        assert!(frame("", 2, hidden).is_empty());
        assert_eq!(frame("", 3, beam), ["\x1b[1;4H\x1b[?25h"]);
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
            assert_eq!(
                difference(&before, &after),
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
