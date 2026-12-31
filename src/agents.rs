//! Coding-agent state, with the same names, order and icons as tmux-argos.
//! Rex servers track OSC 7501 program status themselves, so no daemon is needed.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::Value;

pub const LAUNCHABLE: &[&str] = &["pi", "codex", "claude"];
/// Sessions with this prefix are managed: they open in a popup.
pub const SESSION_PREFIX: &str = "agent-";
pub const BLOCKED_ICON: &str = "●";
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
            State::Blocked => "🔴 blocked",
            State::Done => "🔵 done   ",
            State::Idle => "🟢 idle   ",
            State::Working => "🟡 working",
            State::Unknown => "⚪ unknown",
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
}

#[derive(Default)]
pub struct Agents {
    pub by_block: HashMap<String, Agent>,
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
        let records = status["records"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let reported = records
            .iter()
            .find_map(|record| known_tool(record["effective_app"].as_str()));
        let foreground = &process["foreground"];
        let running = ["script", "argv0", "name"]
            .iter()
            .find_map(|field| known_tool(foreground[field].as_str()));
        let Some(tool) = reported.or(running) else {
            self.by_block.remove(block_id);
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
        let previous = self.by_block.get(block_id);
        let was = previous.map_or(State::Unknown, |agent| agent.state);
        let state = match (reported, was) {
            (State::Done, _) if visible => State::Idle,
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
        };
        self.by_block.insert(block_id.to_string(), agent);
    }

    pub fn mark_seen(&mut self, block_id: &str) {
        if let Some(agent) = self.by_block.get_mut(block_id)
            && agent.state == State::Done
        {
            agent.state = State::Idle;
            agent.changed = Instant::now();
        }
    }

    fn count(&self, state: State) -> usize {
        self.by_block
            .values()
            .filter(|agent| agent.state == state)
            .count()
    }

    pub fn any_working(&self) -> bool {
        self.count(State::Working) > 0
    }

    /// The status-line fragment, such as `agents 1● 2🌕 1✓`.
    pub fn summary(&self, frame: usize) -> String {
        let icons = [
            (State::Blocked, BLOCKED_ICON),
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

fn known_tool(name: Option<&str>) -> Option<&'static str> {
    let name = name?.rsplit('/').next()?.to_lowercase();
    let name = name.split(['.', '-', ' ']).next()?;
    LAUNCHABLE.iter().copied().find(|tool| *tool == name)
}

/// The label for a new managed session: the lowest number no session uses.
pub fn next_label<'a>(tool: &str, labels: impl Iterator<Item = &'a str> + Clone) -> String {
    (1..)
        .map(|number| format!("{SESSION_PREFIX}{tool}-{number}"))
        .find(|candidate| !labels.clone().any(|label| label == candidate))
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
    fn labels_reuse_the_lowest_free_number() {
        let labels = ["agent-pi-1", "agent-pi-3", "agent-codex-2"];
        assert_eq!(next_label("pi", labels.iter().copied()), "agent-pi-2");
    }
}
