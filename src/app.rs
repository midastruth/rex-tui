//! Application state: what the server reports, what the person does, and the
//! requests that connect the two.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

use alacritty_terminal::term::TermMode;
use anyhow::{Result, anyhow, bail};
use base64::Engine;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::agents::{
    self, Agent, Agents, LAUNCHABLE, PI_NAME, PI_SESSION, SESSION_PREFIX, State, short_path,
};
use crate::elsewhere::{self, Elsewhere, Peer, Survey};
use crate::keys::{self, Action, Direction, Mode};
use crate::layout::{Border, PlacedLayer, SessionView, Window, centered, inner};
use crate::moves::{
    self, Away, Failure, Landed, Mover, Place, Target, place_of, sort_agents, start_agent,
    working_directory,
};
use crate::overlay::{
    AgentAction, AgentMenu, Confirm, ConfirmAction, Help, LaunchMenu, Overlay, Picker, PickerKind,
    PickerRow, Prompt, PromptOutcome, PromptPurpose, SESSION_MENU, ServerRow, SessionMenu,
};
use crate::pane::{CopyOutcome, Pane, preview_term};
use crate::proto::{Connection, ControlMessage, StreamItem};
use crate::server::{self, Link, Server};
use crate::ui;

const MESSAGE_TIME: Duration = Duration::from_millis(1500);
const ERROR_TIME: Duration = Duration::from_secs(8);
const HOLD_TIME: Duration = Duration::from_secs(3);
/// How long a move of another client can take, over a slow network too.
const MOVE_TIME: Duration = Duration::from_secs(10);
/// How long to try to get a lost server back.
const RECONNECT_TIME: Duration = Duration::from_secs(10);
const REMOTE_RECONNECT_TIME: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const ANIMATION_INTERVAL: Duration = Duration::from_millis(250);
const RESIZE_STEP: i32 = 5;
const WHEEL_LINES: i32 = 5;
/// How long after the prefix its keys show up. which-key.nvim waits as long.
const HINTS_DELAY: Duration = Duration::from_millis(200);
const TERMINAL_CREATOR: &str = "com.superlogical.terminal";
const SHELL: &str = "com.superlogical.terminal.shell";

/// Agent popups use tmux-argos' default size.
const AGENT_POPUP: (u16, u16) = (90, 90);
/// How long finished work still shows as new when its pane is uncovered.
const NOTICE_TIME: Duration = Duration::from_secs(3);
const PI_POPUP: (u16, u16) = (68, 95);
/// Where Pi starts, from the home directory. $REX_TUI_PI_DIR overrides it.
const PI_DIRECTORY: &str = "workspace/alyn";
/// Rex shows nothing at all when a directory does not exist, so Pi goes there
/// itself, and otherwise stays in the directory of the current pane.
const PI_COMMAND: &str = r#"cd -- "$0" 2>/dev/null; exec pi"#;
/// What opens a directory in the file manager.
const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};
const FIND_FILES: &str =
    r#"file=$(fzf --preview 'bat --style=numbers --color=always -- {}') && exec nvim -- "$file""#;

pub enum Message {
    Control(ControlMessage),
    Notice(String),
    Attached {
        view: SessionView,
        popup: Option<(u16, u16)>,
    },
    OpenFailed(String),
    View(SessionView),
    Sessions(Vec<(String, String)>),
    SessionViews(Vec<SessionView>),
    Snapshot {
        block_id: String,
        generation: u64,
        request: u64,
        content: Option<String>,
    },
    Inspected {
        session_id: String,
        block_id: String,
        process: Value,
        status: Value,
    },
    Preview {
        block_id: String,
        content: String,
        columns: usize,
        rows: usize,
    },
    /// A failed attempt to get a lost server back; more follow.
    Reconnecting(String),
    Reconnected(Box<Result<(Link, Connection)>>),
    Hosts(Vec<Server>),
    /// Which server process this is.
    Instance(String),
    /// What another server holds, and the connection to it if that is new.
    Looked {
        server: Server,
        result: Box<Result<(Option<Opened>, Survey)>>,
    },
    ServerReady(Box<Opened>),
    ServerFailed(String),
    /// What came of moving an agent.
    Moved {
        block_id: String,
        name: String,
        /// The session it was in.
        from: String,
        /// Whether it was to come to the current pane or session.
        pulled: bool,
        result: Result<Landed, Failure>,
    },
    /// What a lost connection left of a move was cleared away.
    MoveUndone {
        name: String,
    },
}

/// A place to come back to.
#[derive(Clone)]
struct Spot {
    session_id: String,
    window_id: String,
    block_id: String,
    zoomed: bool,
}

/// What is known of an agent, wherever it is.
struct Profile {
    name: String,
    /// The repository it belongs to, if its label says so.
    root: Option<String>,
    /// Whether it is in the session of its repository.
    at_home: bool,
    /// The window it is in, such as `work:1`.
    place: String,
}

/// A server this client has connected to, before anything is shown from it.
pub struct Opened {
    pub server: Server,
    pub link: Link,
    pub connection: Connection,
    /// The session to show first.
    pub session_id: String,
    pub messages: mpsc::UnboundedSender<Message>,
    pub receiver: mpsc::UnboundedReceiver<Message>,
}

/// Terminal output, on its own bounded channel so that a flood of it slows the
/// stream down instead of filling memory.
pub struct Output {
    pub block_id: String,
    pub generation: u64,
    pub items: Vec<StreamItem>,
}

#[derive(Clone, Debug)]
pub enum Hit {
    Window(String),
    Session,
    Server,
    MoreWindows,
    AgentLauncher,
    AgentPicker,
    Detach,
    Mode,
    Row(usize),
}

/// A session on screen: the main one, or one in a popup above it.
pub struct ViewState {
    pub session: SessionView,
    pub popup: Option<(u16, u16)>,
    pub frame: Option<Rect>,
    pub content: Rect,
    pub status_line: Rect,
    pub placed: Vec<PlacedLayer>,
    /// Take over blocks another client owns, so they get this terminal's size.
    claim: bool,
    last_window: Option<String>,
    last_blocks: HashMap<String, String>,
}

enum Drag {
    Border(Border),
    Select {
        block_id: String,
        area: Rect,
        from: (u16, u16),
        moved: bool,
    },
    Forward {
        block_id: String,
        area: Rect,
    },
}

pub struct App {
    connection: Connection,
    server: Server,
    pub link: Link,
    pub elsewhere: Elsewhere,
    instance: String,
    connecting: bool,
    messages: mpsc::UnboundedSender<Message>,
    output: mpsc::Sender<Output>,
    pub area: Rect,
    pub outer: OuterTerminal,
    pub views: Vec<ViewState>,
    pub panes: HashMap<String, Pane>,
    pub agents: Agents,
    pub overlay: Option<Overlay>,
    pub prompt: Option<Prompt>,
    pub confirm: Option<Confirm>,
    pub message: Option<(String, Instant)>,
    /// Until when a key doesn't take the message away.
    message_held: Instant,
    pub bells: HashSet<String>,
    pub animation_frame: usize,
    pub hits: Vec<(Rect, Hit)>,
    sessions: Vec<(String, String)>,
    directories: HashMap<String, String>,
    /// The agent that was gone to last, and where from.
    last_agent: Option<String>,
    came_from: Option<Spot>,
    /// While an agent is on its way to another place, where `came_from` was
    /// before.
    moving: Option<Option<Spot>>,
    /// The agent whose move a lost connection cut short.
    interrupted: Option<String>,
    /// Views of sessions that are not on screen, for the session list.
    session_views: HashMap<String, SessionView>,
    prefix_pressed: bool,
    /// When to show the keys that can follow the prefix.
    hints_due: Option<Instant>,
    pub shows_hints: bool,
    /// The mode that is on.
    pub mode: Option<Mode>,
    drag: Option<Drag>,
    copied: String,
    outer_focused: bool,
    reported_focus: Option<(String, String)>,
    /// Whether another application has the keyboard, and the number of views.
    covering: (bool, usize),
    /// Blocks that something covered until just now, and when to forget that.
    uncovered: Option<(Instant, HashSet<String>)>,
    outer_title: String,
    next_generation: u64,
    next_poll: Instant,
    next_animation: Instant,
    connected: bool,
    pub dirty: bool,
    /// Set when the client should exit, with what to print afterwards.
    pub exit: Option<String>,
    /// Set when the client should move to another server.
    pub switch: Option<Box<Opened>>,
}

impl App {
    pub fn new(
        opened: Opened,
        output: mpsc::Sender<Output>,
        area: Rect,
        outer: OuterTerminal,
        mut elsewhere: Elsewhere,
    ) -> (Self, mpsc::UnboundedReceiver<Message>) {
        let now = Instant::now();
        elsewhere.arrived(&opened.server);
        let app = Self {
            connection: opened.connection,
            server: opened.server,
            link: opened.link,
            elsewhere,
            instance: String::new(),
            connecting: false,
            messages: opened.messages,
            output,
            area,
            outer,
            views: Vec::new(),
            panes: HashMap::new(),
            agents: Agents::default(),
            overlay: None,
            prompt: None,
            confirm: None,
            message: None,
            message_held: now,
            bells: HashSet::new(),
            animation_frame: 0,
            hits: Vec::new(),
            sessions: Vec::new(),
            directories: HashMap::new(),
            last_agent: None,
            came_from: None,
            moving: None,
            interrupted: None,
            session_views: HashMap::new(),
            prefix_pressed: false,
            hints_due: None,
            shows_hints: false,
            mode: None,
            drag: None,
            copied: String::new(),
            outer_focused: true,
            reported_focus: None,
            covering: (false, 0),
            uncovered: None,
            outer_title: String::new(),
            next_generation: 0,
            next_poll: now,
            next_animation: now,
            connected: true,
            dirty: true,
            exit: None,
            switch: None,
        };
        (app, opened.receiver)
    }

    /// Subscribe to every session and show the first one.
    pub async fn start(&mut self, session_id: &str) -> Result<()> {
        let bootstrap = json!({"event_scope": "all", "attach_session_ids": []});
        self.connection.call("session.bootstrap", bootstrap).await?;
        self.refresh_sessions();
        self.open(session_id.to_string(), None);
        let shown = session_id.to_string();
        let home = self.link.home.clone();
        self.background(|connection| async move {
            let moved = sort_agents(&connection, &shown, &home).await?;
            Ok((moved > 0).then(|| {
                let agents = count(moved, "agent");
                Message::Notice(format!("Moved {agents} into sessions by repository"))
            }))
        });
        self.undo_interrupted_moves();
        Ok(())
    }

    // ── Requests ────────────────────────────────────────────────────────────

    /// Send a request whose only visible result is an error.
    fn fire(&self, method: &str, payload: Value) {
        let call = self.connection.call(method, payload);
        let messages = self.messages.clone();
        tokio::spawn(async move {
            if let Err(error) = call.await {
                let _ = messages.send(Message::Notice(error.to_string()));
            }
        });
    }

    /// Run a request in the background and turn its outcome into a message.
    fn background<F>(&self, work: impl FnOnce(Connection) -> F)
    where
        F: Future<Output = Result<Option<Message>>> + Send + 'static,
    {
        self.background_on(self.connection.clone(), work);
    }

    /// The same, with the connection to another server.
    fn background_on<F>(&self, connection: Connection, work: impl FnOnce(Connection) -> F)
    where
        F: Future<Output = Result<Option<Message>>> + Send + 'static,
    {
        let work = work(connection);
        let messages = self.messages.clone();
        tokio::spawn(async move {
            match work.await {
                Ok(None) => {}
                Ok(Some(message)) => drop(messages.send(message)),
                Err(error) => drop(messages.send(Message::Notice(error.to_string()))),
            }
        });
    }

    fn refresh_sessions(&self) {
        self.background(|connection| async move {
            Ok(Some(Message::Sessions(list_sessions(&connection).await?)))
        });
    }

    /// Learn what the sessions that are not on screen hold.
    fn refresh_session_views(&self) {
        let sessions: Vec<String> = self
            .sessions
            .iter()
            .map(|(session_id, _)| session_id.clone())
            .filter(|id| !self.views.iter().any(|view| &view.session.session_id == id))
            .collect();
        self.refresh_views_of(sessions);
    }

    /// The labels in a session's view hold the names of its agents, so keep the
    /// views of these sessions.
    fn refresh_agent_sessions(&self) {
        let sessions = self.sessions.iter().map(|(session_id, _)| session_id);
        let sessions = sessions.filter(|session_id| self.holds_agents(session_id));
        self.refresh_views_of(sessions.cloned().collect());
    }

    fn holds_agents(&self, session_id: &str) -> bool {
        agents::is_managed(self.label_of(session_id)) || self.agents.any_in(session_id)
    }

    fn refresh_views_of(&self, sessions: Vec<String>) {
        self.background(|connection| async move {
            // Ask for all of them before waiting for the first answer.
            let calls: Vec<_> = sessions
                .iter()
                .map(|id| connection.call("session.view", json!({"session_id": id})))
                .collect();
            let mut views = Vec::new();
            for call in calls {
                // A session can end while it is being asked.
                let Ok(reply) = call.await else { continue };
                if let Ok(view) = serde_json::from_value(reply) {
                    views.push(view);
                }
            }
            Ok(Some(Message::SessionViews(views)))
        });
    }

    fn refresh_view(&self, session_id: &str) {
        let request = json!({"session_id": session_id});
        self.background(|connection| async move {
            // The session can end at any time; its own event reports that.
            let Ok(view) = connection.call("session.view", request).await else {
                return Ok(None);
            };
            Ok(Some(Message::View(serde_json::from_value(view)?)))
        });
    }

    fn open(&self, session_id: String, popup: Option<(u16, u16)>) {
        tokio::spawn(attach(
            self.connection.clone(),
            self.messages.clone(),
            session_id,
            popup,
        ));
    }

    /// Create a session and open it.
    fn create_session(
        &self,
        label: Option<String>,
        command: Option<Vec<String>>,
        directory: Option<String>,
        popup: Option<(u16, u16)>,
    ) {
        let from = self.focused();
        let messages = self.messages.clone();
        let connection = self.connection.clone();
        tokio::spawn(async move {
            let directory = match (directory, from) {
                (Some(directory), _) => Some(directory),
                (None, Some((session, block))) => {
                    working_directory(&connection, &session, &block).await
                }
                (None, None) => None,
            };
            let mut request = json!({
                "initial_windows": [{"layout": shell_layout(command, directory)}],
            });
            if let Some(label) = label {
                request["label"] = label.into();
            }
            match connection.call("session.create", request).await {
                Ok(reply) => {
                    let session_id = reply["session_id"].as_str().unwrap_or_default().to_string();
                    attach(connection, messages, session_id, popup).await;
                }
                Err(error) => drop(messages.send(Message::Notice(error.to_string()))),
            }
        });
    }

    /// Learn what a terminal runs, where, and what status it reports.
    fn inspect(&self, session_id: &str, block_id: &str) {
        let (session_id, block_id) = (session_id.to_string(), block_id.to_string());
        self.background(|connection| async move {
            let process = connection.terminal_call(&session_id, &block_id, "process", json!({}));
            let status =
                connection.terminal_call(&session_id, &block_id, "program_status", json!({}));
            // A terminal can close while it is being asked.
            let (Ok(process), Ok(status)) = (process.await, status.await) else {
                return Ok(None);
            };
            Ok(Some(Message::Inspected {
                session_id,
                block_id,
                process,
                status,
            }))
        });
    }

    fn inspect_session(&self, session_id: &str) {
        let messages = self.messages.clone();
        let session_id = session_id.to_string();
        let list = self
            .connection
            .call("session.list_blocks", json!({"session_id": session_id}));
        let connection = self.connection.clone();
        tokio::spawn(async move {
            let Ok(reply) = list.await else { return };
            for block in reply["blocks"].as_array().into_iter().flatten() {
                if block["creator_name"] != TERMINAL_CREATOR {
                    continue;
                }
                let block_id = block["block_id"].as_str().unwrap_or_default().to_string();
                let process =
                    connection.terminal_call(&session_id, &block_id, "process", json!({}));
                let status =
                    connection.terminal_call(&session_id, &block_id, "program_status", json!({}));
                if let (Ok(process), Ok(status)) = (process.await, status.await) {
                    let session_id = session_id.clone();
                    let _ = messages.send(Message::Inspected {
                        session_id,
                        block_id,
                        process,
                        status,
                    });
                }
            }
        });
    }

    // ── State helpers ───────────────────────────────────────────────────────

    fn top(&self) -> Option<&ViewState> {
        self.views.last()
    }

    /// The session and block that typing goes to.
    fn focused(&self) -> Option<(String, String)> {
        let session = &self.top()?.session;
        Some((
            session.session_id.clone(),
            session.focused_block()?.to_string(),
        ))
    }

    fn view_mut(&mut self, session_id: &str) -> Option<&mut ViewState> {
        self.views
            .iter_mut()
            .find(|view| view.session.session_id == session_id)
    }

    fn is_visible(&self, block_id: &str) -> bool {
        self.views
            .iter()
            .flat_map(|view| &view.placed)
            .any(|layer| layer.panes.iter().any(|(block, _)| block == block_id))
    }

    /// Whether the person is looking at a block, as far as this client can know:
    /// not from another application, nor below a popup or a list.
    fn is_watched(&self, block_id: &str) -> bool {
        let just_uncovered = self.uncovered.as_ref();
        self.outer_focused
            && self.overlay.is_none()
            && !just_uncovered.is_some_and(|(_, blocks)| blocks.contains(block_id))
            && self.top_blocks().any(|block| block == block_id)
    }

    fn top_blocks(&self) -> impl Iterator<Item = &str> {
        let layers = self.top().into_iter().flat_map(|view| &view.placed);
        layers.flat_map(|layer| layer.panes.iter().map(|(block, _)| block.as_str()))
    }

    /// Finished work counts as seen once its pane is watched. When it was only
    /// covered, there was no time yet to notice it, so then wait a bit.
    fn update_seen(&mut self, now: Instant) {
        let covering = (!self.outer_focused, self.views.len());
        let was = std::mem::replace(&mut self.covering, covering);
        if self.outer_focused && (was.0 || was.1 > covering.1) {
            let blocks = self.top_blocks().map(str::to_string).collect();
            self.uncovered = Some((now + NOTICE_TIME, blocks));
        } else if self.uncovered.as_ref().is_some_and(|(end, _)| *end <= now) {
            self.uncovered = None;
        }
        let watched: Vec<String> = self
            .top_blocks()
            .filter(|block| self.is_watched(block))
            .map(str::to_string)
            .collect();
        for block_id in watched {
            self.dirty |= self.agents.mark_seen(&block_id);
        }
    }

    /// A tab shows its directory, as in statusline.conf, unless it was renamed.
    pub fn window_name(&self, window: &Window) -> String {
        if let Some(label) = window.given_label() {
            return label.to_string();
        }
        let directory = window
            .focused_block_id
            .as_ref()
            .and_then(|block| self.directories.get(block));
        match directory {
            Some(directory) => base_name(directory).to_string(),
            None => "…".to_string(),
        }
    }

    /// Say what went wrong, for long enough to be read while typing goes on.
    fn report_problem(&mut self, text: String) {
        let now = Instant::now();
        self.message = Some((text, now + ERROR_TIME));
        self.message_held = now + HOLD_TIME;
        self.dirty = true;
    }

    pub fn notice(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now() + MESSAGE_TIME));
        self.dirty = true;
    }

    /// Fit every view to the terminal, then bring panes and sizes in line.
    pub fn arrange(&mut self) {
        self.dirty = true;
        for view in &mut self.views {
            let outer = match view.popup {
                Some((width, height)) => {
                    let frame = centered(self.area, width, height);
                    view.frame = Some(frame);
                    inner(frame)
                }
                None => {
                    view.frame = None;
                    self.area
                }
            };
            let height = outer.height.saturating_sub(1);
            view.content = Rect { height, ..outer };
            view.status_line = Rect {
                y: outer.y + height,
                height: outer.height.min(1),
                ..outer
            };
            let window = view.session.active_window();
            view.placed = window
                .map(|window| window.place(view.content))
                .unwrap_or_default();
        }

        let known: HashSet<&str> = self
            .views
            .iter()
            .flat_map(|view| view.session.blocks())
            .map(|block| block.block_id.as_str())
            .collect();
        self.panes.retain(|block, _| known.contains(block.as_str()));

        for index in 0..self.views.len() {
            self.claim_visible(index);
            let session_id = self.views[index].session.session_id.clone();
            let visible: Vec<(String, Rect)> = self.views[index]
                .placed
                .iter()
                .flat_map(|layer| layer.panes.clone())
                .collect();
            for (block_id, area) in visible {
                self.show_pane(&session_id, &block_id, area);
            }
            if let Some(active) = &self.views[index].session.active_window_id {
                self.bells.remove(active);
            }
        }
        self.report_focus();
        self.update_outer_title();
    }

    fn claim_visible(&mut self, index: usize) {
        let view = &mut self.views[index];
        let claim = std::mem::take(&mut view.claim);
        let own = &*self.connection.client_id;
        let owner_of = |id: &String| {
            let block = view.session.blocks().find(|block| &block.block_id == id)?;
            block.owner.as_deref()
        };
        let wanted: Vec<&String> = view
            .placed
            .iter()
            .flat_map(|layer| layer.panes.iter().map(|(block, _)| block))
            .filter(|id| owner_of(id).is_none_or(|owner| claim && owner != own))
            .collect();
        if !wanted.is_empty() {
            let request = json!({
                "session_id": view.session.session_id, "block_ids": wanted, "mode": "take",
            });
            // A block can close while it is being claimed.
            drop(self.connection.call("session.own_block", request));
        }
    }

    fn show_pane(&mut self, session_id: &str, block_id: &str, area: Rect) {
        let pane = self.panes.get(block_id);
        // The stream of a block ends when it moves to another session.
        if pane.is_none_or(|pane| pane.session_id != session_id) {
            self.next_generation += 1;
            let generation = self.next_generation;
            let stream = tokio::spawn(stream_pane(
                self.connection.clone(),
                self.output.clone(),
                session_id.to_string(),
                block_id.to_string(),
                generation,
            ));
            let pane = Pane::new(session_id.to_string(), generation, stream);
            self.panes.insert(block_id.to_string(), pane);
            self.inspect(session_id, block_id);
        }
        let Some(pane) = self.panes.get_mut(block_id) else {
            return;
        };
        let size = ((area.width, area.height), self.outer.cell);
        if area.is_empty() || pane.requested_size == Some(size) {
            return;
        }
        pane.requested_size = Some(size);
        let mut args = json!({"columns": area.width, "rows": area.height});
        // Programs that show images need to know this.
        if let Some((width, height)) = self.outer.cell {
            args["cell_width_px"] = width.into();
            args["cell_height_px"] = height.into();
        }
        drop(
            self.connection
                .terminal_call(session_id, block_id, "resize", args),
        );
    }

    /// Tell programs that asked for focus events which pane has the keyboard.
    fn report_focus(&mut self) {
        let focus = self.outer_focused.then(|| self.focused()).flatten();
        if focus == self.reported_focus {
            return;
        }
        for (target, action) in [(&self.reported_focus, "out"), (&focus, "in")] {
            let Some((session_id, block_id)) = target else {
                continue;
            };
            if self.panes.contains_key(block_id) {
                self.block_event(session_id, block_id, "focus", json!({"action": action}));
            }
        }
        self.reported_focus = focus;
    }

    fn block_event(&self, session_id: &str, block_id: &str, kind: &str, payload: Value) {
        drop(self.connection.call(
            "block.event",
            json!({
                "session_id": session_id, "block_id": block_id,
                "event": {"type": kind, "payload": payload},
            }),
        ));
    }

    fn update_outer_title(&mut self) {
        let title = self
            .focused()
            .and_then(|(_, block)| Some(self.panes.get(&block)?.title.clone()))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "rex".to_string());
        if title != self.outer_title {
            write_terminal(&format!("\x1b]2;{}\x1b\\", printable(&title)));
            self.outer_title = title;
        }
    }

    // ── Messages ────────────────────────────────────────────────────────────

    pub fn handle_output(&mut self, output: Output) {
        let Some(pane) = self.panes.get_mut(&output.block_id) else {
            return;
        };
        if pane.generation != output.generation {
            return;
        }
        for item in output.items {
            pane.feed(item);
        }
        self.dirty |= self.is_visible(&output.block_id);
    }

    pub fn handle_message(&mut self, message: Message) {
        match message {
            Message::Control(ControlMessage::Event(event)) => self.handle_event(&event),
            Message::Control(ControlMessage::Closed) => self.reconnect(),
            Message::Reconnecting(reason) => {
                let text = format!("Rex server connection lost, reconnecting… ({reason})");
                self.message = Some((text, Instant::now() + RECONNECT_TIME));
                self.dirty = true;
            }
            Message::Reconnected(result) => self.reconnected(*result),
            Message::Hosts(hosts) => {
                self.elsewhere.hosts = hosts;
                self.elsewhere.update_peers(&self.server);
                if self.lists_all_sessions() {
                    self.look_elsewhere();
                }
                self.refresh_picker();
            }
            Message::Instance(instance) => {
                self.instance = instance;
                self.refresh_picker();
            }
            Message::Looked { server, result } => {
                if let Some(peer) = self.elsewhere.peer(&server) {
                    peer.looked(*result);
                }
                self.refresh_picker();
                self.request_missing_preview();
            }
            Message::ServerReady(opened) => self.switch = Some(opened),
            Message::ServerFailed(reason) => {
                self.connecting = false;
                self.message = Some((reason, Instant::now() + ERROR_TIME));
                self.dirty = true;
            }
            Message::Notice(text) => self.notice(text),
            Message::MoveUndone { name } => {
                let agents = self.agents.by_block.iter();
                let mut profiles = agents.map(|(block_id, agent)| self.profile(block_id, agent));
                let place = profiles
                    .find(|profile| profile.name == name)
                    .map(|profile| profile.place);
                let place = place.filter(|place| !place.is_empty());
                let place = place.map_or(String::new(), |place| format!(". It is in {place}"));
                self.report_problem(format!(
                    "The connection was lost while {name} was moving{place}"
                ));
            }
            Message::Moved {
                block_id,
                name,
                from,
                pulled,
                result,
            } => {
                self.agent_moved(&block_id, &name, pulled, result);
                // Its popup may have closed before the session was seen empty.
                if agents::is_managed(self.label_of(&from)) {
                    self.end_if_empty(&from);
                }
            }
            Message::OpenFailed(text) => {
                if self.views.is_empty() {
                    self.exit = Some(text);
                } else {
                    self.notice(text);
                }
            }
            Message::Attached { view, popup } => self.attached(view, popup),
            Message::View(session) => self.view_changed(session),
            Message::Sessions(sessions) => {
                for (session_id, _) in &sessions {
                    if !self.sessions.iter().any(|(known, _)| known == session_id) {
                        self.inspect_session(session_id);
                    }
                }
                self.sessions = sessions;
                self.refresh_agent_sessions();
                self.refresh_picker();
                self.dirty = true;
            }
            Message::SessionViews(views) => {
                for view in views {
                    self.place_agents(&view);
                    self.session_views.insert(view.session_id.clone(), view);
                }
                self.refresh_picker();
                self.request_missing_preview();
            }
            Message::Snapshot {
                block_id,
                generation,
                request,
                content,
            } => {
                if let Some(pane) = self.panes.get_mut(&block_id)
                    && pane.generation == generation
                {
                    pane.snapshot_arrived(request, content);
                }
            }
            Message::Inspected {
                session_id,
                block_id,
                process,
                status,
            } => {
                let visible = self.is_watched(&block_id);
                let foreground = process["foreground"]["cwd"].as_str();
                if let Some(directory) = foreground.or(process["child"]["cwd"].as_str())
                    && self.directories.get(&block_id).map(String::as_str) != Some(directory)
                {
                    self.directories
                        .insert(block_id.clone(), directory.to_string());
                    self.dirty = true;
                }
                let before = self.agents.summary(0);
                let agent = self.agents.by_block.get(&block_id);
                let ran_in_shell = agent.is_some_and(|agent| !agent.owns_terminal);
                self.agents
                    .update(&session_id, &block_id, &process, &status, visible);
                self.dirty |= before != self.agents.summary(0);
                let view = self.session_view(&session_id);
                let is_known =
                    view.is_some_and(|view| view.blocks().any(|block| block.block_id == block_id));
                if self.agents.by_block.contains_key(&block_id) {
                    if !is_known {
                        self.refresh_views_of(vec![session_id]);
                    }
                } else if ran_in_shell && process["foreground"]["pid"] == process["child"]["pid"] {
                    self.untag(&session_id, &block_id);
                }
                self.refresh_picker();
            }
            Message::Preview {
                block_id,
                content,
                columns,
                rows,
            } => {
                if let Some(Overlay::Picker(picker)) = &mut self.overlay
                    && picker.current().and_then(|row| row.block_id.as_ref()) == Some(&block_id)
                {
                    picker.preview = Some((block_id, preview_term(&content, columns, rows)));
                    self.dirty = true;
                }
            }
        }
    }

    fn handle_event(&mut self, event: &Value) {
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("session_created" | "session_moved") => self.refresh_sessions(),
            Some("session_destroyed") => {
                if let Some(session_id) = payload["session_id"].as_str() {
                    self.session_gone(session_id);
                }
            }
            Some("session_event") => {
                let session_id = payload["session_id"].as_str().unwrap_or_default();
                self.handle_session_event(session_id, &payload["event"]);
            }
            _ => {}
        }
    }

    fn handle_session_event(&mut self, session_id: &str, event: &Value) {
        let payload = &event["payload"];
        let block_id = payload["block_id"].as_str().unwrap_or_default();
        match event["type"].as_str() {
            Some("session_view_changed") => {
                let revision = payload["revision"].as_u64().unwrap_or(0);
                let stale = self
                    .view_mut(session_id)
                    .is_some_and(|view| revision > view.session.revision);
                if stale {
                    self.refresh_view(session_id);
                } else if self.holds_agents(session_id) {
                    self.refresh_views_of(vec![session_id.to_string()]);
                }
            }
            Some("session_label_changed") => {
                self.refresh_sessions();
                if self.view_mut(session_id).is_some() {
                    self.refresh_view(session_id);
                }
            }
            Some("block_created") => self.inspect(session_id, block_id),
            Some("block_closed") => {
                // A block that moved to another session closes in the old one.
                let agent = self.agents.by_block.get(block_id);
                if agent.is_none_or(|agent| agent.session_id == session_id) {
                    self.agents.close(block_id);
                    self.directories.remove(block_id);
                }
                if agents::is_managed(self.label_of(session_id))
                    && self.view_mut(session_id).is_none()
                {
                    self.end_if_empty(session_id);
                }
                self.refresh_picker();
                self.dirty = true;
            }
            Some("block_event") if payload["creator_name"] == TERMINAL_CREATOR => {
                let name = payload["name"].as_str().unwrap_or_default();
                self.handle_terminal_event(session_id, block_id, name, &payload["payload"]);
            }
            _ => {}
        }
    }

    fn handle_terminal_event(
        &mut self,
        session_id: &str,
        block_id: &str,
        name: &str,
        event: &Value,
    ) {
        match name {
            "process_changed" | "program_status_changed" | "program_status_removed" => {
                self.inspect(session_id, block_id);
            }
            "title_changed" => {
                if let Some(pane) = self.panes.get_mut(block_id) {
                    pane.title = event["title"].as_str().unwrap_or_default().to_string();
                    self.update_outer_title();
                }
            }
            "bell" => {
                let window = self
                    .views
                    .iter()
                    .flat_map(|view| &view.session.windows)
                    .find(|window| window.blocks().any(|block| block.block_id == block_id));
                if let Some(window) = window {
                    let window_id = window.window_id.clone();
                    write_terminal("\x07");
                    if !self.is_visible(block_id) {
                        self.bells.insert(window_id);
                        self.dirty = true;
                    }
                }
            }
            "clipboard_written" if self.is_visible(block_id) => {
                if let Some(text) = event["text"].as_str() {
                    write_terminal(&osc52(text));
                }
            }
            "desktop_notification" => {
                let title = printable(event["title"].as_str().unwrap_or_default());
                let body = printable(event["body"].as_str().unwrap_or_default());
                write_terminal(&format!(
                    "\x1b]777;notify;{};{body}\x1b\\",
                    title.replace(';', ",")
                ));
            }
            _ => {}
        }
    }

    fn attached(&mut self, session: SessionView, popup: Option<(u16, u16)>) {
        let already_main = self
            .views
            .first()
            .is_some_and(|view| view.session.session_id == session.session_id);
        if popup.is_some() && already_main {
            return;
        }
        if popup.is_none() {
            self.close_views_from(0);
        } else {
            self.close_views_from(1);
        }
        self.elsewhere.session_shown(&session.session_id);
        self.views.push(ViewState {
            session,
            popup,
            frame: None,
            content: Rect::default(),
            status_line: Rect::default(),
            placed: Vec::new(),
            claim: true,
            last_window: None,
            last_blocks: HashMap::new(),
        });
        self.drag = None;
        self.next_poll = Instant::now();
        self.arrange();
    }

    /// Rex keeps a session whose last program ended. Without agents, a session
    /// for them would only be in the way.
    fn end_if_empty(&self, session_id: &str) {
        let session_id = session_id.to_string();
        self.background(|connection| async move {
            if let Ok(view) = moves::view_of(&connection, &session_id).await
                && view.windows.is_empty()
            {
                moves::end_session(&connection, &session_id).await;
            }
            Ok(None)
        });
    }

    /// Drop views and detach from their sessions, which gives up their blocks so
    /// that another client's size applies again.
    fn close_views_from(&mut self, index: usize) {
        for view in self.views.drain(index.min(self.views.len())..) {
            drop(self.connection.call(
                "session.detach",
                json!({"session_id": view.session.session_id}),
            ));
            let session_id = view.session.session_id.clone();
            self.session_views.insert(session_id, view.session);
        }
    }

    fn close_popup(&mut self) {
        if let Some((_, block_id)) = self.focused()
            && self.agents.by_block.contains_key(&block_id)
        {
            self.last_agent = Some(block_id);
        }
        self.close_views_from(1);
        self.drag = None;
        self.arrange();
    }

    fn view_changed(&mut self, session: SessionView) {
        let session_id = session.session_id.clone();
        let Some(view) = self.view_mut(&session_id) else {
            return;
        };
        if session.revision < view.session.revision {
            return;
        }
        self.place_agents(&session);
        let Some(view) = self.view_mut(&session_id) else {
            return;
        };
        if session.windows.is_empty() {
            // A tmux session ends with its last window; a Rex session stays, so
            // end it here.
            if !view.session.windows.is_empty() {
                self.background(|connection| async move {
                    moves::end_session(&connection, &session_id).await;
                    Ok(None)
                });
            }
            return;
        }
        let shown = &view.session.active_window_id;
        let shown_is_open = |window: &Window| Some(&window.window_id) == shown.as_ref();
        if view.popup.is_some()
            && agents::is_managed(&session.label)
            && !session.windows.iter().any(shown_is_open)
        {
            // The popup was for this agent, not for the ones beside it.
            view.session = session;
            self.close_popup();
            return;
        }
        if session.active_window_id != view.session.active_window_id {
            view.last_window = view.session.active_window_id.clone();
            view.claim = true;
        }
        for window in &view.session.windows {
            let now = session
                .windows
                .iter()
                .find(|other| other.window_id == window.window_id);
            if let (Some(now), Some(before)) = (now, &window.focused_block_id)
                && now.focused_block_id.as_ref() != Some(before)
            {
                view.last_blocks
                    .insert(window.window_id.clone(), before.clone());
            }
        }
        view.session = session;
        self.arrange();
    }

    fn place_agents(&mut self, session: &SessionView) {
        let before = self.agents.summary(0);
        self.agents.place(&session.session_id, |block_id| {
            session.blocks().any(|block| block.block_id == block_id)
        });
        self.dirty |= before != self.agents.summary(0);
    }

    fn session_gone(&mut self, session_id: &str) {
        self.sessions.retain(|(id, _)| id != session_id);
        self.session_views.remove(session_id);
        self.agents.leave_session(session_id);
        self.refresh_picker();
        self.dirty = true;
        let Some(index) = self
            .views
            .iter()
            .position(|view| view.session.session_id == session_id)
        else {
            return;
        };
        let ended = self.views.remove(index);
        if index > 0 {
            self.arrange();
            return;
        }
        self.close_views_from(0);
        let next = self
            .sessions
            .iter()
            .find(|(_, label)| !agents::is_managed(label));
        match next {
            Some((next, _)) if ended.popup.is_none() => {
                self.open(next.clone(), None);
            }
            _ => self.exit = Some("[exited]".to_string()),
        }
    }

    fn reconnect(&mut self) {
        self.connected = false;
        self.end_prefix();
        self.message = Some((
            "Rex server connection lost, reconnecting…".to_string(),
            Instant::now() + REMOTE_RECONNECT_TIME,
        ));
        self.dirty = true;
        let server = self.server.clone();
        let messages = self.messages.clone();
        tokio::spawn(async move {
            // A network can be away for a while, such as when a laptop sleeps.
            let remote = server.is_remote();
            let limit = if remote {
                REMOTE_RECONNECT_TIME
            } else {
                RECONNECT_TIME
            };
            let started = Instant::now();
            let mut wait = Duration::from_millis(500);
            loop {
                tokio::time::sleep(wait).await;
                // A server that was stopped on purpose is not started again.
                let result = connect(&server, false, &messages).await;
                match result {
                    Err(error) if started.elapsed() < limit => {
                        if remote {
                            wait = (wait * 2).min(Duration::from_secs(10));
                            let _ = messages.send(Message::Reconnecting(error.to_string()));
                        }
                    }
                    result => {
                        let _ = messages.send(Message::Reconnected(Box::new(result)));
                        return;
                    }
                }
            }
        });
    }

    fn reconnected(&mut self, result: Result<(Link, Connection)>) {
        let (link, connection) = match result {
            Ok(opened) => opened,
            Err(_) => {
                self.exit = Some("[lost server]".to_string());
                return;
            }
        };
        self.link = link;
        self.connection = connection;
        self.connected = true;
        self.message = None;
        self.panes.clear();
        self.sessions.clear();
        self.session_views.clear();
        self.agents.clear();
        self.directories.clear();
        self.bells.clear();
        self.reported_focus = None;
        let showing = self
            .views
            .first()
            .map(|view| view.session.session_id.clone());
        self.views.clear();
        self.dirty = true;
        let bootstrap = json!({"event_scope": "all", "attach_session_ids": []});
        drop(self.connection.call("session.bootstrap", bootstrap));
        self.refresh_sessions();
        self.moving = None;
        self.undo_interrupted_moves();
        let connection = self.connection.clone();
        let messages = self.messages.clone();
        let is_remote = self.server.is_remote();
        tokio::spawn(async move {
            match choose_session(&connection, showing.as_deref(), is_remote).await {
                Ok(session_id) => attach(connection, messages, session_id, None).await,
                Err(error) => drop(messages.send(Message::OpenFailed(error.to_string()))),
            }
        });
    }

    /// End this client at the server, so that it doesn't wait for a reconnect.
    pub async fn close(self) {
        self.elsewhere.close();
        self.connection.close();
        // The close frame needs the tunnel, so keep that open for a moment.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Leave for another server. This one stays connected, for the list of all
    /// sessions and a quick way back.
    pub fn leave(mut self, receiver: mpsc::UnboundedReceiver<Message>) -> Elsewhere {
        self.close_views_from(0);
        self.elsewhere.left(Peer {
            opened: self.connected.then(|| Opened {
                server: self.server.clone(),
                link: self.link,
                connection: self.connection,
                session_id: String::new(),
                messages: self.messages,
                receiver,
            }),
            instance: self.instance,
            sessions: self.sessions,
            views: self.session_views,
            directories: self.directories,
            agents: self.agents,
            ..Peer::new(self.server)
        });
        self.elsewhere
    }

    // ── Time ────────────────────────────────────────────────────────────────

    pub fn next_deadline(&self) -> Instant {
        let mut deadline = self.next_poll;
        if self.agents.any_working() {
            deadline = deadline.min(self.next_animation);
        }
        if let Some((_, until)) = &self.message {
            deadline = deadline.min(*until);
        }
        if let Some(due) = self.hints_due {
            deadline = deadline.min(due);
        }
        if let Some((end, _)) = &self.uncovered {
            deadline = deadline.min(*end);
        }
        self.panes
            .values()
            .filter_map(Pane::next_deadline)
            .fold(deadline, Instant::min)
    }

    pub fn tick(&mut self) {
        let now = Instant::now();
        self.update_seen(now);
        if self
            .message
            .as_ref()
            .is_some_and(|(_, until)| *until <= now)
        {
            self.message = None;
            self.dirty = true;
        }
        if self.hints_due.is_some_and(|due| due <= now) {
            self.hints_due = None;
            self.shows_hints = true;
            self.dirty = true;
        }
        if self.agents.any_working() && self.next_animation <= now {
            self.next_animation = now + ANIMATION_INTERVAL;
            self.animation_frame = self.animation_frame.wrapping_add(1);
            self.dirty = true;
        }
        if !self.connected {
            self.next_poll = now + POLL_INTERVAL;
            return;
        }
        let mut requests = Vec::new();
        for (block_id, pane) in &mut self.panes {
            if pane.next_deadline().is_none_or(|deadline| deadline > now) {
                continue;
            }
            pane.end_overdue_update(now);
            if let Some(request) = pane.poll_sync(now) {
                requests.push((
                    pane.session_id.clone(),
                    block_id.clone(),
                    pane.generation,
                    request,
                ));
            }
            self.dirty = true;
        }
        for (session_id, block_id, generation, request) in requests {
            self.background(|connection| async move {
                let content = connection.snapshot(&session_id, &block_id).await.ok();
                Ok(Some(Message::Snapshot {
                    block_id,
                    generation,
                    request,
                    content,
                }))
            });
        }
        if self.next_poll <= now {
            self.next_poll = now + POLL_INTERVAL;
            // A shell's `cd` sends no event, so tab names need a poll.
            for view in &self.views {
                for window in &view.session.windows {
                    if let Some(block) = &window.focused_block_id {
                        self.inspect(&view.session.session_id, block);
                    }
                }
            }
            self.request_preview();
            if let Some(Overlay::Picker(picker)) = &self.overlay {
                match picker.kind {
                    PickerKind::Agents => self.refresh_picker(),
                    PickerKind::Sessions | PickerKind::Destinations => {
                        self.refresh_session_views();
                    }
                    PickerKind::AllSessions => {
                        self.refresh_session_views();
                        self.look_elsewhere();
                    }
                    _ => {}
                }
            }
            self.elsewhere.close_unused();
        }
    }

    // ── Input ───────────────────────────────────────────────────────────────

    pub fn handle_input(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(key),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Paste(text) => self.handle_paste(&text),
            Event::Resize(width, height) => {
                self.area = Rect::new(0, 0, width, height);
                self.outer.cell = cell_size();
                self.claim_all();
                self.arrange();
            }
            Event::FocusGained => {
                self.outer_focused = true;
                self.claim_all();
                self.arrange();
            }
            Event::FocusLost => {
                self.outer_focused = false;
                self.report_focus();
            }
            _ => {}
        }
    }

    fn claim_all(&mut self) {
        for view in &mut self.views {
            view.claim = true;
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if let Some(prompt) = &mut self.prompt {
            prompt.insert(text);
            self.dirty = true;
        } else if let Some(Overlay::Picker(picker)) = &mut self.overlay {
            picker.query.insert(text);
            picker.selected = 0;
            self.refresh_picker();
            self.request_preview();
            self.dirty = true;
        } else if self.overlay.is_none() && self.confirm.is_none() {
            self.paste(text);
        }
    }

    fn paste(&mut self, text: &str) {
        let Some((session_id, block_id)) = self.focused() else {
            return;
        };
        self.uncovered = None;
        self.leave_copy_mode(&block_id);
        self.block_event(&session_id, &block_id, "paste", json!({"text": text}));
    }

    fn leave_copy_mode(&mut self, block_id: &str) {
        if let Some(pane) = self.panes.get_mut(block_id)
            && pane.in_copy_mode()
        {
            pane.leave_copy_mode();
            self.dirty = true;
        }
    }

    fn handle_key(&mut self, event: KeyEvent) {
        if !self.connected {
            if keys::normalize(event) == (KeyCode::Char('c'), KeyModifiers::CONTROL) {
                self.exit = Some("[lost server]".to_string());
            }
            return;
        }
        if self.message_held <= Instant::now() && self.message.take().is_some() {
            self.dirty = true;
        }
        let merged = keys::merge(event);
        if let Some(confirm) = self.confirm.take() {
            self.dirty = true;
            if matches!(event.code, KeyCode::Char('y' | 'Y')) {
                self.confirmed(confirm.action);
            }
            return;
        }
        if self.prompt.is_some() {
            self.prompt_key(merged);
            return;
        }
        if self.overlay.is_some() {
            self.overlay_key(merged);
            return;
        }
        if self.end_prefix() {
            if let Some(action) = keys::lookup(merged, true) {
                self.perform(action);
            }
            return;
        }
        if keys::is_prefix(event) {
            self.prefix_pressed = true;
            self.hints_due = Some(Instant::now() + HINTS_DELAY);
            return;
        }
        if let Some(action) = keys::lookup(event, false) {
            self.perform(action);
            return;
        }
        if let Some(mode) = self.mode {
            if merged.code == KeyCode::Esc {
                self.end_mode();
            } else if let Some(action) = mode.lookup(merged) {
                self.perform(action);
            }
            return;
        }
        let Some((_, block_id)) = self.focused() else {
            return;
        };
        if self.panes.get(&block_id).is_some_and(Pane::in_copy_mode) {
            self.copy_mode_key(&block_id, merged);
            return;
        }
        self.send_key(event);
    }

    /// Stop waiting for the key after the prefix. Returns whether it was awaited.
    fn end_prefix(&mut self) -> bool {
        self.hints_due = None;
        if std::mem::take(&mut self.shows_hints) {
            self.dirty = true;
        }
        std::mem::take(&mut self.prefix_pressed)
    }

    fn end_mode(&mut self) {
        if self.mode.take().is_some() {
            self.dirty = true;
        }
    }

    /// Type a key. The server picks the focused block itself, in order with the
    /// layout changes before it, so a key typed right after a split reaches the
    /// new pane.
    fn send_key(&mut self, event: KeyEvent) {
        let Some(key) = keys::to_rex(event) else {
            return;
        };
        self.uncovered = None;
        let own = self.connection.client_id.clone();
        let Some(view) = self.views.last_mut() else {
            return;
        };
        let focused = view.session.focused_block();
        let taken_over = view.session.blocks().any(|block| {
            Some(block.block_id.as_str()) == focused
                && block.owner.as_deref().is_some_and(|owner| owner != &*own)
        });
        let session_id = view.session.session_id.clone();
        if taken_over {
            view.claim = true;
            self.arrange();
        }
        drop(
            self.connection
                .call("client.key", json!({"session_id": session_id, "key": key})),
        );
    }

    fn copy_mode_key(&mut self, block_id: &str, event: KeyEvent) {
        self.dirty = true;
        let Some(pane) = self.panes.get_mut(block_id) else {
            return;
        };
        match pane.copy_mode_key(event) {
            CopyOutcome::None => {}
            CopyOutcome::Copy(text) => self.copy(text),
            CopyOutcome::SearchPrompt { forward } => {
                let label = if forward {
                    "(search down) "
                } else {
                    "(search up) "
                };
                self.prompt = Some(Prompt::new(label, "", PromptPurpose::Search { forward }));
            }
            CopyOutcome::NotFound => self.notice("No match"),
        }
    }

    /// Copy like tmux with `set-clipboard on` and `copy-command wl-copy`, or
    /// `pbcopy` on a Mac.
    fn copy(&mut self, text: String) {
        write_terminal(&osc52(&text));
        let command = if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("pbcopy");
            // It reads the text in the encoding of the locale.
            command.env("LC_ALL", "en_US.UTF-8");
            Some(command)
        } else {
            std::env::var_os("WAYLAND_DISPLAY").map(|_| std::process::Command::new("wl-copy"))
        };
        if let Some(mut command) = command {
            let child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            // Without the command, the escape sequence above still did the job.
            if let Ok(mut child) = child {
                let text = text.clone();
                std::thread::spawn(move || {
                    if let Some(mut input) = child.stdin.take() {
                        let _ = input.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                });
            }
        }
        self.copied = text;
    }

    fn prompt_key(&mut self, event: KeyEvent) {
        self.dirty = true;
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        match prompt.key(event) {
            PromptOutcome::Editing => return,
            PromptOutcome::Cancelled => {
                self.prompt = None;
                return;
            }
            PromptOutcome::Submitted => {}
        }
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        let text: String = prompt.text.iter().collect();
        match prompt.purpose {
            PromptPurpose::RenameWindow {
                session_id,
                window_id,
            } => {
                self.fire(
                    "session.set_window_label",
                    json!({
                        "session_id": session_id, "window_id": window_id, "label": text,
                    }),
                );
            }
            PromptPurpose::RenameSession { session_id } => {
                self.fire(
                    "session.set_label",
                    json!({"session_id": session_id, "label": text}),
                );
            }
            PromptPurpose::RenameAgent { block_id } => self.rename_agent(&block_id, text),
            PromptPurpose::Search { forward } => {
                let Some((_, block_id)) = self.focused() else {
                    return;
                };
                let Some(pane) = self.panes.get_mut(&block_id) else {
                    return;
                };
                if !text.is_empty() && !pane.start_search(&text, forward) {
                    self.notice("No match");
                }
            }
        }
    }

    fn overlay_key(&mut self, event: KeyEvent) {
        self.dirty = true;
        let (code, modifiers) = keys::normalize(event);
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let shortcut = keys::lookup(event, false);
        if matches!(&self.overlay, Some(Overlay::Picker(picker)) if picker.kind == PickerKind::Agents)
            && let Some(action) = picker_action(code, modifiers)
        {
            self.picked_agent_action(action);
            return;
        }
        let toggles_picker = shortcut == Some(Action::AgentPicker);
        let area = self.area;
        let Some(overlay) = &mut self.overlay else {
            return;
        };
        match overlay {
            Overlay::Help(help) if help.typing => help.type_key(event),
            Overlay::Help(help) => {
                let (page, last) = ui::help_scroll(help, area);
                let help_page = page / 2;
                let scroll = &mut help.scroll;
                *scroll = match code {
                    KeyCode::Char('j') | KeyCode::Down => *scroll + 1,
                    KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
                    KeyCode::Char(' ' | 'd' | 'f') | KeyCode::PageDown => *scroll + help_page,
                    KeyCode::Char('u' | 'b') | KeyCode::PageUp => scroll.saturating_sub(help_page),
                    KeyCode::Char('g') => 0,
                    KeyCode::Char('G') => last,
                    KeyCode::Char('/') => {
                        help.typing = true;
                        return;
                    }
                    KeyCode::Esc if !help.query.text.is_empty() => {
                        *help = Help::new();
                        return;
                    }
                    KeyCode::Char('q') | KeyCode::Esc => {
                        self.overlay = None;
                        return;
                    }
                    _ => *scroll,
                }
                .min(last);
            }
            Overlay::SessionMenu(menu) => {
                let count = SESSION_MENU.len();
                match code {
                    KeyCode::Down | KeyCode::Char('j') => {
                        menu.selected = (menu.selected + 1) % count;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        menu.selected = (menu.selected + count - 1) % count;
                    }
                    KeyCode::Enter => {
                        let selected = menu.selected;
                        self.choose_session_action(selected);
                    }
                    KeyCode::Esc | KeyCode::Char('q') => self.overlay = None,
                    KeyCode::Char('c') if control => self.overlay = None,
                    KeyCode::Char(letter) => {
                        let letter = letter.to_ascii_uppercase();
                        if let Some(index) = SESSION_MENU.iter().position(|row| row.1 == letter) {
                            self.choose_session_action(index);
                        }
                    }
                    _ => {}
                }
                return;
            }
            Overlay::AgentMenu(menu) => {
                let count = menu.rows.len();
                match code {
                    KeyCode::Down => menu.selected = (menu.selected + 1) % count,
                    KeyCode::Up => menu.selected = (menu.selected + count - 1) % count,
                    KeyCode::Char('n') if control => menu.selected = (menu.selected + 1) % count,
                    KeyCode::Char('p') if control => {
                        menu.selected = (menu.selected + count - 1) % count;
                    }
                    KeyCode::Enter => {
                        let selected = menu.selected;
                        self.choose_agent_action(selected);
                    }
                    KeyCode::Esc | KeyCode::Char('q') => self.overlay = None,
                    KeyCode::Char('c') if control => self.overlay = None,
                    KeyCode::Char(letter) => {
                        let letter = letter.to_ascii_lowercase();
                        if let Some(index) = menu.rows.iter().position(|row| row.1 == letter) {
                            self.choose_agent_action(index);
                        }
                    }
                    _ => {}
                }
                return;
            }
            Overlay::LaunchMenu(menu) => match code {
                KeyCode::Down | KeyCode::Char('j') => menu.selected += 1,
                KeyCode::Char('n') if control => menu.selected += 1,
                KeyCode::Up | KeyCode::Char('k') => menu.selected += LAUNCHABLE.len() - 1,
                KeyCode::Char('p') if control => menu.selected += LAUNCHABLE.len() - 1,
                KeyCode::Char(digit @ '1'..='9') => {
                    self.launch_agent(digit as usize - '1' as usize);
                    return;
                }
                KeyCode::Enter => {
                    let selected = menu.selected;
                    self.launch_agent(selected);
                    return;
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.overlay = None;
                    return;
                }
                KeyCode::Char('c') if control => {
                    self.overlay = None;
                    return;
                }
                _ => {}
            },
            Overlay::Picker(picker) => {
                picker.untouched = false;
                match code {
                    _ if toggles_picker => {
                        self.overlay = None;
                        return;
                    }
                    KeyCode::Esc => {
                        self.overlay = None;
                        return;
                    }
                    KeyCode::Char('c' | 'g') if control => {
                        self.overlay = None;
                        return;
                    }
                    _ if picker.kind == PickerKind::Agents
                        && shortcut == Some(Action::AgentLauncher) =>
                    {
                        self.overlay = None;
                        self.perform(Action::AgentLauncher);
                        return;
                    }
                    KeyCode::Down => picker.step(1),
                    KeyCode::Up => picker.step(-1),
                    KeyCode::Char('n' | 'j') if control => picker.step(1),
                    KeyCode::Char('p' | 'k') if control => picker.step(-1),
                    KeyCode::Char('x') if control => {
                        self.kill_picked();
                        return;
                    }
                    KeyCode::Char('r') if control => {
                        self.kill_matched();
                        return;
                    }
                    KeyCode::Enter => {
                        self.open_picked();
                        return;
                    }
                    _ => {
                        let before = picker.query.text.len();
                        picker.query.key(event);
                        if picker.query.text.len() != before {
                            picker.selected = 0;
                        }
                    }
                }
                self.refresh_picker();
                self.request_preview();
            }
        }
        if let Some(Overlay::LaunchMenu(menu)) = &mut self.overlay {
            menu.selected %= LAUNCHABLE.len();
        }
    }

    // ── Mouse ───────────────────────────────────────────────────────────────

    fn pane_at(&self, position: Position) -> Option<(String, Rect)> {
        let layers = self.top()?.placed.iter().rev();
        for layer in layers {
            let pane = layer.panes.iter().find(|(_, area)| area.contains(position));
            if let Some(pane) = pane {
                return Some(pane.clone());
            }
            if layer.frame.is_some_and(|frame| frame.contains(position)) {
                return None;
            }
        }
        None
    }

    fn handle_mouse(&mut self, event: MouseEvent) {
        let position = Position::new(event.column, event.row);
        if self.prompt.is_some() || self.confirm.is_some() || !self.connected {
            return;
        }
        if self.overlay.is_some() {
            self.overlay_mouse(event, position);
            return;
        }
        if self.shows_hints {
            // They cover panes, which a click must not reach.
            if matches!(event.kind, MouseEventKind::Down(_)) {
                self.end_prefix();
            }
            return;
        }
        if self.drag.is_none() && matches!(self.hit_at(position), Some(Hit::Mode)) {
            // This line covers a pane too.
            if matches!(event.kind, MouseEventKind::Down(_)) {
                self.end_mode();
            }
            return;
        }
        match event.kind {
            MouseEventKind::Down(button) => self.mouse_down(event, button, position),
            MouseEventKind::Drag(_) => self.mouse_drag(event),
            MouseEventKind::Up(_) => self.mouse_up(event),
            MouseEventKind::ScrollUp => self.mouse_wheel(event, position, WHEEL_LINES),
            MouseEventKind::ScrollDown => self.mouse_wheel(event, position, -WHEEL_LINES),
            MouseEventKind::Moved => {
                if let Some((block_id, area)) = self.pane_at(position) {
                    self.forward_mouse(event, &block_id, area, TermMode::MOUSE_MOTION);
                }
            }
            _ => {}
        }
    }

    fn hit_at(&self, position: Position) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|(area, _)| area.contains(position))
            .map(|(_, hit)| hit.clone())
    }

    fn overlay_mouse(&mut self, event: MouseEvent, position: Position) {
        let hovered = match self.hit_at(position) {
            Some(Hit::Row(row)) => Some(row),
            _ => None,
        };
        let row = hovered.filter(|_| event.kind == MouseEventKind::Down(MouseButton::Left));
        let step = match event.kind {
            MouseEventKind::ScrollDown => 1,
            MouseEventKind::ScrollUp => -1,
            _ => 0,
        };
        self.dirty = true;
        if row.is_none() && event.kind == MouseEventKind::Down(MouseButton::Left) {
            // A click beside a list closes it.
            let outside = match &self.overlay {
                Some(Overlay::LaunchMenu(_) | Overlay::SessionMenu(_) | Overlay::AgentMenu(_)) => {
                    true
                }
                Some(Overlay::Picker(picker)) => {
                    let (frame, ..) = ui::picker_areas(picker.kind, self.area);
                    !frame.contains(position)
                }
                _ => false,
            };
            if outside {
                self.overlay = None;
                return;
            }
        }
        match &mut self.overlay {
            Some(Overlay::SessionMenu(menu)) => {
                if let Some(row) = row {
                    self.choose_session_action(row);
                } else if let Some(row) = hovered {
                    menu.selected = row;
                }
            }
            Some(Overlay::AgentMenu(menu)) => {
                if let Some(row) = row {
                    self.choose_agent_action(row);
                } else if let Some(row) = hovered {
                    menu.selected = row;
                }
            }
            Some(Overlay::LaunchMenu(menu)) => {
                if let Some(row) = row {
                    self.launch_agent(row);
                } else if let Some(row) = hovered {
                    menu.selected = row;
                }
            }
            Some(Overlay::Picker(picker)) => {
                picker.untouched &= row.is_none() && step == 0;
                if let Some(row) = row {
                    // The first click selects and previews, the second opens.
                    if picker.selected == row {
                        self.open_picked();
                        return;
                    }
                    picker.selected = row;
                }
                picker.step(step);
                self.request_preview();
            }
            Some(Overlay::Help(help)) => {
                let (_, last) = ui::help_scroll(help, self.area);
                help.scroll = help.scroll.saturating_add_signed(step * 3).min(last);
            }
            None => {}
        }
    }

    fn mouse_down(&mut self, event: MouseEvent, button: MouseButton, position: Position) {
        self.drag = None;
        if button == MouseButton::Left {
            match self.hit_at(position) {
                Some(Hit::Window(window_id)) => return self.focus_window(&window_id),
                Some(Hit::Session) => return self.perform(Action::ChooseSession),
                Some(Hit::MoreWindows) => return self.perform(Action::ChooseWindow),
                Some(Hit::Server) => return self.perform(Action::ChooseServer),
                Some(Hit::AgentLauncher) => return self.perform(Action::AgentLauncher),
                Some(Hit::AgentPicker) => return self.perform(Action::AgentPicker),
                Some(Hit::Detach) => return self.perform(Action::Detach),
                _ => {}
            }
        }
        if button == MouseButton::Right && matches!(self.hit_at(position), Some(Hit::Session)) {
            self.overlay = Some(Overlay::SessionMenu(SessionMenu {
                selected: 0,
                column: position.x,
            }));
            self.dirty = true;
            return;
        }
        let Some((block_id, area)) = self.pane_at(position) else {
            let borders = self.top().into_iter().flat_map(|view| &view.placed);
            let border = borders
                .flat_map(|layer| &layer.borders)
                .find(|b| b.line.contains(position));
            self.drag = border.cloned().map(Drag::Border);
            return;
        };
        if let Some((session_id, focused)) = self.focused()
            && focused != block_id
        {
            self.fire(
                "session.focus_block",
                json!({"session_id": session_id, "block_id": block_id}),
            );
        }
        if self.forward_mouse(event, &block_id, area, TermMode::MOUSE_MODE) {
            self.drag = Some(Drag::Forward { block_id, area });
        } else if button == MouseButton::Left {
            if let Some(pane) = self.panes.get_mut(&block_id) {
                pane.term.selection = None;
                self.dirty = true;
            }
            let from = (position.x - area.x, position.y - area.y);
            self.drag = Some(Drag::Select {
                block_id,
                area,
                from,
                moved: false,
            });
        }
    }

    fn mouse_drag(&mut self, event: MouseEvent) {
        match self.drag.take() {
            None => {}
            Some(Drag::Border(border)) => {
                let vertical = border.direction == "vertical";
                let position = i32::from(if vertical { event.row } else { event.column });
                self.move_border(&border, position);
                self.drag = Some(Drag::Border(border));
            }
            Some(Drag::Forward { block_id, area }) => {
                let modes = TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION;
                self.forward_mouse(event, &block_id, area, modes);
                self.drag = Some(Drag::Forward { block_id, area });
            }
            Some(Drag::Select {
                block_id,
                area,
                from,
                moved,
            }) => {
                let to = relative(event, area);
                let started = moved || to != from;
                if started && let Some(pane) = self.panes.get_mut(&block_id) {
                    // Past the top or bottom edge, scroll to reach more text.
                    if event.row < area.y {
                        pane.wheel(1);
                    } else if event.row >= area.bottom() && pane.in_copy_mode() {
                        pane.wheel(-1);
                    }
                    pane.mouse_select(from, to);
                    self.dirty = true;
                }
                self.drag = Some(Drag::Select {
                    block_id,
                    area,
                    from,
                    moved: started,
                });
            }
        }
    }

    fn mouse_up(&mut self, event: MouseEvent) {
        match self.drag.take() {
            Some(Drag::Forward { block_id, area }) => {
                self.forward_mouse(event, &block_id, area, TermMode::MOUSE_MODE);
            }
            Some(Drag::Select {
                block_id,
                moved: true,
                ..
            }) => {
                self.dirty = true;
                let text = self.panes.get_mut(&block_id).and_then(Pane::take_selection);
                if let Some(text) = text {
                    self.copy(text);
                }
            }
            _ => {}
        }
    }

    fn mouse_wheel(&mut self, event: MouseEvent, position: Position, lines: i32) {
        let Some((block_id, area)) = self.pane_at(position) else {
            return;
        };
        if self.forward_mouse(event, &block_id, area, TermMode::MOUSE_MODE) {
            return;
        }
        let Some(pane) = self.panes.get_mut(&block_id) else {
            return;
        };
        let mode = *pane.term.mode();
        if mode.contains(TermMode::ALT_SCREEN) && !pane.in_copy_mode() {
            // Full-screen programs without mouse support scroll by arrow keys.
            let arrow = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            let session_id = pane.session_id.clone();
            self.write(&session_id, &block_id, &arrow.repeat(3));
            return;
        }
        pane.wheel(lines);
        self.dirty = true;
    }

    /// Pass a mouse event on if the program asked for one of `modes`.
    fn forward_mouse(
        &self,
        event: MouseEvent,
        block_id: &str,
        area: Rect,
        modes: TermMode,
    ) -> bool {
        let Some(pane) = self.panes.get(block_id) else {
            return false;
        };
        let mode = *pane.term.mode();
        if pane.in_copy_mode() || !mode.intersects(modes) {
            return false;
        }
        let (column, row) = relative(event, area);
        if let Some(report) =
            keys::encode_mouse(event, column, row, mode.contains(TermMode::SGR_MOUSE))
        {
            self.write(&pane.session_id, block_id, &report);
        }
        true
    }

    fn write(&self, session_id: &str, block_id: &str, data: &str) {
        drop(
            self.connection
                .terminal_call(session_id, block_id, "write", json!({"data": data})),
        );
    }

    // ── Actions ─────────────────────────────────────────────────────────────

    fn perform(&mut self, action: Action) {
        if self.mode.is_some_and(|mode| !mode.has(action)) {
            self.end_mode();
        }
        let Some(view) = self.top() else { return };
        let session_id = view.session.session_id.clone();
        let label = view.session.label.clone();
        let focused = view.session.focused_block().map(str::to_string);
        let window = view.session.active_window().cloned();
        let index = view.session.active_index();
        // In a repository's agent session these would affect every agent, and the
        // session is found by its name.
        let action = match action {
            Action::KillSession if agents::is_managed(&label) => {
                // Only the agent, as its window can hold other panes too.
                let (Some(focused), Some(window)) = (focused, window) else {
                    return;
                };
                let agent = self.agents.by_block.get(&focused);
                let name = match agent {
                    Some(agent) => self.profile(&focused, agent).name,
                    None => self.window_name(&window),
                };
                let what = if agent.is_some() { "agent" } else { "pane" };
                let action = ConfirmAction::Pane {
                    session_id,
                    block_id: focused,
                };
                self.ask(&format!("kill-{what} {name}? (y/n) "), action);
                return;
            }
            Action::RenameSession if agents::is_managed(&label) => Action::RenameWindow,
            action => action,
        };
        match action {
            Action::SendPrefix => {
                self.send_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
            }
            Action::ReloadConfig => self.background(|connection| async move {
                let reply = connection.call("server.config_reload", json!({})).await?;
                let problems = reply["diagnostics"].as_array().map_or(0, Vec::len);
                Ok(Some(Message::Notice(match problems {
                    0 => "Configuration reloaded".to_string(),
                    count => format!(
                        "Configuration reloaded with {count} problems: run `rex config check`"
                    ),
                })))
            }),
            Action::Toggle(mode) => {
                self.mode = (self.mode != Some(mode)).then_some(mode);
                self.dirty = true;
            }
            Action::Help => {
                self.overlay = Some(Overlay::Help(Help::new()));
                self.dirty = true;
            }
            Action::Split { horizontal, full } => {
                let (Some(window), Some(focused)) = (window, focused) else {
                    return;
                };
                let root = window.tiled().and_then(|node| node.split.as_ref());
                let anchor = match root {
                    Some(split) if full => split.split_id.clone(),
                    _ => focused.clone(),
                };
                let direction = if horizontal { "horizontal" } else { "vertical" };
                self.background(|connection| async move {
                    let directory = working_directory(&connection, &session_id, &focused).await;
                    connection.call("session.new_split", json!({
                        "session_id": session_id, "anchor_id": anchor, "direction": direction,
                        "side": "after", "focus": true, "layout": shell_layout(None, directory),
                    })).await?;
                    Ok(None)
                });
            }
            Action::SplitBestFit => {
                let (Some(window), Some(focused)) = (window, focused) else {
                    return;
                };
                let cell = self.outer.cell;
                let horizontal = window.splits_side_by_side(&focused, view.content, cell);
                self.perform(Action::Split {
                    horizontal,
                    full: false,
                });
            }
            Action::KillPane => {
                let Some(focused) = focused else { return };
                self.close_block(&session_id, &focused);
            }
            Action::KillOtherPanes => {
                let Some(window) = window else { return };
                let block_ids: Vec<String> = window
                    .blocks()
                    .map(|block| block.block_id.clone())
                    .filter(|block| Some(block) != focused.as_ref())
                    .collect();
                if !block_ids.is_empty() {
                    let action = ConfirmAction::OtherPanes {
                        session_id,
                        block_ids,
                    };
                    self.ask("kill all other panes? (y/n) ", action);
                }
            }
            Action::ZoomPane => self.fire("session.zoom_block", json!({"session_id": session_id})),
            Action::LastPane => {
                let last = window.and_then(|window| view.last_blocks.get(&window.window_id));
                if let Some(last) = last {
                    self.fire(
                        "session.focus_block",
                        json!({"session_id": session_id, "block_id": last}),
                    );
                }
            }
            Action::SwapPane { next } => {
                let (Some(window), Some(focused)) = (window, focused) else {
                    return;
                };
                let blocks: Vec<&str> = window
                    .blocks()
                    .map(|block| block.block_id.as_str())
                    .collect();
                let Some(at) = blocks.iter().position(|block| *block == focused) else {
                    return;
                };
                let step = if next { 1 } else { blocks.len() - 1 };
                let other = blocks[(at + step) % blocks.len()];
                if other != focused {
                    self.fire(
                        "session.swap_blocks",
                        json!({
                            "session_id": session_id, "block_id": focused, "other_block_id": other,
                        }),
                    );
                }
            }
            Action::Focus(direction) => self.fire(
                "session.focus_direction",
                json!({
                    "session_id": session_id, "direction": direction.name(), "wrap": true,
                }),
            ),
            Action::Resize(direction) => self.resize_pane(direction),
            Action::RenameWindow => {
                let Some(window) = window else { return };
                let name = self.window_name(&window);
                let purpose = PromptPurpose::RenameWindow {
                    session_id,
                    window_id: window.window_id,
                };
                self.prompt = Some(Prompt::new("(rename-window) ", &name, purpose));
                self.dirty = true;
            }
            Action::RenameSession => {
                let purpose = PromptPurpose::RenameSession { session_id };
                self.prompt = Some(Prompt::new("(rename-session) ", &label, purpose));
                self.dirty = true;
            }
            Action::NewWindow => self.new_window(None, None),
            Action::Nvim => {
                self.new_window(Some("nvim"), Some(vec!["nvim".into(), ".".into()]));
            }
            Action::KillWindow => {
                let Some(window) = window else { return };
                let question = format!("kill-window {}? (y/n) ", self.window_name(&window));
                let window_id = window.window_id;
                self.ask(
                    &question,
                    ConfirmAction::Window {
                        session_id,
                        window_id,
                    },
                );
            }
            Action::SelectWindow(number) => match view.session.windows.get(number) {
                Some(window) => {
                    let window_id = window.window_id.clone();
                    self.focus_window(&window_id);
                }
                None => self.notice(format!("can't find window: {number}")),
            },
            Action::StepWindow(step) => {
                let count = view.session.windows.len() as i32;
                let Some(index) = index else { return };
                let target = (index as i32 + step).rem_euclid(count) as usize;
                let window_id = view.session.windows[target].window_id.clone();
                self.focus_window(&window_id);
            }
            Action::LastWindow => {
                if let Some(window_id) = view.last_window.clone() {
                    self.focus_window(&window_id);
                }
            }
            Action::SwapWindow(step) => {
                let (Some(index), Some(window)) = (index, window) else {
                    return;
                };
                let windows = &view.session.windows;
                // `move_window` names the window to go in front of.
                let before = match step {
                    -1 if index > 0 => Some(windows[index - 1].window_id.clone()),
                    1 if index + 1 < windows.len() => windows
                        .get(index + 2)
                        .map(|window| window.window_id.clone()),
                    _ => return,
                };
                self.fire(
                    "session.move_window",
                    json!({
                        "session_id": session_id, "window_id": window.window_id,
                        "before_window_id": before,
                    }),
                );
            }
            Action::NewSession => self.create_session(None, None, None, None),
            Action::KillSession => {
                let question = format!("kill-session {label}? (y/n) ");
                let server = None;
                self.ask(&question, ConfirmAction::Session { session_id, server });
            }
            Action::StepSession(step) => {
                let count = self.sessions.len() as i32;
                let at = self.sessions.iter().position(|(id, _)| *id == session_id);
                if let Some(at) = at.filter(|_| count > 1) {
                    let target = (at as i32 + step).rem_euclid(count) as usize;
                    self.open(self.sessions[target].0.clone(), None);
                }
            }
            Action::ChooseSession => self.open_picker(PickerKind::Sessions),
            Action::ChooseWindow => self.open_picker(PickerKind::Windows),
            Action::ChooseServer => {
                self.open_picker(PickerKind::Servers);
                self.refresh_hosts();
            }
            Action::ChooseAnySession => {
                // Try those again that could not be reached.
                for peer in &mut self.elsewhere.peers {
                    peer.problem = None;
                }
                self.background(|connection| async move {
                    Ok(Some(Message::Instance(
                        elsewhere::instance(&connection).await?,
                    )))
                });
                self.look_elsewhere();
                self.refresh_hosts();
                self.open_picker(PickerKind::AllSessions);
            }
            Action::Detach => {
                if self.views.len() > 1 {
                    self.close_popup();
                } else {
                    self.exit = Some(format!("[detached (from session {label})]"));
                }
            }
            Action::UndoClose => self.fire("client.undo_close", json!({})),
            Action::CopyMode | Action::CopyModePageUp => {
                let Some(pane) = focused.and_then(|block| self.panes.get_mut(&block)) else {
                    return;
                };
                pane.enter_copy_mode();
                if action == Action::CopyModePageUp {
                    pane.copy_mode_key(KeyEvent::from(KeyCode::PageUp));
                }
                self.dirty = true;
            }
            Action::Paste => {
                let text = self.copied.clone();
                if !text.is_empty() {
                    self.paste(&text);
                }
            }
            Action::FileManager => {
                let Some(focused) = focused else { return };
                if self.server.is_remote() {
                    self.notice("The file manager can't show a directory on another machine");
                    return;
                }
                self.background(|connection| async move {
                    let directory = working_directory(&connection, &session_id, &focused).await;
                    std::process::Command::new(OPENER)
                        .arg(directory.unwrap_or_else(|| ".".to_string()))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|error| anyhow!("{OPENER}: {error}"))?;
                    Ok(None)
                });
            }
            Action::HunkDiff => self.float(0.98, vec!["hunk".into(), "diff".into()]),
            Action::FindFiles => {
                self.float(0.95, vec!["bash".into(), "-lc".into(), FIND_FILES.into()]);
            }
            Action::PiPopup => {
                if self.popup_is_open() {
                    return;
                }
                // It can have been moved out of its session.
                let moved = self.agents.by_block.iter().find(|(block_id, agent)| {
                    let profile = self.profile(block_id, agent);
                    profile.name == PI_NAME && !profile.at_home
                });
                if let Some(block_id) = moved.map(|(block_id, _)| block_id.clone()) {
                    self.go_to_agent(&block_id);
                    return;
                }
                let existing = self.sessions.iter().find(|(_, label)| label == PI_SESSION);
                match existing {
                    Some((session, _)) => self.open(session.clone(), Some(PI_POPUP)),
                    None => {
                        let chosen = std::env::var("REX_TUI_PI_DIR").ok();
                        let directory = pi_directory(chosen.as_deref(), &self.link.home);
                        let command = ["sh", "-c", PI_COMMAND, &directory];
                        self.create_session(
                            Some(PI_SESSION.to_string()),
                            Some(command.map(String::from).to_vec()),
                            None,
                            Some(PI_POPUP),
                        );
                    }
                }
            }
            Action::AgentPicker => self.open_picker(PickerKind::Agents),
            Action::AgentSwitch => self.switch_agent(),
            Action::AgentMenu | Action::SendAgentHome => {
                let agent = focused.filter(|block| self.agents.by_block.contains_key(block));
                let Some(block_id) = agent else {
                    self.notice("No agent in this pane");
                    return;
                };
                if action == Action::AgentMenu {
                    self.open_agent_menu(block_id);
                } else {
                    self.agent_action(&block_id, AgentAction::SendHome);
                }
            }
            Action::AgentLauncher => {
                if !self.popup_is_open() {
                    self.overlay = Some(Overlay::LaunchMenu(LaunchMenu { selected: 0 }));
                    self.dirty = true;
                }
            }
        }
    }

    fn popup_is_open(&mut self) -> bool {
        let open = self.views.len() > 1;
        if open {
            self.notice("Agent popup already open");
        }
        open
    }

    fn focus_window(&self, window_id: &str) {
        let Some(view) = self.top() else { return };
        let request = json!({"session_id": view.session.session_id, "window_id": window_id});
        self.fire("session.focus_window", request);
    }

    fn close_block(&self, session_id: &str, block_id: &str) {
        self.fire(
            "block.close",
            json!({
                "session_id": session_id, "block_id": block_id, "undoable": true,
            }),
        );
    }

    fn new_window(&self, label: Option<&str>, command: Option<Vec<String>>) {
        let Some((session_id, block_id)) = self.focused() else {
            return;
        };
        let label = label.map(str::to_string);
        self.background(|connection| async move {
            let directory = working_directory(&connection, &session_id, &block_id).await;
            let mut request = json!({
                "session_id": session_id, "layout": shell_layout(command, directory),
            });
            if let Some(label) = label {
                request["window_label"] = label.into();
            }
            connection.call("session.new_window", request).await?;
            Ok(None)
        });
    }

    /// Run a command in a floating layer, the way `display-popup -E` does.
    fn float(&self, size: f64, command: Vec<String>) {
        let Some((session_id, block_id)) = self.focused() else {
            return;
        };
        let margin = (1.0 - size) / 2.0;
        self.background(|connection| async move {
            let directory = working_directory(&connection, &session_id, &block_id).await;
            connection
                .call(
                    "session.new_layer",
                    json!({
                        "session_id": session_id, "bounds": [margin, margin, size, size],
                        "layout": shell_layout(Some(command), directory), "focus": true,
                    }),
                )
                .await?;
            Ok(None)
        });
    }

    fn resize_pane(&self, direction: Direction) {
        let Some(view) = self.top() else { return };
        let Some(focused) = view.session.focused_block() else {
            return;
        };
        let (axis, step) = match direction {
            Direction::Left => ("horizontal", -RESIZE_STEP),
            Direction::Right => ("horizontal", RESIZE_STEP),
            Direction::Up => ("vertical", -RESIZE_STEP),
            Direction::Down => ("vertical", RESIZE_STEP),
        };
        let layout = view
            .session
            .active_window()
            .and_then(|window| window.layout_of(focused));
        let Some(split) = layout.and_then(|layout| layout.resize_target(focused, axis)) else {
            return;
        };
        let borders = view.placed.iter().flat_map(|layer| &layer.borders);
        if let Some(border) = borders.into_iter().find(|border| border.split_id == split) {
            self.move_border(border, border.position() + step);
        }
    }

    fn move_border(&self, border: &Border, position: i32) {
        let (Some(view), Some(ratio)) = (self.top(), border.ratio_at(position)) else {
            return;
        };
        self.fire(
            "session.resize_pane",
            json!({
                "session_id": view.session.session_id, "direction": border.direction,
                "before_block_id": border.before_block, "after_block_id": border.after_block,
                "ratio": ratio,
            }),
        );
    }

    fn ask(&mut self, question: &str, action: ConfirmAction) {
        self.confirm = Some(Confirm {
            question: question.to_string(),
            action,
        });
        self.dirty = true;
    }

    fn confirmed(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::OtherPanes {
                session_id,
                block_ids,
            } => {
                for block_id in block_ids {
                    self.close_block(&session_id, &block_id);
                }
            }
            ConfirmAction::Pane {
                session_id,
                block_id,
            } => self.close_block(&session_id, &block_id),
            ConfirmAction::Window {
                session_id,
                window_id,
            } => {
                self.fire(
                    "session.close_window",
                    json!({
                        "session_id": session_id, "window_id": window_id, "undoable": true,
                    }),
                );
            }
            ConfirmAction::Session { session_id, server } => match server {
                None => self.destroy_session(&session_id),
                Some(server) => {
                    let request = json!({"session_id": session_id});
                    let Some(connection) = self.connection_to(&server) else {
                        return;
                    };
                    self.background_on(connection, |connection| async move {
                        connection.call("session.destroy", request).await?;
                        Ok(None)
                    });
                }
            },
            ConfirmAction::Agents { targets } => {
                for (session_id, block_id) in targets {
                    // An agent may have started working since the question.
                    if !self.agent_is_busy(&block_id) {
                        self.close_block(&session_id, &block_id);
                    }
                }
            }
        }
    }

    fn destroy_session(&self, session_id: &str) {
        self.fire(
            "session.destroy",
            json!({"session_id": session_id, "undoable": true}),
        );
    }

    fn session_is_protected(&self, session_id: &str) -> bool {
        let mut agents = self.agents.by_block.values();
        agents.any(|agent| agent.session_id == session_id && is_busy(agent.state))
    }

    fn agent_is_busy(&self, block_id: &str) -> bool {
        let agent = self.agents.by_block.get(block_id);
        agent.is_some_and(|agent| is_busy(agent.state))
    }

    /// Whether ending a session ends several agents, or one among other programs.
    fn has_agents(&self, session_id: &str) -> bool {
        let view = self.session_view(session_id);
        match agents::is_managed(self.label_of(session_id)) {
            true => view.is_some_and(|view| view.windows.len() > 1),
            false => self.holds_agents(session_id),
        }
    }

    fn label_of(&self, session_id: &str) -> &str {
        let session = self.sessions.iter().find(|(id, _)| id == session_id);
        session.map_or("", |(_, label)| label)
    }

    // ── Agents and pickers ──────────────────────────────────────────────────

    fn choose_session_action(&mut self, index: usize) {
        self.overlay = None;
        self.dirty = true;
        if let Some((_, _, action)) = SESSION_MENU.get(index) {
            self.perform(*action);
        }
    }

    fn launch_agent(&mut self, index: usize) {
        let Some(tool) = LAUNCHABLE.get(index) else {
            return;
        };
        self.overlay = None;
        let from = self.focused();
        let home = self.link.home.clone();
        let messages = self.messages.clone();
        let away = self.agents_away();
        self.background(|connection| async move {
            let place = match &from {
                Some((session, block)) => place_of(&connection, session, block, &home).await,
                None => None,
            };
            let place = place.unwrap_or_else(|| Place::at(&home));
            let session_id = start_agent(&connection, tool, &place, &away, &home).await?;
            attach(connection, messages, session_id, Some(AGENT_POPUP)).await;
            Ok(None)
        });
    }

    /// Show an agent in the popup.
    fn open_agent(&self, session_id: String, block_id: String) {
        let request = json!({"session_id": session_id, "block_id": block_id});
        let is_open = self
            .top()
            .is_some_and(|view| view.session.session_id == session_id);
        if is_open {
            self.fire("session.focus_block", request);
            return;
        }
        let messages = self.messages.clone();
        self.background(|connection| async move {
            connection.call("session.focus_block", request).await?;
            attach(connection, messages, session_id, Some(AGENT_POPUP)).await;
            Ok(None)
        });
    }

    fn open_picker(&mut self, kind: PickerKind) {
        self.overlay = Some(Overlay::Picker(Box::new(Picker::new(kind))));
        self.refresh_picker();
        if let Some(Overlay::Picker(picker)) = &mut self.overlay
            && kind != PickerKind::Agents
        {
            let view = self.views.last().map(|view| &view.session);
            let current = picker.rows.iter().position(|row| {
                view.is_some_and(|view| {
                    row.session_id == view.session_id
                        && (row.window_id.is_none() || row.window_id == view.active_window_id)
                })
            });
            if kind != PickerKind::AllSessions {
                picker.selected = current.unwrap_or(0);
            }
        }
        if matches!(
            kind,
            PickerKind::Sessions | PickerKind::AllSessions | PickerKind::Destinations
        ) {
            self.refresh_session_views();
        }
        self.request_preview();
        self.dirty = true;
    }

    fn refresh_picker(&mut self) {
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        let rows = match picker.kind {
            PickerKind::Agents => self.agent_rows(),
            PickerKind::Destinations => self.destination_rows(picker.moving.as_deref()),
            PickerKind::Sessions => self.session_rows(),
            PickerKind::AllSessions => self.all_session_rows(),
            PickerKind::Windows => self.window_rows(),
            PickerKind::Servers => self.server_rows(&picker.query.text),
        };
        let notes = match picker.kind {
            PickerKind::AllSessions => self.missing_servers(),
            _ => Vec::new(),
        };
        let mut previews_another = false;
        if let Some(Overlay::Picker(picker)) = &mut self.overlay {
            let block_of = |picker: &Picker| picker.current().and_then(|row| row.block_id.clone());
            let before = block_of(picker);
            picker.set_rows(rows);
            picker.notes = notes;
            if picker.kind == PickerKind::AllSessions && picker.untouched {
                // The current session is first, and the one before it second.
                // Once there is a second row, keep to it.
                picker.selected = usize::from(picker.rows.len() > 1);
                picker.untouched = picker.selected == 0;
            }
            previews_another = block_of(picker) != before;
            self.dirty = true;
        }
        if previews_another {
            self.request_preview();
        }
    }

    fn agent_rows(&self) -> Vec<PickerRow> {
        let mut agents: Vec<_> = self.agents.by_block.iter().collect();
        agents.sort_by_key(|(block, agent)| (agent.state.rank(), agent.changed.elapsed(), *block));
        let agents: Vec<_> = agents
            .into_iter()
            .map(|(block_id, agent)| {
                let profile = self.profile(block_id, agent);
                let project = self.project_of(agent, &profile);
                (block_id, agent, profile, project)
            })
            .collect();
        let widest = |widths: &mut dyn Iterator<Item = usize>| widths.max().unwrap_or(0);
        let names = widest(&mut agents.iter().map(|agent| agent.2.name.width()));
        let projects = widest(&mut agents.iter().map(|agent| agent.3.width()));
        agents
            .into_iter()
            .map(|(block_id, agent, profile, project)| {
                let gap = " ".repeat(names - profile.name.width() + 2);
                let mut text = format!("{}{gap}{project}", profile.name);
                let root = profile.root.as_deref();
                let mut heading = self.short_path(&agent.cwd);
                if !profile.at_home && !profile.place.is_empty() {
                    let gap = " ".repeat(projects - project.width() + 2);
                    text = format!("{text}{gap}↗ {}", profile.place);
                    // Its directory may be another by now.
                    if let Some(root) = root.filter(|root| !agent.cwd.starts_with(root)) {
                        heading = format!("{heading} ({})", self.short_path(root));
                    }
                }
                if !profile.place.is_empty() {
                    heading = format!("{heading} in {}", profile.place);
                }
                let managed = agents::is_managed(self.label_of(&agent.session_id));
                PickerRow {
                    text,
                    detail: agents::humanize(agent.changed.elapsed().as_secs()),
                    state: Some(agent.state),
                    heading,
                    session_id: agent.session_id.clone(),
                    window_id: None,
                    block_id: Some(block_id.clone()),
                    killable: managed || agent.owns_terminal,
                    protected: self.agent_is_busy(block_id),
                    server: None,
                }
            })
            .collect()
    }

    /// The window that holds a block, and its index.
    fn window_of(&self, session_id: &str, block_id: &str) -> Option<(usize, &Window)> {
        let mut windows = self.session_view(session_id)?.windows.iter().enumerate();
        windows.find(|(_, window)| window.blocks().any(|block| block.block_id == block_id))
    }

    fn profile(&self, block_id: &str, agent: &Agent) -> Profile {
        let label = self.label_of(&agent.session_id);
        let managed = agents::is_managed(label);
        let window = self.window_of(&agent.session_id, block_id);
        let block = window.and_then(|(_, window)| {
            let mut blocks = window.blocks();
            blocks.find(|block| block.block_id == block_id)
        });
        let tag = block.and_then(|block| agents::read_tag(&block.label, &self.link.home));
        let (tagged_name, root) = tag.map_or((None, None), |(name, root)| (Some(name), root));
        let belongs = tagged_name.as_deref() == Some(PI_NAME) && label == PI_SESSION
            || root.as_deref().is_none_or(|root| {
                let mut labels = agents::repository_labels(root).into_iter();
                labels.any(|other| other == label)
            });
        let at_home = managed && belongs;
        // At home the window has its name, which can be changed in any client.
        let window_name = window
            .filter(|(_, window)| at_home && window.blocks().count() == 1)
            .and_then(|(_, window)| window.given_label());
        // Or else an earlier version gave the session its name.
        let session_name =
            agents::numbered_name(label).or((label == PI_SESSION).then_some(PI_NAME));
        let name = window_name
            .map(str::to_string)
            .or(tagged_name)
            .or(session_name.map(str::to_string))
            .unwrap_or_else(|| agent.tool.clone());
        let place = window.map_or(String::new(), |(index, _)| format!("{label}:{index}"));
        Profile {
            name,
            root,
            at_home,
            place,
        }
    }

    /// The repository of an agent as the session for it names it, or else its
    /// directory.
    fn project_of(&self, agent: &Agent, profile: &Profile) -> String {
        if let (false, Some(root)) = (profile.at_home, &profile.root) {
            return base_name(root).to_string();
        }
        let label = self.label_of(&agent.session_id);
        let place = label.strip_prefix(SESSION_PREFIX);
        let place = place.filter(|_| profile.at_home && agents::numbered_name(label).is_none());
        let place = place.filter(|_| label != PI_SESSION);
        place.unwrap_or_else(|| base_name(&agent.cwd)).to_string()
    }

    /// The agents that are not in the session of their repository.
    fn agents_away(&self) -> Vec<Away> {
        let agents = self.agents.by_block.iter();
        let profiles = agents.map(|(block_id, agent)| (block_id, self.profile(block_id, agent)));
        profiles
            .filter(|(_, profile)| !profile.at_home)
            .map(|(block_id, profile)| Away {
                block_id: block_id.clone(),
                name: profile.name,
                root: profile.root,
            })
            .collect()
    }

    fn mover(&self, block_id: &str) -> Option<Mover> {
        let agent = self.agents.by_block.get(block_id)?;
        let profile = self.profile(block_id, agent);
        let (_, window) = self.window_of(&agent.session_id, block_id)?;
        let shown = self.views.iter();
        let mut shown = shown.filter(|view| view.session.session_id == agent.session_id);
        let before = shown.next().and_then(|view| {
            let last = view.last_blocks.get(&window.window_id)?;
            (last != block_id).then(|| last.clone())
        });
        Some(Mover {
            session_id: agent.session_id.clone(),
            block_id: block_id.to_string(),
            name: profile.name,
            tool: agent.tool.clone(),
            root: profile.root,
            focus_after: before,
        })
    }

    /// The label on a terminal is out of date once its agent has ended and a
    /// shell is back.
    fn untag(&self, session_id: &str, block_id: &str) {
        let window = self.window_of(session_id, block_id);
        let block = window.and_then(|(_, window)| {
            let mut blocks = window.blocks();
            blocks.find(|block| block.block_id == block_id)
        });
        if block.is_some_and(|block| agents::read_tag(&block.label, &self.link.home).is_some()) {
            let request = json!({
                "session_id": session_id, "block_id": block_id, "label": "shell",
            });
            drop(self.connection.call("session.set_block_label", request));
        }
    }

    // ── Moving agents ───────────────────────────────────────────────────────

    /// The block in the main view that an agent goes beside: the focused one, or
    /// another if that is the agent itself.
    fn anchor_for(&self, block_id: &str) -> Option<String> {
        let view = self.views.first()?;
        let window = view.session.active_window()?;
        let tiled = window.tiled()?;
        let focused = window.focused_block_id.as_ref();
        let last = view.last_blocks.get(&window.window_id);
        let good = |block: &&String| *block != block_id && tiled.contains(block);
        let chosen = focused.filter(good).or(last.filter(good));
        chosen.cloned().or_else(|| {
            let mut blocks = window.blocks().map(|block| &block.block_id);
            blocks.find(good).cloned()
        })
    }

    fn open_agent_menu(&mut self, block_id: String) {
        let Some(agent) = self.agents.by_block.get(&block_id) else {
            return;
        };
        let profile = self.profile(&block_id, agent);
        let project = self.project_of(agent, &profile);
        let main = self.views.first().map(|view| &view.session);
        let window = self.window_of(&agent.session_id, &block_id);
        let is_alone = window.is_some_and(|(_, window)| window.blocks().count() == 1);
        let is_here = main.is_some_and(|main| main.session_id == agent.session_id);
        let mut rows = Vec::new();
        if let Some(anchor) = self.anchor_for(&block_id) {
            // An agent that has the focus goes beside the pane that had it before.
            let focused = main.and_then(SessionView::focused_block);
            let pane = match focused == Some(&anchor) {
                true => "this pane",
                false => "the last pane",
            };
            for (side, letter, direction) in [
                ("Left of", 'h', Direction::Left),
                ("Below", 'j', Direction::Down),
                ("Above", 'k', Direction::Up),
                ("Right of", 'l', Direction::Right),
            ] {
                let label = format!("{side} {pane}");
                rows.push((label, letter, AgentAction::Pull(direction)));
            }
        }
        let mut row = |label: &str, letter, action| rows.push((label.to_string(), letter, action));
        if !(is_here && is_alone) {
            row("Own window here", 'w', AgentAction::OwnWindow);
        }
        row("Other session or window…", 's', AgentAction::Elsewhere);
        if !(profile.at_home && is_alone) {
            row("Back to its session", 'b', AgentAction::SendHome);
        }
        row("Rename", 'r', AgentAction::Rename);
        row("Kill", 'x', AgentAction::Kill);
        self.overlay = Some(Overlay::AgentMenu(AgentMenu {
            block_id,
            title: format!("{} · {project}", profile.name),
            rows,
            selected: 0,
        }));
        self.dirty = true;
    }

    fn choose_agent_action(&mut self, index: usize) {
        let Some(Overlay::AgentMenu(menu)) = self.overlay.take() else {
            return;
        };
        self.dirty = true;
        if let Some((_, _, action)) = menu.rows.get(index) {
            self.agent_action(&menu.block_id, *action);
        }
    }

    /// A key for the selected agent in the picker.
    fn picked_agent_action(&mut self, action: Option<AgentAction>) {
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        let Some(block_id) = picker.current().and_then(|row| row.block_id.clone()) else {
            return;
        };
        self.overlay = None;
        match action {
            Some(action) => self.agent_action(&block_id, action),
            None => self.open_agent_menu(block_id),
        }
    }

    fn agent_action(&mut self, block_id: &str, action: AgentAction) {
        let Some(main) = self.views.first() else {
            return;
        };
        let here = main.session.session_id.clone();
        match action {
            AgentAction::Pull(side) => {
                let Some(anchor) = self.anchor_for(block_id) else {
                    self.notice("There is no other pane to put it beside");
                    return;
                };
                let target = Target::Beside {
                    session_id: here,
                    anchor,
                    side,
                };
                self.move_agent(block_id, target, true);
            }
            AgentAction::OwnWindow => {
                self.move_agent(block_id, Target::Window { session_id: here }, true);
            }
            AgentAction::Elsewhere => {
                self.open_picker(PickerKind::Destinations);
                if let Some(Overlay::Picker(picker)) = &mut self.overlay {
                    picker.moving = Some(block_id.to_string());
                    picker.selected = 0;
                }
                self.refresh_picker();
            }
            AgentAction::SendHome => self.move_agent(block_id, Target::Home, false),
            AgentAction::Rename => {
                let Some(mover) = self.mover(block_id) else {
                    return;
                };
                let purpose = PromptPurpose::RenameAgent {
                    block_id: block_id.to_string(),
                };
                self.prompt = Some(Prompt::new("(rename-agent) ", &mover.name, purpose));
                self.dirty = true;
            }
            AgentAction::Kill => {
                let Some(agent) = self.agents.by_block.get(block_id) else {
                    return;
                };
                let session_id = agent.session_id.clone();
                let managed = agents::is_managed(self.label_of(&session_id));
                if managed || agent.owns_terminal {
                    self.close_block(&session_id, block_id);
                } else {
                    self.write(&session_id, block_id, "\x03");
                }
            }
        }
    }

    fn move_agent(&mut self, block_id: &str, target: Target, pulled: bool) {
        if self.moving.is_some() {
            self.notice("Another agent is still on its way");
            return;
        }
        let Some(mover) = self.mover(block_id) else {
            self.notice("That agent is gone");
            return;
        };
        self.moving = Some(self.came_from.clone());
        // What went wrong before is not about this move.
        self.message = None;
        self.message_held = Instant::now();
        if pulled {
            self.remember_spot(block_id, false);
        }
        let away = self.agents_away();
        let home = self.link.home.clone();
        self.background(|connection| async move {
            let result = moves::move_agent(&connection, &mover, target, &away, &home).await;
            Ok(Some(Message::Moved {
                block_id: mover.block_id,
                name: mover.name,
                from: mover.session_id,
                pulled,
                result,
            }))
        });
    }

    /// Clear up after moves that lost their connection, this client's own or
    /// another's.
    fn undo_interrupted_moves(&mut self) {
        let own = self.interrupted.take();
        let wait = if own.is_some() {
            Duration::ZERO
        } else {
            MOVE_TIME
        };
        self.background(|connection| async move {
            moves::undo_interrupted(&connection, wait).await?;
            if own.is_some() {
                // The agents are known again a moment after a connection.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Ok(own.map(|name| Message::MoveUndone { name }))
        });
    }

    fn agent_moved(
        &mut self,
        block_id: &str,
        name: &str,
        pulled: bool,
        result: Result<Landed, Failure>,
    ) {
        let came_from = self.moving.take();
        let landed = match result {
            Ok(landed) => landed,
            Err(failure) => {
                self.came_from = came_from.flatten();
                if failure.interrupted {
                    // Once the connection is back, more can be said.
                    self.interrupted = Some(name.to_string());
                } else {
                    self.report_problem(failure.text);
                    self.refresh_agent_sessions();
                }
                return;
            }
        };
        if let Some(agent) = self.agents.by_block.get_mut(block_id) {
            agent.session_id = landed.session_id.clone();
        }
        self.inspect(&landed.session_id, block_id);
        if pulled {
            if self.views.len() > 1 {
                self.close_popup();
            }
            self.last_agent = Some(block_id.to_string());
        } else {
            let label = self.label_of(&landed.session_id);
            let to = landed.home.as_deref().unwrap_or(label);
            self.notice(format!("Moved {name} to {to}"));
        }
        self.refresh_agent_sessions();
    }

    fn rename_agent(&mut self, block_id: &str, name: String) {
        let Some(mover) = self.mover(block_id) else {
            return;
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let home = self.link.home.clone();
        self.background(|connection| async move {
            moves::rename_agent(&connection, &mover, &name, &home).await?;
            Ok(None)
        });
    }

    /// Where an agent can go: beside what a window shows, or into a new window.
    /// The sessions for agents are left out, as an agent belongs in its own.
    fn destination_rows(&self, moving: Option<&str>) -> Vec<PickerRow> {
        let mut rows = Vec::new();
        for (session_id, label) in &self.sessions {
            if agents::is_managed(label) {
                continue;
            }
            let Some(view) = self.session_view(session_id) else {
                continue;
            };
            let row = |text, detail, window_id, block_id: Option<String>| PickerRow {
                text,
                detail,
                state: None,
                heading: self.heading_of(block_id.as_ref()),
                session_id: session_id.clone(),
                window_id,
                block_id,
                killable: false,
                protected: false,
                server: None,
            };
            let mut holds_it_alone = false;
            for (index, window) in view.windows.iter().enumerate() {
                let others = || {
                    let blocks = window.blocks().map(|block| &block.block_id);
                    blocks.filter(|block| Some(block.as_str()) != moving)
                };
                let focused = window.focused_block_id.as_ref();
                let focused = focused.filter(|block| others().any(|other| other == *block));
                let Some(anchor) = focused.or_else(|| others().next()) else {
                    holds_it_alone = true;
                    continue;
                };
                rows.push(row(
                    format!("{label}:{index} {}", self.window_name(window)),
                    count(window.blocks().count(), "pane"),
                    Some(window.window_id.clone()),
                    Some(anchor.clone()),
                ));
            }
            if !holds_it_alone {
                let shown = view.focused_block().map(str::to_string);
                rows.push(row(label.clone(), "new window".to_string(), None, shown));
            }
        }
        rows
    }

    // ── Going to agents, and back ───────────────────────────────────────────

    /// Remember where the main view is before an agent gets the focus.
    fn remember_spot(&mut self, agent: &str, keeps_zoom: bool) {
        let Some(view) = self.views.first() else {
            return;
        };
        let (Some(window), Some(focused)) =
            (view.session.active_window(), view.session.focused_block())
        else {
            return;
        };
        // From one agent to the next, the way back stays the same.
        let was_gone_to = self.last_agent.as_deref() == Some(focused);
        if focused == agent || was_gone_to && self.came_from.is_some() {
            return;
        }
        let zoomed = window.tiled_zoomed_block_id.as_deref() == Some(focused);
        self.came_from = Some(Spot {
            session_id: view.session.session_id.clone(),
            window_id: window.window_id.clone(),
            block_id: focused.to_string(),
            zoomed: zoomed && keeps_zoom,
        });
    }

    /// Show an agent: in the popup if it is in the session of its repository, and
    /// otherwise where it is.
    fn go_to_agent(&mut self, block_id: &str) {
        let Some(agent) = self.agents.by_block.get(block_id) else {
            self.notice("That agent is gone");
            return;
        };
        let session_id = agent.session_id.clone();
        self.agents.mark_seen(block_id);
        let main = self.views.first().map(|view| &view.session.session_id);
        let is_main = main == Some(&session_id);
        if agents::is_managed(self.label_of(&session_id)) && !is_main {
            self.last_agent = Some(block_id.to_string());
            self.open_agent(session_id, block_id.to_string());
            return;
        }
        if self.views.len() > 1 {
            self.close_popup();
        }
        self.remember_spot(block_id, true);
        self.last_agent = Some(block_id.to_string());
        self.fire(
            "session.focus_block",
            json!({"session_id": session_id, "block_id": block_id}),
        );
        if !is_main {
            self.open(session_id, None);
        }
    }

    /// From an agent to where the person was before, or else to the last agent.
    fn switch_agent(&mut self) {
        if self.views.len() > 1 {
            self.close_popup();
            return;
        }
        let focused = self.focused().map(|(_, block_id)| block_id);
        let Some(focused) = focused.filter(|block| self.agents.by_block.contains_key(block)) else {
            let last = self.last_agent.clone();
            match last.filter(|block| self.agents.by_block.contains_key(block)) {
                Some(block_id) => self.go_to_agent(&block_id),
                None => self.open_picker(PickerKind::Agents),
            }
            return;
        };
        let was_gone_to = self.last_agent.as_ref() == Some(&focused);
        self.last_agent = Some(focused);
        match self.came_from.take() {
            Some(spot) if was_gone_to => self.go_back(spot),
            _ => self.perform(Action::LastPane),
        }
    }

    fn go_back(&self, spot: Spot) {
        let main = self.views.first().map(|view| &view.session.session_id);
        let is_main = main == Some(&spot.session_id);
        let messages = self.messages.clone();
        self.background(|connection| async move {
            let block = json!({"session_id": spot.session_id, "block_id": spot.block_id});
            let focused = if spot.zoomed {
                let mut block = block;
                block["zoom"] = true.into();
                connection.call("session.zoom_block", block).await
            } else {
                connection.call("session.focus_block", block).await
            };
            if focused.is_err() {
                // The pane is gone, but its window may still be there.
                let window = json!({"session_id": spot.session_id, "window_id": spot.window_id});
                let focused = connection.call("session.focus_window", window).await;
                if is_main && focused.is_err() {
                    bail!("The pane from before is gone");
                }
            }
            if !is_main {
                attach(connection, messages, spot.session_id, None).await;
            }
            Ok(None)
        });
    }

    fn short_path(&self, path: &str) -> String {
        short_path(path, &self.link.home)
    }

    /// Where a terminal is, for the line above its preview.
    fn heading_of(&self, block_id: Option<&String>) -> String {
        let directory = block_id.and_then(|block| self.directories.get(block));
        directory.map_or(String::new(), |path| self.short_path(path))
    }

    /// The view of any session, on screen or not.
    fn session_view(&self, session_id: &str) -> Option<&SessionView> {
        let mut shown = self.views.iter().map(|view| &view.session);
        shown
            .find(|session| session.session_id == session_id)
            .or_else(|| self.session_views.get(session_id))
    }

    /// What the agent in a session that needs attention most does.
    fn session_state(&self, session_id: &str) -> Option<State> {
        self.agents.state_of(session_id)
    }

    fn session_rows(&self) -> Vec<PickerRow> {
        let shown = self.top().map(|view| view.session.session_id.as_str());
        self.sessions
            .iter()
            .map(|(session_id, label)| PickerRow {
                text: format!(
                    "{label}{}",
                    if Some(session_id.as_str()) == shown {
                        " (attached)"
                    } else {
                        ""
                    }
                ),
                detail: self
                    .session_view(session_id)
                    .map_or(String::new(), |view| count(view.windows.len(), "window")),
                state: self.session_state(session_id),
                heading: self.heading_of(self.block_to_preview(session_id).as_ref()),
                session_id: session_id.clone(),
                window_id: None,
                block_id: self.block_to_preview(session_id),
                killable: true,
                protected: self.session_is_protected(session_id),
                server: None,
            })
            .collect()
    }

    /// The sessions of every server, the last shown first.
    fn all_session_rows(&self) -> Vec<PickerRow> {
        let mut rows: Vec<(String, PickerRow)> = self
            .session_rows()
            .into_iter()
            .map(|row| (self.server.name.clone(), row))
            .collect();
        for peer in self.elsewhere.distinct_peers(&self.instance) {
            let name = &peer.server.name;
            let home = peer.opened.as_ref().map_or("", |opened| &opened.link.home);
            for (session_id, label) in &peer.sessions {
                let view = peer.views.get(session_id);
                let block_id = view.and_then(SessionView::focused_block);
                let directory = block_id.and_then(|block| peer.directories.get(block));
                let path = directory.map_or(String::new(), |path| short_path(path, home));
                let row = PickerRow {
                    text: label.clone(),
                    detail: view.map_or(String::new(), |view| count(view.windows.len(), "window")),
                    state: peer.agents.state_of(session_id),
                    heading: format!("{name}: {path}"),
                    session_id: session_id.clone(),
                    window_id: None,
                    block_id: block_id.map(str::to_string),
                    killable: true,
                    protected: false,
                    server: Some(ServerRow {
                        server: peer.server.clone(),
                        save: None,
                    }),
                };
                rows.push((name.clone(), row));
            }
        }
        let shown = self.top().map(|view| &view.session.session_id);
        rows.sort_by_key(|(_, row)| {
            let is_shown = Some(&row.session_id) == shown;
            (!is_shown, self.elsewhere.age(&row.session_id))
        });
        // One long name must not push every server out of view.
        let widths = rows.iter().map(|(_, row)| row.text.width());
        let longest = widths.filter(|width| *width <= 24).max().unwrap_or(0);
        rows.into_iter()
            .map(|(server, mut row)| {
                let gap = longest.saturating_sub(row.text.width()) + 2;
                row.text = format!("{}{}{server}", row.text, " ".repeat(gap));
                row
            })
            .collect()
    }

    /// The servers whose sessions are not in the list, and why.
    fn missing_servers(&self) -> Vec<String> {
        let peers = self.elsewhere.peers.iter();
        peers
            .filter_map(|peer| {
                let name = &peer.server.name;
                match &peer.problem {
                    Some(problem) => Some(format!("{name}: {}", short_reason(problem))),
                    None if peer.opened.is_none() => Some(format!("{name}: connecting…")),
                    None => None,
                }
            })
            .collect()
    }

    fn lists_all_sessions(&self) -> bool {
        matches!(&self.overlay, Some(Overlay::Picker(picker)) if picker.kind == PickerKind::AllSessions)
    }

    fn refresh_hosts(&self) {
        self.background(|_| async { Ok(Some(Message::Hosts(server::saved_hosts().await?))) });
    }

    /// Learn what the other servers hold, except those that failed just now.
    fn look_elsewhere(&mut self) {
        self.elsewhere.used();
        for peer in &mut self.elsewhere.peers {
            if peer.busy || peer.problem.is_some() {
                continue;
            }
            peer.busy = true;
            let server = peer.server.clone();
            let connection = peer.opened.as_ref().map(|opened| opened.connection.clone());
            let messages = self.messages.clone();
            tokio::spawn(async move {
                let result = Box::new(elsewhere::look(server.clone(), connection).await);
                let _ = messages.send(Message::Looked { server, result });
            });
        }
    }

    /// The open connection to another server.
    fn connection_to(&mut self, server: &Server) -> Option<Connection> {
        let opened = self.elsewhere.peer(server)?.opened.as_ref()?;
        Some(opened.connection.clone())
    }

    fn block_to_preview(&self, session_id: &str) -> Option<String> {
        let focused = self
            .session_view(session_id)
            .and_then(SessionView::focused_block)
            .map(str::to_string);
        focused.or_else(|| {
            let mut agents = self.agents.by_block.iter();
            agents
                .find(|(_, agent)| agent.session_id == session_id)
                .map(|(block, _)| block.clone())
        })
    }

    fn window_rows(&self) -> Vec<PickerRow> {
        let Some(view) = self.top() else {
            return Vec::new();
        };
        let session = &view.session;
        session
            .windows
            .iter()
            .enumerate()
            .map(|(index, window)| PickerRow {
                text: format!("{index}: {}", self.window_name(window)),
                detail: count(window.blocks().count(), "pane"),
                state: None,
                heading: self.heading_of(window.focused_block_id.as_ref()),
                session_id: session.session_id.clone(),
                window_id: Some(window.window_id.clone()),
                block_id: window.focused_block_id.clone(),
                killable: true,
                protected: false,
                server: None,
            })
            .collect()
    }

    /// This machine, the saved hosts, and an address being typed.
    fn server_rows(&self, query: &[char]) -> Vec<PickerRow> {
        let row = |text: String, server: Server, save| PickerRow {
            text,
            detail: String::new(),
            state: None,
            heading: String::new(),
            session_id: String::new(),
            window_id: None,
            block_id: None,
            killable: false,
            protected: false,
            server: Some(ServerRow { server, save }),
        };
        let known =
            std::iter::once(Server::this_machine()).chain(self.elsewhere.hosts.iter().cloned());
        let mut rows: Vec<PickerRow> = known
            .map(|server| {
                let current = if server == self.server {
                    " (connected)"
                } else {
                    ""
                };
                let address = server.endpoints.iter().find_map(|endpoint| match endpoint {
                    server::Endpoint::Ssh { destination, .. } => Some(format!("  {destination}")),
                    _ => None,
                });
                let address = address.unwrap_or_default();
                row(format!("{}{current}{address}", server.name), server, None)
            })
            .collect();
        let query: String = query.iter().collect();
        if let Some(start) = query.find("ssh://") {
            let (name, address) = (query[..start].trim(), query[start..].trim());
            if let Some(Ok(mut server)) = Server::from_address(address) {
                rows.push(if name.is_empty() {
                    row(format!("Connect to {address}"), server, None)
                } else {
                    server.name = name.to_string();
                    let save = Some((name.to_string(), address.to_string()));
                    row(format!("Save {name} as {address}"), server, save)
                });
            }
        }
        rows
    }

    /// Go to another server, to its first session if none is named. This one
    /// stays on screen until that works.
    fn connect_to(&mut self, row: ServerRow, session_id: Option<String>) {
        if self.connecting {
            self.notice("Still connecting to another server");
            return;
        }
        if row.server == self.server {
            return;
        }
        self.connecting = true;
        let text = format!("Connecting to {}…", row.server.name);
        self.message = Some((text, Instant::now() + Duration::from_secs(60)));
        let messages = self.messages.clone();
        let peer = self.elsewhere.peer(&row.server);
        let ready = peer.and_then(|peer| peer.opened.take());
        tokio::spawn(async move {
            let opened = async {
                if let Some(session_id) = session_id {
                    return open_session(row.server, ready, session_id).await;
                }
                if let Some((name, address)) = &row.save {
                    server::save_host(name, address).await?;
                }
                let mut opened = Opened::open(row.server, true).await?;
                opened.show_first_session().await?;
                anyhow::Ok(opened)
            };
            let _ = messages.send(match opened.await {
                Ok(opened) => Message::ServerReady(Box::new(opened)),
                Err(error) => Message::ServerFailed(format!("{error:#}")),
            });
        });
    }

    /// Who the server runs as, and where, if that is another machine.
    pub fn identity(&self) -> String {
        match self.server.is_remote() {
            true => format!("{}@{}", self.link.user, self.link.host),
            false => self.link.user.clone(),
        }
    }

    fn request_missing_preview(&mut self) {
        if matches!(&self.overlay, Some(Overlay::Picker(picker)) if picker.preview.is_none()) {
            self.request_preview();
        }
    }

    fn request_preview(&mut self) {
        let Some(Overlay::Picker(picker)) = &mut self.overlay else {
            return;
        };
        if picker.kind == PickerKind::Servers {
            return;
        }
        let row = picker.current().cloned();
        let shown = picker.preview.as_ref().map(|(block, _)| block);
        if shown != row.as_ref().and_then(|row| row.block_id.as_ref()) {
            picker.preview = None;
        }
        let Some(row) = row else { return };
        let connection = match &row.server {
            Some(row) => self.connection_to(&row.server),
            None => Some(self.connection.clone()),
        };
        let Some(connection) = connection else { return };
        self.background_on(connection, |connection| async move {
            // The preview is a convenience: a session that just ended has none.
            let block_id = match row.block_id {
                Some(block_id) => block_id,
                None => match focused_block(&connection, &row.session_id).await {
                    Some(block_id) => block_id,
                    None => return Ok(None),
                },
            };
            let size = connection
                .terminal_call(&row.session_id, &block_id, "size", json!({}))
                .await;
            let content = connection.snapshot(&row.session_id, &block_id).await;
            let (Ok(size), Ok(content)) = (size, content) else {
                return Ok(None);
            };
            let cells = |name: &str| size[name].as_u64().unwrap_or(1) as usize;
            let (columns, rows) = (cells("columns"), cells("rows"));
            Ok(Some(Message::Preview {
                block_id,
                content,
                columns,
                rows,
            }))
        });
    }

    fn open_picked(&mut self) {
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        if let Some(name) = picker.new_session() {
            self.overlay = None;
            self.dirty = true;
            if self.views.len() > 1 {
                self.close_popup();
            }
            self.create_session(Some(name), None, None, None);
            return;
        }
        let Some(row) = picker.current().cloned() else {
            return;
        };
        let kind = picker.kind;
        let moving = picker.moving.clone();
        self.overlay = None;
        self.dirty = true;
        if let Some(moving) = moving {
            let target = match (row.window_id, row.block_id) {
                (Some(_), Some(anchor)) => Target::Beside {
                    session_id: row.session_id,
                    anchor,
                    side: Direction::Right,
                },
                _ => Target::Window {
                    session_id: row.session_id,
                },
            };
            self.move_agent(&moving, target, false);
            return;
        }
        if let Some(server) = row.server {
            let session_id = (kind == PickerKind::AllSessions).then_some(row.session_id);
            self.connect_to(server, session_id);
            return;
        }
        if let Some(window_id) = row.window_id {
            self.focus_window(&window_id);
            return;
        }
        let main = self
            .views
            .first()
            .map(|view| view.session.session_id.clone());
        if let (PickerKind::Agents, Some(block_id)) = (kind, &row.block_id) {
            self.go_to_agent(block_id);
            return;
        }
        if self.views.len() > 1 {
            self.close_popup();
        }
        if main.as_ref() != Some(&row.session_id) {
            self.open(row.session_id, None);
        }
    }

    fn kill_picked(&mut self) {
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        let Some(row) = picker.current().cloned() else {
            return;
        };
        if picker.kind == PickerKind::Destinations {
            return;
        }
        let is_session = matches!(picker.kind, PickerKind::Sessions | PickerKind::AllSessions);
        if let Some(window_id) = row.window_id {
            self.fire(
                "session.close_window",
                json!({
                    "session_id": row.session_id, "window_id": window_id, "undoable": true,
                }),
            );
        } else if let (PickerKind::AllSessions, Some(there)) = (picker.kind, row.server) {
            // Nothing there can bring it back.
            let sessions = self
                .elsewhere
                .peer(&there.server)
                .map(|peer| &peer.sessions);
            let session = sessions.and_then(|sessions| {
                let mut sessions = sessions.iter();
                sessions.find(|(id, _)| *id == row.session_id)
            });
            let label = session.map_or("", |(_, label)| label);
            let question = format!("kill-session {label} on {}? (y/n) ", there.server.name);
            let action = ConfirmAction::Session {
                session_id: row.session_id,
                server: Some(there.server),
            };
            self.ask(&question, action);
        } else if is_session && self.has_agents(&row.session_id) {
            // One key would end them all.
            let label = self.label_of(&row.session_id);
            let agents = self.agents.by_block.values();
            let agents = agents.filter(|agent| agent.session_id == row.session_id);
            let holds = match agents::is_managed(label) {
                true => row.detail,
                false => format!("{}, {}", row.detail, count(agents.count(), "agent")),
            };
            let question = format!("kill-session {label} ({holds})? (y/n) ");
            let (session_id, server) = (row.session_id, None);
            self.ask(&question, ConfirmAction::Session { session_id, server });
        } else if is_session {
            self.destroy_session(&row.session_id);
        } else if row.killable {
            if let Some(block_id) = &row.block_id {
                self.close_block(&row.session_id, block_id);
            }
        } else if let Some(block_id) = &row.block_id {
            // An agent in an ordinary pane gets Ctrl-C, not a closed pane.
            self.write(&row.session_id, block_id, "\x03");
        }
    }

    fn kill_matched(&mut self) {
        let Some(Overlay::Picker(picker)) = &self.overlay else {
            return;
        };
        if picker.kind != PickerKind::Agents {
            return;
        }
        let targets: Vec<(String, String)> = picker
            .matches()
            .into_iter()
            .filter(|row| row.killable && !row.protected)
            .filter_map(|row| Some((row.session_id.clone(), row.block_id.clone()?)))
            .collect();
        if targets.is_empty() {
            self.notice("No idle or finished agents match");
            return;
        }
        let question = format!("kill {}? (y/n) ", count(targets.len(), "matched agent"));
        self.ask(&question, ConfirmAction::Agents { targets });
    }
}

// ── Background work ─────────────────────────────────────────────────────────

impl Opened {
    /// `start` lets a server that isn't running be started.
    pub async fn open(server: Server, start: bool) -> Result<Self> {
        let (messages, receiver) = mpsc::unbounded_channel();
        let (link, connection) = connect(&server, start, &messages).await?;
        Ok(Self {
            server,
            link,
            connection,
            session_id: String::new(),
            messages,
            receiver,
        })
    }

    /// Drop what the server reported so far.
    pub fn forget_events(&mut self) {
        while self.receiver.try_recv().is_ok() {}
    }

    pub async fn show_first_session(&mut self) -> Result<()> {
        self.session_id = choose_session(&self.connection, None, self.server.is_remote()).await?;
        Ok(())
    }

    pub async fn show_new_session(&mut self, label: Option<String>) -> Result<()> {
        self.session_id = new_session(&self.connection, label, self.server.is_remote()).await?;
        Ok(())
    }
}

/// Open a server at one of its sessions, with the connection that is there if it
/// still works.
async fn open_session(server: Server, ready: Option<Opened>, session_id: String) -> Result<Opened> {
    let works = match &ready {
        Some(opened) => elsewhere::has_session(&opened.connection, &session_id).await,
        None => Err(anyhow!("not connected")),
    };
    let (mut opened, has_session) = match (ready, works) {
        (Some(opened), Ok(has_session)) => (opened, has_session),
        _ => {
            let opened = Opened::open(server, true).await?;
            let has_session = elsewhere::has_session(&opened.connection, &session_id).await?;
            (opened, has_session)
        }
    };
    if !has_session {
        bail!("That session on {} has ended", opened.server.name);
    }
    // Its first request here will tell the current state.
    opened.forget_events();
    opened.session_id = session_id;
    Ok(opened)
}

/// Why a server can't be reached, without the address that a label stands for.
fn short_reason(problem: &str) -> &str {
    let reason = problem.split_once("ssh: ").map_or(problem, |(_, ssh)| {
        ssh.rsplit_once(": ").map_or(ssh, |(_, reason)| reason)
    });
    let address_end = reason
        .strip_prefix("ssh://")
        .and_then(|r| r.split_once(": "));
    address_end.map_or(reason, |(_, reason)| reason)
}

/// The session to show: the one shown before, if it is still there (a restarted
/// server restores sessions with their old IDs), or else the first one a person
/// made. Creates one if there is none.
async fn choose_session(
    connection: &Connection,
    before: Option<&str>,
    is_remote: bool,
) -> Result<String> {
    let sessions = list_sessions(connection).await?;
    let kept = sessions.iter().find(|(id, _)| Some(id.as_str()) == before);
    let ordinary = || {
        let mut sessions = sessions.iter();
        sessions.find(|(_, label)| !agents::is_managed(label))
    };
    match kept.or_else(ordinary).or(sessions.first()) {
        Some((session_id, _)) => Ok(session_id.clone()),
        None => new_session(connection, None, is_remote).await,
    }
}

async fn new_session(
    connection: &Connection,
    label: Option<String>,
    is_remote: bool,
) -> Result<String> {
    // Another machine doesn't have this directory; Rex uses the home there.
    let directory = std::env::current_dir()
        .ok()
        .filter(|_| !is_remote)
        .map(|path| path.display().to_string());
    let mut request = json!({"initial_windows": [{"layout": shell_layout(None, directory)}]});
    if let Some(label) = label {
        request["label"] = label.into();
    }
    let reply = connection.call("session.create", request).await?;
    Ok(reply["session_id"].as_str().unwrap_or_default().to_string())
}

async fn connect(
    server: &Server,
    start: bool,
    messages: &mpsc::UnboundedSender<Message>,
) -> Result<(Link, Connection)> {
    let link = Link::open(server, start).await?;
    let connection = open_connection(&link.socket, messages).await?;
    Ok((link, connection))
}

/// Connect, passing the connection's events on as messages.
async fn open_connection(
    socket: &std::path::Path,
    messages: &mpsc::UnboundedSender<Message>,
) -> Result<Connection> {
    let (sender, mut events) = mpsc::unbounded_channel();
    let connection = Connection::open(socket, sender).await?;
    let messages = messages.clone();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if messages.send(Message::Control(event)).is_err() {
                return;
            }
        }
    });
    Ok(connection)
}

/// Attach to a session and report its view. One without windows gets a shell.
async fn attach(
    connection: Connection,
    messages: mpsc::UnboundedSender<Message>,
    session_id: String,
    popup: Option<(u16, u16)>,
) {
    let session = json!({"session_id": session_id});
    let attached = async {
        let mut reply = connection.call("session.attach", session.clone()).await?;
        let view: SessionView = serde_json::from_value(reply["view"].take())?;
        if !view.windows.is_empty() {
            return Ok(view);
        }
        let request = json!({"session_id": session_id, "layout": shell_layout(None, None)});
        connection.call("session.new_window", request).await?;
        anyhow::Ok(serde_json::from_value(
            connection.call("session.view", session).await?,
        )?)
    };
    let _ = messages.send(match attached.await {
        Ok(view) => Message::Attached { view, popup },
        Err(error) => Message::OpenFailed(error.to_string()),
    });
}

pub async fn list_sessions(connection: &Connection) -> Result<Vec<(String, String)>> {
    let reply = connection.call("session.list", json!({})).await?;
    Ok(read_sessions(&reply))
}

/// The IDs and labels in a reply that lists sessions.
pub fn read_sessions(reply: &Value) -> Vec<(String, String)> {
    let sessions = reply["sessions"].as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    sessions
        .iter()
        .map(|s| (text(&s["session_id"]), text(&s["label"])))
        .collect()
}

/// `chosen` can be absolute, or start from the home directory on the server.
fn pi_directory(chosen: Option<&str>, home: &str) -> String {
    let directory = chosen.filter(|path| !path.is_empty());
    let directory = directory.unwrap_or(PI_DIRECTORY);
    if directory.starts_with('/') {
        return directory.to_string();
    }
    let below_home = directory.strip_prefix('~').unwrap_or(directory);
    format!("{home}/{}", below_home.trim_start_matches('/'))
}

pub fn shell_layout(command: Option<Vec<String>>, directory: Option<String>) -> Value {
    let mut options = json!({});
    if let Some(command) = command {
        options["command"] = command.into();
    }
    if let Some(directory) = directory {
        options["cwd"] = directory.into();
    }
    json!({"block": {"flavor": SHELL, "options": options}})
}

async fn focused_block(connection: &Connection, session_id: &str) -> Option<String> {
    let view = connection
        .call("session.view", json!({"session_id": session_id}))
        .await
        .ok()?;
    let view: SessionView = serde_json::from_value(view).ok()?;
    view.focused_block().map(str::to_string)
}

async fn stream_pane(
    connection: Connection,
    output: mpsc::Sender<Output>,
    session_id: String,
    block_id: String,
    generation: u64,
) {
    // The task is aborted when its pane goes away. Until then a stream that ends
    // early is opened again; its first size message triggers a new snapshot.
    for attempt in 0..10u32 {
        let deliver = |items| {
            let item = Output {
                block_id: block_id.clone(),
                generation,
                items,
            };
            let output = output.clone();
            async move { output.send(item).await.is_ok() }
        };
        let _ = connection
            .stream_terminal(&session_id, &block_id, deliver)
            .await;
        tokio::time::sleep(Duration::from_millis(100) * (attempt + 1)).await;
    }
}

// ── Small helpers ───────────────────────────────────────────────────────────

fn is_busy(state: State) -> bool {
    matches!(state, State::Working | State::Blocked)
}

fn count(number: usize, what: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {what}{plural}")
}

/// What a key in the agent picker does to the selected agent: an action, or the
/// menu with all of them.
fn picker_action(code: KeyCode, held: KeyModifiers) -> Option<Option<AgentAction>> {
    let side = match code {
        KeyCode::Char('o') if held == KeyModifiers::CONTROL => return Some(None),
        KeyCode::Char('b') if held == KeyModifiers::CONTROL => {
            return Some(Some(AgentAction::SendHome));
        }
        KeyCode::Left => Direction::Left,
        KeyCode::Right => Direction::Right,
        KeyCode::Up => Direction::Up,
        KeyCode::Down => Direction::Down,
        _ => return None,
    };
    (held == KeyModifiers::ALT).then_some(Some(AgentAction::Pull(side)))
}

fn base_name(path: &str) -> &str {
    match path.trim_end_matches('/').rsplit('/').next() {
        Some("") | None => "/",
        Some(name) => name,
    }
}

/// A mouse position inside a pane, held to its edges.
fn relative(event: MouseEvent, area: Rect) -> (u16, u16) {
    let column = event
        .column
        .clamp(area.x, area.right().saturating_sub(1).max(area.x))
        - area.x;
    let row = event
        .row
        .clamp(area.y, area.bottom().saturating_sub(1).max(area.y))
        - area.y;
    (column, row)
}

/// Text from a program, safe to put inside an escape sequence.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn osc52(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x1b\\")
}

/// Send a sequence to the outer terminal, between frames.
/// What the terminal that rex-tui runs in can do.
#[derive(Clone, Copy)]
pub struct OuterTerminal {
    pub shows_images: bool,
    /// A cell's width and height in pixels, if it says.
    pub cell: Option<(u16, u16)>,
}

pub fn cell_size() -> Option<(u16, u16)> {
    let window = crossterm::terminal::window_size().ok()?;
    let width = window.width.checked_div(window.columns)?;
    let height = window.height.checked_div(window.rows)?;
    (width > 0 && height > 0).then_some((width, height))
}

fn write_terminal(sequence: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(sequence.as_bytes());
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_leaves_out_the_address() {
        for (problem, reason) in [
            (
                "ssh://a@b:22: ssh: connect to host b port 22: Connection refused",
                "Connection refused",
            ),
            (
                "a@b: Permission denied (publickey). (check that `ssh ssh://a@b` logs in)",
                "a@b: Permission denied (publickey). (check that `ssh ssh://a@b` logs in)",
            ),
            (
                "ssh://a@b: rex is not installed there",
                "rex is not installed there",
            ),
            (
                "the Rex server is not running",
                "the Rex server is not running",
            ),
        ] {
            assert_eq!(short_reason(problem), reason);
        }
    }

    #[test]
    fn the_pi_directory_can_be_chosen() {
        let directory = |chosen| pi_directory(chosen, "/home/me");
        assert_eq!(directory(None), "/home/me/workspace/alyn");
        assert_eq!(directory(Some("")), "/home/me/workspace/alyn");
        assert_eq!(directory(Some("~/notes")), "/home/me/notes");
        assert_eq!(directory(Some("notes")), "/home/me/notes");
        assert_eq!(directory(Some("~")), "/home/me/");
        assert_eq!(directory(Some("/srv/pi")), "/srv/pi");
    }
}
