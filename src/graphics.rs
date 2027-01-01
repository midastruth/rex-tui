//! Images that programs show with the Kitty graphics protocol.
//!
//! An image has to scroll, get cut off and be covered together with the text
//! around it. So the cells it lies on are marked as such in the terminal's grid,
//! and drawn as Kitty's Unicode placeholders, which the outer terminal replaces
//! with the picture. Rex turns images that a program passes as a file or in
//! shared memory into plain data before they get here.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use alacritty_terminal::term::cell::{Cell, Hyperlink};
use alacritty_terminal::vte::ansi::Color;
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// The size of a cell in pixels that Rex assumes when no client tells it.
pub const DEFAULT_CELL: (u16, u16) = (8, 16);
pub const PLACEHOLDER: char = '\u{10eeee}';
/// More images than this for one terminal, in bytes, push out the oldest.
const MAX_BYTES: usize = 256 << 20;
/// Pictures larger than this are not decoded.
const MAX_PIXEL_BYTES: usize = 256 << 20;
const MAX_CELLS: u32 = 10_000;
/// Marks a cell's hyperlink as ours. No program can send this character in one.
const MARK: &str = "\u{1}image";
/// Ids for images that a program did not number itself.
const FIRST_OWN_ID: u32 = 1 << 31;

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// One command: `ESC _ G key=value,… ; payload ESC \`.
#[derive(Clone, Default)]
pub struct Command {
    keys: BTreeMap<u8, String>,
    payload: Vec<u8>,
}

impl Command {
    /// `bytes` is what comes after the `G`.
    pub fn parse(bytes: &[u8]) -> Self {
        let mut parts = bytes.splitn(2, |byte| *byte == b';');
        let keys = parts.next().unwrap_or_default();
        let keys = keys.split(|byte| *byte == b',').filter_map(|pair| {
            let (key, value) = pair.split_first()?;
            let value = value.strip_prefix(b"=")?;
            let plain = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'-';
            (key.is_ascii_alphabetic() && value.iter().all(plain))
                .then(|| (*key, String::from_utf8_lossy(value).into_owned()))
        });
        Self {
            keys: keys.collect(),
            payload: parts
                .next()
                .and_then(|payload| BASE64.decode(payload).ok())
                .unwrap_or_default(),
        }
    }

    pub fn deletes(&self) -> bool {
        self.letter(b'a', b't') == b'd'
    }

    fn letter(&self, key: u8, default: u8) -> u8 {
        self.keys
            .get(&key)
            .and_then(|value| value.bytes().next())
            .unwrap_or(default)
    }

    fn number(&self, key: u8) -> u32 {
        self.keys
            .get(&key)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }
}

struct Image {
    number: u32,
    /// The command that brought it, with all of its data.
    source: Arc<Command>,
    width: u32,
    height: u32,
    /// Later frames and animation controls.
    updates: Vec<(u32, Arc<Command>)>,
    age: u32,
}

impl Image {
    fn bytes(&self) -> usize {
        let updates = self.updates.iter().map(|(_, update)| update.payload.len());
        self.source.payload.len() + updates.sum::<usize>()
    }
}

/// An image shown somewhere, on the grid or by a program's own placeholders.
struct Placement {
    image: u32,
    id: u32,
    /// Shown by the program's own placeholders.
    is_virtual: bool,
    z: i32,
    columns: u32,
    rows: u32,
    /// The part of the image to show, and where to draw it, in pixels.
    crop: Rectangle,
    drawn: Rectangle,
    cell: (u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rectangle {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// What to mark on the grid for a new placement.
pub struct Stamp {
    pub key: u32,
    pub columns: usize,
    pub rows: usize,
    pub moves_cursor: bool,
}

/// Where a placement is on the screen, for commands that delete by position.
pub struct Spot {
    pub key: u32,
    pub line: usize,
    pub column: usize,
}

#[derive(Default)]
pub struct Graphics {
    /// Commands whose place in the output has not been reached.
    pub queue: VecDeque<Command>,
    pub cell: Option<(u16, u16)>,
    loading: Option<Command>,
    images: BTreeMap<u32, Image>,
    /// By a number that is unique in this process, which is also the id that
    /// the outer terminal knows the picture by.
    placements: BTreeMap<u32, Placement>,
    collect_at: usize,
}

/// A colour must be able to hold these, so they have 24 bits.
fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    0x01_0000 + NEXT.fetch_add(1, Ordering::Relaxed) % 0xfe_0000
}

impl Graphics {
    /// Forget everything but the size of a cell.
    pub fn clear(&mut self) {
        self.loading = None;
        self.images.clear();
        self.placements.clear();
    }

    pub fn has(&self, key: u32) -> bool {
        self.placements.contains_key(&key)
    }

    pub fn keys(&self) -> impl Iterator<Item = u32> {
        self.placements.keys().copied()
    }

    /// Carry out a command, except for deletions. A new placement is returned
    /// for the caller to mark on the grid.
    pub fn run(&mut self, mut command: Command) -> Option<Stamp> {
        let action = command.letter(b'a', b't');
        if matches!(action, b't' | b'T' | b'f') {
            let more = command.number(b'm') == 1;
            if let Some(mut first) = self.loading.take() {
                first.payload.append(&mut command.payload);
                command = first;
            }
            if more {
                if command.payload.len() <= MAX_BYTES {
                    self.loading = Some(command);
                }
                return None;
            }
        }
        let command = Arc::new(command);
        match command.letter(b'a', b't') {
            b't' => {
                self.store(command);
                None
            }
            b'T' => {
                let image = self.store(command.clone())?;
                self.place(image, &command)
            }
            b'p' => {
                let image = self.find(&command)?;
                self.place(image, &command)
            }
            b'f' | b'a' | b'c' => {
                let image = self.find(&command)?;
                self.update(image, command);
                None
            }
            _ => None,
        }
    }

    fn find(&self, command: &Command) -> Option<u32> {
        let number = command.number(b'I');
        match command.number(b'i') {
            0 if number != 0 => {
                let named = self
                    .images
                    .iter()
                    .filter(|(_, image)| image.number == number);
                named.max_by_key(|(_, image)| image.age).map(|(id, _)| *id)
            }
            id => self.images.contains_key(&id).then_some(id),
        }
    }

    fn store(&mut self, command: Arc<Command>) -> Option<u32> {
        let (width, height) = dimensions(&command)?;
        let number = command.number(b'I');
        let first_free = |from: u32| (from..).find(|id| !self.images.contains_key(id));
        let id = match command.number(b'i') {
            // Rex picks the same one and tells the program.
            0 if number != 0 => first_free(1)?,
            0 => first_free(FIRST_OWN_ID)?,
            id => id,
        };
        self.placements.retain(|_, placement| placement.image != id);
        let image = Image {
            number,
            source: command,
            width,
            height,
            updates: Vec::new(),
            age: unique(),
        };
        self.images.insert(id, image);
        self.evict(id);
        Some(id)
    }

    fn update(&mut self, id: u32, command: Arc<Command>) {
        if let Some(image) = self.images.get_mut(&id) {
            if command.payload.is_empty() {
                // The newest control of a kind replaces the one before it.
                image.updates.retain(|(_, update)| {
                    !update.payload.is_empty() || !update.keys.keys().eq(command.keys.keys())
                });
            }
            image.updates.push((unique(), command));
            self.evict(id);
        }
    }

    fn evict(&mut self, newest: u32) {
        let mut total: usize = self.images.values().map(Image::bytes).sum();
        while total > MAX_BYTES {
            let others = self.images.iter().filter(|(id, _)| **id != newest);
            let oldest = others.min_by_key(|(_, image)| image.age);
            let Some((id, bytes)) = oldest.map(|(id, image)| (*id, image.bytes())) else {
                return;
            };
            total -= bytes;
            self.images.remove(&id);
            self.placements.retain(|_, placement| placement.image != id);
        }
    }

    fn place(&mut self, id: u32, command: &Command) -> Option<Stamp> {
        // Placements relative to another one are not supported.
        if command.number(b'P') != 0 {
            return None;
        }
        let image = self.images.get(&id)?;
        let cell = self.cell.unwrap_or(DEFAULT_CELL);
        let layout = layout(command, (image.width, image.height), cell);
        let placement_id = command.number(b'p');
        if placement_id != 0 {
            self.placements
                .retain(|_, placement| (placement.image, placement.id) != (id, placement_id));
        }
        let is_virtual = command.number(b'U') == 1;
        let z = command.keys.get(&b'z').and_then(|z| z.parse().ok());
        let placement = Placement {
            image: id,
            id: placement_id,
            is_virtual,
            z: z.unwrap_or(0),
            cell,
            ..layout
        };
        let stamp = Stamp {
            key: unique(),
            columns: placement.columns as usize,
            rows: placement.rows as usize,
            moves_cursor: command.number(b'C') != 1,
        };
        self.placements.insert(stamp.key, placement);
        (!is_virtual).then_some(stamp)
    }

    /// Whether to look for placements that are no longer on the grid.
    pub fn wants_collection(&self) -> bool {
        self.placements.len() > self.collect_at.max(32)
    }

    pub fn collect(&mut self, on_grid: &HashSet<u32>) {
        self.placements
            .retain(|key, placement| placement.is_virtual || on_grid.contains(key));
        self.collect_at = self.placements.len() * 2;
        self.drop_unnamed();
    }

    /// Images without an id can only be reached through their placement.
    fn drop_unnamed(&mut self) {
        let placements = &self.placements;
        self.images.retain(|id, _| {
            *id < FIRST_OWN_ID || placements.values().any(|placement| placement.image == *id)
        });
    }

    pub fn delete(&mut self, command: &Command, cursor: (usize, usize), spots: &[Spot]) {
        self.loading = None;
        let what = command.letter(b'd', b'a');
        let frees = what.is_ascii_uppercase();
        let (x, y) = (command.number(b'x') as usize, command.number(b'y') as usize);
        let z: i32 = command
            .keys
            .get(&b'z')
            .and_then(|z| z.parse().ok())
            .unwrap_or(0);
        let mut named = HashSet::new();
        let mut hit = HashSet::new();
        match what.to_ascii_lowercase() {
            b'i' | b'n' => {
                named.extend(self.find(command));
            }
            b'r' => named.extend(
                self.images
                    .keys()
                    .filter(|id| (x..=y).contains(&(**id as usize))),
            ),
            what => {
                let matches = |spot: &&Spot| match what {
                    b'a' => true,
                    b'c' => (spot.line, spot.column) == cursor,
                    b'p' | b'q' => (spot.column + 1, spot.line + 1) == (x, y),
                    b'x' => spot.column + 1 == x,
                    b'y' => spot.line + 1 == y,
                    b'z' => true,
                    _ => false,
                };
                hit.extend(spots.iter().filter(matches).map(|spot| spot.key));
                if matches!(what, b'q' | b'z') {
                    let placements = &self.placements;
                    hit.retain(|key| placements.get(key).is_some_and(|found| found.z == z));
                }
            }
        }
        let only = command.number(b'p');
        let mut freed = named.clone();
        self.placements.retain(|key, placement| {
            let by_name = named.contains(&placement.image) && (only == 0 || only == placement.id);
            let gone = by_name || (hit.contains(key) && !placement.is_virtual);
            if gone {
                freed.insert(placement.image);
            }
            !gone
        });
        if frees {
            let placements = &self.placements;
            self.images.retain(|id, _| {
                !freed.contains(id) || placements.values().any(|placement| placement.image == *id)
            });
        }
        self.drop_unnamed();
    }

    /// The placement that a program's own placeholders refer to.
    fn find_virtual(&self, image: u32, id: u32) -> Option<u32> {
        let mut found = self.placements.iter().filter(|(_, placement)| {
            placement.is_virtual && placement.image == image && (id == 0 || placement.id == id)
        });
        found.next().map(|(key, _)| *key)
    }
}

/// The size of an image in pixels, if its data can be right.
fn dimensions(command: &Command) -> Option<(u32, u32)> {
    let (width, height) = match command.number(b'f') {
        100 => {
            let header = command.payload.get(..24)?;
            if !header.starts_with(b"\x89PNG\r\n\x1a\n") {
                return None;
            }
            let number = |at: usize| header[at..at + 4].try_into().map(u32::from_be_bytes);
            (number(16).ok()?, number(20).ok()?)
        }
        format => {
            let (width, height) = (command.number(b's'), command.number(b'v'));
            let depth = if format == 24 { 3 } else { 4 };
            let expected = u64::from(width) * u64::from(height) * depth;
            let is_plain = command.letter(b'o', 0) != b'z';
            if is_plain && (command.payload.len() as u64) < expected {
                return None;
            }
            (width, height)
        }
    };
    let allowed = 1..=10_000;
    (allowed.contains(&width) && allowed.contains(&height)).then_some((width, height))
}

/// How many cells a placement takes and what it shows there.
fn layout(command: &Command, image: (u32, u32), cell: (u16, u16)) -> Placement {
    let (cell_width, cell_height) = (u32::from(cell.0), u32::from(cell.1));
    let part = |start: u32, size: u32, whole: u32| {
        let start = start.min(whole);
        let rest = whole - start;
        (start, if size == 0 { rest } else { size.min(rest) })
    };
    let (x, width) = part(command.number(b'x'), command.number(b'w'), image.0);
    let (y, height) = part(command.number(b'y'), command.number(b'h'), image.1);
    let offset_x = command.number(b'X').min(cell_width - 1);
    let offset_y = command.number(b'Y').min(cell_height - 1);
    let columns = command.number(b'c').min(MAX_CELLS);
    let rows = command.number(b'r').min(MAX_CELLS);
    let scale = |size: u32, to: u32, from: u32| match from {
        0 => 0,
        from => (f64::from(size) * f64::from(to) / f64::from(from)).round() as u32,
    };
    let (drawn_width, drawn_height) = match (columns, rows) {
        (0, 0) => (width, height),
        (columns, 0) => {
            let drawn = columns * cell_width - offset_x;
            (drawn, scale(height, drawn, width))
        }
        (0, rows) => {
            let drawn = rows * cell_height - offset_y;
            (scale(width, drawn, height), drawn)
        }
        (columns, rows) => (
            columns * cell_width - offset_x,
            rows * cell_height - offset_y,
        ),
    };
    let cells = |given: u32, pixels: u32, cell: u32| match given {
        0 => pixels.div_ceil(cell).min(MAX_CELLS),
        given => given,
    };
    Placement {
        image: 0,
        id: 0,
        is_virtual: false,
        z: 0,
        columns: cells(columns, drawn_width + offset_x, cell_width),
        rows: cells(rows, drawn_height + offset_y, cell_height),
        crop: Rectangle {
            x,
            y,
            width,
            height,
        },
        drawn: Rectangle {
            x: offset_x,
            y: offset_y,
            width: drawn_width,
            height: drawn_height,
        },
        cell,
    }
}

// ── The grid ────────────────────────────────────────────────────────────────

/// A cell's part of a placement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub key: u32,
    pub row: usize,
    pub column: usize,
}

impl Part {
    /// The cell keeps its text, which shows again when the image is deleted.
    pub fn mark(self, cell: &mut Cell) {
        let uri = format!("{};{};{}", self.key, self.row, self.column);
        cell.set_hyperlink(Some(Hyperlink::new(Some(MARK), uri)));
    }

    pub fn of(cell: &Cell) -> Option<Self> {
        cell.extra.as_ref()?;
        let link = cell.hyperlink().filter(|link| link.id() == MARK)?;
        let mut numbers = link.uri().split(';').map(str::parse);
        let mut next = || numbers.next()?.ok();
        Some(Self {
            key: next()? as u32,
            row: next()?,
            column: next()?,
        })
    }

    /// The text that shows this part in the outer terminal.
    pub fn symbol(self) -> Option<String> {
        let (row, column) = (DIACRITICS.get(self.row)?, DIACRITICS.get(self.column)?);
        Some([PLACEHOLDER, *row, *column].iter().collect())
    }

    pub fn color(self) -> (u8, u8, u8) {
        let [_, red, green, blue] = self.key.to_be_bytes();
        (red, green, blue)
    }
}

/// Reads the placeholders that programs write themselves. One may leave out what
/// follows from the placeholder to its left.
#[derive(Default)]
pub struct PlaceholderReader {
    last: Option<Placeholder>,
}

#[derive(Clone, Copy)]
struct Placeholder {
    at: (usize, usize),
    colors: (u32, u32),
    row: usize,
    column: usize,
    high: usize,
}

impl PlaceholderReader {
    pub fn read(&mut self, graphics: &Graphics, cell: &Cell, at: (usize, usize)) -> Option<Part> {
        let colors = (
            color_number(cell.fg),
            cell.underline_color().map_or(0, color_number),
        );
        let marks = cell.zerowidth().unwrap_or_default();
        let mut marks = marks.iter().map(|mark| {
            let found = DIACRITICS.binary_search(mark);
            found.ok()
        });
        let mut next = || marks.next().flatten();
        let (row, column, high) = (next(), next(), next());
        let left = self.last.filter(|last| {
            (last.at.0, last.at.1 + 1) == at
                && last.colors == colors
                && row.is_none_or(|row| row == last.row)
                && column.is_none_or(|column| column == last.column + 1)
                && high.is_none_or(|high| high == last.high)
        });
        let found = Placeholder {
            at,
            colors,
            row: row.or(left.map(|left| left.row)).unwrap_or(0),
            column: column.or(left.map(|left| left.column + 1)).unwrap_or(0),
            high: high.or(left.map(|left| left.high)).unwrap_or(0),
        };
        self.last = Some(found);
        let image = (found.high as u32) << 24 | colors.0;
        Some(Part {
            key: graphics.find_virtual(image, colors.1)?,
            row: found.row,
            column: found.column,
        })
    }
}

fn color_number(color: Color) -> u32 {
    match color {
        Color::Spec(rgb) => u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b]),
        Color::Indexed(index) => u32::from(index),
        Color::Named(name) if (name as usize) < 16 => name as u32,
        Color::Named(_) => 0,
    }
}

// ── The outer terminal ──────────────────────────────────────────────────────

/// Keeps the outer terminal's pictures in step with what is on the screen.
#[derive(Default)]
pub struct Uploads {
    /// By placement: the age of the last update sent.
    sent: HashMap<u32, u32>,
}

impl Uploads {
    pub fn show(&mut self, out: &mut impl Write, graphics: &Graphics, key: u32) -> io::Result<()> {
        let Some(placement) = graphics.placements.get(&key) else {
            return Ok(());
        };
        let Some(image) = graphics.images.get(&placement.image) else {
            return Ok(());
        };
        let mut last = self.sent.get(&key).copied();
        if last.is_none() {
            let own;
            let source = if image.updates.is_empty() && !fits(placement, image) {
                own = redraw(placement, &image.source);
                own.as_ref().unwrap_or(&image.source)
            } else {
                &*image.source
            };
            send(out, source, b"fsvo", &format!("a=t,i={key}"))?;
            let (columns, rows) = (placement.columns, placement.rows);
            write!(out, "\x1b_Ga=p,U=1,i={key},c={columns},r={rows},q=2\x1b\\")?;
            last = Some(image.age);
        }
        for (age, update) in &image.updates {
            if last.is_none_or(|last| *age > last) {
                let action = char::from(update.letter(b'a', b'f'));
                send(
                    out,
                    update,
                    b"fsvoxywhrczXYC",
                    &format!("a={action},i={key}"),
                )?;
                last = Some(*age);
            }
        }
        self.sent.insert(key, last.unwrap_or(0));
        Ok(())
    }

    /// Delete the pictures that are not in `alive`.
    pub fn keep(&mut self, out: &mut impl Write, alive: &HashSet<u32>) -> io::Result<()> {
        let gone: Vec<u32> = self
            .sent
            .keys()
            .filter(|key| !alive.contains(key))
            .copied()
            .collect();
        for key in gone {
            self.sent.remove(&key);
            write!(out, "\x1b_Ga=d,d=I,i={key},q=2\x1b\\")?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }
}

fn send(out: &mut impl Write, command: &Command, keep: &[u8], keys: &str) -> io::Result<()> {
    write!(out, "\x1b_G{keys},q=2")?;
    for (key, value) in command.keys.iter().filter(|(key, _)| keep.contains(key)) {
        write!(out, ",{}={value}", char::from(*key))?;
    }
    let mut chunks = command.payload.chunks(3072).peekable();
    let mut start = ",";
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        write!(out, "{start}m={more};{}\x1b\\", BASE64.encode(chunk))?;
        start = "\x1b_Gq=2,";
        if more == 1 && command.letter(b'a', b't') == b'f' {
            start = "\x1b_Ga=f,q=2,";
        }
    }
    if command.payload.is_empty() {
        out.write_all(b"\x1b\\")?;
    }
    Ok(())
}

/// The outer terminal scales a picture to fill its cells and centres it. Whether
/// that is close enough to what the program asked for. For the program's own
/// placeholders that is what it asked for, but not for a part of the image.
fn fits(placement: &Placement, image: &Image) -> bool {
    let crop = placement.crop;
    if (crop.width, crop.height) != (image.width, image.height) {
        return false;
    }
    if placement.is_virtual {
        return true;
    }
    let width = f64::from(placement.columns * u32::from(placement.cell.0));
    let height = f64::from(placement.rows * u32::from(placement.cell.1));
    let scale = (width / f64::from(crop.width)).min(height / f64::from(crop.height));
    let drawn = placement.drawn;
    [
        (crop.width, width, drawn.x, drawn.width),
        (crop.height, height, drawn.y, drawn.height),
    ]
    .iter()
    .all(|&(size, room, start, wanted)| {
        let shown = f64::from(size) * scale;
        let shift = (room - shown) / 2.0 - f64::from(start);
        let growth = (shown / f64::from(wanted.max(1)) - 1.0).abs();
        growth < 0.05 && shift.abs() <= f64::from(placement.cell.1) / 2.0
    })
}

/// Draw the part that a placement shows on a picture of exactly its cells. For
/// the program's own placeholders, the part is the whole picture, because the
/// outer terminal has to scale it.
fn redraw(placement: &Placement, source: &Command) -> Option<Command> {
    let crop = placement.crop;
    let (width, height, drawn) = if placement.is_virtual {
        let drawn = Rectangle { x: 0, y: 0, ..crop };
        (crop.width, crop.height, drawn)
    } else {
        let width = placement.columns * u32::from(placement.cell.0);
        let height = placement.rows * u32::from(placement.cell.1);
        (width, height, placement.drawn)
    };
    let (width, height) = (width as usize, height as usize);
    if !(1..=MAX_PIXEL_BYTES).contains(&(width * height * 4)) {
        return None;
    }
    let (image_width, pixels) = decode(source)?;
    let mut canvas = vec![0; width * height * 4];
    let from = |at: u32, start: u32, size: u32, drawn: u32| {
        (start + (u64::from(at) * u64::from(size) / u64::from(drawn)) as u32) as usize
    };
    for y in 0..drawn.height {
        let line = (y + drawn.y) as usize;
        if line >= height {
            break;
        }
        let source_line = from(y, crop.y, crop.height, drawn.height) * image_width;
        for x in 0..drawn.width {
            let column = (x + drawn.x) as usize;
            if column >= width {
                break;
            }
            let source = (source_line + from(x, crop.x, crop.width, drawn.width)) * 4;
            let target = (line * width + column) * 4;
            canvas[target..target + 4].copy_from_slice(pixels.get(source..source + 4)?);
        }
    }
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    packed.write_all(&canvas).ok()?;
    let keys = [
        (b'f', "32".to_string()),
        (b's', width.to_string()),
        (b'v', height.to_string()),
        (b'o', "z".to_string()),
    ];
    Some(Command {
        keys: keys.into(),
        payload: packed.finish().ok()?,
    })
}

/// An image's width and its pixels as RGBA.
fn decode(source: &Command) -> Option<(usize, Vec<u8>)> {
    let (width, height) = dimensions(source)?;
    let (width, height) = (width as usize, height as usize);
    if width * height * 4 > MAX_PIXEL_BYTES {
        return None;
    }
    let (depth, pixels) = match source.number(b'f') {
        100 => {
            let mut decoder = png::Decoder::new(io::Cursor::new(&source.payload));
            decoder.set_transformations(png::Transformations::normalize_to_color8());
            let mut reader = decoder.read_info().ok()?;
            let mut pixels = vec![0; reader.output_buffer_size()?];
            let frame = reader.next_frame(&mut pixels).ok()?;
            (frame.color_type.samples(), pixels)
        }
        format => {
            let depth = if format == 24 { 3 } else { 4 };
            let mut pixels = Vec::new();
            let limit = (width * height * depth) as u64;
            if source.letter(b'o', 0) == b'z' {
                let unpacked = flate2::read::ZlibDecoder::new(&source.payload[..]);
                unpacked.take(limit).read_to_end(&mut pixels).ok()?;
            } else {
                pixels.clone_from(&source.payload);
            }
            (depth, pixels)
        }
    };
    let rgba = pixels.chunks_exact(depth).flat_map(|pixel| match *pixel {
        [gray] => [gray, gray, gray, 255],
        [gray, alpha] => [gray, gray, gray, alpha],
        [red, green, blue] => [red, green, blue, 255],
        [red, green, blue, alpha, ..] => [red, green, blue, alpha],
        [] => [0; 4],
    });
    Some((width, rgba.collect()))
}

/// Ask the outer terminal whether it can show images with placeholders. Must run
/// in raw mode and before anything else reads the terminal's input.
pub fn supported() -> bool {
    // These answer yes but do not know placeholders.
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    if program == "WezTerm" || std::env::var_os("KONSOLE_VERSION").is_some() {
        return false;
    }
    ask_terminal().unwrap_or(false)
}

fn ask_terminal() -> io::Result<bool> {
    use std::time::{Duration, Instant};

    let mut terminal = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")?;
    // Every terminal answers the second question, so there is no need to wait
    // for an answer to the first that may never come.
    terminal.write_all(b"\x1b_Gi=1,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c")?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut answer = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if !readable(&terminal, left)? {
            return Ok(false);
        }
        let mut bytes = [0; 256];
        let count = terminal.read(&mut bytes)?;
        if count == 0 {
            return Ok(false);
        }
        answer.extend_from_slice(&bytes[..count]);
        let text = String::from_utf8_lossy(&answer);
        let device = text.split("\x1b[?").nth(1);
        if device.is_some_and(|rest| rest.contains('c')) {
            return Ok(text.contains("\x1b_Gi=1;OK"));
        }
    }
}

/// Wait for input with `select`, because `poll` on macOS refuses `/dev/tty`.
fn readable(terminal: &std::fs::File, patience: std::time::Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let fd = terminal.as_raw_fd();
    if fd as usize >= libc::FD_SETSIZE {
        return Ok(false);
    }
    let mut timeout = libc::timeval {
        tv_sec: patience.as_secs() as _,
        tv_usec: patience.subsec_micros() as _,
    };
    // SAFETY: an fd_set may be all zeros, `fd` fits in it, and both values are
    // valid for the whole call.
    let ready = unsafe {
        let mut waiting: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(fd, &mut waiting);
        let none = std::ptr::null_mut();
        libc::select(fd + 1, &mut waiting, none, none, &mut timeout)
    };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ready > 0)
}

/// The marks that stand for a number in a placeholder, from Kitty's
/// `rowcolumn-diacritics.txt`.
#[rustfmt::skip]
const DIACRITICS: [char; 297] = [
    '\u{305}', '\u{30d}', '\u{30e}', '\u{310}', '\u{312}', '\u{33d}', '\u{33e}', '\u{33f}',
    '\u{346}', '\u{34a}', '\u{34b}', '\u{34c}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35b}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36a}', '\u{36b}', '\u{36c}', '\u{36d}', '\u{36e}', '\u{36f}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59c}', '\u{59d}', '\u{59e}', '\u{59f}', '\u{5a0}', '\u{5a1}',
    '\u{5a8}', '\u{5a9}', '\u{5ab}', '\u{5ac}', '\u{5af}', '\u{5c4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65a}', '\u{65b}', '\u{65d}', '\u{65e}', '\u{6d6}', '\u{6d7}', '\u{6d8}',
    '\u{6d9}', '\u{6da}', '\u{6db}', '\u{6dc}', '\u{6df}', '\u{6e0}', '\u{6e1}', '\u{6e2}',
    '\u{6e4}', '\u{6e7}', '\u{6e8}', '\u{6eb}', '\u{6ec}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73a}', '\u{73d}', '\u{73f}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74a}', '\u{7eb}', '\u{7ec}', '\u{7ed}', '\u{7ee}',
    '\u{7ef}', '\u{7f0}', '\u{7f1}', '\u{7f3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81b}', '\u{81c}', '\u{81d}', '\u{81e}', '\u{81f}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82a}', '\u{82b}', '\u{82c}',
    '\u{82d}', '\u{951}', '\u{953}', '\u{954}', '\u{f82}', '\u{f83}', '\u{f86}', '\u{f87}',
    '\u{135d}', '\u{135e}', '\u{135f}', '\u{17dd}', '\u{193a}', '\u{1a17}', '\u{1a75}', '\u{1a76}',
    '\u{1a77}', '\u{1a78}', '\u{1a79}', '\u{1a7a}', '\u{1a7b}', '\u{1a7c}', '\u{1b6b}', '\u{1b6d}',
    '\u{1b6e}', '\u{1b6f}', '\u{1b70}', '\u{1b71}', '\u{1b72}', '\u{1b73}', '\u{1cd0}', '\u{1cd1}',
    '\u{1cd2}', '\u{1cda}', '\u{1cdb}', '\u{1ce0}', '\u{1dc0}', '\u{1dc1}', '\u{1dc3}', '\u{1dc4}',
    '\u{1dc5}', '\u{1dc6}', '\u{1dc7}', '\u{1dc8}', '\u{1dc9}', '\u{1dcb}', '\u{1dcc}', '\u{1dd1}',
    '\u{1dd2}', '\u{1dd3}', '\u{1dd4}', '\u{1dd5}', '\u{1dd6}', '\u{1dd7}', '\u{1dd8}', '\u{1dd9}',
    '\u{1dda}', '\u{1ddb}', '\u{1ddc}', '\u{1ddd}', '\u{1dde}', '\u{1ddf}', '\u{1de0}', '\u{1de1}',
    '\u{1de2}', '\u{1de3}', '\u{1de4}', '\u{1de5}', '\u{1de6}', '\u{1dfe}', '\u{20d0}', '\u{20d1}',
    '\u{20d4}', '\u{20d5}', '\u{20d6}', '\u{20d7}', '\u{20db}', '\u{20dc}', '\u{20e1}', '\u{20e7}',
    '\u{20e9}', '\u{20f0}', '\u{2cef}', '\u{2cf0}', '\u{2cf1}', '\u{2de0}', '\u{2de1}', '\u{2de2}',
    '\u{2de3}', '\u{2de4}', '\u{2de5}', '\u{2de6}', '\u{2de7}', '\u{2de8}', '\u{2de9}', '\u{2dea}',
    '\u{2deb}', '\u{2dec}', '\u{2ded}', '\u{2dee}', '\u{2def}', '\u{2df0}', '\u{2df1}', '\u{2df2}',
    '\u{2df3}', '\u{2df4}', '\u{2df5}', '\u{2df6}', '\u{2df7}', '\u{2df8}', '\u{2df9}', '\u{2dfa}',
    '\u{2dfb}', '\u{2dfc}', '\u{2dfd}', '\u{2dfe}', '\u{2dff}', '\u{a66f}', '\u{a67c}', '\u{a67d}',
    '\u{a6f0}', '\u{a6f1}', '\u{a8e0}', '\u{a8e1}', '\u{a8e2}', '\u{a8e3}', '\u{a8e4}', '\u{a8e5}',
    '\u{a8e6}', '\u{a8e7}', '\u{a8e8}', '\u{a8e9}', '\u{a8ea}', '\u{a8eb}', '\u{a8ec}', '\u{a8ed}',
    '\u{a8ee}', '\u{a8ef}', '\u{a8f0}', '\u{a8f1}', '\u{aab0}', '\u{aab2}', '\u{aab3}', '\u{aab7}',
    '\u{aab8}', '\u{aabe}', '\u{aabf}', '\u{aac1}', '\u{fe20}', '\u{fe21}', '\u{fe22}', '\u{fe23}',
    '\u{fe24}', '\u{fe25}', '\u{fe26}', '\u{10a0f}', '\u{10a38}', '\u{1d185}', '\u{1d186}', '\u{1d187}',
    '\u{1d188}', '\u{1d189}', '\u{1d1aa}', '\u{1d1ab}', '\u{1d1ac}', '\u{1d1ad}', '\u{1d242}', '\u{1d243}',
    '\u{1d244}',
];

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::term::{Config, Term};

    use super::*;
    use crate::margins::Emulator;

    /// A red picture of 20 by 40 pixels: two columns and two rows.
    fn red(keys: &str) -> String {
        let data = BASE64.encode([255, 0, 0].repeat(20 * 40));
        format!("\x1b_G{keys},f=24,s=20,v=40;{data}\x1b\\")
    }

    fn run(outputs: &[&str]) -> (Term<VoidListener>, Emulator) {
        let mut term = Term::new(Config::default(), &TermSize::new(6, 4), VoidListener);
        let mut emulator = Emulator::default();
        emulator.graphics.cell = Some((10, 20));
        for output in outputs {
            emulator.advance(&mut term, output.as_bytes());
        }
        (term, emulator)
    }

    /// The text of each line, with the row of the image instead where one is.
    fn screen(outputs: &[&str]) -> Vec<String> {
        let (term, emulator) = run(outputs);
        let cell = |line: i32, column| {
            let cell = &term.grid()[Line(line)][Column(column)];
            match Part::of(cell).filter(|part| emulator.graphics.has(part.key)) {
                Some(part) => char::from(b'0' + part.row as u8),
                None => cell.c,
            }
        };
        (0..term.screen_lines() as i32)
            .map(|line| (0..6).map(|column| cell(line, column)).collect::<String>())
            .map(|line| line.trim_end().to_string())
            .collect()
    }

    #[test]
    fn an_image_moves_the_cursor_and_scrolls_with_the_text() {
        let image = red("a=T");
        assert_eq!(screen(&["ab", &image, "c"]), ["ab00", "  11c", "", ""]);
        assert_eq!(
            screen(&["\x1b[4;1H", &image, "\r\nd"]),
            ["", "00", "11", "d"]
        );
        let still = red("a=T,C=1");
        assert_eq!(screen(&[&still, "c"]), ["c0", "11", "", ""]);
    }

    #[test]
    fn commands_can_arrive_in_pieces_and_during_an_update() {
        let output = format!("\x1b[?2026ha{}b\x1b[?2026l", red("a=T"));
        let bytes: Vec<String> = output.chars().map(String::from).collect();
        let bytes: Vec<&str> = bytes.iter().map(String::as_str).collect();
        assert_eq!(screen(&bytes), ["a00", " 11b", "", ""]);
        // One image in two commands.
        let data = BASE64.encode([0; 20 * 40 * 3]);
        let (first, second) = data.split_at(400);
        let first = format!("\x1b_Ga=T,f=24,s=20,v=40,m=1;{first}\x1b\\");
        let second = format!("\x1b_Gm=0;{second}\x1b\\");
        assert_eq!(screen(&[&first, &second])[..2], ["00", "11"]);
    }

    #[test]
    fn deleting_an_image_shows_the_text_under_it() {
        let image = red("a=T,i=7,C=1");
        for delete in ["a=d", "a=d,d=I,i=7", "a=d,d=p,x=2,y=2", "a=d,d=c"] {
            let delete = format!("\x1b_G{delete}\x1b\\");
            assert_eq!(screen(&["abc\r", &image, &delete])[0], "abc", "{delete:?}");
        }
        for other in ["a=d,d=i,i=8", "a=d,d=x,x=3", "a=d,d=z,z=1"] {
            let other = format!("\x1b_G{other}\x1b\\");
            assert_eq!(screen(&["abc\r", &image, &other])[0], "00c", "{other:?}");
        }
    }

    #[test]
    fn sizes_follow_rex() {
        let size = |keys: &str| {
            let command = Command::parse(keys.as_bytes());
            let placement = layout(&command, (100, 100), (10, 20));
            (placement.columns, placement.rows)
        };
        assert_eq!(size(""), (10, 5));
        assert_eq!(size("X=5,Y=5"), (11, 6));
        assert_eq!(size("c=3,X=5"), (3, 2));
        assert_eq!(size("r=3,X=5"), (7, 3));
        assert_eq!(size("x=90,h=10"), (1, 1));
        assert_eq!(size("c=4,r=1"), (4, 1));
    }

    #[test]
    fn placeholders_may_leave_out_what_the_left_one_says() {
        let output = format!(
            "{}\x1b[38;5;7m{PLACEHOLDER}\u{30d}{PLACEHOLDER}{PLACEHOLDER}",
            red("a=T,U=1,i=7,c=3,r=2")
        );
        let (term, emulator) = run(&[&output]);
        let mut reader = PlaceholderReader::default();
        let parts: Vec<_> = (0..3)
            .filter_map(|column| {
                let cell = &term.grid()[Line(0)][Column(column)];
                reader.read(&emulator.graphics, cell, (0, column))
            })
            .map(|part| (part.row, part.column))
            .collect();
        assert_eq!(parts, [(1, 0), (1, 1), (1, 2)]);
    }

    #[test]
    fn a_cropped_image_is_drawn_again() {
        let keys = "s=2,v=1,f=24";
        let mut source = Command::parse(format!("a=T,{keys}").as_bytes());
        source.payload = vec![255, 0, 0, 0, 0, 255];
        let placement = layout(&Command::parse(b"x=1,c=1,r=1"), (2, 1), (2, 2));
        let drawn = redraw(&placement, &source).unwrap();
        let (width, pixels) = decode(&drawn).unwrap();
        assert_eq!((width, pixels), (2, [0, 0, 255, 255].repeat(4)));
    }

    #[test]
    fn placeholders_show_only_the_chosen_part() {
        // The outer terminal gets the part at its own size, and scales it.
        for (keys, size) in [("", "s=20,v=40"), (",x=5,y=8,w=10,h=6", "s=10,v=6")] {
            let (_, emulator) = run(&[&red(&format!("a=T,U=1,i=7,c=3,r=2{keys}"))]);
            let key = emulator.graphics.keys().next().unwrap();
            let mut out = Vec::new();
            let mut uploads = Uploads::default();
            uploads.show(&mut out, &emulator.graphics, key).unwrap();
            let sent = String::from_utf8(out).unwrap();
            assert!(sent.contains(size), "{sent}");
            assert!(sent.ends_with(&format!("\x1b_Ga=p,U=1,i={key},c=3,r=2,q=2\x1b\\")));
        }
    }

    #[test]
    fn a_picture_is_sent_once_and_deleted_with_its_placement() {
        let (_, mut emulator) = run(&[&red("a=T,i=7")]);
        let key = emulator.graphics.keys().next().unwrap();
        let mut uploads = Uploads::default();
        let mut out = Vec::new();
        uploads.show(&mut out, &emulator.graphics, key).unwrap();
        let sent = String::from_utf8(out).unwrap();
        assert!(sent.starts_with(&format!("\x1b_Ga=t,i={key},q=2,f=24,s=20,v=40,m=0;")));
        assert!(sent.ends_with(&format!("\x1b_Ga=p,U=1,i={key},c=2,r=2,q=2\x1b\\")));
        let mut out = Vec::new();
        uploads.show(&mut out, &emulator.graphics, key).unwrap();
        assert!(out.is_empty());
        emulator.graphics.clear();
        uploads
            .keep(&mut out, &emulator.graphics.keys().collect())
            .unwrap();
        assert_eq!(out, format!("\x1b_Ga=d,d=I,i={key},q=2\x1b\\").as_bytes());
    }

    #[test]
    fn marks_are_sorted() {
        assert!(DIACRITICS.is_sorted());
    }
}
