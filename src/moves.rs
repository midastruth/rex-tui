//! Where agents live, and how they move. An agent belongs to the repository it
//! was started in, whose session is its home. It can be shown anywhere else
//! meanwhile. Its block keeps running through every move, so that the program,
//! its directory and its scrollback stay as they are.
//!
//! Rex moves a block only within a session, and only whole windows between
//! sessions. A stand-in that takes the place of a block makes the rest possible,
//! and lets a block whose move fails return to that place.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::agents::{self, OLD_SHARED_SESSION, PI_NAME, PI_SESSION};
use crate::app::{list_sessions, shell_layout};
use crate::keys::Direction;
use crate::layout::{Block, SessionView, Window};
use crate::proto::{Connection, RexError};

/// An agent to move, as the client knows it.
pub struct Mover {
    pub session_id: String,
    pub block_id: String,
    pub name: String,
    pub tool: String,
    /// The repository it belongs to, unless its directory has to tell.
    pub root: Option<String>,
    /// What to focus in the window it leaves.
    pub focus_after: Option<String>,
}

/// An agent that is not in the session of its repository.
pub struct Away {
    pub block_id: String,
    pub name: String,
    pub root: Option<String>,
}

pub enum Target {
    /// Next to another block, which can be in any session.
    Beside {
        session_id: String,
        anchor: String,
        side: Direction,
    },
    /// A window of its own.
    Window { session_id: String },
    /// The session of its repository.
    Home,
}

/// Where a move ended.
pub struct Landed {
    pub session_id: String,
    /// The session's label, if the agent went home.
    pub home: Option<String>,
}

/// Why an agent didn't move, and where it is now.
pub struct Failure {
    pub text: String,
    /// The connection was lost on the way, so nothing could be put right yet.
    pub interrupted: bool,
}

/// A move that makes no sense. Its text says all there is to say.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Move an agent. If that fails, its session is as it was before.
pub async fn move_agent(
    connection: &Connection,
    mover: &Mover,
    target: Target,
    away: &[Away],
    home: &str,
) -> Result<Landed, Failure> {
    let plain = |text| Failure {
        text,
        interrupted: false,
    };
    let from = match view_of(connection, &mover.session_id).await {
        Ok(from) => from,
        Err(error) => return Err(plain(format!("Can't move {}: {}", mover.name, why(&error)))),
    };
    let found = window_with(&from, &mover.block_id).and_then(|window| {
        let mut blocks = window.blocks();
        let block = blocks.find(|block| block.block_id == mover.block_id)?;
        Some((window, block))
    });
    let Some((window, block)) = found else {
        return Err(plain(format!("{} is no longer there", mover.name)));
    };
    let error = match relocate(connection, mover, &from, window, target, away, home).await {
        Ok(landed) => return Ok(landed),
        Err(error) if error.is::<Refused>() => return Err(plain(error.to_string())),
        Err(error) => error,
    };
    let (name, why) = (&mover.name, why(&error));
    let found = match find_block(connection, &mover.block_id).await {
        Ok(found) => found,
        Err(_) => {
            return Err(Failure {
                text: format!("The connection was lost while {name} was moving"),
                interrupted: true,
            });
        }
    };
    Err(plain(match found {
        None => format!("{name} ended while it was moving"),
        Some((view, index)) if view.windows[index].window_id == window.window_id => {
            let label = json!({
                "session_id": from.session_id, "block_id": mover.block_id, "label": block.label,
            });
            drop(connection.call("session.set_block_label", label).await);
            restore_focus(connection, &from, window).await;
            format!("{name} stays where it was: {why}")
        }
        Some((view, index)) => {
            let window_id = &view.windows[index].window_id;
            set_window_label(connection, &view.session_id, window_id, name).await;
            format!("{name} is in {}:{index} now: {why}", view.label)
        }
    }))
}

/// What an error from Rex means for a move.
fn why(error: &anyhow::Error) -> String {
    let Some(rex) = error.downcast_ref::<RexError>() else {
        return error.to_string();
    };
    let message = rex.message.as_str();
    match rex.code.as_str() {
        "session_not_found" => "the session has ended".to_string(),
        "not_found" => "the pane or window there is gone".to_string(),
        "conflict" if message.contains("panes") => "that window has no room for more panes".into(),
        "conflict" if message.contains("windows") => {
            "that session has no room for more windows".into()
        }
        // IDs say nothing to a person, and hide the rest of the message.
        _ => {
            let words = message.split_whitespace();
            let words = words.filter(|word| !is_id(word));
            words.collect::<Vec<_>>().join(" ")
        }
    }
}

fn is_id(word: &str) -> bool {
    let kinds = ["session:", "window:", "block:", "split:", "layer:"];
    kinds.iter().any(|kind| word.starts_with(kind))
}

/// The session and window that hold a block.
async fn find_block(
    connection: &Connection,
    block_id: &str,
) -> Result<Option<(SessionView, usize)>> {
    for (session_id, _) in list_sessions(connection).await? {
        // A session can end meanwhile.
        let Ok(view) = view_of(connection, &session_id).await else {
            continue;
        };
        let holds = |window: &Window| window.blocks().any(|block| block.block_id == block_id);
        if let Some(index) = view.windows.iter().position(holds) {
            return Ok(Some((view, index)));
        }
    }
    Ok(None)
}

/// Focus and zoom follow a block out of its window, but not all of it back.
async fn restore_focus(connection: &Connection, before: &SessionView, window: &Window) {
    let session_id = &before.session_id;
    let Ok(now) = view_of(connection, session_id).await else {
        return;
    };
    let Some(shared) = now.windows.iter().find(|w| w.window_id == window.window_id) else {
        return;
    };
    let mut active = now.active_window_id;
    if let Some(block_id) = &window.focused_block_id
        && shared.focused_block_id.as_ref() != Some(block_id)
    {
        focus(connection, session_id, block_id).await;
        active = Some(window.window_id.clone());
    }
    for (was, is) in [
        (&window.tiled_zoomed_block_id, &shared.tiled_zoomed_block_id),
        (&window.zoomed_block_id, &shared.zoomed_block_id),
    ] {
        if let Some(block_id) = was
            && is != was
        {
            let zoom = json!({"session_id": session_id, "block_id": block_id, "zoom": true});
            drop(connection.call("session.zoom_block", zoom).await);
            active = Some(window.window_id.clone());
        }
    }
    if let Some(window_id) = &before.active_window_id
        && active.as_ref() != Some(window_id)
    {
        let request = json!({"session_id": session_id, "window_id": window_id});
        drop(connection.call("session.focus_window", request).await);
    }
}

/// Clear away what moves that lost their connection left behind: an agent that
/// was on its way goes back to its place. `wait` leaves time for the moves of
/// other clients to end. Returns whether there was anything.
pub async fn undo_interrupted(connection: &Connection, wait: Duration) -> Result<bool> {
    let left = stand_ins(connection).await?;
    if left.is_empty() {
        return Ok(false);
    }
    tokio::time::sleep(wait).await;
    for (session_id, block_id, agent) in stand_ins(connection).await? {
        if !left.iter().any(|(_, known, _)| *known == block_id) {
            continue;
        }
        if let Some(agent) = agent {
            let view = view_of(connection, &session_id).await?;
            let is_placed = window_with(&view, &block_id).is_some();
            let waits = window_with(&view, &agent).is_some_and(is_alone);
            if is_placed && waits {
                drop(swap(connection, &session_id, &agent, &block_id).await);
            }
        }
        dismiss(connection, &session_id, &block_id).await;
    }
    // A session may have been made for an agent that then didn't come.
    for (session_id, label) in list_sessions(connection).await? {
        if agents::is_managed(&label) {
            drop(used_view(connection, &session_id).await);
        }
    }
    Ok(true)
}

/// The stand-ins of every session: their session, their block, and the agent
/// whose place they keep.
async fn stand_ins(connection: &Connection) -> Result<Vec<(String, String, Option<String>)>> {
    let mut found = Vec::new();
    for (session_id, _) in list_sessions(connection).await? {
        let request = json!({"session_id": session_id});
        let Ok(reply) = connection.call("session.list_blocks", request).await else {
            continue;
        };
        for block in reply["blocks"].as_array().into_iter().flatten() {
            let label = block["label"].as_str().unwrap_or_default();
            let Some(agent) = label.strip_prefix(STAND_IN) else {
                continue;
            };
            let agent = agent.strip_prefix(" for ").map(str::to_string);
            found.push((session_id.clone(), text(&block["block_id"]), agent));
        }
    }
    Ok(found)
}

async fn relocate(
    connection: &Connection,
    mover: &Mover,
    from: &SessionView,
    window: &Window,
    target: Target,
    away: &[Away],
    home: &str,
) -> Result<Landed> {
    // From now on its directory can't tell where it belongs.
    let root = root_of(connection, mover, home).await;
    set_tag(connection, mover, &mover.name, &root, home).await?;
    match target {
        Target::Beside {
            session_id,
            anchor,
            side,
        } => {
            if session_id == from.session_id {
                let mut request = beside(side);
                request["session_id"] = session_id.as_str().into();
                request["block_id"] = mover.block_id.as_str().into();
                request["anchor_block_id"] = anchor.into();
                connection.call("session.move_block", request).await?;
            } else {
                join(connection, mover, from, window, &session_id, &anchor, side).await?;
            }
            focus(connection, &session_id, &mover.block_id).await;
            Ok(Landed {
                session_id,
                home: None,
            })
        }
        Target::Window { session_id } => {
            let mut lifted = Lifted::lift(connection, mover, from, window).await?;
            if session_id != from.session_id {
                lifted.transfer(connection, &session_id).await?;
            }
            lifted.leave(connection).await;
            set_window_label(connection, &session_id, &lifted.window_id, &mover.name).await;
            focus(connection, &session_id, &mover.block_id).await;
            Ok(Landed {
                session_id,
                home: None,
            })
        }
        Target::Home => go_home(connection, mover, from, window, &root, away, home).await,
    }
}

/// Put an agent beside a block of another session.
async fn join(
    connection: &Connection,
    mover: &Mover,
    from: &SessionView,
    window: &Window,
    session_id: &str,
    anchor: &str,
    side: Direction,
) -> Result<()> {
    // Take the place first: this fails if there is no room, or no anchor.
    let mut request = beside(side);
    request["session_id"] = session_id.into();
    request["anchor_id"] = anchor.into();
    request["layout"] = stand_in(None);
    let reply = connection.call("session.new_split", request).await?;
    let holder = first_block(&reply);
    let moved = async {
        let mut lifted = Lifted::lift(connection, mover, from, window).await?;
        lifted.transfer(connection, session_id).await?;
        let swapped = swap(connection, session_id, &mover.block_id, &holder);
        // Ask for the focus at once, so that no key goes to the pane beside it.
        let focused = focus(connection, session_id, &mover.block_id);
        let swapped = swapped.await;
        focused.await;
        if swapped.is_err() {
            lifted.transfer_back(connection, session_id).await;
        }
        swapped.map(|()| lifted)
    };
    let moved = moved.await;
    // After a swap this also ends the window that the agent came in.
    dismiss(connection, session_id, &holder).await;
    moved?.leave(connection).await;
    Ok(())
}

async fn go_home(
    connection: &Connection,
    mover: &Mover,
    from: &SessionView,
    window: &Window,
    root: &str,
    away: &[Away],
    home: &str,
) -> Result<Landed> {
    let (label, view) = match mover.name == PI_NAME {
        true => {
            let sessions = list_sessions(connection).await?;
            let session = sessions.iter().find(|(_, label)| label == PI_SESSION);
            let view = match session {
                Some((session_id, _)) => used_view(connection, session_id).await?,
                None => None,
            };
            (PI_SESSION.to_string(), view)
        }
        false => agent_session(connection, root, home).await?,
    };
    let stays = view
        .as_ref()
        .is_some_and(|view| view.session_id == from.session_id);
    if stays && is_alone(window) {
        let text = format!("{} is already in {label}", mover.name);
        return Err(Refused(text).into());
    }
    let others = away.iter().filter(|other| other.block_id != mover.block_id);
    let taken = taken_names(view.as_ref(), others, root);
    let mut lifted = Lifted::lift(connection, mover, from, window).await?;
    let into = match view {
        _ if stays => from.session_id.clone(),
        Some(view) => {
            lifted.transfer(connection, &view.session_id).await?;
            view.session_id
        }
        None => {
            let created = connection.call("session.create", json!({"label": label}));
            let created = match created.await {
                Ok(reply) => text(&reply["session_id"]),
                Err(error) => {
                    lifted.put_back(connection).await;
                    return Err(error);
                }
            };
            if let Err(error) = lifted.transfer(connection, &created).await {
                end_session(connection, &created).await;
                return Err(error);
            }
            created
        }
    };
    lifted.leave(connection).await;
    // One that was started by hand has no name of its own yet.
    let keeps_name = mover.name != mover.tool && !taken.contains(&mover.name);
    let name = match keeps_name {
        true => mover.name.clone(),
        false => agents::next_name(&mover.tool, &taken),
    };
    set_window_label(connection, &into, &lifted.window_id, &name).await;
    if !keeps_name {
        let mover = Mover {
            session_id: into.clone(),
            block_id: mover.block_id.clone(),
            name: name.clone(),
            tool: mover.tool.clone(),
            root: None,
            focus_after: None,
        };
        drop(set_tag(connection, &mover, &name, root, home).await);
    }
    Ok(Landed {
        session_id: into,
        home: Some(label),
    })
}

/// Give an agent another name, wherever it is.
pub async fn rename_agent(
    connection: &Connection,
    mover: &Mover,
    name: &str,
    home: &str,
) -> Result<()> {
    let view = view_of(connection, &mover.session_id).await?;
    let Some(window) = window_with(&view, &mover.block_id) else {
        bail!("{} is no longer there", mover.name);
    };
    let root = root_of(connection, mover, home).await;
    set_tag(connection, mover, name, &root, home).await?;
    // Its window too, unless that was named for something else.
    let given = window.given_label();
    let named_for_it = given.is_none_or(|label| label == mover.name);
    if is_alone(window) && (agents::is_managed(&view.label) || named_for_it) {
        set_window_label(connection, &view.session_id, &window.window_id, name).await;
    }
    Ok(())
}

/// An agent that has a window to itself, so that it can go to another session.
struct Lifted<'a> {
    mover: &'a Mover,
    from: &'a SessionView,
    window_id: String,
    /// What keeps its place, if it shared a window with others.
    stand_in: Option<String>,
    /// The window it shared, if that was the active one.
    shared: Option<&'a str>,
    /// What keeps the session it leaves open: a shell, or a stand-in until the
    /// move is done.
    keeper: Option<(Keeper, String)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Keeper {
    Shell,
    StandIn,
}

impl<'a> Lifted<'a> {
    async fn lift(
        connection: &Connection,
        mover: &'a Mover,
        from: &'a SessionView,
        window: &'a Window,
    ) -> Result<Self> {
        if is_alone(window) {
            return Ok(Self {
                mover,
                from,
                window_id: window.window_id.clone(),
                stand_in: None,
                shared: None,
                keeper: None,
            });
        }
        let request = json!({
            "session_id": from.session_id, "window_label": mover.name, "focus": false,
            "layout": stand_in(Some(&mover.block_id)),
        });
        let reply = connection.call("session.new_window", request).await?;
        let stand_in = first_block(&reply);
        let swapped = swap(connection, &from.session_id, &mover.block_id, &stand_in).await;
        if let Err(error) = swapped {
            dismiss(connection, &from.session_id, &stand_in).await;
            return Err(error);
        }
        let is_active = from.active_window_id.as_ref() == Some(&window.window_id);
        Ok(Self {
            mover,
            from,
            window_id: text(&reply["window_id"]),
            stand_in: Some(stand_in),
            shared: is_active.then_some(window.window_id.as_str()),
            keeper: None,
        })
    }

    /// Move its window to another session. If that fails, everything is back in
    /// its place.
    async fn transfer(&mut self, connection: &Connection, to: &str) -> Result<()> {
        let session_id = &self.from.session_id;
        // A session ends with its last window. One that a person made gets a
        // shell. One for agents may end, but not before the move is done.
        if self.stand_in.is_none() && self.from.windows.len() == 1 {
            let (kind, layout) = match agents::is_managed(&self.from.label) {
                true => (Keeper::StandIn, stand_in(None)),
                false => {
                    let block_id = &self.mover.block_id;
                    let directory = working_directory(connection, session_id, block_id).await;
                    (Keeper::Shell, shell_layout(None, directory))
                }
            };
            let request = json!({"session_id": session_id, "layout": layout, "focus": false});
            let reply = connection.call("session.new_window", request).await?;
            self.keeper = Some((kind, first_block(&reply)));
        }
        let request = json!({
            "session_id": session_id, "window_id": self.window_id, "to_session_id": to,
        });
        let transferred = connection.call("session.transfer_window", request).await;
        if let Err(error) = transferred {
            self.put_back(connection).await;
            return Err(error);
        }
        Ok(())
    }

    /// Undo a transfer. If that fails too, the agent stays in its window there.
    async fn transfer_back(&self, connection: &Connection, from: &str) {
        let windows = self.from.windows.iter().map(|window| &window.window_id);
        let mut next = windows.skip_while(|window| **window != self.window_id);
        let request = json!({
            "session_id": from, "window_id": self.window_id,
            "to_session_id": self.from.session_id, "before_window_id": next.nth(1),
        });
        let transferred = connection.call("session.transfer_window", request);
        if transferred.await.is_ok() {
            self.put_back(connection).await;
        } else {
            self.leave(connection).await;
        }
    }

    /// Return it to the window it shared.
    async fn put_back(&self, connection: &Connection) {
        match &self.keeper {
            Some((Keeper::Shell, shell)) => {
                close_block(connection, &self.from.session_id, shell).await;
            }
            Some((Keeper::StandIn, keeper)) => {
                dismiss(connection, &self.from.session_id, keeper).await;
            }
            None => {}
        }
        let Some(stand_in) = &self.stand_in else {
            return;
        };
        let (session_id, block_id) = (&self.from.session_id, &self.mover.block_id);
        if swap(connection, session_id, block_id, stand_in)
            .await
            .is_ok()
        {
            dismiss(connection, session_id, stand_in).await;
        }
    }

    /// Close the gap that it left.
    async fn leave(&self, connection: &Connection) {
        let session_id = &self.from.session_id;
        if let Some(stand_in) = &self.stand_in {
            dismiss(connection, session_id, stand_in).await;
        }
        if let Some((Keeper::StandIn, keeper)) = &self.keeper {
            dismiss(connection, session_id, keeper).await;
        }
        let Some(window_id) = self.shared else {
            return;
        };
        // Focus followed it out of the window.
        let window = json!({"session_id": session_id, "window_id": window_id});
        drop(connection.call("session.focus_window", window).await);
        if let Some(block_id) = &self.mover.focus_after {
            focus(connection, session_id, block_id).await;
        }
    }
}

// ── Requests ────────────────────────────────────────────────────────────────

/// The label of a stand-in. It names the block whose place it keeps, if any.
const STAND_IN: &str = "rex-tui stand-in";

/// A program that waits in the place of a block until it gets a line. Should this
/// client be gone before the move is done, its label lets the next one clear up.
fn stand_in(place_of: Option<&str>) -> Value {
    let program = ["sh", "-c", "read -r _"].map(String::from);
    let mut layout = shell_layout(Some(program.into()), None);
    let label = match place_of {
        Some(block_id) => format!("{STAND_IN} for {block_id}"),
        None => STAND_IN.to_string(),
    };
    layout["block"]["label"] = label.into();
    layout
}

/// End a stand-in. Closing a block whose program is just starting can hold up
/// every key for a second, so let the program end by itself, out of sight.
async fn dismiss(connection: &Connection, session_id: &str, stand_in: &str) {
    let request = json!({"session_id": session_id, "block_id": stand_in});
    drop(connection.call("session.detach_block", request).await);
    let line = json!({"data": "\n"});
    drop(
        connection
            .terminal_call(session_id, stand_in, "write", line)
            .await,
    );
}

fn beside(side: Direction) -> Value {
    let direction = match side {
        Direction::Left | Direction::Right => "horizontal",
        Direction::Up | Direction::Down => "vertical",
    };
    let side = match side {
        Direction::Left | Direction::Up => "before",
        Direction::Right | Direction::Down => "after",
    };
    json!({"direction": direction, "side": side})
}

// These two send their request when they are called, not when they are awaited.

fn swap(
    connection: &Connection,
    session_id: &str,
    block: &str,
    other: &str,
) -> impl Future<Output = Result<()>> + use<> {
    let request = json!({"session_id": session_id, "block_id": block, "other_block_id": other});
    let call = connection.call("session.swap_blocks", request);
    async { call.await.map(drop) }
}

fn focus(
    connection: &Connection,
    session_id: &str,
    block_id: &str,
) -> impl Future<Output = ()> + use<> {
    let request = json!({"session_id": session_id, "block_id": block_id});
    let call = connection.call("session.focus_block", request);
    async { drop(call.await) }
}

async fn close_block(connection: &Connection, session_id: &str, block_id: &str) {
    let request = json!({"session_id": session_id, "block_id": block_id});
    drop(connection.call("block.close", request).await);
}

async fn set_window_label(connection: &Connection, session_id: &str, window_id: &str, name: &str) {
    let request = json!({"session_id": session_id, "window_id": window_id, "label": name});
    drop(connection.call("session.set_window_label", request).await);
}

async fn set_tag(
    connection: &Connection,
    mover: &Mover,
    name: &str,
    root: &str,
    home: &str,
) -> Result<()> {
    let request = json!({
        "session_id": mover.session_id, "block_id": mover.block_id,
        "label": agents::tag(name, root, home),
    });
    connection.call("session.set_block_label", request).await?;
    Ok(())
}

/// The repository that an agent belongs to.
async fn root_of(connection: &Connection, mover: &Mover, home: &str) -> String {
    if let Some(root) = &mover.root {
        return root.clone();
    }
    let place = place_of(connection, &mover.session_id, &mover.block_id, home).await;
    place.map_or_else(|| home.to_string(), |place| place.root)
}

fn window_with<'a>(view: &'a SessionView, block_id: &str) -> Option<&'a Window> {
    let holds = |window: &&Window| window.blocks().any(|block| block.block_id == block_id);
    view.windows.iter().find(holds)
}

fn is_alone(window: &Window) -> bool {
    window.blocks().count() == 1
}

fn first_block(reply: &Value) -> String {
    text(&reply["block_ids"][0])
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The names that a new agent of a repository can't have.
fn taken_names<'a>(
    view: Option<&SessionView>,
    away: impl IntoIterator<Item = &'a Away>,
    root: &str,
) -> Vec<String> {
    let mut names = view.map(window_labels).unwrap_or_default();
    let same = away
        .into_iter()
        .filter(|agent| agent.root.as_deref() == Some(root));
    names.extend(same.map(|agent| agent.name.clone()));
    names
}

// ── Repositories ────────────────────────────────────────────────────────────

/// The directory of a terminal's foreground program, for `#{pane_current_path}`.
pub async fn working_directory(
    connection: &Connection,
    session_id: &str,
    block_id: &str,
) -> Option<String> {
    let process = connection
        .terminal_call(session_id, block_id, "process", json!({}))
        .await
        .ok()?;
    let directory = process["foreground"]["cwd"]
        .as_str()
        .or(process["child"]["cwd"].as_str());
    directory.map(str::to_string)
}

/// Where an agent works.
pub struct Place {
    pub directory: String,
    /// The repository that holds the directory, or else the directory.
    pub root: String,
}

impl Place {
    pub fn at(directory: &str) -> Self {
        Self {
            directory: directory.to_string(),
            root: directory.to_string(),
        }
    }
}

/// Where a terminal is. Rex looks for the repository, as it can be on another
/// machine.
pub async fn place_of(
    connection: &Connection,
    session_id: &str,
    block_id: &str,
    home: &str,
) -> Option<Place> {
    let directory = working_directory(connection, session_id, block_id).await?;
    let mut place = Place::at(&directory);
    let mut at = directory.trim_end_matches('/');
    // A repository of dotfiles in the home directory doesn't hold the projects.
    while !at.is_empty() && (at != home || at == directory) {
        let args = json!({"path": format!("{at}/.git"), "limit": 1});
        let reply = connection.terminal_call(session_id, block_id, "list_dir", args);
        // In a worktree `.git` is a file.
        let Ok(reply) = reply.await else {
            break;
        };
        if matches!(reply["status"].as_str(), Some("ok" | "not_dir")) {
            place.root = at.to_string();
            break;
        }
        at = at.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    Some(place)
}

/// The label for a repository's agent session, and the session if there is one.
async fn agent_session(
    connection: &Connection,
    root: &str,
    home: &str,
) -> Result<(String, Option<SessionView>)> {
    let sessions = list_sessions(connection).await?;
    let mut labels = agents::repository_labels(root);
    let last = labels.pop().unwrap_or_default();
    for label in labels {
        let Some((session_id, _)) = sessions.iter().find(|(_, other)| *other == label) else {
            return Ok((label, None));
        };
        let Some(view) = used_view(connection, session_id).await? else {
            return Ok((label, None));
        };
        // Another repository can have the same name.
        if is_session_of(connection, &view, root, home).await {
            return Ok((label, Some(view)));
        }
    }
    let session = sessions.iter().find(|(_, other)| *other == last);
    let view = match session {
        Some((session_id, _)) => used_view(connection, session_id).await?,
        None => None,
    };
    Ok((last, view))
}

/// Whether the agents in a session belong to the repository at `root`.
async fn is_session_of(
    connection: &Connection,
    view: &SessionView,
    root: &str,
    home: &str,
) -> bool {
    let root_in = |block: &Block| agents::read_tag(&block.label, home)?.1;
    if view.blocks().any(|b| root_in(b).as_deref() == Some(root)) {
        return true;
    }
    // Agents that came here from elsewhere don't count.
    let untagged = view.blocks().find(|block| root_in(block).is_none());
    let Some(block) = untagged else {
        return false;
    };
    let place = place_of(connection, &view.session_id, &block.block_id, home).await;
    place.is_none_or(|place| place.root == root)
}

/// The view of a session for agents, unless it is empty. Then a client may be
/// about to end it, which would end an agent that goes there now as well.
async fn used_view(connection: &Connection, session_id: &str) -> Result<Option<SessionView>> {
    let view = view_of(connection, session_id).await?;
    if view.windows.is_empty() {
        end_session(connection, session_id).await;
        return Ok(None);
    }
    Ok(Some(view))
}

/// End a session that should be empty. If it isn't after all, it can be brought
/// back. Another client may have been faster.
pub async fn end_session(connection: &Connection, session_id: &str) {
    let request = json!({"session_id": session_id, "undoable": true});
    drop(connection.call("session.destroy", request).await);
}

pub async fn view_of(connection: &Connection, session_id: &str) -> Result<SessionView> {
    let view = connection.call("session.view", json!({"session_id": session_id}));
    Ok(serde_json::from_value(view.await?)?)
}

fn window_labels(view: &SessionView) -> Vec<String> {
    let windows = view.windows.iter();
    windows.map(|window| window.label.clone()).collect()
}

/// Start an agent in a window of its repository's session. Returns that session.
/// `away` has the names of the agents that are shown elsewhere.
pub async fn start_agent(
    connection: &Connection,
    tool: &str,
    place: &Place,
    away: &[Away],
    home: &str,
) -> Result<String> {
    let (label, view) = agent_session(connection, &place.root, home).await?;
    let taken = taken_names(view.as_ref(), away, &place.root);
    let name = agents::next_name(tool, &taken);
    let mut layout = shell_layout(Some(vec![tool.to_string()]), Some(place.directory.clone()));
    layout["block"]["label"] = agents::tag(&name, &place.root, home).into();
    match view {
        Some(view) => {
            let request = json!({
                "session_id": view.session_id, "window_label": name, "layout": layout,
            });
            connection.call("session.new_window", request).await?;
            Ok(view.session_id)
        }
        None => {
            let window = json!({"window_label": name, "layout": layout});
            let request = json!({"label": label, "initial_windows": [window]});
            let reply = connection.call("session.create", request).await?;
            Ok(reply["session_id"].as_str().unwrap_or_default().to_string())
        }
    }
}

/// Move the agents that other versions started into the sessions of their
/// repositories, still running, except in the session on screen. Returns how
/// many moved.
pub async fn sort_agents(connection: &Connection, shown: &str, home: &str) -> Result<usize> {
    let mut moved = 0;
    for (session_id, label) in list_sessions(connection).await? {
        let own_name = agents::numbered_name(&label);
        if session_id == shown || own_name.is_none() && label != OLD_SHARED_SESSION {
            continue;
        }
        // A session can end meanwhile.
        let Ok(view) = view_of(connection, &session_id).await else {
            continue;
        };
        if own_name.is_some() && view.windows.len() > 1 {
            // Someone made more of it than an agent's session.
            continue;
        }
        let mut left = view.windows.len();
        for window in &view.windows {
            let name = own_name.unwrap_or(&window.label);
            let (Some(tool), Some(block)) = (agents::tool_of(name), &window.focused_block_id)
            else {
                continue;
            };
            let Some(place) = place_of(connection, &session_id, block, home).await else {
                continue;
            };
            if sort_agent(connection, &session_id, window, (name, tool), &place, home)
                .await
                .is_ok()
            {
                moved += 1;
                left -= 1;
            }
        }
        if left == 0 {
            let session = json!({"session_id": session_id});
            drop(connection.call("session.destroy", session).await);
        }
    }
    Ok(moved)
}

async fn sort_agent(
    connection: &Connection,
    from: &str,
    window: &Window,
    (name, tool): (&str, &str),
    place: &Place,
    home: &str,
) -> Result<()> {
    let (label, view) = agent_session(connection, &place.root, home).await?;
    let is_new = view.is_none();
    let (into, labels) = match view {
        Some(view) => (view.session_id.clone(), window_labels(&view)),
        None => {
            let reply = connection.call("session.create", json!({"label": label}));
            let session_id = reply.await?["session_id"].as_str().map(str::to_string);
            (session_id.unwrap_or_default(), Vec::new())
        }
    };
    let request = json!({
        "session_id": from, "window_id": window.window_id, "to_session_id": into,
    });
    if let Err(error) = connection.call("session.transfer_window", request).await {
        if is_new {
            let session = json!({"session_id": into});
            drop(connection.call("session.destroy", session).await);
        }
        return Err(error);
    }
    let name = match labels.iter().any(|label| label == name) {
        true => agents::next_name(tool, &labels),
        false => name.to_string(),
    };
    let request = json!({"session_id": into, "window_id": window.window_id, "label": name});
    connection.call("session.set_window_label", request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_for_a_person() {
        let reason = |code: &str, message: &str| {
            why(&anyhow::Error::new(RexError {
                code: code.into(),
                message: message.into(),
            }))
        };
        for (code, message, text) in [
            (
                "conflict",
                "limit reached: window window:01-ab would have 65 panes, more than its maximum of 64",
                "that window has no room for more panes",
            ),
            (
                "session_not_found",
                "session session:01-ab",
                "the session has ended",
            ),
            (
                "not_found",
                "block block:01-ab",
                "the pane or window there is gone",
            ),
            (
                "conflict",
                "block block:01-ab is being moved",
                "block is being moved",
            ),
        ] {
            assert_eq!(reason(code, message), text);
        }
        assert_eq!(why(&anyhow::anyhow!("connection lost")), "connection lost");
    }
}
