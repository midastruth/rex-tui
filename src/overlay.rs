//! What can cover the session: prompts, the launch menu, pickers and help.

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::term::Term;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::keys::{self, Action};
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
                _ => {}
            }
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
    Window {
        session_id: String,
        window_id: String,
    },
    Sessions {
        session_ids: Vec<String>,
        from_picker: bool,
    },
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

#[derive(Clone, Copy, PartialEq)]
pub enum PickerKind {
    Agents,
    Sessions,
    Windows,
    Servers,
}

#[derive(Clone)]
pub struct PickerRow {
    pub text: String,
    pub session_id: String,
    pub window_id: Option<String>,
    /// The terminal to preview and focus.
    pub block_id: Option<String>,
    pub killable: bool,
    /// Bulk kill leaves working and blocked agents alone.
    pub protected: bool,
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
        }
    }

    /// Rows that hold every word of the query, ignoring case.
    pub fn matches(&self) -> Vec<&PickerRow> {
        let query: String = self.query.text.iter().collect::<String>().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        self.rows
            .iter()
            .filter(|row| {
                let text = row.text.to_lowercase();
                words.iter().all(|word| text.contains(word))
            })
            .collect()
    }

    pub fn current(&self) -> Option<&PickerRow> {
        self.matches().get(self.selected).copied()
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

pub enum Overlay {
    LaunchMenu(LaunchMenu),
    SessionMenu(SessionMenu),
    Picker(Box<Picker>),
    Help { scroll: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str) -> PickerRow {
        PickerRow {
            text: text.into(),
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
        picker.query.insert("zzz");
        picker.set_rows(vec![row("a")]);
        assert!(picker.current().is_none());
    }

    #[test]
    fn prompt_edits_at_the_cursor() {
        let mut prompt = Prompt::new("", "ac", PromptPurpose::Search { forward: true });
        prompt.key(KeyEvent::from(KeyCode::Left));
        prompt.key(KeyEvent::from(KeyCode::Char('b')));
        prompt.key(KeyEvent::from(KeyCode::End));
        prompt.key(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(prompt.text.iter().collect::<String>(), "ab");
    }
}
