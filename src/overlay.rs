//! What can cover the session: prompts, the launch menu, pickers and help.

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::term::Term;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::agents::State;
use crate::keys::{self, Action, Direction};
use crate::server::Server;

pub struct Prompt {
    pub label: String,
    pub text: Vec<char>,
    pub cursor: usize,
    pub purpose: PromptPurpose,
}

pub enum PromptPurpose {
    RenameWindow {
        session_id: String,
        window_id: String,
    },
    RenameSession {
        session_id: String,
    },
    RenameAgent {
        block_id: String,
    },
    Search {
        forward: bool,
    },
}

pub enum PromptOutcome {
    Editing,
    Cancelled,
    Submitted,
}

impl Prompt {
    pub fn new(label: &str, text: &str, purpose: PromptPurpose) -> Self {
        let text: Vec<char> = text.chars().collect();
        Self {
            label: label.to_string(),
            cursor: text.len(),
            text,
            purpose,
        }
    }

    pub fn key(&mut self, event: KeyEvent) -> PromptOutcome {
        let (code, modifiers) = keys::normalize(event);
        if modifiers.contains(KeyModifiers::CONTROL) {
            match code {
                KeyCode::Char('c' | 'g') => return PromptOutcome::Cancelled,
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.text.len(),
                KeyCode::Char('u') => {
                    self.text.clear();
                    self.cursor = 0;
                }
                KeyCode::Char('k') => self.text.truncate(self.cursor),
                KeyCode::Char('w') | KeyCode::Backspace => self.delete_word(),
                _ => {}
            }
            return PromptOutcome::Editing;
        }
        if modifiers.contains(KeyModifiers::ALT) {
            if code == KeyCode::Backspace {
                self.delete_word();
            }
            // Other keys with Alt are shortcuts, not text.
            return PromptOutcome::Editing;
        }
        match code {
            KeyCode::Esc => return PromptOutcome::Cancelled,
            KeyCode::Enter => return PromptOutcome::Submitted,
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Char(character) => self.insert(&character.to_string()),
            _ => {}
        }
        PromptOutcome::Editing
    }

    /// Delete the word before the cursor, as a shell does.
    fn delete_word(&mut self) {
        let before = &self.text[..self.cursor];
        let end = before.iter().rposition(|c| !c.is_whitespace());
        let start = end
            .and_then(|end| before[..end].iter().rposition(|c| c.is_whitespace()))
            .map_or(0, |space| space + 1);
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    pub fn insert(&mut self, text: &str) {
        for character in text.chars().filter(|character| !character.is_control()) {
            self.text.insert(self.cursor, character);
            self.cursor += 1;
        }
    }
}

/// A yes-or-no question in the status line.
pub struct Confirm {
    pub question: String,
    pub action: ConfirmAction,
}

/// What to kill if the answer is yes.
pub enum ConfirmAction {
    OtherPanes {
        session_id: String,
        block_ids: Vec<String>,
    },
    Pane {
        session_id: String,
        block_id: String,
    },
    Window {
        session_id: String,
        window_id: String,
    },
    Session {
        session_id: String,
        /// Where it is, if not on the current server.
        server: Option<Server>,
    },
    /// Agents that were not busy, as sessions and blocks.
    Agents { targets: Vec<(String, String)> },
}

/// What a right click on the session name offers. The letters are the ones the
/// same actions have after the prefix.
pub const SESSION_MENU: [(&str, char, Action); 3] = [
    ("New session", 'C', Action::NewSession),
    ("Rename session", 'R', Action::RenameSession),
    ("Kill session", 'X', Action::KillSession),
];

pub struct SessionMenu {
    pub selected: usize,
    /// The column that was clicked.
    pub column: u16,
}

pub struct LaunchMenu {
    pub selected: usize,
}

/// What can be done with one agent. Each row has a letter.
pub struct AgentMenu {
    pub block_id: String,
    pub title: String,
    pub rows: Vec<(String, char, AgentAction)>,
    pub selected: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AgentAction {
    /// Put it on this side of the current pane.
    Pull(Direction),
    /// Give it a window in the current session.
    OwnWindow,
    /// Choose another session or window for it.
    Elsewhere,
    SendHome,
    Rename,
    Kill,
}

#[derive(Clone, Copy, PartialEq)]
pub enum PickerKind {
    Agents,
    /// Where an agent can go: the windows, and a new one in each session.
    Destinations,
    Sessions,
    /// Those of every server.
    AllSessions,
    Windows,
    Servers,
}

#[derive(Clone)]
pub struct PickerRow {
    pub text: String,
    /// Shown after the text. The query doesn't search it.
    pub detail: String,
    /// What the agent in it does. Its name is searched too.
    pub state: Option<State>,
    /// Shown above the preview, and searched.
    pub heading: String,
    pub session_id: String,
    pub window_id: Option<String>,
    /// The terminal to preview and focus.
    pub block_id: Option<String>,
    /// Killing it closes its pane. Another agent only gets Ctrl-C.
    pub killable: bool,
    /// Bulk kill leaves working and blocked agents alone.
    pub protected: bool,
    /// The server to go to, if not the current one.
    pub server: Option<ServerRow>,
}

#[derive(Clone, PartialEq)]
pub struct ServerRow {
    pub server: Server,
    /// Save it under this name and address before connecting.
    pub save: Option<(String, String)>,
}

pub struct Picker {
    pub kind: PickerKind,
    pub query: Prompt,
    pub rows: Vec<PickerRow>,
    pub selected: usize,
    pub preview: Option<(String, Term<VoidListener>)>,
    /// Nobody chose the selected row yet.
    pub untouched: bool,
    /// Shown below the rows.
    pub notes: Vec<String>,
    /// The agent that goes to the chosen destination.
    pub moving: Option<String>,
}

impl Picker {
    pub fn new(kind: PickerKind) -> Self {
        let query = Prompt::new("> ", "", PromptPurpose::Search { forward: true });
        Self {
            kind,
            query,
            rows: Vec::new(),
            selected: 0,
            preview: None,
            untouched: true,
            notes: Vec::new(),
            moving: None,
        }
    }

    /// The words that a row must hold.
    pub fn words(&self) -> Vec<String> {
        words(&self.query)
    }

    /// Rows that hold every word of the query, ignoring case.
    pub fn matches(&self) -> Vec<&PickerRow> {
        let words = self.words();
        self.rows
            .iter()
            .filter(|row| {
                let state = row.state.map_or("", State::label);
                let text = format!("{state} {} {}", row.text, row.heading).to_lowercase();
                words.iter().all(|word| text.contains(word))
            })
            .collect()
    }

    pub fn current(&self) -> Option<&PickerRow> {
        self.matches().get(self.selected).copied()
    }

    /// The name for a new session: what was typed, if no session matches it.
    pub fn new_session(&self) -> Option<String> {
        let query: String = self.query.text.iter().collect();
        let name = query.trim();
        let is_new =
            self.kind == PickerKind::Sessions && !name.is_empty() && self.matches().is_empty();
        is_new.then(|| name.to_string())
    }

    pub fn step(&mut self, by: isize) {
        let count = self.matches().len() as isize;
        if count > 0 {
            self.selected = (self.selected as isize + by).rem_euclid(count) as usize;
        }
    }

    /// Replace the rows, keeping the selection on the same target.
    pub fn set_rows(&mut self, rows: Vec<PickerRow>) {
        let target = |row: &PickerRow| {
            (
                row.session_id.clone(),
                row.window_id.clone(),
                row.block_id.clone(),
                row.server.clone(),
            )
        };
        let selected = self.current().map(target);
        self.rows = rows;
        let matches = self.matches();
        let kept = matches.iter().position(|row| Some(target(row)) == selected);
        self.selected = kept
            .unwrap_or(self.selected)
            .min(matches.len().saturating_sub(1));
    }
}

fn words(query: &Prompt) -> Vec<String> {
    let query: String = query.text.iter().collect();
    let words = query.split_whitespace();
    words.map(str::to_lowercase).collect()
}

/// The key list, which `/` searches as in `less`.
pub struct Help {
    pub scroll: usize,
    pub query: Prompt,
    pub typing: bool,
}

impl Help {
    pub fn new() -> Self {
        Self {
            scroll: 0,
            query: Prompt::new("/", "", PromptPurpose::Search { forward: true }),
            typing: false,
        }
    }

    pub fn words(&self) -> Vec<String> {
        words(&self.query)
    }

    /// Enter keeps the search and gives the scrolling keys back; Escape ends it.
    pub fn type_key(&mut self, event: KeyEvent) {
        self.scroll = 0;
        match self.query.key(event) {
            PromptOutcome::Editing => {}
            PromptOutcome::Submitted => self.typing = false,
            PromptOutcome::Cancelled => *self = Self::new(),
        }
    }
}

pub enum Overlay {
    LaunchMenu(LaunchMenu),
    SessionMenu(SessionMenu),
    AgentMenu(AgentMenu),
    Picker(Box<Picker>),
    Help(Help),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str) -> PickerRow {
        PickerRow {
            text: text.into(),
            detail: "detail".into(),
            state: None,
            heading: String::new(),
            session_id: text.into(),
            window_id: None,
            block_id: None,
            killable: true,
            protected: false,
            server: None,
        }
    }

    #[test]
    fn selection_follows_its_row_when_rows_change() {
        let mut picker = Picker::new(PickerKind::Agents);
        picker.set_rows(vec![row("a"), row("b"), row("c")]);
        picker.step(-1);
        assert_eq!(picker.current().unwrap().text, "c");
        picker.set_rows(vec![row("c"), row("a")]);
        assert_eq!(picker.current().unwrap().text, "c");
        picker.query.insert("detail");
        picker.set_rows(vec![row("a")]);
        assert!(picker.current().is_none());
    }

    #[test]
    fn a_name_that_matches_no_session_is_a_new_one() {
        let mut picker = Picker::new(PickerKind::Sessions);
        picker.set_rows(vec![row("work")]);
        picker.query.insert("  ");
        assert_eq!(picker.new_session(), None);
        picker.query.insert("WOR");
        assert_eq!(picker.new_session(), None);
        picker.query.insert("ld map ");
        assert_eq!(picker.new_session().as_deref(), Some("WORld map"));
        picker.kind = PickerKind::Windows;
        assert_eq!(picker.new_session(), None);
    }

    #[test]
    fn prompt_edits_at_the_cursor() {
        let mut prompt = Prompt::new("", "ac", PromptPurpose::Search { forward: true });
        prompt.key(KeyEvent::from(KeyCode::Left));
        prompt.key(KeyEvent::from(KeyCode::Char('b')));
        prompt.key(KeyEvent::from(KeyCode::End));
        prompt.key(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(prompt.text.iter().collect::<String>(), "ab");
        prompt.insert(" cd  ");
        prompt.key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT));
        prompt.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(prompt.text.iter().collect::<String>(), "ab ");
        prompt.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(prompt.text.iter().collect::<String>(), "");
    }
}
