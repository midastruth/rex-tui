//! Key bindings, copied from `omarchy-tmux-config/keyboard.conf` plus the
//! tmux, tmux-pain-control and tmux-argos defaults that config relies on.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Direction::Left => "left",
            Direction::Right => "right",
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    SendPrefix,
    ReloadConfig,
    Help,
    /// Side by side when `horizontal`; `full` spans the whole window.
    Split {
        horizontal: bool,
        full: bool,
    },
    /// Across the pane's longer side.
    SplitBestFit,
    KillPane,
    KillOtherPanes,
    ZoomPane,
    LastPane,
    SwapPane {
        next: bool,
    },
    Focus(Direction),
    Resize(Direction),
    RenameWindow,
    NewWindow,
    KillWindow,
    SelectWindow(usize),
    StepWindow(i32),
    SwapWindow(i32),
    LastWindow,
    RenameSession,
    NewSession,
    KillSession,
    StepSession(i32),
    ChooseSession,
    /// From the sessions of every server.
    ChooseAnySession,
    ChooseWindow,
    ChooseServer,
    Detach,
    UndoClose,
    CopyMode,
    CopyModePageUp,
    Paste,
    FileManager,
    HunkDiff,
    Nvim,
    FindFiles,
    PiPopup,
    AgentPicker,
    AgentLauncher,
    /// Go to the last agent, and back.
    AgentSwitch,
    /// What can be done with the focused agent.
    AgentMenu,
    SendAgentHome,
    /// Turn a mode on, or off when it is on.
    Toggle(Mode),
}

/// While a mode is on, its actions need no prefix. Their keys are the ones that
/// follow the prefix, so there is nothing new to learn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Layout,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Layout => "LAYOUT",
        }
    }

    /// Whether this action is part of the mode. Any other ends the mode, since
    /// most open something to type in.
    pub fn has(self, action: Action) -> bool {
        match self {
            _ if action == Action::Help || action == Toggle(self) => true,
            Mode::Layout => {
                action.section() == "Panes"
                    || matches!(
                        action,
                        NewWindow
                            | SelectWindow(_)
                            | StepWindow(_)
                            | SwapWindow(_)
                            | LastWindow
                            | UndoClose
                    )
            }
        }
    }

    /// What its keys do, most useful first, as the line at the bottom shows them.
    pub fn keys(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Mode::Layout => &[
                ("hjkl", "focus"),
                ("HJKL", "resize"),
                ("| -", "split"),
                ("{ }", "swap"),
                ("z", "zoom"),
                ("x", "kill"),
                ("U", "undo"),
                ("n p", "window"),
                ("< >", "move window"),
                ("c", "new window"),
            ],
        }
    }

    pub fn lookup(self, event: KeyEvent) -> Option<Action> {
        lookup(event, true).filter(|action| self.has(*action))
    }
}

pub const PREFIX: &str = "C-Space";

pub struct Binding {
    pub key: &'static str,
    pub needs_prefix: bool,
    pub action: Action,
    pub note: &'static str,
}

const fn prefix(key: &'static str, action: Action, note: &'static str) -> Binding {
    Binding {
        key,
        needs_prefix: true,
        action,
        note,
    }
}

const fn root(key: &'static str, action: Action, note: &'static str) -> Binding {
    Binding {
        key,
        needs_prefix: false,
        action,
        note,
    }
}

use Action::*;
use Direction::*;

pub const BINDINGS: &[Binding] = &[
    // Prefix, config and help
    prefix("C-Space", SendPrefix, "Send prefix"),
    prefix("q", ReloadConfig, "Reload Rex configuration"),
    prefix("?", Help, "Show keybindings"),
    // Panes
    root(
        "M-S-Enter",
        Split {
            horizontal: true,
            full: false,
        },
        "Split pane horizontally",
    ),
    prefix(
        "|",
        Split {
            horizontal: true,
            full: false,
        },
        "Split pane horizontally",
    ),
    prefix(
        "%",
        Split {
            horizontal: true,
            full: false,
        },
        "Split pane horizontally",
    ),
    prefix(
        "-",
        Split {
            horizontal: false,
            full: false,
        },
        "Split pane vertically",
    ),
    prefix(
        "\"",
        Split {
            horizontal: false,
            full: false,
        },
        "Split pane vertically",
    ),
    prefix(
        "\\",
        Split {
            horizontal: true,
            full: true,
        },
        "Split window horizontally, full height",
    ),
    prefix(
        "_",
        Split {
            horizontal: false,
            full: true,
        },
        "Split window vertically, full width",
    ),
    prefix("Enter", SplitBestFit, "Split pane along its longer side"),
    prefix("x", KillPane, "Kill pane"),
    prefix("e", KillOtherPanes, "Kill all other panes"),
    prefix("z", ZoomPane, "Zoom pane"),
    prefix(";", LastPane, "Focus last pane"),
    prefix(
        "{",
        SwapPane { next: false },
        "Swap pane with the previous one",
    ),
    prefix("}", SwapPane { next: true }, "Swap pane with the next one"),
    prefix("h", Focus(Left), "Focus pane left"),
    prefix("j", Focus(Down), "Focus pane down"),
    prefix("k", Focus(Up), "Focus pane up"),
    prefix("l", Focus(Right), "Focus pane right"),
    prefix("C-h", Focus(Left), "Focus pane left"),
    prefix("C-j", Focus(Down), "Focus pane down"),
    prefix("C-k", Focus(Up), "Focus pane up"),
    prefix("C-l", Focus(Right), "Focus pane right"),
    prefix("Left", Focus(Left), "Focus pane left"),
    prefix("Down", Focus(Down), "Focus pane down"),
    prefix("Up", Focus(Up), "Focus pane up"),
    prefix("Right", Focus(Right), "Focus pane right"),
    root("C-M-Left", Focus(Left), "Focus pane left"),
    root("C-M-Right", Focus(Right), "Focus pane right"),
    root("C-M-Up", Focus(Up), "Focus pane up"),
    root("C-M-Down", Focus(Down), "Focus pane down"),
    prefix("H", Resize(Left), "Resize pane left"),
    prefix("J", Resize(Down), "Resize pane down"),
    prefix("K", Resize(Up), "Resize pane up"),
    prefix("L", Resize(Right), "Resize pane right"),
    root("C-M-S-Left", Resize(Left), "Resize pane left"),
    root("C-M-S-Down", Resize(Down), "Resize pane down"),
    root("C-M-S-Up", Resize(Up), "Resize pane up"),
    root("C-M-S-Right", Resize(Right), "Resize pane right"),
    // Windows
    prefix("r", RenameWindow, "Rename window"),
    prefix(",", RenameWindow, "Rename window"),
    prefix("c", NewWindow, "Create window"),
    prefix("&", KillWindow, "Kill window"),
    root("M-0", SelectWindow(0), "Switch to window 0"),
    root("M-1", SelectWindow(1), "Switch to window 1"),
    root("M-2", SelectWindow(2), "Switch to window 2"),
    root("M-3", SelectWindow(3), "Switch to window 3"),
    root("M-4", SelectWindow(4), "Switch to window 4"),
    root("M-5", SelectWindow(5), "Switch to window 5"),
    root("M-6", SelectWindow(6), "Switch to window 6"),
    root("M-7", SelectWindow(7), "Switch to window 7"),
    root("M-8", SelectWindow(8), "Switch to window 8"),
    root("M-9", SelectWindow(9), "Switch to window 9"),
    prefix("0", SelectWindow(0), "Switch to window 0"),
    prefix("1", SelectWindow(1), "Switch to window 1"),
    prefix("2", SelectWindow(2), "Switch to window 2"),
    prefix("3", SelectWindow(3), "Switch to window 3"),
    prefix("4", SelectWindow(4), "Switch to window 4"),
    prefix("5", SelectWindow(5), "Switch to window 5"),
    prefix("6", SelectWindow(6), "Switch to window 6"),
    prefix("7", SelectWindow(7), "Switch to window 7"),
    prefix("8", SelectWindow(8), "Switch to window 8"),
    prefix("9", SelectWindow(9), "Switch to window 9"),
    root("M-Left", StepWindow(-1), "Previous window"),
    root("M-Right", StepWindow(1), "Next window"),
    prefix("p", StepWindow(-1), "Previous window"),
    prefix("n", StepWindow(1), "Next window"),
    prefix("Tab", LastWindow, "Last window"),
    root("M-S-Left", SwapWindow(-1), "Move window left"),
    root("M-S-Right", SwapWindow(1), "Move window right"),
    prefix("<", SwapWindow(-1), "Move window left"),
    prefix(">", SwapWindow(1), "Move window right"),
    // Sessions
    prefix("Space", ChooseAnySession, "Choose a session on any server"),
    prefix("R", RenameSession, "Rename session"),
    prefix("$", RenameSession, "Rename session"),
    prefix("C", NewSession, "Create session"),
    prefix("X", KillSession, "Kill session"),
    prefix("P", StepSession(-1), "Previous session"),
    prefix("N", StepSession(1), "Next session"),
    prefix("(", StepSession(-1), "Previous session"),
    prefix(")", StepSession(1), "Next session"),
    root("M-Up", StepSession(-1), "Previous session"),
    root("M-Down", StepSession(1), "Next session"),
    prefix("s", ChooseSession, "Choose a session"),
    prefix("w", ChooseWindow, "Choose a window"),
    prefix("S", ChooseServer, "Choose or add a Rex server"),
    root("C-M-d", Detach, "Detach client, or close the popup"),
    prefix("d", Detach, "Detach client, or close the popup"),
    prefix("U", UndoClose, "Reopen what was closed last"),
    // Copy mode
    prefix("[", CopyMode, "Enter copy mode"),
    prefix("PageUp", CopyModePageUp, "Enter copy mode and scroll up"),
    prefix("]", Paste, "Paste the last copy"),
    // Tools
    prefix("o", FileManager, "Open current directory in file manager"),
    prefix("g", HunkDiff, "Show hunk diff"),
    prefix("v", Nvim, "Open nvim in current directory"),
    prefix("F", FindFiles, "Fuzzy-find files with preview"),
    prefix("i", PiPopup, "Open Pi (Alyn) popup"),
    // tmux-argos
    prefix("a", AgentPicker, "Open agent picker"),
    prefix("A", AgentLauncher, "Launch an agent"),
    root("M-a", AgentPicker, "Open agent picker"),
    root("M-A", AgentLauncher, "Launch an agent"),
    // Agents that move
    prefix("C-a", AgentSwitch, "Go to the last agent, and back"),
    root("C-M-a", AgentSwitch, "Go to the last agent, and back"),
    prefix("m", AgentMenu, "Move, rename or kill the focused agent"),
    prefix(
        "b",
        SendAgentHome,
        "Send the focused agent back to its session",
    ),
    // Modes
    prefix(
        "M",
        Toggle(Mode::Layout),
        "Layout mode: no prefix until Escape",
    ),
];

impl Action {
    /// The heading this action has in the help popup.
    pub fn section(self) -> &'static str {
        match self {
            SendPrefix | ReloadConfig | Action::Help | Toggle(_) => "General",
            Split { .. }
            | SplitBestFit
            | KillPane
            | KillOtherPanes
            | ZoomPane
            | LastPane
            | SwapPane { .. }
            | Focus(_)
            | Resize(_) => "Panes",
            RenameWindow | NewWindow | KillWindow | SelectWindow(_) | StepWindow(_)
            | SwapWindow(_) | LastWindow | ChooseWindow => "Windows",
            RenameSession | NewSession | KillSession | StepSession(_) | ChooseSession
            | ChooseAnySession | ChooseServer | Detach | UndoClose => "Sessions",
            Action::CopyMode | CopyModePageUp | Paste => "Copy and paste",
            FileManager | HunkDiff | Nvim | FindFiles | PiPopup => "Tools",
            AgentPicker | AgentLauncher | AgentSwitch | Action::AgentMenu | SendAgentHome => {
                "Agents"
            }
        }
    }
}

/// A key that can follow the prefix, as the hints show it.
#[derive(Debug, PartialEq)]
pub struct Hint {
    pub key: &'static str,
    pub note: &'static str,
}

/// The keys that can follow the prefix, in the order of which-key.nvim: digits
/// and letters, then symbols, then named keys. Of several keys for one action
/// only the first is here. `popup` and `managed` say whether a popup has the
/// focus, and whether an agent session has.
pub fn hints(popup: bool, managed: bool) -> Vec<Hint> {
    let mut hints: Vec<Hint> = Vec::new();
    for binding in BINDINGS.iter().filter(|binding| binding.needs_prefix) {
        let mut key = binding.key;
        // Notes that don't fit in a column get a shorter one.
        let note = match binding.action {
            Focus(_) => {
                key = "hjkl";
                "Focus pane"
            }
            Resize(_) => {
                key = "HJKL";
                "Resize pane"
            }
            SelectWindow(_) => {
                key = "0…9";
                "Switch to window"
            }
            KillSession if managed => "Kill agent",
            RenameSession if managed => "Rename agent",
            Detach if popup => "Close popup",
            Detach => "Detach client",
            Split {
                full: true,
                horizontal,
            } => {
                if horizontal {
                    "Split, full height"
                } else {
                    "Split, full width"
                }
            }
            Split { horizontal, .. } => {
                if horizontal {
                    "Split horizontally"
                } else {
                    "Split vertically"
                }
            }
            SplitBestFit => "Split, best fit",
            ReloadConfig => "Reload Rex config",
            Action::Help => "Search all keys",
            KillOtherPanes => "Kill other panes",
            SwapPane { next: false } => "Swap with previous",
            SwapPane { next: true } => "Swap with next",
            ChooseAnySession => "All sessions",
            ChooseServer => "Choose a server",
            UndoClose => "Reopen last closed",
            Action::CopyMode => "Copy mode",
            CopyModePageUp => "Copy mode, page up",
            Paste => "Paste last copy",
            FileManager => "Open file manager",
            Nvim => "Open nvim",
            FindFiles => "Find files",
            PiPopup => "Open Pi popup",
            AgentSwitch => "Last agent, and back",
            Action::AgentMenu => "Move this agent",
            SendAgentHome => "Send agent home",
            Toggle(Mode::Layout) => "Layout mode",
            _ => binding.note,
        };
        if !hints.iter().any(|hint| hint.note == note) {
            hints.push(Hint { key, note });
        }
    }
    hints.sort_by_key(|hint| {
        let first = hint.key.chars().next().unwrap_or(' ');
        let named = hint.key.len() > 1 && parse(hint.key).0 != KeyCode::Char(first);
        let kind = if named || hint.key == PREFIX {
            2
        } else {
            u8::from(!first.is_ascii_alphanumeric())
        };
        (kind, first.to_ascii_lowercase(), first.is_ascii_uppercase())
    });
    hints
}

/// Copy-mode keys are matched in `pane.rs`; these lines are for the help popup.
pub const COPY_MODE_HELP: &[(&str, &str)] = &[
    ("h j k l", "Move"),
    ("w b e / W B E", "Move by word"),
    ("0 ^ $", "Start, first character, end of line"),
    ("g G / H M L", "Top, bottom / screen top, middle, bottom"),
    ("C-u C-d / C-b C-f", "Half page / page up and down"),
    ("v / V / C-v", "Begin selection / line / block"),
    ("y / Enter", "Copy selection and leave"),
    ("/ ? n N", "Search down, up, next, previous"),
    ("Escape / q", "Clear selection / leave"),
];

/// Give equal keys one spelling, whichever keyboard protocol reported them.
pub fn normalize(event: KeyEvent) -> (KeyCode, KeyModifiers) {
    let mut modifiers =
        event.modifiers & (KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT);
    match event.code {
        KeyCode::Char(character) => {
            let shifted = modifiers.contains(KeyModifiers::SHIFT);
            modifiers.remove(KeyModifiers::SHIFT);
            let character = if shifted { shift(character) } else { character };
            (KeyCode::Char(character), modifiers)
        }
        KeyCode::BackTab => (KeyCode::Tab, modifiers | KeyModifiers::SHIFT),
        code => (code, modifiers),
    }
}

/// Some keys with Ctrl are the same key as another in older keyboard protocols.
/// They stay the same for rex-tui's own keys. A program in a pane gets the key
/// as pressed, and Rex decides what to send.
pub fn merge(event: KeyEvent) -> KeyEvent {
    let (code, mut modifiers) = normalize(event);
    let code = match code {
        KeyCode::Char('[') => KeyCode::Esc,
        KeyCode::Char('i') => KeyCode::Tab,
        KeyCode::Char('m') => KeyCode::Enter,
        KeyCode::Char('-' | '_') => KeyCode::Char('/'),
        _ => return event,
    };
    if !modifiers.contains(KeyModifiers::CONTROL) {
        return event;
    }
    if code != KeyCode::Char('/') {
        modifiers.remove(KeyModifiers::CONTROL);
    }
    KeyEvent {
        code,
        modifiers,
        ..event
    }
}

/// Parse tmux key notation such as `C-M-S-Left`.
fn parse(notation: &str) -> (KeyCode, KeyModifiers) {
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = notation;
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        modifiers |= match rest.as_bytes()[0] {
            b'C' => KeyModifiers::CONTROL,
            b'M' => KeyModifiers::ALT,
            b'S' => KeyModifiers::SHIFT,
            _ => break,
        };
        rest = &rest[2..];
    }
    let code = match rest {
        "Space" => KeyCode::Char(' '),
        "Enter" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "PageUp" => KeyCode::PageUp,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        _ => KeyCode::Char(rest.chars().next().unwrap_or(' ')),
    };
    (code, modifiers)
}

pub fn is_prefix(event: KeyEvent) -> bool {
    normalize(event) == parse(PREFIX)
}

pub fn lookup(event: KeyEvent, after_prefix: bool) -> Option<Action> {
    let key = normalize(event);
    BINDINGS
        .iter()
        .find(|binding| binding.needs_prefix == after_prefix && parse(binding.key) == key)
        .map(|binding| binding.action)
}

/// Each US-layout key: its W3C name, and what it types without and with shift.
const US_KEYS: &[(&str, char, char)] = &[
    ("backquote", '`', '~'),
    ("backslash", '\\', '|'),
    ("bracket_left", '[', '{'),
    ("bracket_right", ']', '}'),
    ("comma", ',', '<'),
    ("digit_0", '0', ')'),
    ("digit_1", '1', '!'),
    ("digit_2", '2', '@'),
    ("digit_3", '3', '#'),
    ("digit_4", '4', '$'),
    ("digit_5", '5', '%'),
    ("digit_6", '6', '^'),
    ("digit_7", '7', '&'),
    ("digit_8", '8', '*'),
    ("digit_9", '9', '('),
    ("equal", '=', '+'),
    ("minus", '-', '_'),
    ("period", '.', '>'),
    ("quote", '\'', '"'),
    ("semicolon", ';', ':'),
    ("slash", '/', '?'),
    ("space", ' ', ' '),
];

fn shift(character: char) -> char {
    if character.is_ascii_lowercase() {
        return character.to_ascii_uppercase();
    }
    US_KEYS
        .iter()
        .find(|key| key.1 == character)
        .map_or(character, |key| key.2)
}

/// A key as `client.key` takes it. The server encodes it for the program, since
/// it knows which keyboard modes the program turned on.
pub fn to_rex(event: KeyEvent) -> Option<Value> {
    let (code, modifiers) = normalize(event);
    let mut shift_held = modifiers.contains(KeyModifiers::SHIFT);
    let mut text = String::new();
    let mut unshifted = 0;
    let mut consumed = "";
    let name = match code {
        KeyCode::Char(character) => {
            let us_key = US_KEYS
                .iter()
                .find(|key| key.1 == character || key.2 == character);
            let (name, base) = if character.is_ascii_alphabetic() {
                let base = character.to_ascii_lowercase();
                (format!("key_{base}"), base)
            } else if let Some((name, base, _)) = us_key {
                (name.to_string(), *base)
            } else {
                ("unidentified".to_string(), character)
            };
            unshifted = base as u32;
            shift_held = character != base || event.modifiers.contains(KeyModifiers::SHIFT);
            if shift_held {
                consumed = "shift";
            }
            if !modifiers.contains(KeyModifiers::CONTROL) {
                text.push(character);
            }
            name
        }
        KeyCode::F(number) => format!("f{number}"),
        code => match code {
            KeyCode::Enter => "enter",
            KeyCode::Tab => "tab",
            KeyCode::Backspace => "backspace",
            KeyCode::Esc => "escape",
            KeyCode::Left => "arrow_left",
            KeyCode::Right => "arrow_right",
            KeyCode::Up => "arrow_up",
            KeyCode::Down => "arrow_down",
            KeyCode::Home => "home",
            KeyCode::End => "end",
            KeyCode::PageUp => "page_up",
            KeyCode::PageDown => "page_down",
            KeyCode::Insert => "insert",
            KeyCode::Delete => "delete",
            _ => return None,
        }
        .to_string(),
    };
    let held: Vec<&str> = [
        (shift_held, "shift"),
        (modifiers.contains(KeyModifiers::CONTROL), "ctrl"),
        (modifiers.contains(KeyModifiers::ALT), "alt"),
    ]
    .iter()
    .filter_map(|(held, name)| held.then_some(*name))
    .collect();
    Some(json!({
        "key": name, "mods": held.join("+"), "consumed_mods": consumed, "text": text,
        "unshifted_codepoint": unshifted, "composing": false, "action": "press",
    }))
}

/// Encode a mouse event for a program that asked for mouse reports. `column` and
/// `row` are relative to its pane.
pub fn encode_mouse(event: MouseEvent, column: u16, row: u16, sgr: bool) -> Option<String> {
    let button = |button| match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (mut code, released) = match event.kind {
        MouseEventKind::Down(which) => (button(which), false),
        MouseEventKind::Up(which) => (button(which), true),
        MouseEventKind::Drag(which) => (button(which) + 32, false),
        MouseEventKind::Moved => (35, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };
    for (modifier, bit) in [
        (KeyModifiers::SHIFT, 4),
        (KeyModifiers::ALT, 8),
        (KeyModifiers::CONTROL, 16),
    ] {
        if event.modifiers.contains(modifier) {
            code += bit;
        }
    }
    if sgr {
        let end = if released { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{};{}{end}", column + 1, row + 1));
    }
    // The original encoding adds 32 to each value. `terminal.write` takes text,
    // so positions past 95 have no single-byte form to send.
    if released {
        code = code & !3 | 3;
    }
    let byte = |value: u16| {
        u8::try_from(value + 32)
            .ok()
            .filter(u8::is_ascii)
            .map(char::from)
    };
    Some(format!(
        "\x1b[M{}{}{}",
        byte(code)?,
        byte(column + 1)?,
        byte(row + 1)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn no_key_is_bound_twice() {
        for (index, binding) in BINDINGS.iter().enumerate() {
            let same = |other: &&Binding| {
                other.needs_prefix == binding.needs_prefix && parse(other.key) == parse(binding.key)
            };
            assert!(
                BINDINGS[index + 1..].iter().find(same).is_none(),
                "{}",
                binding.key
            );
        }
    }

    #[test]
    fn hints_cover_every_action_after_the_prefix() {
        let hints = hints(false, false);
        let keys: Vec<&str> = hints.iter().map(|hint| hint.key).collect();
        assert_eq!(keys[..6], ["0…9", "a", "A", "b", "c", "C"]);
        let named = ["C-Space", "C-a", "Enter", "PageUp", "Space", "Tab"];
        assert_eq!(keys[keys.len() - 6..], named);
        let mut actions = Vec::new();
        for binding in BINDINGS.iter().filter(|binding| binding.needs_prefix) {
            let family = matches!(binding.action, Focus(_) | Resize(_) | SelectWindow(_));
            if !family && !actions.contains(&binding.action) {
                actions.push(binding.action);
                assert!(keys.contains(&binding.key), "{}", binding.key);
            }
        }
        assert_eq!(hints.len(), actions.len() + 3);
        for hint in &hints {
            assert!(hint.note.len() <= 20, "{}", hint.note);
        }
    }

    #[test]
    fn hints_say_what_a_key_does_in_an_agent_popup() {
        let note = |key| {
            let hints = hints(true, true);
            hints
                .into_iter()
                .find(|hint| hint.key == key)
                .map(|hint| hint.note)
        };
        assert_eq!(note("X"), Some("Kill agent"));
        assert_eq!(note("R"), Some("Rename agent"));
        assert_eq!(note("d"), Some("Close popup"));
    }

    #[test]
    fn shifted_letters_match_in_both_keyboard_protocols() {
        let shift = KeyModifiers::SHIFT;
        for event in [
            key(KeyCode::Char('R'), shift),
            key(KeyCode::Char('r'), shift),
        ] {
            assert_eq!(lookup(event, true), Some(RenameSession));
        }
        assert_eq!(
            lookup(key(KeyCode::Char('r'), KeyModifiers::NONE), true),
            Some(RenameWindow)
        );
        assert_eq!(lookup(key(KeyCode::Char('?'), shift), true), Some(Help));
        assert_eq!(
            lookup(key(KeyCode::Char('|'), KeyModifiers::NONE), true),
            Some(Split {
                horizontal: true,
                full: false
            })
        );
    }

    #[test]
    fn enter_splits_only_after_the_prefix() {
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(lookup(enter, true), Some(SplitBestFit));
        assert_eq!(lookup(enter, false), None);
    }

    #[test]
    fn files_are_found_with_shift_f() {
        let shift = KeyModifiers::SHIFT;
        // Older keyboard protocols, then Kitty's.
        for event in [
            key(KeyCode::Char('F'), KeyModifiers::NONE),
            key(KeyCode::Char('f'), shift),
        ] {
            assert_eq!(lookup(event, true), Some(FindFiles));
        }
        assert_eq!(lookup(key(KeyCode::Char('v'), shift), true), None);
    }

    #[test]
    fn agent_keys_are_all_on_a() {
        let (none, alt, shift) = (KeyModifiers::NONE, KeyModifiers::ALT, KeyModifiers::SHIFT);
        for (held, after_prefix) in [(none, true), (alt, false)] {
            let press =
                |character, more| lookup(key(KeyCode::Char(character), held | more), after_prefix);
            assert_eq!(press('a', none), Some(AgentPicker));
            // Older keyboard protocols, then Kitty's.
            assert_eq!(press('A', none), Some(AgentLauncher));
            assert_eq!(press('a', shift), Some(AgentLauncher));
            assert_eq!(press('a', KeyModifiers::CONTROL), Some(AgentSwitch));
            assert_eq!(press('u', none), None);
        }
        assert_eq!(lookup(key(KeyCode::Char('i'), none), true), Some(PiPopup));
        assert_eq!(lookup(key(KeyCode::Char('i'), alt), false), None);
    }

    #[test]
    fn keys_that_used_to_be_the_same_are_merged() {
        let (none, alt, control, shift) = (
            KeyModifiers::NONE,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
        );
        for (from, held, to, left) in [
            ('[', control, KeyCode::Esc, none),
            ('i', control, KeyCode::Tab, none),
            ('m', control, KeyCode::Enter, none),
            ('m', control | alt, KeyCode::Enter, alt),
            ('-', control, KeyCode::Char('/'), control),
            ('-', control | shift, KeyCode::Char('/'), control),
            // These are keys of their own.
            ('[', none, KeyCode::Char('['), none),
            ('i', alt, KeyCode::Char('i'), alt),
            ('i', control | shift, KeyCode::Char('i'), control | shift),
            ('a', control, KeyCode::Char('a'), control),
        ] {
            assert_eq!(merge(key(KeyCode::Char(from), held)), key(to, left));
        }
    }

    #[test]
    fn a_mode_has_the_keys_it_shows_and_none_that_open_something() {
        let press = |character| {
            let event = key(KeyCode::Char(character), KeyModifiers::NONE);
            Mode::Layout.lookup(event)
        };
        for (keys, what) in Mode::Layout.keys() {
            for character in keys.chars().filter(|character| *character != ' ') {
                assert!(press(character).is_some(), "{character} {what}");
            }
        }
        assert_eq!(press('h'), Some(Focus(Left)));
        assert_eq!(press('L'), Some(Resize(Right)));
        assert_eq!(press('M'), Some(Toggle(Mode::Layout)));
        for character in "adgimrsvARSX[ ".chars() {
            assert_eq!(press(character), None, "{character}");
        }
    }

    #[test]
    fn modified_arrows_resolve_to_their_own_actions() {
        let (alt, control, shift) = (
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
        );
        assert_eq!(lookup(key(KeyCode::Left, alt), false), Some(StepWindow(-1)));
        assert_eq!(
            lookup(key(KeyCode::Left, alt | shift), false),
            Some(SwapWindow(-1))
        );
        assert_eq!(
            lookup(key(KeyCode::Left, alt | control), false),
            Some(Focus(Left))
        );
        assert_eq!(
            lookup(key(KeyCode::Left, alt | control | shift), false),
            Some(Resize(Left))
        );
        assert_eq!(lookup(key(KeyCode::Left, KeyModifiers::NONE), false), None);
    }

    #[test]
    fn mouse_reports_are_one_based() {
        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(encode_mouse(event, 4, 2, true).unwrap(), "\x1b[<0;5;3M");
        assert_eq!(encode_mouse(event, 0, 0, false).unwrap(), "\x1b[M !!");
        assert_eq!(encode_mouse(event, 200, 0, false), None);
    }
}
