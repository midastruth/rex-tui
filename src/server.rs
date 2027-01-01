//! Which Rex server to use, and how to reach it.
//!
//! An `ssh://` server is reached the way the `rex` command does it: one `ssh`
//! asks the machine where its server listens, starting it if needed, and
//! another forwards that Unix socket to one here. Both run the system's `ssh`,
//! so keys, agents and `~/.ssh/config` apply.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const SSH_TIMEOUT: Duration = Duration::from_secs(30);

/// Startup files can print to the output too, so the answer starts here.
const ANSWER: &str = "rex-tui-answer";

/// Where Rex for Mac keeps its `rex`. Only Rex's own terminals have it on the
/// PATH.
const MAC_APP: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS";

#[derive(Clone, Debug, PartialEq)]
pub enum Endpoint {
    /// This machine's own server, found and started with `rex`.
    ThisMachine,
    Socket(PathBuf),
    Ssh {
        /// `ssh://[USER@]HOST[:PORT]`, which `ssh` accepts as it is.
        destination: String,
        socket: Option<String>,
    },
}

impl Endpoint {
    /// Read an address with a scheme. `None` means it has none.
    pub fn parse(address: &str) -> Option<Result<Self>> {
        let (scheme, rest) = address.split_once("://")?;
        Some(match scheme {
            "unix" if rest.starts_with('/') => Ok(Self::Socket(PathBuf::from(decoded(rest)))),
            "ssh" => {
                let (login, socket) = match rest.find('/') {
                    Some(slash) => rest.split_at(slash),
                    None => (rest, ""),
                };
                let host = login.rsplit_once('@').map_or(login, |(_, host)| host);
                if host.is_empty() || host.starts_with(':') || login.contains(char::is_whitespace) {
                    Err(anyhow!("{address}: expected ssh://[USER@]HOST[:PORT]"))
                } else {
                    Ok(Self::Ssh {
                        destination: format!("ssh://{login}"),
                        socket: (socket.len() > 1).then(|| decoded(socket)),
                    })
                }
            }
            _ => Err(anyhow!(
                "{address}: only ssh:// and unix:// addresses work here"
            )),
        })
    }
}

/// A server to choose: a name, and the endpoints to try in turn.
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub name: String,
    pub endpoints: Vec<Endpoint>,
}

impl Server {
    pub fn this_machine() -> Self {
        Self {
            name: "this machine".to_string(),
            endpoints: vec![Endpoint::ThisMachine],
        }
    }

    pub fn socket(path: PathBuf) -> Self {
        Self {
            name: path.display().to_string(),
            endpoints: vec![Endpoint::Socket(path)],
        }
    }

    pub fn from_address(address: &str) -> Option<Result<Self>> {
        let endpoint = Endpoint::parse(address)?;
        Some(endpoint.map(|endpoint| Self {
            name: address.to_string(),
            endpoints: vec![endpoint],
        }))
    }

    /// Read a value as `rex --server` takes it: an address, or a host's label.
    pub async fn resolve(value: &str) -> Result<Self> {
        if let Some(server) = Self::from_address(value) {
            return server;
        }
        let hosts = saved_hosts().await?;
        let host = hosts
            .into_iter()
            .find(|host| host.name.to_lowercase() == value.to_lowercase());
        let host = host.with_context(|| {
            format!("no host is called {value}; see `rex hosts`, or use ssh://{value}")
        })?;
        if host.endpoints.is_empty() {
            bail!("{value} has no ssh:// or unix:// address");
        }
        Ok(host)
    }

    /// Whether both lead to the same server, whatever their names.
    pub fn shares_address(&self, other: &Self) -> bool {
        let mut endpoints = self.endpoints.iter();
        self == other || endpoints.any(|endpoint| other.endpoints.contains(endpoint))
    }

    pub fn is_remote(&self) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| matches!(endpoint, Endpoint::Ssh { .. }))
    }
}

/// The `rex` on the PATH, or else the one in Rex for Mac.
fn rex() -> Command {
    let on_path = || {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path).any(|directory| directory.join("rex").is_file())
    };
    if cfg!(target_os = "macos") && !on_path() {
        let home = std::env::var("HOME").unwrap_or_default();
        for program in [format!("{MAC_APP}/rex"), format!("{home}{MAC_APP}/rex")] {
            if Path::new(&program).is_file() {
                return Command::new(program);
            }
        }
    }
    Command::new("rex")
}

/// The hosts saved with `rex hosts add`, shared with every Rex client.
pub async fn saved_hosts() -> Result<Vec<Server>> {
    let reply = rex()
        .args(["hosts", "list", "--json"])
        .stdin(Stdio::null())
        .output()
        .await
        .context("cannot run `rex hosts`")?;
    if !reply.status.success() {
        bail!("rex hosts: {}", last_line(&reply.stderr));
    }
    Ok(parse_hosts(&serde_json::from_slice(&reply.stdout)?))
}

fn parse_hosts(reply: &Value) -> Vec<Server> {
    let hosts = reply["hosts"].as_array().into_iter().flatten();
    hosts
        .filter_map(|entry| {
            let host = &entry["host"];
            let endpoints = host["endpoints"].as_array()?.iter();
            Some(Server {
                name: host["label"].as_str()?.to_string(),
                // Other kinds of address, such as https://, are left out.
                endpoints: endpoints
                    .filter_map(|address| Endpoint::parse(address.as_str()?)?.ok())
                    .collect(),
            })
        })
        .collect()
}

pub async fn save_host(name: &str, address: &str) -> Result<()> {
    let reply = rex()
        .args(["hosts", "add", "--", name, address])
        .stdin(Stdio::null())
        .output()
        .await
        .context("cannot run `rex hosts`")?;
    if !reply.status.success() {
        bail!("rex hosts: {}", last_line(&reply.stderr));
    }
    Ok(())
}

/// A way to a server that is open now. Dropping it closes the SSH tunnel.
pub struct Link {
    pub socket: PathBuf,
    pub user: String,
    pub host: String,
    pub home: String,
    _tunnel: Option<Tunnel>,
}

impl Link {
    /// Open the first endpoint that works. `start` lets a server that isn't
    /// running be started.
    pub async fn open(server: &Server, start: bool) -> Result<Self> {
        let mut result = Err(anyhow!("{} has no address to use", server.name));
        for endpoint in &server.endpoints {
            result = Self::open_endpoint(endpoint, start).await;
            if result.is_ok() {
                break;
            }
        }
        result
    }

    async fn open_endpoint(endpoint: &Endpoint, start: bool) -> Result<Self> {
        match endpoint {
            Endpoint::ThisMachine => Ok(Self::local(find_socket(start).await?)),
            Endpoint::Socket(path) => {
                // The other end can be a forwarded server, so check it first.
                UnixStream::connect(path)
                    .await
                    .with_context(|| format!("cannot reach a Rex server at {}", path.display()))?;
                Ok(Self::local(path.clone()))
            }
            Endpoint::Ssh {
                destination,
                socket,
            } => tokio::time::timeout(
                SSH_TIMEOUT,
                Self::open_ssh(destination, socket.as_deref(), start),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow!("{destination}: no answer"))),
        }
    }

    fn local(socket: PathBuf) -> Self {
        Self {
            socket,
            user: std::env::var("USER").unwrap_or_else(|_| "rex".to_string()),
            host: short_host(&host_name()),
            home: std::env::var("HOME").unwrap_or_default(),
            _tunnel: None,
        }
    }

    async fn open_ssh(destination: &str, socket: Option<&str>, start: bool) -> Result<Self> {
        let reply = ssh()
            .args(["-o", "ClearAllForwardings=yes", "--", destination])
            .arg(remote_command(socket.is_none(), start))
            .stdin(Stdio::null())
            .output()
            .await
            .context("cannot run `ssh`")?;
        if !reply.status.success() {
            let reason = last_line(&reply.stderr);
            // Nothing here can answer a question from ssh.
            let refused = ["Permission denied", "Host key", "Too many authentication"];
            if refused.iter().any(|start| reason.contains(start)) {
                bail!("{reason} (check that `ssh {destination}` logs in without asking anything)");
            }
            bail!("{destination}: {reason}");
        }
        let answer = Answer::parse(&String::from_utf8_lossy(&reply.stdout))
            .with_context(|| format!("{destination}: unexpected answer"))?;
        let remote_socket = match socket {
            Some(socket) => socket.to_string(),
            None => answer
                .socket
                .with_context(|| format!("{destination}: its Rex server has no Unix socket"))?,
        };
        let tunnel = Tunnel::open(destination, &remote_socket).await?;
        Ok(Self {
            socket: tunnel.socket(),
            user: answer.user,
            host: answer.host,
            home: answer.home,
            _tunnel: Some(tunnel),
        })
    }
}

/// Nothing may prompt: this can run while the terminal shows a session.
fn ssh() -> Command {
    let mut command = Command::new("ssh");
    for option in [
        "BatchMode=yes",
        "ConnectTimeout=10",
        "ServerAliveInterval=5",
        "ServerAliveCountMax=3",
        "ForwardAgent=no",
    ] {
        command.args(["-o", option]);
    }
    command.arg("-T").kill_on_drop(true);
    command
}

/// What to run on the other machine, for any login shell.
fn remote_command(ask_rex: bool, start: bool) -> String {
    let mut script = format!(r#"printf "%s\n" {ANSWER} "$HOME" "$(id -un)" "$(uname -n)"; "#);
    if ask_rex {
        let status = "rex server status --json";
        // A command over ssh often gets a short PATH, on macOS above all, so add
        // the places where Rex's installer, Homebrew and Rex for Mac put it.
        script += &format!(
            r#"PATH="$PATH:$HOME/.local/bin:/usr/local/bin:/opt/homebrew/bin:{MAC_APP}"; "#
        );
        script += r#"command -v rex >/dev/null || { echo "rex is not installed there, or not on the PATH" >&2; exit 1; }; "#;
        script += &if start {
            format!(
                r#"case "${{REX_AUTOSTART-}}" in ""|1|t|T|true|TRUE|True) rex server start --json;; *) {status};; esac"#
            )
        } else {
            status.to_string()
        };
    }
    format!("sh -c '{script}'")
}

struct Answer {
    home: String,
    user: String,
    host: String,
    socket: Option<String>,
}

impl Answer {
    fn parse(output: &str) -> Option<Self> {
        let (_, answer) = output.split_once(&format!("{ANSWER}\n"))?;
        let mut parts = answer.splitn(4, '\n');
        let mut next = || Some(parts.next()?.to_string());
        let (home, user, host) = (next()?, next()?, next()?);
        let status: Value = serde_json::from_str(&next()?).unwrap_or_default();
        let socket = status["endpoint"].as_str().and_then(unix_path);
        Some(Self {
            home,
            user,
            host: short_host(&host),
            socket: socket.map(|path| path.display().to_string()),
        })
    }
}

/// An `ssh -L` process and the private directory its socket is in.
struct Tunnel {
    directory: PathBuf,
    _process: Child,
}

impl Tunnel {
    async fn open(destination: &str, remote_socket: &str) -> Result<Self> {
        let directory = private_directory()?;
        let socket = directory.join("rex.sock");
        let forward = format!("{}:{remote_socket}", socket.display());
        let process = ssh()
            .args(["-N", "-o", "ExitOnForwardFailure=yes"])
            .args(["-o", "StreamLocalBindMask=0177"])
            // Joining a shared connection would leave the forward behind in it.
            .args(["-o", "ControlMaster=no", "-o", "ControlPath=none"])
            .args(["-L", &forward, "--", destination])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        let process = match process {
            Ok(process) => process,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&directory);
                return Err(error).context("cannot run `ssh`");
            }
        };
        let mut tunnel = Self {
            directory,
            _process: process,
        };
        while UnixStream::connect(&socket).await.is_err() {
            if tunnel._process.try_wait()?.is_some() {
                let mut reason = Vec::new();
                if let Some(mut stderr) = tunnel._process.stderr.take() {
                    stderr.read_to_end(&mut reason).await?;
                }
                bail!("{destination}: {}", last_line(&reason));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Later output, such as a refused forward, must not fill the pipe.
        if let Some(mut stderr) = tunnel._process.stderr.take() {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            });
        }
        Ok(tunnel)
    }

    fn socket(&self) -> PathBuf {
        self.directory.join("rex.sock")
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A new directory only this account can enter. Short, because the path of a
/// Unix socket has room for about 100 bytes.
fn private_directory() -> Result<PathBuf> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    loop {
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("rex-tui-{}-{count}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && count < 1000 => {}
            Err(error) => {
                return Err(error).with_context(|| format!("cannot create {}", path.display()));
            }
        }
    }
}

/// Ask `rex` where this machine's server listens.
async fn find_socket(start: bool) -> Result<PathBuf> {
    if let Some(path) = server_endpoint().await? {
        return Ok(path);
    }
    if !start {
        bail!("the Rex server is not running");
    }
    let started = rex()
        .args(["server", "start"])
        .env_remove("REX_SERVER")
        .output()
        .await?;
    if !started.status.success() {
        bail!(
            "cannot start the Rex server: {}",
            last_line(&started.stderr)
        );
    }
    server_endpoint()
        .await?
        .context("the Rex server has no Unix socket")
}

async fn server_endpoint() -> Result<Option<PathBuf>> {
    let status = rex()
        .args(["server", "status", "--json"])
        .env_remove("REX_SERVER")
        .output()
        .await
        .context("cannot run `rex`; install it from https://www.superlogical.com/rex/download")?;
    let status: Value = serde_json::from_slice(&status.stdout).unwrap_or_default();
    Ok(status["endpoint"].as_str().and_then(unix_path))
}

fn unix_path(endpoint: &str) -> Option<PathBuf> {
    endpoint
        .strip_prefix("unix://")
        .map(|path| PathBuf::from(decoded(path)))
}

/// Undo the `%20` and such in an address. On a Mac, Rex keeps its socket in
/// `Application Support`.
fn decoded(path: &str) -> String {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let [first, after @ ..] = rest {
        let digit = |index: usize| char::from(*after.get(index)?).to_digit(16);
        let code = (*first == b'%').then(|| digit(0).zip(digit(1))).flatten();
        if let Some((high, low)) = code {
            bytes.push((high * 16 + low) as u8);
            rest = &after[2..];
        } else {
            bytes.push(*first);
            rest = after;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// This machine's name, as `uname -n` prints it.
fn host_name() -> String {
    let mut name = [0; 256];
    // SAFETY: the buffer is valid for the length given, less one byte that
    // stays zero, because a name that is cut off may not end with one.
    let failed = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } != 0;
    let end = name.iter().position(|byte| *byte == 0).unwrap_or(0);
    if failed {
        return String::new();
    }
    String::from_utf8_lossy(&name[..end]).into_owned()
}

fn short_host(name: &str) -> String {
    name.trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_string()
}

fn last_line(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().rev().find(|line| !line.trim().is_empty());
    line.unwrap_or("no reason given").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh_parts(address: &str) -> Option<(String, Option<String>)> {
        match Endpoint::parse(address)?.ok()? {
            Endpoint::Ssh {
                destination,
                socket,
            } => Some((destination, socket)),
            _ => None,
        }
    }

    #[test]
    fn reads_ssh_addresses() {
        let parsed =
            |to: &str, socket: Option<&str>| Some((to.to_string(), socket.map(str::to_string)));
        assert_eq!(ssh_parts("ssh://build"), parsed("ssh://build", None));
        assert_eq!(ssh_parts("ssh://a@b:22/"), parsed("ssh://a@b:22", None));
        assert_eq!(
            ssh_parts("ssh://a@b/run/rex.sock"),
            parsed("ssh://a@b", Some("/run/rex.sock"))
        );
        assert_eq!(ssh_parts("ssh://[::1]:22"), parsed("ssh://[::1]:22", None));
        for wrong in [
            "ssh://",
            "ssh://a@",
            "ssh://a@:22",
            "ssh://a b",
            "https://x",
        ] {
            assert!(Endpoint::parse(wrong).unwrap().is_err(), "{wrong}");
        }
        assert!(Endpoint::parse("build").is_none());
    }

    #[test]
    fn finds_the_answer_after_startup_noise() {
        let output = "welcome!\nrex-tui-answer\n/home/a\na\nbuild.example.com\n{\n  \"endpoint\": \"unix:///run/rex.sock\"\n}\n";
        let answer = Answer::parse(output).unwrap();
        assert_eq!(
            (answer.home.as_str(), answer.user.as_str()),
            ("/home/a", "a")
        );
        assert_eq!(answer.host, "build");
        assert_eq!(answer.socket.as_deref(), Some("/run/rex.sock"));
        assert!(Answer::parse("welcome!\n").is_none());
    }

    #[test]
    fn finds_rex_with_a_short_path() {
        let home = private_directory().unwrap();
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rex"), "#!/bin/sh\necho \"PATH=$PATH\"\n").unwrap();
        // The system's own directories may have a real `rex`.
        let short = home.join("bin");
        std::fs::create_dir(&short).unwrap();
        for program in ["sh", "id", "uname"] {
            let found = ["/bin", "/usr/bin"].map(|directory| Path::new(directory).join(program));
            let found = found.iter().find(|path| path.exists()).unwrap();
            std::os::unix::fs::symlink(found, short.join(program)).unwrap();
        }
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(bin.join("rex"), executable).unwrap();
        let run = std::process::Command::new("sh")
            .args(["-c", &remote_command(true, false)])
            .env("PATH", &short)
            .env("HOME", &home)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        let output = String::from_utf8(run.stdout).unwrap();
        let path = output.lines().last().unwrap();
        for directory in [
            "/.local/bin",
            "/usr/local/bin",
            "/opt/homebrew/bin",
            MAC_APP,
        ] {
            assert!(path.contains(directory), "{output}");
        }
    }

    #[test]
    fn decodes_the_address_of_a_socket() {
        let socket = "/Users/a/Library/Application Support/rex/server.sock";
        let address = "unix:///Users/a/Library/Application%20Support/rex/server.sock";
        assert_eq!(unix_path(address), Some(PathBuf::from(socket)));
        assert_eq!(
            Endpoint::parse(address).unwrap().unwrap(),
            Endpoint::Socket(PathBuf::from(socket))
        );
        assert_eq!(decoded("/%E4%BD%A0/100%/%zz/%2"), "/你/100%/%zz/%2");
    }

    #[test]
    fn knows_the_name_of_this_machine() {
        let uname = std::process::Command::new("uname")
            .arg("-n")
            .output()
            .unwrap();
        assert_eq!(host_name(), String::from_utf8(uname.stdout).unwrap().trim());
    }

    #[test]
    fn keeps_only_usable_host_addresses() {
        let reply = serde_json::json!({"hosts": [
            {"host": {"label": "build", "endpoints": ["https://rex.ts.net", "ssh://a@build"]}},
        ]});
        let hosts = parse_hosts(&reply);
        assert_eq!(hosts[0].name, "build");
        assert_eq!(hosts[0].endpoints.len(), 1);
        assert!(hosts[0].is_remote());
    }
}
