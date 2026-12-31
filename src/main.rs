mod agents;
mod app;
mod clusters;
mod graphics;
mod keys;
mod layout;
mod margins;
mod outer;
mod overlay;
mod pane;
mod proto;
mod server;
mod ui;

use std::collections::{BTreeSet, HashSet};
use std::io::{Write, stdout};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use alacritty_terminal::vte::ansi::CursorShape;
use anyhow::{Context, Result, bail};
use crossterm::cursor::{MoveTo, SetCursorStyle};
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
use ratatui::layout::Rect;
use tokio::sync::mpsc;

use crate::app::{App, Message, Opened, OuterTerminal, Output, cell_size, list_sessions};
use crate::graphics::Uploads;
use crate::outer::Outer;
use crate::server::Server;

const FRAME_INTERVAL: Duration = Duration::from_millis(8);

const USAGE: &str = "\
A tmux-style terminal client for Rex

Usage:
  rex-tui [attach] [SESSION]   show a session, by label or ID (default: the first)
  rex-tui new [LABEL]          create a session and show it
  rex-tui keys                 print the key bindings

An ssh://[USER@]HOST[:PORT] address anywhere uses the server on that machine:
  rex-tui ssh://alice@build
  rex-tui new work ssh://alice@build

Options:
  -S, --server SERVER   use SERVER: an address, or a label from `rex hosts`
                        (default: $REX_SERVER, or this machine's server)
  --socket PATH         use the server at this Unix socket
  -h, --help            print this help
  -V, --version         print the version

Environment:
  REX_TUI_PI_DIR        where the Pi popup starts (default: ~/workspace/alyn)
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
    let mut server = None;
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
                let path = arguments.next().context("--socket needs a path")?;
                server = Some(Server::socket(PathBuf::from(path)));
            }
            "-S" | "--server" => {
                let value = arguments.next().context("--server needs a value")?;
                server = Some(Server::resolve(&value).await?);
            }
            address if address.starts_with("ssh://") => {
                server = Some(Server::resolve(address).await?);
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

    let server = match server {
        Some(server) => server,
        None => match std::env::var("REX_SERVER") {
            Ok(value) if !value.is_empty() => Server::resolve(&value).await?,
            _ => Server::this_machine(),
        },
    };
    if server.is_remote() {
        eprintln!("Connecting to {}…", server.name);
    }
    let mut opened = Opened::open(server).await?;
    match request {
        Request::Attach(None) => opened.show_first_session().await?,
        Request::Attach(Some(name)) => {
            let sessions = list_sessions(&opened.connection).await?;
            let found = sessions
                .into_iter()
                .find(|(id, label)| *id == name || *label == name);
            let (session_id, _) = found.with_context(|| format!("can't find session: {name}"))?;
            opened.session_id = session_id;
        }
        Request::New(label) => {
            if let Some(label) = &label {
                let sessions = list_sessions(&opened.connection).await?;
                if sessions.iter().any(|(_, known)| known == label) {
                    bail!("duplicate session: {label}");
                }
            }
            opened.show_new_session(label).await?;
        }
    }

    let (width, height) = terminal::size().context("rex-tui needs a terminal")?;
    let mut area = Rect::new(0, 0, width, height);
    let farewell = {
        let _screen = Screen::enter()?;
        let mut outer = OuterTerminal {
            shows_images: graphics::supported(),
            cell: cell_size(),
        };
        let mut uploads = Uploads::default();
        let mut terminal = Terminal::new(Outer::new(stdout()))?;
        let mut input = EventStream::new();
        // Each server gets a fresh state, so nothing of the last one is left.
        loop {
            let session_id = opened.session_id.clone();
            let (output, output_receiver) = mpsc::channel(64);
            let (mut app, messages) = App::new(opened, output, area, outer);
            app.start(&session_id).await?;
            let end = event_loop(
                &mut app,
                &mut terminal,
                &mut uploads,
                &mut input,
                messages,
                output_receiver,
            )
            .await?;
            area = app.area;
            outer = app.outer;
            app.close().await;
            match end {
                End::Exit(farewell) => {
                    uploads.keep(&mut stdout(), &HashSet::new())?;
                    break farewell;
                }
                End::Switch(next) => opened = *next,
            }
        }
    };
    println!("{farewell}");
    Ok(())
}

/// Why the event loop ended.
enum End {
    Exit(String),
    Switch(Box<Opened>),
}

async fn event_loop(
    app: &mut App,
    terminal: &mut Terminal<Outer<std::io::Stdout>>,
    uploads: &mut Uploads,
    input: &mut EventStream,
    mut messages: mpsc::UnboundedReceiver<Message>,
    mut output: mpsc::Receiver<Output>,
) -> Result<End> {
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut last_frame = Instant::now() - FRAME_INTERVAL;
    let mut cursor_shape = CursorShape::Block;
    loop {
        if let Some(farewell) = app.exit.take() {
            return Ok(End::Exit(farewell));
        }
        if let Some(opened) = app.switch.take() {
            return Ok(End::Switch(opened));
        }
        if app.dirty && last_frame.elapsed() >= FRAME_INTERVAL {
            app.dirty = false;
            last_frame = Instant::now();
            draw(app, terminal, uploads, &mut cursor_shape)?;
        }
        let mut deadline = app.next_deadline();
        if app.dirty {
            deadline = deadline.min(last_frame + FRAME_INTERVAL);
        }
        tokio::select! {
            biased;
            event = input.next() => match event {
                Some(event) => app.handle_input(event?),
                None => return Ok(End::Exit("[lost tty]".to_string())),
            },
            Some(message) = messages.recv() => app.handle_message(message),
            Some(output) = output.recv() => app.handle_output(output),
            _ = hangup.recv() => return Ok(End::Exit("[hangup]".to_string())),
            _ = terminate.recv() => return Ok(End::Exit("[terminated]".to_string())),
            () = tokio::time::sleep_until(deadline.into()) => {}
        }
        app.tick();
    }
}

fn draw(
    app: &mut App,
    terminal: &mut Terminal<Outer<std::io::Stdout>>,
    uploads: &mut Uploads,
    cursor_shape: &mut CursorShape,
) -> Result<()> {
    let mut drawn = None;
    // A synchronized update keeps a half-drawn frame off the screen.
    execute!(stdout(), terminal::BeginSynchronizedUpdate)?;
    terminal.draw(|frame| {
        let result = ui::draw(app, frame.buffer_mut());
        if let Some((position, shape)) = result.cursor
            && shape != CursorShape::Hidden
        {
            frame.set_cursor_position(position);
        }
        drawn = Some(result);
    })?;
    if let Some(drawn) = drawn {
        show_images(app, uploads, &drawn.images)?;
        app.hits = drawn.hits;
        if let Some((position, CursorShape::Hidden)) = drawn.cursor {
            // Input methods open their window at the cursor, also when a program
            // hides it and draws its own.
            execute!(stdout(), MoveTo(position.x, position.y))?;
        } else if let Some((_, shape)) = drawn.cursor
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

/// Give the outer terminal the pictures that the frame refers to, and take away
/// the ones that no pane has any more.
fn show_images(app: &App, uploads: &mut Uploads, shown: &BTreeSet<(String, u32)>) -> Result<()> {
    if shown.is_empty() && uploads.is_empty() {
        return Ok(());
    }
    let mut out = stdout().lock();
    for (block, key) in shown {
        if let Some(pane) = app.panes.get(block) {
            uploads.show(&mut out, pane.graphics(), *key)?;
        }
    }
    let alive = app.panes.values().flat_map(|pane| pane.graphics().keys());
    uploads.keep(&mut out, &alive.collect())?;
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
