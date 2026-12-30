mod agents;
mod app;
mod keys;
mod layout;
mod overlay;
mod pane;
mod proto;
mod ui;

use std::io::{Write, stdout};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use alacritty_terminal::vte::ansi::CursorShape;
use anyhow::{Context, Result, bail};
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, EventStream, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use crossterm::{execute, terminal};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::app::{App, Message, Output, list_sessions, open_connection, shell_layout};

const FRAME_INTERVAL: Duration = Duration::from_millis(8);

const USAGE: &str = "\
A tmux-style terminal client for Rex

Usage:
  rex-tui [attach] [SESSION]   show a session, by label or ID (default: the first)
  rex-tui new [LABEL]          create a session and show it
  rex-tui keys                 print the key bindings

Options:
  --socket PATH   the Rex server's Unix socket (default: found with `rex`)
  -h, --help      print this help
  -V, --version   print the version
";

enum Request {
    Attach(Option<String>),
    New(Option<String>),
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rex-tui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let mut socket = None;
    let mut words = Vec::new();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("rex-tui {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--socket" => {
                socket = Some(PathBuf::from(
                    arguments.next().context("--socket needs a path")?,
                ));
            }
            option if option.starts_with('-') => bail!("unknown option {option}; see --help"),
            _ => words.push(argument),
        }
    }
    let mut words = words.into_iter();
    let request = match words.next().as_deref() {
        Some("keys") => {
            println!("{}", ui::help_lines().join("\n"));
            return Ok(());
        }
        Some("new") => Request::New(words.next()),
        Some("attach") => Request::Attach(words.next()),
        Some(session) => Request::Attach(Some(session.to_string())),
        None => Request::Attach(None),
    };
    if let Some(extra) = words.next() {
        bail!("unexpected argument {extra}; see --help");
    }
    if std::env::var_os("REX_BLOCK").is_some() {
        bail!("already inside a Rex terminal; unset REX_BLOCK to nest anyway");
    }

    let socket = match socket {
        Some(socket) => socket,
        None => find_socket().await?,
    };
    let (messages, message_receiver) = mpsc::unbounded_channel();
    let connection = open_connection(&socket, &messages).await?;
    let sessions = list_sessions(&connection).await?;
    let label = match request {
        Request::Attach(None) if sessions.is_empty() => None,
        Request::Attach(None) => {
            let ordinary = sessions
                .iter()
                .find(|(_, label)| !label.starts_with(agents::SESSION_PREFIX));
            Some(ordinary.unwrap_or(&sessions[0]).0.clone())
        }
        Request::Attach(Some(name)) => {
            let found = sessions
                .iter()
                .find(|(id, label)| *id == name || *label == name);
            Some(
                found
                    .with_context(|| format!("can't find session: {name}"))?
                    .0
                    .clone(),
            )
        }
        Request::New(label) => {
            if let Some(label) = &label
                && sessions.iter().any(|(_, known)| known == label)
            {
                bail!("duplicate session: {label}");
            }
            Some(create_session(&connection, label).await?)
        }
    };
    let session_id = match label {
        Some(session_id) => session_id,
        None => create_session(&connection, None).await?,
    };

    let (output, output_receiver) = mpsc::channel(64);
    let (width, height) = terminal::size().context("rex-tui needs a terminal")?;
    let area = Rect::new(0, 0, width, height);
    let mut app = App::new(connection, socket, messages, output, area);
    app.start(&session_id).await?;

    let farewell = {
        let _screen = Screen::enter()?;
        event_loop(&mut app, message_receiver, output_receiver).await?
    };
    // Dropping the app closes its connection; give the close frame a moment.
    drop(app);
    tokio::time::sleep(Duration::from_millis(20)).await;
    println!("{farewell}");
    Ok(())
}

async fn create_session(connection: &proto::Connection, label: Option<String>) -> Result<String> {
    let directory = std::env::current_dir()
        .ok()
        .map(|path| path.display().to_string());
    let mut request = json!({"initial_windows": [{"layout": shell_layout(None, directory)}]});
    if let Some(label) = label {
        request["label"] = label.into();
    }
    let reply = connection.call("session.create", request).await?;
    Ok(reply["session_id"].as_str().unwrap_or_default().to_string())
}

/// Ask `rex` where the local server listens, starting it if needed.
async fn find_socket() -> Result<PathBuf> {
    if let Some(path) = std::env::var("REX_SERVER")
        .ok()
        .as_deref()
        .and_then(unix_path)
    {
        return Ok(path);
    }
    if let Some(path) = server_endpoint().await? {
        return Ok(path);
    }
    let started = Command::new("rex")
        .args(["server", "start"])
        .output()
        .await?;
    if !started.status.success() {
        bail!(
            "cannot start the Rex server: {}",
            String::from_utf8_lossy(&started.stderr).trim()
        );
    }
    server_endpoint()
        .await?
        .context("the Rex server has no Unix socket")
}

async fn server_endpoint() -> Result<Option<PathBuf>> {
    let status = Command::new("rex")
        .args(["server", "status", "--json"])
        .output()
        .await
        .context("cannot run `rex`; install it from https://www.superlogical.com/rex/download")?;
    let status: Value = serde_json::from_slice(&status.stdout).unwrap_or_default();
    Ok(status["endpoint"].as_str().and_then(unix_path))
}

fn unix_path(endpoint: &str) -> Option<PathBuf> {
    endpoint.strip_prefix("unix://").map(PathBuf::from)
}

async fn event_loop(
    app: &mut App,
    mut messages: mpsc::UnboundedReceiver<Message>,
    mut output: mpsc::Receiver<Output>,
) -> Result<String> {
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut input = EventStream::new();
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut last_frame = Instant::now() - FRAME_INTERVAL;
    let mut cursor_shape = CursorShape::Block;
    loop {
        if let Some(farewell) = app.exit.take() {
            return Ok(farewell);
        }
        if app.dirty && last_frame.elapsed() >= FRAME_INTERVAL {
            app.dirty = false;
            last_frame = Instant::now();
            draw(app, &mut terminal, &mut cursor_shape)?;
        }
        let mut deadline = app.next_deadline();
        if app.dirty {
            deadline = deadline.min(last_frame + FRAME_INTERVAL);
        }
        tokio::select! {
            biased;
            event = input.next() => match event {
                Some(event) => app.handle_input(event?),
                None => return Ok("[lost tty]".to_string()),
            },
            Some(message) = messages.recv() => app.handle_message(message),
            Some(output) = output.recv() => app.handle_output(output),
            _ = hangup.recv() => return Ok("[hangup]".to_string()),
            _ = terminate.recv() => return Ok("[terminated]".to_string()),
            () = tokio::time::sleep_until(deadline.into()) => {}
        }
        app.tick();
    }
}

fn draw(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    cursor_shape: &mut CursorShape,
) -> Result<()> {
    let mut drawn = None;
    // A synchronized update keeps a half-drawn frame off the screen.
    execute!(stdout(), terminal::BeginSynchronizedUpdate)?;
    terminal.draw(|frame| {
        let result = ui::draw(app, frame.buffer_mut());
        if let Some((position, _)) = result.cursor {
            frame.set_cursor_position(position);
        }
        drawn = Some(result);
    })?;
    if let Some(drawn) = drawn {
        app.hits = drawn.hits;
        if let Some((_, shape)) = drawn.cursor
            && shape != *cursor_shape
        {
            *cursor_shape = shape;
            execute!(
                stdout(),
                match shape {
                    CursorShape::Underline => SetCursorStyle::SteadyUnderScore,
                    CursorShape::Beam => SetCursorStyle::SteadyBar,
                    _ => SetCursorStyle::DefaultUserShape,
                }
            )?;
        }
    }
    execute!(stdout(), terminal::EndSynchronizedUpdate)?;
    Ok(())
}

/// The outer terminal's modes, restored on drop and on panic.
struct Screen {
    enhanced_keys: bool,
}

impl Screen {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let enhanced_keys = supports_keyboard_enhancement().unwrap_or(false);
        execute!(
            stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        if enhanced_keys {
            // Without this, terminals cannot tell M-S-Enter from Enter.
            execute!(
                stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            Screen::restore(enhanced_keys);
            default_hook(panic);
        }));
        Ok(Self { enhanced_keys })
    }

    fn restore(enhanced_keys: bool) {
        let mut out = stdout();
        if enhanced_keys {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            out,
            DisableFocusChange,
            DisableBracketedPaste,
            DisableMouseCapture,
            SetCursorStyle::DefaultUserShape,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = disable_raw_mode();
        let _ = out.flush();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        Screen::restore(self.enhanced_keys);
    }
}
