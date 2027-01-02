//! The control connection (`rex.control.v1`) and terminal data streams
//! (`rex.data.terminal.v1`) of a Rex server, as documented by the server itself
//! at `GET /llms.txt`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// The API revision this client was written for.
const API_REVISION: u32 = 31;
const TERMINAL_SUBPROTOCOL: &str = "rex.data.terminal.v1";

/// The calls that wait for a reply. None once the connection is lost: a call that
/// is made after that would wait forever.
type Pending = Arc<Mutex<Option<HashMap<String, oneshot::Sender<Result<Value>>>>>>;

/// A request that the server answered with an error.
#[derive(Debug)]
pub struct RexError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for RexError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RexError {}

pub enum ControlMessage {
    Event(Value),
    Closed,
}

/// A cheap handle on one control connection. Requests go out in the order the
/// methods here are called, which is what keeps typed keys in order.
#[derive(Clone)]
pub struct Connection {
    socket: Arc<PathBuf>,
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
    pub client_id: Arc<str>,
}

async fn open_websocket(
    socket: &Path,
    path: &str,
    subprotocol: &str,
) -> Result<WebSocketStream<UnixStream>> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("cannot reach the Rex server at {}", socket.display()))?;
    let mut request = format!("ws://localhost{path}").into_client_request()?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", subprotocol.parse()?);
    let (websocket, _) = tokio_tungstenite::client_async(request, stream).await?;
    Ok(websocket)
}

impl Connection {
    /// End the connection now, even if background work still holds a handle.
    pub fn close(&self) {
        let _ = self.outgoing.send(Message::Close(None));
    }

    pub async fn open(
        socket: &Path,
        events: mpsc::UnboundedSender<ControlMessage>,
    ) -> Result<Connection> {
        let mut websocket = open_websocket(socket, "/api/control", "rex.control.v1").await?;
        let hello = json!({
            "type": "hello",
            "api_revision": API_REVISION,
            "client": {
                "kind": "app",
                "platform": std::env::consts::OS,
                "name": "rex-tui",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        websocket.send(Message::text(hello.to_string())).await?;
        let welcome: Value = match websocket.next().await {
            Some(Ok(Message::Text(text))) => serde_json::from_str(&text)?,
            Some(Ok(Message::Close(Some(frame)))) => bail!("server refused: {}", frame.reason),
            _ => bail!("server closed the connection before its welcome"),
        };
        if welcome["type"] != "welcome" || welcome["protocol"] != "rex.control.v1" {
            bail!("unexpected welcome from the server");
        }
        let client_id: Arc<str> = welcome["client"]["id"].as_str().unwrap_or_default().into();

        let (mut sink, mut source) = websocket.split();
        let (outgoing, mut requests) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));

        tokio::spawn(async move {
            while let Some(message) = requests.recv().await {
                if sink.send(message).await.is_err() {
                    return;
                }
            }
            // Every handle is gone: a close frame ends this client at once
            // instead of leaving it attached for the reconnect window.
            let _ = sink.close().await;
        });

        let reader_pending = pending.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = source.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match value["type"].as_str() {
                    Some("event") => {
                        if events
                            .send(ControlMessage::Event(value["payload"].take()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("response") => {
                        let id = value["id"].as_str().unwrap_or_default();
                        let mut waiting = reader_pending.lock().unwrap();
                        let waiting = waiting.as_mut().and_then(|calls| calls.remove(id));
                        if let Some(waiting) = waiting {
                            let result = match value["error"]["message"].as_str() {
                                Some(message) => Err(anyhow::Error::new(RexError {
                                    code: value["error"]["code"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_string(),
                                    message: message.to_string(),
                                })),
                                None => Ok(value["payload"].take()),
                            };
                            let _ = waiting.send(result);
                        }
                    }
                    _ => {}
                }
            }
            *reader_pending.lock().unwrap() = None;
            let _ = events.send(ControlMessage::Closed);
        });

        Ok(Connection {
            socket: Arc::new(socket.to_path_buf()),
            outgoing,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
            client_id,
        })
    }

    /// Queue a request now; the returned future resolves to its result.
    pub fn call(
        &self,
        method: &str,
        payload: Value,
    ) -> impl Future<Output = Result<Value>> + Send + use<> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (sender, receiver) = oneshot::channel();
        if let Some(calls) = self.pending.lock().unwrap().as_mut() {
            calls.insert(id.clone(), sender);
        }
        let request = json!({"type": "request", "id": id, "method": method, "payload": payload});
        let sent = self.outgoing.send(Message::text(request.to_string()));
        async move {
            sent.map_err(|_| anyhow!("not connected"))?;
            receiver.await.map_err(|_| anyhow!("connection lost"))?
        }
    }

    pub fn terminal_call(
        &self,
        session_id: &str,
        block_id: &str,
        method: &str,
        args: Value,
    ) -> impl Future<Output = Result<Value>> + Send + use<> {
        self.call(
            &format!("com.superlogical.terminal.{method}"),
            json!({"session_id": session_id, "block_id": block_id, "args": args}),
        )
    }

    /// Fetch a terminal's screen and recent scrollback as escape sequences.
    pub async fn snapshot(&self, session_id: &str, block_id: &str) -> Result<String> {
        const PART: usize = 983_040;
        let args = json!({
            "format": "vt", "max_bytes": PART, "extra_modes": true, "extra_cursor": true,
            "extra_style": true, "extra_scrolling_region": true, "extra_charsets": true,
        });
        let mut reply = self
            .terminal_call(session_id, block_id, "format", args)
            .await?;
        let Some(blob) = reply["id"].as_u64() else {
            return match reply["content"].take() {
                Value::String(content) => Ok(content),
                _ => bail!("terminal returned no content"),
            };
        };
        // Too long for one reply: keep the modes at its start and the newest
        // part at its end, and drop the oldest scrollback between them.
        let head = reply["content"].as_str().unwrap_or_default();
        let mut text = leading_modes(head).to_string();
        let total = reply["total"].as_u64().unwrap_or(0);
        let mut offset = total.saturating_sub(PART as u64 * 2).max(head.len() as u64);
        let mut skipped_partial_line = offset == head.len() as u64;
        loop {
            let args = json!({"id": blob, "offset": offset, "max_bytes": PART});
            let part = self
                .terminal_call(session_id, block_id, "blob_read", args)
                .await?;
            let data = part["data"].as_str().unwrap_or_default();
            let mut usable = data;
            if !skipped_partial_line {
                usable = data.split_once('\n').map_or("", |(_, rest)| rest);
                skipped_partial_line = true;
            }
            text.push_str(usable);
            offset += data.len() as u64;
            if part["eof"].as_bool() == Some(true) || data.is_empty() {
                return Ok(text);
            }
        }
    }

    /// Open a terminal's output stream and forward it until it ends.
    pub async fn stream_terminal<F: Future<Output = bool>>(
        &self,
        session_id: &str,
        block_id: &str,
        deliver: impl Fn(Vec<StreamItem>) -> F,
    ) -> Result<()> {
        let request = json!({
            "session_id": session_id, "block_id": block_id,
            "data_ref_id": "terminal", "subprotocol": TERMINAL_SUBPROTOCOL,
        });
        let reply = self.call("data.connect", request).await?;
        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(reply["ticket"].as_str().unwrap_or_default())?;
        let mut websocket = open_websocket(&self.socket, "/api/data", TERMINAL_SUBPROTOCOL).await?;
        let mut hello = vec![0x01];
        hello.extend_from_slice(&ticket);
        websocket.send(Message::binary(hello)).await?;

        let mut parser: Option<StreamParser> = None;
        while let Some(message) = websocket.next().await {
            let Message::Binary(bytes) = message? else {
                continue;
            };
            match &mut parser {
                None => {
                    if bytes.len() != 32 || bytes[0] != 0x81 {
                        bail!("terminal stream was rejected");
                    }
                    let nonce = u64::from_le_bytes(bytes[24..32].try_into()?);
                    parser = Some(StreamParser::new(nonce));
                }
                Some(parser) => {
                    let items = parser.feed(&bytes);
                    if !items.is_empty() && !deliver(items).await {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

/// The run of `CSI ? … h/l` sequences a snapshot starts with.
fn leading_modes(text: &str) -> &str {
    let mut end = 0;
    while let Some(rest) = text[end..].strip_prefix("\x1b[") {
        let Some(length) = rest.find(|c: char| c.is_ascii_alphabetic()) else {
            break;
        };
        if !matches!(rest.as_bytes()[length], b'h' | b'l') {
            break;
        }
        end += 2 + length + 1;
    }
    &text[..end]
}

#[derive(Debug, PartialEq)]
pub enum StreamItem {
    Output(Vec<u8>),
    Resize {
        columns: usize,
        rows: usize,
        /// A cell's width and height in pixels, if known.
        cell: Option<(u16, u16)>,
    },
}

/// Splits a terminal stream into program output and Rex's own messages, which
/// are APC sequences marked with the connection's nonce.
///
/// The stream opens with a snapshot in Ghostty's private format. It ends at the
/// first Rex message, so everything before that is dropped; the caller reads the
/// screen with `Connection::snapshot` instead.
pub struct StreamParser {
    marker: Vec<u8>,
    buffer: Vec<u8>,
    in_snapshot: bool,
}

impl StreamParser {
    pub fn new(nonce: u64) -> Self {
        Self {
            marker: format!("\x1b_rex1;{nonce};").into_bytes(),
            buffer: Vec::new(),
            in_snapshot: true,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<StreamItem> {
        self.buffer.extend_from_slice(bytes);
        let mut items = Vec::new();
        loop {
            let Some(start) = find(&self.buffer, &self.marker) else {
                // Hold back only a tail that could be the start of a marker.
                let held = partial_suffix(&self.buffer, &self.marker);
                self.emit(self.buffer.len() - held, &mut items);
                return items;
            };
            self.emit(start, &mut items);
            let Some(end) = find(&self.buffer, b"\x1b\\") else {
                return items;
            };
            let message: Value =
                serde_json::from_slice(&self.buffer[self.marker.len()..end]).unwrap_or_default();
            self.buffer.drain(..end + 2);
            self.in_snapshot = false;
            if message["type"] == "resize" {
                let size = |name: &str| message[name].as_u64().unwrap_or(0) as usize;
                let (columns, rows) = (size("cols"), size("rows"));
                if columns > 0 && rows > 0 {
                    let pixels = |name: &str| {
                        let size = u16::try_from(message[name].as_u64()?).ok()?;
                        (size > 0).then_some(size)
                    };
                    let cell = pixels("cell_width_px").zip(pixels("cell_height_px"));
                    items.push(StreamItem::Resize {
                        columns,
                        rows,
                        cell,
                    });
                }
            }
        }
    }

    fn emit(&mut self, length: usize, items: &mut Vec<StreamItem>) {
        let output: Vec<u8> = self.buffer.drain(..length).collect();
        if !self.in_snapshot && !output.is_empty() {
            items.push(StreamItem::Output(output));
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn partial_suffix(buffer: &[u8], marker: &[u8]) -> usize {
    (1..marker.len().min(buffer.len() + 1))
        .rev()
        .find(|&length| buffer.ends_with(&marker[..length]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Vec<u8> {
        let mut bytes = b"GHOSTSNP\x01\x00junk".to_vec();
        bytes.extend(b"\x1b_rex1;7;{\"type\":\"resize\",\"cols\":80,\"rows\":24}\x1b\\");
        bytes.extend(b"hello\x1b_rex1;8;{\"type\":\"resize\",\"cols\":1,\"rows\":1}\x1b\\");
        bytes.extend(b"\x1b_rex1;7;{\"type\":\"child_exited\",\"exit_code\":0}\x1b\\bye");
        bytes
    }

    fn merge(items: Vec<StreamItem>) -> (Vec<(usize, usize)>, Vec<u8>) {
        let (mut sizes, mut output) = (Vec::new(), Vec::new());
        for item in items {
            match item {
                StreamItem::Resize { columns, rows, .. } => sizes.push((columns, rows)),
                StreamItem::Output(bytes) => output.extend(bytes),
            }
        }
        (sizes, output)
    }

    #[test]
    fn drops_snapshot_and_ignores_messages_with_a_foreign_nonce() {
        let (sizes, output) = merge(StreamParser::new(7).feed(&stream()));
        assert_eq!(sizes, [(80, 24)]);
        assert_eq!(
            output,
            b"hello\x1b_rex1;8;{\"type\":\"resize\",\"cols\":1,\"rows\":1}\x1b\\bye"
        );
    }

    #[test]
    fn result_does_not_depend_on_message_boundaries() {
        let whole = merge(StreamParser::new(7).feed(&stream()));
        for size in 1..20 {
            let mut parser = StreamParser::new(7);
            let items = stream()
                .chunks(size)
                .flat_map(|part| parser.feed(part))
                .collect();
            assert_eq!(merge(items), whole, "chunk size {size}");
        }
    }

    #[test]
    fn finds_only_the_modes_at_the_start() {
        assert_eq!(
            leading_modes("\x1b[?25l\x1b[?1049hA\x1b[?7h"),
            "\x1b[?25l\x1b[?1049h"
        );
        assert_eq!(leading_modes("\x1b[31mA"), "");
    }
}
