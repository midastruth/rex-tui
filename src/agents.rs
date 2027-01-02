//! Coding-agent state, with the same names, order and icons as tmux-argos.
//! Rex servers track OSC 7501 program status themselves, so no daemon is needed.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const LAUNCHABLE: &[&str] = &["pi", "codex", "claude"];
/// Sessions with this prefix are managed: they open in a popup. Each repository
/// has one, such as `agent-rex-tui`, with a window for each of its agents.
pub const SESSION_PREFIX: &str = "agent-";
/// A preview of this version put the agents of all repositories in this session.
pub const OLD_SHARED_SESSION: &str = "agents";
/// The session of the Pi popup, and the name of the agent in it.
pub const PI_SESSION: &str = "agent-pi-alyn";
pub const PI_NAME: &str = "pi-alyn";
/// How long a block's label can be.
const TAG_LENGTH: usize = 128;
/// An agent that moves to another session closes in the old one. What it did is
/// kept this long for when it shows up again.
const MOVE_TIME: Duration = Duration::from_secs(60);
const WORKING_FRAMES: &[&str] = &["🌑", "🌒", "🌓", "🌔", "🌕", "🌖", "🌗", "🌘"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Blocked,
    Done,
    Idle,
    Working,
    Unknown,
}

impl State {
    /// Sort order in the picker: what needs attention comes first.
    pub fn rank(self) -> u8 {
        match self {
            State::Blocked => 0,
            State::Done => 1,
            State::Idle | State::Unknown => 2,
            State::Working => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            State::Blocked => "blocked",
            State::Done => "done",
            State::Idle => "idle",
            State::Working => "working",
            State::Unknown => "unknown",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            State::Blocked => "needs input",
            State::Done => "finished, unseen",
            State::Idle => "waiting for prompt",
            State::Working => "actively running",
            State::Unknown => "no reported status",
        }
    }
}

pub struct Agent {
    pub session_id: String,
    pub tool: String,
    pub state: State,
    pub changed: Instant,
    pub cwd: String,
    /// Whether the terminal is only for the agent, and not for a shell that runs
    /// it.
    pub owns_terminal: bool,
}

#[derive(Default)]
pub struct Agents {
    pub by_block: HashMap<String, Agent>,
    /// Blocks that still report work as done after the person has seen it.
    seen: HashSet<String>,
    /// Agents whose blocks closed just now, and whether they had been seen.
    closed: HashMap<String, (Instant, Agent, bool)>,
    /// Agents in no window. Rex keeps a closed pane running for a minute, so that
    /// it can be brought back, but to the person it is gone.
    unplaced: HashMap<String, Agent>,
}

impl Agents {
    /// Record what a terminal runs and reports. `visible` is whether the person
    /// is looking at it, which decides if finished work counts as unseen.
    pub fn update(
        &mut self,
        session_id: &str,
        block_id: &str,
        process: &Value,
        status: &Value,
        visible: bool,
    ) {
        let unplaced = self.unplaced.remove(block_id);
        // One that another session reports has moved there.
        let stays_unplaced = unplaced
            .as_ref()
            .is_some_and(|agent| agent.session_id == session_id);
        if let Some(agent) = unplaced {
            self.by_block.insert(block_id.to_string(), agent);
        }
        let records = status["records"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let reported = records
            .iter()
            .find_map(|record| known_tool(record["effective_app"].as_str()));
        let foreground = &process["foreground"];
        let Some(tool) = reported.or(runs_tool(foreground)) else {
            self.remove(block_id);
            return;
        };
        let root = records
            .iter()
            .find(|record| record["id"].as_str().unwrap_or("").is_empty());
        let reported = match root.and_then(|record| record["state"].as_str()) {
            None => State::Unknown,
            Some("blocked" | "error") => State::Blocked,
            Some("working") => State::Working,
            Some("done") => State::Done,
            Some(_) => State::Idle,
        };
        if let Some((_, agent, seen)) = self.closed.remove(block_id)
            && !self.by_block.contains_key(block_id)
        {
            self.by_block.insert(block_id.to_string(), agent);
            if seen {
                self.seen.insert(block_id.to_string());
            }
        }
        // A script can hide its name. Then the process that reported tells.
        let child = process["child"]["pid"].as_u64();
        let reported_itself = child.is_some()
            && records
                .iter()
                .any(|record| record["owner"]["pid"].as_u64() == child);
        let previous = self.by_block.get(block_id);
        let was = previous.map_or(State::Unknown, |agent| agent.state);
        if reported != State::Done {
            self.seen.remove(block_id);
        } else if visible {
            self.seen.insert(block_id.to_string());
        }
        let state = match (reported, was) {
            (State::Done, _) if self.seen.contains(block_id) => State::Idle,
            (State::Idle, State::Working | State::Blocked | State::Done) if !visible => State::Done,
            (state, _) => state,
        };
        let changed = previous
            .filter(|agent| agent.state == state)
            .map_or_else(Instant::now, |agent| agent.changed);
        let agent = Agent {
            session_id: session_id.to_string(),
            tool: tool.to_string(),
            state,
            changed,
            cwd: foreground["cwd"].as_str().unwrap_or_default().to_string(),
            owns_terminal: reported_itself || runs_tool(&process["child"]).is_some(),
        };
        match stays_unplaced {
            true => {
                self.by_block.remove(block_id);
                self.unplaced.insert(block_id.to_string(), agent)
            }
            false => self.by_block.insert(block_id.to_string(), agent),
        };
    }

    /// Learn which blocks are in the windows of a session.
    pub fn place(&mut self, session_id: &str, is_placed: impl Fn(&str) -> bool) {
        let here = |agent: &Agent| agent.session_id == session_id;
        let gone = self
            .by_block
            .extract_if(|block_id, agent| here(agent) && !is_placed(block_id));
        let gone: Vec<_> = gone.collect();
        let back = self
            .unplaced
            .extract_if(|block_id, agent| here(agent) && is_placed(block_id));
        self.by_block.extend(back);
        self.unplaced.extend(gone);
    }

    /// Whether a session has agents, in a window or not.
    pub fn any_in(&self, session_id: &str) -> bool {
        let mut agents = self.by_block.values().chain(self.unplaced.values());
        agents.any(|agent| agent.session_id == session_id)
    }

    pub fn leave_session(&mut self, session_id: &str) {
        self.by_block
            .retain(|_, agent| agent.session_id != session_id);
        self.unplaced
            .retain(|_, agent| agent.session_id != session_id);
    }

    /// Returns whether there was finished work that had not been seen.
    pub fn mark_seen(&mut self, block_id: &str) -> bool {
        let Some(agent) = self.by_block.get_mut(block_id) else {
            return false;
        };
        if agent.state != State::Done {
            return false;
        }
        agent.state = State::Idle;
        agent.changed = Instant::now();
        self.seen.insert(block_id.to_string());
        true
    }

    /// A block closed: it ended, or it moved to another session.
    pub fn close(&mut self, block_id: &str) {
        let now = Instant::now();
        self.closed
            .retain(|_, (since, ..)| now.duration_since(*since) < MOVE_TIME);
        let seen = self.seen.remove(block_id);
        let unplaced = self.unplaced.remove(block_id);
        if let Some(agent) = self.by_block.remove(block_id).or(unplaced) {
            self.closed.insert(block_id.to_string(), (now, agent, seen));
        }
    }

    pub fn remove(&mut self, block_id: &str) {
        self.by_block.remove(block_id);
        self.unplaced.remove(block_id);
        self.seen.remove(block_id);
    }

    /// Forget the agents, but not what the person has seen of them.
    pub fn clear(&mut self) {
        self.by_block.clear();
        self.unplaced.clear();
    }

    fn count(&self, state: State) -> usize {
        self.by_block
            .values()
            .filter(|agent| agent.state == state)
            .count()
    }

    /// What the agent in a session that needs attention most does.
    pub fn state_of(&self, session_id: &str) -> Option<State> {
        let agents = self.by_block.values();
        agents
            .filter(|agent| agent.session_id == session_id && agent.state != State::Unknown)
            .map(|agent| agent.state)
            .min_by_key(|state| state.rank())
    }

    pub fn any_working(&self) -> bool {
        self.count(State::Working) > 0
    }

    /// The status-line fragment, such as `agents 1● 2🌕 1✓`.
    pub fn summary(&self, frame: usize) -> String {
        let icons = [
            (State::Blocked, "●"),
            (State::Working, WORKING_FRAMES[frame % WORKING_FRAMES.len()]),
            (State::Done, "✓"),
        ];
        let mut summary = String::new();
        for (state, icon) in icons {
            let count = self.count(state);
            if count > 0 {
                summary.push_str(&format!(" {count}{icon}"));
            }
        }
        if summary.is_empty() {
            summary
        } else {
            format!("agents{summary}")
        }
    }
}

/// The tool that a process is, as a program or as a script.
fn runs_tool(process: &Value) -> Option<&'static str> {
    ["script", "argv0", "name"]
        .iter()
        .find_map(|field| known_tool(process[field].as_str()))
}

fn known_tool(name: Option<&str>) -> Option<&'static str> {
    let name = name?.rsplit('/').next()?.to_lowercase();
    let name = name.split(['.', '-', ' ']).next()?;
    LAUNCHABLE.iter().copied().find(|tool| *tool == name)
}

/// Whether a session with this label is for agents, which open in a popup.
pub fn is_managed(label: &str) -> bool {
    label.starts_with(SESSION_PREFIX)
}

/// The tool in an agent's name, such as `pi` in `pi-1`.
pub fn tool_of(name: &str) -> Option<&str> {
    let (tool, number) = name.split_once('-')?;
    let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    (LAUNCHABLE.contains(&tool) && is_number).then_some(tool)
}

/// The agent's name, such as `pi-1`, if an earlier version gave it a session.
pub fn numbered_name(label: &str) -> Option<&str> {
    let name = label.strip_prefix(SESSION_PREFIX)?;
    tool_of(name).map(|_| name)
}

/// Labels for the session of the repository at `root`, the best one first. A
/// longer one tells repositories with the same name apart.
pub fn repository_labels(root: &str) -> Vec<String> {
    let parts: Vec<&str> = root.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return vec![format!("{SESSION_PREFIX}/")];
    }
    (0..parts.len())
        .rev()
        .map(|start| format!("{SESSION_PREFIX}{}", parts[start..].join("/")))
        .collect()
}

/// The label of an agent's block, such as `pi-1 @ ~/src/web`. It says which
/// repository the agent belongs to, wherever it is shown. Rex keeps it, so every
/// client can read it.
pub fn tag(name: &str, root: &str, home: &str) -> String {
    let name = name.replace(" @ ", " ");
    let name: String = name.chars().take(TAG_LENGTH / 2).collect();
    let tag = format!("{name} @ {}", short_path(root, home));
    if tag.chars().count() <= TAG_LENGTH {
        return tag;
    }
    // Too long to be found again: then the agent's directory has to tell.
    let room = TAG_LENGTH - name.chars().count() - 4;
    let skipped = root.chars().count() - room;
    format!(
        "{name} @ …{}",
        root.chars().skip(skipped).collect::<String>()
    )
}

/// The name and the repository in an agent's label.
pub fn read_tag(label: &str, home: &str) -> Option<(String, Option<String>)> {
    let (name, path) = label.split_once(" @ ")?;
    let root = match path.chars().next()? {
        '/' => Some(path.to_string()),
        '~' => Some(format!("{home}{}", &path[1..])),
        '…' => None,
        _ => return None,
    };
    Some((name.to_string(), root))
}

/// A path with `~` for the home directory.
pub fn short_path(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_string(),
    }
}

/// The name for a new agent: the lowest number no other has.
pub fn next_name(tool: &str, names: &[String]) -> String {
    (1..)
        .map(|number| format!("{tool}-{number}"))
        .find(|candidate| !names.contains(candidate))
        .unwrap_or_default()
}

pub fn humanize(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report(agents: &mut Agents, state: &str, visible: bool) -> State {
        let process = json!({"foreground": {"name": "node", "script": "/opt/bin/pi", "cwd": "/w"}});
        let status = json!({"records": [{"state": state}]});
        agents.update("s", "b", &process, &status, visible);
        agents.by_block["b"].state
    }

    #[test]
    fn finished_work_is_done_until_seen() {
        let mut agents = Agents::default();
        assert_eq!(report(&mut agents, "working", false), State::Working);
        assert_eq!(report(&mut agents, "idle", false), State::Done);
        assert_eq!(report(&mut agents, "idle", false), State::Done);
        assert_eq!(agents.summary(0), "agents 1✓");
        agents.mark_seen("b");
        assert_eq!(report(&mut agents, "idle", false), State::Idle);
        assert_eq!(agents.summary(0), "");
    }

    #[test]
    fn work_that_finishes_in_view_is_never_done() {
        let mut agents = Agents::default();
        report(&mut agents, "working", true);
        assert_eq!(report(&mut agents, "done", true), State::Idle);
    }

    #[test]
    fn seen_work_stays_seen_while_it_is_reported() {
        let mut agents = Agents::default();
        report(&mut agents, "working", true);
        report(&mut agents, "done", true);
        assert_eq!(report(&mut agents, "done", false), State::Idle);
        // The next work that finishes is news again.
        report(&mut agents, "working", false);
        assert_eq!(report(&mut agents, "done", false), State::Done);
        assert!(agents.mark_seen("b"));
        assert!(!agents.mark_seen("b"));
        assert_eq!(report(&mut agents, "done", false), State::Idle);
        // After a lost connection too.
        agents.clear();
        assert_eq!(report(&mut agents, "done", false), State::Idle);
    }

    #[test]
    fn an_agent_that_moves_keeps_its_state() {
        let mut agents = Agents::default();
        report(&mut agents, "working", false);
        report(&mut agents, "idle", false);
        let changed = agents.by_block["b"].changed;
        agents.close("b");
        assert!(agents.by_block.is_empty());
        assert_eq!(report(&mut agents, "idle", false), State::Done);
        assert_eq!(agents.by_block["b"].changed, changed);
        // Also that its work was seen.
        report(&mut agents, "done", true);
        agents.close("b");
        assert_eq!(report(&mut agents, "done", false), State::Idle);
        // A new agent in the same terminal starts afresh.
        report(&mut agents, "working", false);
        agents.remove("b");
        assert_eq!(report(&mut agents, "idle", false), State::Idle);
    }

    #[test]
    fn a_closed_agent_is_gone_until_it_is_brought_back() {
        let mut agents = Agents::default();
        report(&mut agents, "working", false);
        agents.place("s", |_| false);
        assert!(agents.by_block.is_empty() && agents.any_in("s"));
        // It still runs for a while.
        let process = json!({"foreground": {"script": "/opt/bin/pi"}});
        let status = json!({"records": [{"state": "idle"}]});
        agents.update("s", "b", &process, &status, false);
        assert!(agents.by_block.is_empty());
        agents.place("other", |_| true);
        assert!(agents.by_block.is_empty());
        agents.place("s", |block_id| block_id == "b");
        assert!(agents.by_block["b"].state == State::Done);
        // One that went to another session closes here.
        agents.place("s", |_| false);
        agents.close("b");
        assert!(!agents.any_in("s"));
        assert_eq!(report(&mut agents, "idle", false), State::Done);
    }

    #[test]
    fn a_tag_says_where_an_agent_belongs() {
        for (root, tag_of_it) in [
            ("/home/me/src/web", "pi-1 @ ~/src/web"),
            ("/home/me", "pi-1 @ ~"),
            ("/home/mel/web", "pi-1 @ /home/mel/web"),
            ("/srv/a @ b", "pi-1 @ /srv/a @ b"),
        ] {
            assert_eq!(tag("pi-1", root, "/home/me"), tag_of_it);
            let read = read_tag(tag_of_it, "/home/me");
            assert_eq!(read, Some(("pi-1".into(), Some(root.into()))));
        }
        for label in ["shell", "me @ work", "pi @ "] {
            assert_eq!(read_tag(label, "/home/me"), None, "{label}");
        }
        let long = tag("审查", &format!("/srv/{}", "目录/".repeat(60)), "/home/me");
        assert_eq!(long.chars().count(), TAG_LENGTH);
        assert_eq!(read_tag(&long, "/home/me"), Some(("审查".into(), None)));
    }

    #[test]
    fn a_shell_that_runs_an_agent_is_not_the_agents_terminal() {
        let owns = |child: Value, owner: u64| {
            let process = json!({"child": child, "foreground": {"pid": 7, "name": "bash"}});
            let status = json!({"records": [
                {"state": "idle", "effective_app": "pi", "owner": {"pid": owner}},
            ]});
            let mut agents = Agents::default();
            agents.update("s", "b", &process, &status, false);
            agents.by_block["b"].owns_terminal
        };
        assert!(owns(json!({"pid": 7, "name": "bash"}), 7));
        assert!(owns(json!({"pid": 5, "script": "/opt/bin/pi"}), 7));
        assert!(!owns(json!({"pid": 5, "name": "bash"}), 7));
        assert!(!owns(json!(null), 7));
    }

    #[test]
    fn other_programs_are_not_agents() {
        let mut agents = Agents::default();
        report(&mut agents, "working", false);
        agents.update(
            "s",
            "b",
            &json!({"foreground": {"name": "pip"}}),
            &json!({}),
            false,
        );
        assert!(agents.by_block.is_empty());
    }

    #[test]
    fn names_reuse_the_lowest_free_number() {
        let names = ["pi-1", "pi-3", "codex-2"].map(String::from);
        assert_eq!(next_name("pi", &names), "pi-2");
    }

    #[test]
    fn repositories_with_the_same_name_get_different_labels() {
        let labels = repository_labels("/home/me/web");
        assert_eq!(labels, ["agent-web", "agent-me/web", "agent-home/me/web"]);
        assert_eq!(repository_labels("/"), ["agent-/"]);
    }

    #[test]
    fn only_numbered_agent_sessions_are_moved() {
        assert_eq!(numbered_name("agent-pi-12"), Some("pi-12"));
        for label in [
            "agent-pi-alyn",
            "agent-pi-",
            "agent-vim-1",
            "agents",
            "pi-1",
        ] {
            assert_eq!(numbered_name(label), None, "{label}");
        }
    }
}
