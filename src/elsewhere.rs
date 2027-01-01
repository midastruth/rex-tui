//! The sessions of the servers that are not on screen, for the list of all
//! sessions. Their connections stay open for a while, so that the list shows at
//! once the next time, and going to a session there doesn't wait for SSH.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::agents::Agents;
use crate::app::{Opened, list_sessions, read_sessions};
use crate::layout::SessionView;
use crate::proto::Connection;
use crate::server::Server;

/// A connection that doesn't answer for so long is opened again.
const ANSWER_TIME: Duration = Duration::from_secs(5);
/// How long connections stay open after the list was last used.
const KEEP_TIME: Duration = Duration::from_secs(600);

/// Goes along when the client moves to another server.
#[derive(Default)]
pub struct Elsewhere {
    pub hosts: Vec<Server>,
    /// The servers shown so far, as these need not be saved hosts.
    visited: Vec<Server>,
    pub peers: Vec<Peer>,
    /// The sessions shown so far, the last one first. IDs are unique everywhere.
    recent: Vec<String>,
    last_use: Option<Instant>,
}

/// A server other than the one on screen.
pub struct Peer {
    pub server: Server,
    pub opened: Option<Opened>,
    /// A `look` is under way.
    pub busy: bool,
    /// Why it can't be reached.
    pub problem: Option<String>,
    pub instance: String,
    pub sessions: Vec<(String, String)>,
    pub views: HashMap<String, SessionView>,
    pub directories: HashMap<String, String>,
    pub agents: Agents,
}

/// What a server holds.
pub struct Survey {
    instance: String,
    sessions: Vec<(String, String)>,
    views: Vec<SessionView>,
    terminals: Vec<Terminal>,
}

struct Terminal {
    session_id: String,
    block_id: String,
    process: Value,
    status: Value,
}

impl Elsewhere {
    /// Keep the server that was on screen.
    pub fn left(&mut self, peer: Peer) {
        self.peers.push(peer);
        self.used();
    }

    pub fn close(&self) {
        let opened = self.peers.iter().filter_map(|peer| peer.opened.as_ref());
        opened.for_each(|opened| opened.connection.close());
    }

    pub fn arrived(&mut self, current: &Server) {
        // What was under way reported to the state for the last server.
        for peer in &mut self.peers {
            peer.busy = false;
        }
        if !self.visited.contains(current) {
            self.visited.push(current.clone());
        }
        self.update_peers(current);
    }

    /// Have a peer for each known server but the current one.
    pub fn update_peers(&mut self, current: &Server) {
        let mut wanted: Vec<Server> = Vec::new();
        let known = std::iter::once(Server::this_machine())
            .chain(self.hosts.iter().cloned())
            .chain(self.visited.iter().cloned());
        for server in known {
            let is_same = |other: &Server| other.shares_address(&server);
            if !is_same(current) && !wanted.iter().any(is_same) {
                wanted.push(server);
            }
        }
        let mut before = std::mem::take(&mut self.peers);
        for server in wanted {
            // It can have got another name.
            let known = before
                .iter()
                .position(|peer| peer.server.shares_address(&server));
            self.peers.push(match known {
                Some(index) => Peer {
                    server,
                    ..before.swap_remove(index)
                },
                None => Peer::new(server),
            });
        }
    }

    /// The peer for a server, also when its host got another name meanwhile.
    pub fn peer(&mut self, server: &Server) -> Option<&mut Peer> {
        let mut peers = self.peers.iter_mut();
        peers.find(|peer| peer.server.shares_address(server))
    }

    /// The peers to list. Two addresses can lead to one server.
    pub fn distinct_peers(&self, current_instance: &str) -> Vec<&Peer> {
        let mut instances = HashSet::from([current_instance]);
        let mut peers: Vec<&Peer> = self.peers.iter().collect();
        peers.retain(|peer| peer.instance.is_empty() || instances.insert(&peer.instance));
        peers
    }

    pub fn session_shown(&mut self, session_id: &str) {
        self.recent.retain(|other| other != session_id);
        self.recent.insert(0, session_id.to_string());
    }

    /// Sorts sessions by when they were last shown, those never shown last.
    pub fn age(&self, session_id: &str) -> usize {
        let position = self.recent.iter().position(|other| other == session_id);
        position.unwrap_or(usize::MAX)
    }

    pub fn used(&mut self) {
        self.last_use = Some(Instant::now());
    }

    /// Close the connections if the list was not used for long.
    pub fn close_unused(&mut self) {
        if self.last_use.is_some_and(|at| at.elapsed() > KEEP_TIME) {
            self.last_use = None;
            for peer in &mut self.peers {
                peer.opened = None;
            }
        }
    }
}

impl Peer {
    pub fn new(server: Server) -> Self {
        Self {
            server,
            opened: None,
            busy: false,
            problem: None,
            instance: String::new(),
            sessions: Vec::new(),
            views: HashMap::new(),
            directories: HashMap::new(),
            agents: Agents::default(),
        }
    }

    pub fn looked(&mut self, result: Result<(Option<Opened>, Survey)>) {
        self.busy = false;
        let (opened, survey) = match result {
            Ok(result) => result,
            Err(error) => {
                *self = Self::new(self.server.clone());
                self.problem = Some(format!("{error:#}"));
                return;
            }
        };
        if opened.is_some() {
            self.opened = opened;
        }
        if let Some(opened) = &mut self.opened {
            opened.forget_events();
        }
        self.problem = None;
        self.instance = survey.instance;
        self.sessions = survey.sessions;
        let views = survey.views.into_iter();
        self.views = views.map(|view| (view.session_id.clone(), view)).collect();
        let open: HashSet<&String> = survey.terminals.iter().map(|t| &t.block_id).collect();
        self.agents.by_block.retain(|block, _| open.contains(block));
        self.directories.clear();
        for terminal in survey.terminals {
            let (session, block) = (&terminal.session_id, &terminal.block_id);
            let (process, status) = (&terminal.process, &terminal.status);
            self.agents.update(session, block, process, status, false);
            let foreground = process["foreground"]["cwd"].as_str();
            if let Some(directory) = foreground.or(process["child"]["cwd"].as_str()) {
                self.directories
                    .insert(terminal.block_id, directory.to_string());
            }
        }
    }
}

/// See what a server holds, connecting first if there is no working connection.
/// Returns the connection if it is a new one.
pub async fn look(
    server: Server,
    connection: Option<Connection>,
) -> Result<(Option<Opened>, Survey)> {
    if let Some(connection) = connection
        && let Ok(Ok(survey)) = tokio::time::timeout(ANSWER_TIME, survey(&connection)).await
    {
        return Ok((None, survey));
    }
    // Looking must not start servers.
    let opened = Opened::open(server, false).await?;
    let survey = tokio::time::timeout(ANSWER_TIME, survey(&opened.connection))
        .await
        .context("no answer")??;
    Ok((Some(opened), survey))
}

/// Whether a connection still works and its server still has the session.
pub async fn has_session(connection: &Connection, session_id: &str) -> Result<bool> {
    let sessions = tokio::time::timeout(ANSWER_TIME, list_sessions(connection))
        .await
        .context("no answer")??;
    Ok(sessions.iter().any(|(id, _)| id == session_id))
}

/// The ID of a server process.
pub async fn instance(connection: &Connection) -> Result<String> {
    let status = connection.call("server.status", json!({})).await?;
    let instance = status["instance_id"].as_str();
    Ok(instance.unwrap_or_default().to_string())
}

async fn survey(connection: &Connection) -> Result<Survey> {
    let instance = instance(connection).await?;
    // Without this, the server refuses questions about sessions. The events that
    // come with it are not needed, so ask for the fewest.
    let scope = json!({"event_scope": "session"});
    let sessions = read_sessions(&connection.call("session.attach_all", scope).await?);
    // Ask for everything before waiting for the first answer. Sessions and
    // terminals can end meanwhile, which leaves them out.
    let calls: Vec<_> = sessions
        .iter()
        .map(|(id, _)| connection.call("session.view", json!({"session_id": id})))
        .collect();
    let mut views: Vec<SessionView> = Vec::new();
    for call in calls {
        if let Ok(view) = call.await {
            views.extend(serde_json::from_value::<SessionView>(view));
        }
    }
    let mut calls = Vec::new();
    for view in &views {
        for block in view.blocks() {
            let (session, block) = (view.session_id.clone(), block.block_id.clone());
            let process = connection.terminal_call(&session, &block, "process", json!({}));
            let status = connection.terminal_call(&session, &block, "program_status", json!({}));
            calls.push((session, block, process, status));
        }
    }
    let mut terminals = Vec::new();
    for (session_id, block_id, process, status) in calls {
        if let (Ok(process), Ok(status)) = (process.await, status.await) {
            terminals.push(Terminal {
                session_id,
                block_id,
                process,
                status,
            });
        }
    }
    Ok(Survey {
        instance,
        sessions,
        views,
        terminals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(elsewhere: &Elsewhere) -> Vec<&str> {
        let peers = elsewhere.peers.iter();
        peers.map(|peer| peer.server.name.as_str()).collect()
    }

    fn server(name: &str, address: &str) -> Server {
        let mut server = Server::from_address(address).unwrap().unwrap();
        server.name = name.to_string();
        server
    }

    #[test]
    fn every_known_server_but_the_current_one_is_a_peer() {
        let typed = server("ssh://a@build", "ssh://a@build");
        let mut elsewhere = Elsewhere::default();
        elsewhere.arrived(&Server::this_machine());
        assert!(elsewhere.peers.is_empty());
        elsewhere.arrived(&typed);
        assert_eq!(names(&elsewhere), ["this machine"]);
        elsewhere.arrived(&Server::this_machine());
        assert_eq!(names(&elsewhere), ["ssh://a@build"]);
        // Saved under a name, it is still one server.
        elsewhere.hosts = vec![
            server("build", "ssh://a@build"),
            server("nas", "ssh://a@nas"),
        ];
        elsewhere.update_peers(&Server::this_machine());
        assert_eq!(names(&elsewhere), ["build", "nas"]);
        elsewhere.arrived(&typed);
        assert_eq!(names(&elsewhere), ["this machine", "nas"]);
    }

    #[test]
    fn a_host_with_a_new_name_keeps_its_peer() {
        let old = server("ssh://a@build", "ssh://a@build");
        let mut elsewhere = Elsewhere {
            hosts: vec![old.clone()],
            ..Elsewhere::default()
        };
        elsewhere.update_peers(&Server::this_machine());
        elsewhere.peer(&old).unwrap().busy = true;
        elsewhere.hosts = vec![server("build", "ssh://a@build")];
        elsewhere.update_peers(&Server::this_machine());
        // The answer under way comes with the old name.
        let peer = elsewhere.peer(&old).unwrap();
        peer.looked(Err(anyhow::anyhow!("refused")));
        assert_eq!((peer.server.name.as_str(), peer.busy), ("build", false));
    }

    #[test]
    fn two_ways_to_one_server_list_it_once() {
        let mut elsewhere = Elsewhere {
            hosts: ["a", "b", "c"]
                .map(|name| server(name, &format!("ssh://{name}")))
                .to_vec(),
            ..Elsewhere::default()
        };
        elsewhere.update_peers(&Server::this_machine());
        for (peer, instance) in elsewhere.peers.iter_mut().zip(["1", "2", "2"]) {
            peer.instance = instance.to_string();
        }
        let listed = |current| {
            let peers = elsewhere.distinct_peers(current).into_iter();
            peers
                .map(|peer| peer.server.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(listed("0"), ["a", "b"]);
        assert_eq!(listed("1"), ["b"]);
    }

    #[test]
    fn the_last_shown_session_comes_first() {
        let mut elsewhere = Elsewhere::default();
        for session in ["a", "b", "a"] {
            elsewhere.session_shown(session);
        }
        let mut sessions = ["c", "b", "a"];
        sessions.sort_by_key(|session| elsewhere.age(session));
        assert_eq!(sessions, ["a", "b", "c"]);
    }
}
