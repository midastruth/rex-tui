//! One terminal: an emulator fed by the server's stream, plus copy mode.

use std::time::{Duration, Instant};

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction as Side, Line, Point};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vi_mode::ViMotion;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::task::JoinHandle;

use crate::graphics::{Graphics, Part};
use crate::keys;
use crate::margins::Emulator;
use crate::proto::StreamItem;

const HISTORY_LINES: usize = 65_536;
/// How long a terminal must stay quiet before and after a snapshot is taken for
/// the snapshot to be known to match the stream.
const QUIET: Duration = Duration::from_millis(15);
const MAX_TRIES: u32 = 6;

/// The stream carries no readable starting screen, so the screen comes from a
/// separate call. The two arrive on different connections; a snapshot is used
/// only if no output arrived around it, or it would repeat that output.
enum Sync {
    Done,
    Wanted {
        tries: u32,
        not_before: Instant,
    },
    Requested {
        tries: u32,
        at_bytes: u64,
        request: u64,
    },
    Settling {
        tries: u32,
        at_bytes: u64,
        since: Instant,
        content: String,
    },
}

/// The size last asked for, and the size of a cell that went with it.
type RequestedSize = ((u16, u16), Option<(u16, u16)>);

pub struct Pane {
    pub session_id: String,
    pub term: Term<VoidListener>,
    emulator: Emulator,
    /// Distinguishes this pane's stream from an earlier one for the same block.
    pub generation: u64,
    pub stream: JoinHandle<()>,
    pub requested_size: Option<RequestedSize>,
    pub title: String,
    sync: Sync,
    requests: u64,
    bytes: u64,
    last_output: Instant,
    /// The snapshot was taken on the alternate screen, so the primary screen
    /// under it is still unknown.
    primary_unknown: bool,
    pub search: Option<Search>,
    leave_copy_mode_at_bottom: bool,
}

pub struct Search {
    regex: RegexSearch,
    forward: bool,
}

/// What a key in copy mode asks the app to do.
pub enum CopyOutcome {
    None,
    Copy(String),
    SearchPrompt { forward: bool },
    NotFound,
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.stream.abort();
    }
}

impl Pane {
    pub fn new(session_id: String, generation: u64, stream: JoinHandle<()>) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            term: new_term(80, 24),
            emulator: Emulator::default(),
            generation,
            stream,
            requested_size: None,
            title: String::new(),
            sync: Sync::Done,
            requests: 0,
            bytes: 0,
            last_output: now,
            primary_unknown: false,
            search: None,
            leave_copy_mode_at_bottom: false,
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.term.columns(), self.term.screen_lines())
    }

    pub fn feed(&mut self, item: StreamItem) {
        let now = Instant::now();
        match item {
            StreamItem::Output(bytes) => {
                self.bytes += bytes.len() as u64;
                self.last_output = now;
                self.emulator.advance(&mut self.term, &bytes);
                self.recover_primary(now);
            }
            StreamItem::Resize {
                columns,
                rows,
                cell,
            } => {
                self.emulator.graphics.cell = cell;
                if self.size() != (columns, rows) {
                    self.term.resize(TermSize::new(columns, rows));
                    self.emulator.resized();
                }
                // The first size opens the stream. Later ones make the server
                // rewrap its lines, not always the way this emulator does.
                self.want_snapshot(now);
            }
        }
    }

    fn recover_primary(&mut self, now: Instant) {
        if self.primary_unknown && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.primary_unknown = false;
            self.want_snapshot(now);
        }
    }

    fn want_snapshot(&mut self, now: Instant) {
        self.sync = Sync::Wanted {
            tries: 0,
            not_before: now,
        };
    }

    /// Move the snapshot along. A number means the app should request one now
    /// and hand it to `snapshot_arrived` with that number.
    pub fn poll_sync(&mut self, now: Instant) -> Option<u64> {
        if self.in_copy_mode() {
            return None;
        }
        let quiet = now.duration_since(self.last_output) >= QUIET;
        match std::mem::replace(&mut self.sync, Sync::Done) {
            Sync::Wanted { tries, not_before }
                if now >= not_before && (quiet || tries + 1 >= MAX_TRIES) =>
            {
                self.requests += 1;
                let request = self.requests;
                self.sync = Sync::Requested {
                    tries,
                    at_bytes: self.bytes,
                    request,
                };
                Some(request)
            }
            Sync::Settling {
                tries,
                at_bytes,
                since,
                content,
            } => {
                if at_bytes != self.bytes && tries < MAX_TRIES {
                    self.retry(tries, now);
                } else if now.duration_since(since) >= QUIET || tries >= MAX_TRIES {
                    self.install(&content);
                } else {
                    self.sync = Sync::Settling {
                        tries,
                        at_bytes,
                        since,
                        content,
                    };
                }
                None
            }
            other => {
                self.sync = other;
                None
            }
        }
    }

    fn retry(&mut self, tries: u32, now: Instant) {
        let not_before = now + QUIET * (tries + 1);
        self.sync = Sync::Wanted {
            tries: tries + 1,
            not_before,
        };
    }

    pub fn snapshot_arrived(&mut self, answered: u64, content: Option<String>) {
        let Sync::Requested {
            tries,
            at_bytes,
            request,
        } = self.sync
        else {
            return;
        };
        if request != answered {
            return;
        }
        let now = Instant::now();
        match content {
            Some(content) => {
                self.sync = Sync::Settling {
                    tries,
                    at_bytes,
                    since: now,
                    content,
                }
            }
            None if tries < MAX_TRIES => self.retry(tries, now),
            None => self.sync = Sync::Done,
        }
    }

    fn install(&mut self, content: &str) {
        let (columns, rows) = self.size();
        let old = std::mem::replace(&mut self.term, new_term(columns, rows));
        self.emulator.restart(&mut self.term, content);
        self.primary_unknown = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.keep_images(&old);
    }

    /// A snapshot has no images. The ones that were there go back to where they
    /// were, counted from the cursor.
    fn keep_images(&mut self, old: &Term<VoidListener>) {
        let screen = |term: &Term<VoidListener>| term.mode().contains(TermMode::ALT_SCREEN);
        if self.emulator.graphics.keys().next().is_none() || screen(old) != screen(&self.term) {
            return;
        }
        let shift = self.term.grid().cursor.point.line - old.grid().cursor.point.line;
        let columns = self.term.columns().min(old.columns());
        let mut line = old.topmost_line().max(self.term.topmost_line() - shift);
        while line
            <= old
                .bottommost_line()
                .min(self.term.bottommost_line() - shift)
        {
            for column in (0..columns).map(Column) {
                if let Some(part) = Part::of(&old.grid()[line][column]) {
                    part.mark(&mut self.term.grid_mut()[line + shift][column]);
                }
            }
            line += 1;
        }
    }

    pub fn graphics(&self) -> &Graphics {
        &self.emulator.graphics
    }

    /// When the app should next call `poll_sync` or `end_overdue_update`.
    pub fn next_deadline(&self) -> Option<Instant> {
        let update = self.emulator.update_deadline();
        let sync = match &self.sync {
            Sync::Wanted { not_before, .. } => Some((self.last_output + QUIET).max(*not_before)),
            Sync::Settling { since, .. } => Some(*since + QUIET),
            Sync::Done | Sync::Requested { .. } => None,
        };
        let sync = sync.filter(|_| !self.in_copy_mode());
        [update, sync].into_iter().flatten().min()
    }

    /// Show a synchronized update that its program never ended.
    pub fn end_overdue_update(&mut self, now: Instant) {
        if self
            .emulator
            .update_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.emulator.stop_update(&mut self.term);
        }
    }

    // ── Copy mode ───────────────────────────────────────────────────────────

    /// Whether the program turned on the Kitty keyboard protocol.
    pub fn tells_keys_apart(&self) -> bool {
        let modes = TermMode::KITTY_KEYBOARD_PROTOCOL;
        self.term.mode().intersects(modes)
    }

    pub fn in_copy_mode(&self) -> bool {
        self.term.mode().contains(TermMode::VI)
    }

    pub fn enter_copy_mode(&mut self) {
        if !self.in_copy_mode() {
            self.term.selection = None;
            self.term.toggle_vi_mode();
            self.leave_copy_mode_at_bottom = false;
        }
    }

    pub fn leave_copy_mode(&mut self) {
        if self.in_copy_mode() {
            self.term.toggle_vi_mode();
        }
        self.term.selection = None;
        self.search = None;
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Scroll with the mouse wheel. Copy mode entered this way ends on its own
    /// at the bottom, as `copy-mode -e` does.
    pub fn wheel(&mut self, lines: i32) {
        if !self.in_copy_mode() {
            if lines < 0 {
                return;
            }
            self.enter_copy_mode();
            self.leave_copy_mode_at_bottom = true;
        }
        self.term.scroll_display(Scroll::Delta(lines));
        let at_bottom = self.term.grid().display_offset() == 0;
        if lines < 0 && at_bottom && self.leave_copy_mode_at_bottom && self.term.selection.is_none()
        {
            self.leave_copy_mode();
        }
    }

    pub fn copy_position(&self) -> (usize, usize) {
        (
            self.term.grid().display_offset(),
            self.term.grid().history_size(),
        )
    }

    fn viewport_point(&self, column: u16, row: u16) -> Point {
        let offset = self.term.grid().display_offset() as i32;
        let row = usize::from(row).min(self.term.screen_lines() - 1);
        let column = usize::from(column).min(self.term.columns() - 1);
        Point::new(Line(row as i32 - offset), Column(column))
    }

    pub fn mouse_select(&mut self, from: (u16, u16), to: (u16, u16)) {
        self.enter_copy_mode();
        if self.term.selection.is_none() {
            let start = self.viewport_point(from.0, from.1);
            self.term.selection = Some(Selection::new(SelectionType::Simple, start, Side::Left));
        }
        let end = self.viewport_point(to.0, to.1);
        self.term.vi_mode_cursor.point = end;
        if let Some(selection) = &mut self.term.selection {
            selection.update(end, Side::Right);
            selection.include_all();
        }
    }

    pub fn take_selection(&mut self) -> Option<String> {
        let text = self
            .term
            .selection_to_string()
            .filter(|text| !text.is_empty());
        self.leave_copy_mode();
        text
    }

    fn toggle_selection(&mut self, kind: SelectionType) {
        let point = self.term.vi_mode_cursor.point;
        let same_kind = self
            .term
            .selection
            .as_ref()
            .is_some_and(|selection| selection.ty == kind);
        self.term.selection = (!same_kind).then(|| {
            let mut selection = Selection::new(kind, point, Side::Left);
            selection.include_all();
            selection
        });
    }

    fn scroll_by(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
        let point = self.term.vi_mode_cursor.point;
        let (top, bottom) = (self.term.topmost_line(), self.term.bottommost_line());
        let line = Line((point.line.0 - lines).clamp(top.0, bottom.0));
        self.term.vi_goto_point(Point::new(line, point.column));
    }

    pub fn start_search(&mut self, text: &str, forward: bool) -> bool {
        let escaped: String = text
            .chars()
            .flat_map(|c| {
                (!c.is_alphanumeric() && c.is_ascii())
                    .then_some('\\')
                    .into_iter()
                    .chain([c])
            })
            .collect();
        let Ok(regex) = RegexSearch::new(&escaped) else {
            return false;
        };
        self.search = Some(Search { regex, forward });
        self.search_step(true)
    }

    fn search_step(&mut self, same_direction: bool) -> bool {
        let Some(mut search) = self.search.take() else {
            return false;
        };
        let forward = search.forward == same_direction;
        let point = self.term.vi_mode_cursor.point;
        let last_column = self.term.last_column();
        // Start one cell on, so the match under the cursor is not found again.
        let (origin, direction) = if forward {
            let next = if point.column < last_column {
                Point::new(point.line, point.column + 1)
            } else if point.line < self.term.bottommost_line() {
                Point::new(point.line + 1, Column(0))
            } else {
                Point::new(self.term.topmost_line(), Column(0))
            };
            (next, Side::Right)
        } else {
            let previous = if point.column > Column(0) {
                Point::new(point.line, point.column - 1)
            } else if point.line > self.term.topmost_line() {
                Point::new(point.line - 1, last_column)
            } else {
                Point::new(self.term.bottommost_line(), last_column)
            };
            (previous, Side::Left)
        };
        let found = self
            .term
            .search_next(&mut search.regex, origin, direction, Side::Left, None);
        self.search = Some(search);
        let Some(found) = found else { return false };
        self.term.vi_goto_point(*found.start());
        true
    }

    pub fn copy_mode_key(&mut self, event: KeyEvent) -> CopyOutcome {
        let (code, modifiers) = keys::normalize(event);
        let page = self.term.screen_lines() as i32;
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let motion = match code {
            KeyCode::Char(character) if control => {
                match character {
                    'u' => self.scroll_by(page / 2),
                    'd' => self.scroll_by(-(page / 2)),
                    'b' => self.scroll_by(page - 2),
                    'f' => self.scroll_by(-(page - 2)),
                    'y' => self.term.scroll_display(Scroll::Delta(1)),
                    'e' => self.term.scroll_display(Scroll::Delta(-1)),
                    'v' => self.toggle_selection(SelectionType::Block),
                    'c' => self.leave_copy_mode(),
                    _ => {}
                }
                return CopyOutcome::None;
            }
            KeyCode::PageUp => {
                self.scroll_by(page - 2);
                return CopyOutcome::None;
            }
            KeyCode::PageDown => {
                self.scroll_by(-(page - 2));
                return CopyOutcome::None;
            }
            KeyCode::Char('q') => {
                self.leave_copy_mode();
                return CopyOutcome::None;
            }
            KeyCode::Esc => {
                self.term.selection = None;
                return CopyOutcome::None;
            }
            KeyCode::Char('v') => {
                self.toggle_selection(SelectionType::Simple);
                return CopyOutcome::None;
            }
            KeyCode::Char('V') => {
                self.toggle_selection(SelectionType::Lines);
                return CopyOutcome::None;
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                return self
                    .take_selection()
                    .map_or(CopyOutcome::None, CopyOutcome::Copy);
            }
            KeyCode::Char('/') => return CopyOutcome::SearchPrompt { forward: true },
            KeyCode::Char('?') => return CopyOutcome::SearchPrompt { forward: false },
            KeyCode::Char(key @ ('n' | 'N')) => {
                let found = self.search.is_none() || self.search_step(key == 'n');
                return if found {
                    CopyOutcome::None
                } else {
                    CopyOutcome::NotFound
                };
            }
            KeyCode::Char('g') => {
                let top = Point::new(self.term.topmost_line(), Column(0));
                self.term.vi_goto_point(top);
                return CopyOutcome::None;
            }
            KeyCode::Char('G') => {
                let bottom = Point::new(self.term.bottommost_line(), Column(0));
                self.term.vi_goto_point(bottom);
                return CopyOutcome::None;
            }
            KeyCode::Char('h') | KeyCode::Left => ViMotion::Left,
            KeyCode::Char('j') | KeyCode::Down => ViMotion::Down,
            KeyCode::Char('k') | KeyCode::Up => ViMotion::Up,
            KeyCode::Char('l') | KeyCode::Right => ViMotion::Right,
            KeyCode::Char('0') | KeyCode::Home => ViMotion::First,
            KeyCode::Char('$') | KeyCode::End => ViMotion::Last,
            KeyCode::Char('^') => ViMotion::FirstOccupied,
            KeyCode::Char('H') => ViMotion::High,
            KeyCode::Char('M') => ViMotion::Middle,
            KeyCode::Char('L') => ViMotion::Low,
            KeyCode::Char('w') => ViMotion::SemanticRight,
            KeyCode::Char('b') => ViMotion::SemanticLeft,
            KeyCode::Char('e') => ViMotion::SemanticRightEnd,
            KeyCode::Char('W') => ViMotion::WordRight,
            KeyCode::Char('B') => ViMotion::WordLeft,
            KeyCode::Char('E') => ViMotion::WordRightEnd,
            KeyCode::Char('%') => ViMotion::Bracket,
            KeyCode::Char('{') => ViMotion::ParagraphUp,
            KeyCode::Char('}') => ViMotion::ParagraphDown,
            _ => return CopyOutcome::None,
        };
        self.term.vi_motion(motion);
        CopyOutcome::None
    }
}

fn new_term(columns: usize, rows: usize) -> Term<VoidListener> {
    let config = Config {
        scrolling_history: HISTORY_LINES,
        kitty_keyboard: true,
        ..Config::default()
    };
    Term::new(config, &TermSize::new(columns, rows), VoidListener)
}

/// A terminal holding a snapshot, for previews.
pub fn preview_term(content: &str, columns: usize, rows: usize) -> Term<VoidListener> {
    let mut term = new_term(columns.max(1), rows.max(1));
    Emulator::default().advance(&mut term, content.as_bytes());
    term
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_snapshot_taken_during_output_is_retried_not_applied() {
        let mut pane = Pane::new("s".into(), 1, tokio::spawn(async {}));
        pane.feed(StreamItem::Resize {
            columns: 20,
            rows: 4,
            cell: None,
        });
        let later = Instant::now() + Duration::from_secs(1);
        assert_eq!(pane.poll_sync(later), Some(1));
        pane.snapshot_arrived(1, Some("ab".into()));
        // "b" is already in the snapshot but arrives on the stream after it.
        pane.feed(StreamItem::Output(b"b".to_vec()));
        assert_eq!(pane.poll_sync(later), None);
        assert_eq!(pane.poll_sync(later + Duration::from_secs(1)), Some(2));
        pane.snapshot_arrived(2, Some("ab".into()));
        assert_eq!(pane.poll_sync(later + Duration::from_secs(2)), None);
        let row = pane.term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(Line(0), Column(19)),
        );
        assert_eq!(row.trim_end(), "ab");
    }

    #[tokio::test]
    async fn images_stay_where_they_were_when_a_snapshot_replaces_the_screen() {
        let mut pane = Pane::new("s".into(), 1, tokio::spawn(async {}));
        pane.feed(StreamItem::Resize {
            columns: 20,
            rows: 4,
            cell: Some((10, 20)),
        });
        let image = b"one\r\ntwo\r\n\x1b_Ga=T,f=24,s=1,v=1,c=2,r=1;AAAA\x1b\\";
        pane.feed(StreamItem::Output(image.to_vec()));
        pane.install("zero\r\none\r\ntwo\r\n  ");
        let part = |line| Part::of(&pane.term.grid()[Line(line)][Column(1)]);
        assert_eq!(part(2), None);
        let part = part(3).expect("the image is gone");
        assert_eq!((part.row, part.column), (0, 1));
        assert!(pane.graphics().has(part.key));
    }

    #[tokio::test]
    async fn copy_mode_selects_searches_and_copies() {
        let mut pane = Pane::new("s".into(), 1, tokio::spawn(async {}));
        pane.feed(StreamItem::Resize {
            columns: 20,
            rows: 4,
            cell: None,
        });
        pane.feed(StreamItem::Output(b"one two\r\nthree a.b\r\n$ ".to_vec()));
        pane.enter_copy_mode();
        assert!(pane.start_search("a.b", false));
        let press = |pane: &mut Pane, c| {
            pane.copy_mode_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
        };
        press(&mut pane, 'v');
        press(&mut pane, 'l');
        press(&mut pane, 'l');
        let CopyOutcome::Copy(text) = press(&mut pane, 'y') else {
            panic!("nothing copied")
        };
        assert_eq!(text, "a.b");
        assert!(!pane.in_copy_mode());
    }
}
