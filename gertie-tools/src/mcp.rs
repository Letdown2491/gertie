//! MCP (Model Context Protocol) client, tools-only, stdio and
//! Streamable HTTP transports.
//!
//! **stdio**: a server is an external process gertie spawns and speaks
//! JSON-RPC to over stdin/stdout (line-delimited JSON, MCP's original
//! transport). At connect time gertie performs the `initialize`
//! handshake and lists the server's tools; each becomes an [`McpTool`]
//! in the registry.
//!
//! **Streamable HTTP** (the 2025-03-26 transport): the server is a URL.
//! Every message is a POST of one JSON-RPC body to that single
//! endpoint; the answer comes back either as `application/json` (one
//! response) or `text/event-stream` (messages wrapped in `data:`
//! lines). The `initialize` response may carry an `Mcp-Session-Id`
//! header, which gertie echoes on every later request, alongside
//! `MCP-Protocol-Version`.
//!
//! Trust posture (from the M3 research): an MCP server is third-party
//! code talking to the model. Its tool descriptions are *untrusted
//! input*, a prompt-injection surface, so they are sanitized and
//! capped before entering the registry, and every MCP call goes through
//! the permission prompt (gertie can't know whether a foreign tool
//! mutates; the user is the capability system).
//!
//! Boring choices for v1: requests are serialized (one at a time, MCP
//! allows concurrency, but correctness first), each stdio request waits
//! at most its server's timeout on a reader thread (a hung server must
//! not hang the UI), HTTP requests carry the same timeout, and stdio
//! stderr is discarded rather than interleaved into model-visible
//! output.

use crate::{Tool, ToolResult};
use serde_json::{Value, json};
use std::future::Future;
use std::io::{BufReader, Read, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// How long a request may sit unanswered before it fails, unless the
/// server's `timeout_secs` says otherwise (#166). Generous: real MCP
/// tools include things like scrapers and compilers.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

/// Images one tool result may carry to the model (#166).
const MAX_RESULT_IMAGES: usize = 4;

/// Wire protocol version gertie speaks. Servers negotiate down; the
/// tools-only subset used here is stable across versions.
const PROTOCOL_VERSION: &str = "2024-11-05";

/// Descriptions from servers are untrusted: strip control characters
/// (terminal-escape and prompt-injection hygiene) and cap the length.
/// Delegates to the core sanitizer so the rule lives in one place.
pub(crate) fn sanitize_description(raw: &str, cap: usize) -> String {
    gertie_core::sanitize_untrusted(raw, cap)
}

fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// What one waiting request listens on. The reader thread routes
/// each answer to exactly one of these, by the answer's `id`.
type Waiter = std::sync::mpsc::Sender<Result<Value, String>>;

pub struct McpClient {
    server_name: String,
    /// How long one request may wait for its answer (#166).
    timeout: Duration,
    inner: Arc<std::sync::Mutex<Inner>>,
    /// stdio only, the spawned server process, killed on drop. None
    /// for HTTP (nothing to reap; the server outlives the client).
    child: Option<Arc<std::sync::Mutex<std::process::Child>>>,
}

struct Inner {
    transport: Transport,
    next_id: u64,
}

enum Transport {
    Stdio {
        stdin: std::process::ChildStdin,
        /// Requests waiting on their answers, shared with the reader
        /// thread: it routes every line by its `id`. Keyed dispatch is
        /// what lets two tool calls run at once, each waits on its
        /// own answer instead of whoever spoke first.
        pending: Arc<std::sync::Mutex<std::collections::HashMap<u64, Waiter>>>,
    },
    Http {
        url: String,
        client: reqwest::blocking::Client,
        /// Echoed from the initialize response's `Mcp-Session-Id`
        /// header, when the server issues one.
        session_id: Option<String>,
    },
}

/// One \n-terminated frame, bounded: a server that streams an endless
/// line cannot balloon the reader's memory. Returns Eof when nothing
/// was read and the stream is done; Line { oversized } when a frame
/// (whole if false, discarded if true) was consumed. Discarding keeps
/// the connection alive and the next frame intact.
enum Frame {
    Eof,
    Line { oversized: bool },
}

const MAX_FRAME: usize = 8 * 1024 * 1024;

fn read_bounded_frame<R: std::io::BufRead>(reader: &mut R, out: &mut Vec<u8>, cap: usize) -> Frame {
    loop {
        // Snapshot a bounded slice, then release the fill_buf borrow
        // before consuming: the two calls cannot overlap.
        let (chunk, ends_frame) = match reader.fill_buf() {
            Ok(buf) => match buf.iter().position(|&byte| byte == b'\n') {
                Some(end) => (buf[..=end].to_vec(), true),
                None => (buf.to_vec(), false),
            },
            Err(_) => {
                return Frame::Line {
                    oversized: out.len() > cap,
                };
            }
        };
        if chunk.is_empty() {
            return if out.is_empty() {
                Frame::Eof
            } else {
                Frame::Line {
                    oversized: out.len() > cap,
                }
            };
        }
        reader.consume(chunk.len());
        out.extend_from_slice(&chunk);
        if ends_frame {
            return Frame::Line {
                oversized: out.len() > cap,
            };
        }
        if out.len() > cap {
            // Overflowed: stop buffering, discard to the next newline.
            loop {
                let discard = match reader.fill_buf() {
                    Ok(buf) => match buf.iter().position(|&byte| byte == b'\n') {
                        Some(end) => buf[..=end].to_vec(),
                        None => buf.to_vec(),
                    },
                    Err(_) => return Frame::Line { oversized: true },
                };
                if discard.is_empty() {
                    return Frame::Line { oversized: true }; // EOF mid-frame
                }
                reader.consume(discard.len());
                if discard.ends_with(b"\n") {
                    return Frame::Line { oversized: true };
                }
            }
        }
    }
}

/// A server's tool, bridged into gertie's Tool trait.
pub struct McpTool {
    client: Arc<McpClient>,
    /// Name as the model calls it: `mcp_{server}_{tool}`. Leaked once at
    /// construction: `Tool::name` is `&'static str` by contract, and one
    /// allocation per configured tool is bounded by config.
    name: &'static str,
    /// The server's own name for `tools/call`.
    remote_name: String,
    description: String,
    parameters: Value,
}

impl McpClient {
    /// Spawns `command args…`, performs the initialize handshake, and
    /// returns the client. Fails cleanly if the server won't start or
    /// won't speak the protocol.
    pub fn connect(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        timeout: Duration,
    ) -> Result<Self, String> {
        let mut cmd = std::process::Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            // Third-party code: none of your keys unless its own `env`
            // config names them, which lands after (#147).
            .env_clear()
            .envs(crate::child_env());
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|error| format!("mcp `{server_name}`: could not spawn {command}: {error}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("mcp `{server_name}`: no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("mcp `{server_name}`: no stdout"))?;

        // Reader thread: the child owns the pipe's read side. Each
        // line is parsed here and routed by its `id` to whoever is
        // waiting on it, notifications and unparseable noise are
        // dropped, model-visible output stays clean. When the server
        // dies, every waiter learns immediately instead of at its
        // timeout.
        let pending = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            u64,
            Waiter,
        >::new()));
        let reader_pending = pending.clone();
        let reader_name = server_name.to_string();
        std::thread::Builder::new()
            .name(format!("mcp-{server_name}-reader"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    // One JSON-RPC frame per read, bounded: a hostile
                    // (or wedged) server can stream an endless line
                    // without a newline, and read_line would allocate
                    // forever. Frames over the cap are discarded up to
                    // their newline and the connection keeps working
                    // (read_bounded_frame).
                    let mut bytes: Vec<u8> = Vec::with_capacity(4096);
                    match read_bounded_frame(&mut reader, &mut bytes, MAX_FRAME) {
                        Frame::Eof => break, // the server is gone
                        Frame::Line { oversized: true } => {
                            continue; // the frame is dropped, the server lives
                        }
                        Frame::Line { oversized: false } => {}
                    }
                    let Ok(value) = serde_json::from_slice::<Value>(bytes.trim_ascii()) else {
                        continue; // not JSON, server noise
                    };
                    let Some(id) = value.get("id").and_then(Value::as_u64) else {
                        continue; // a notification, nothing waits on it
                    };
                    let answer = Self::rpc_result(&reader_name, id, &value);
                    let waiter = reader_pending.lock().unwrap().remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(answer);
                    }
                }
                // The server is gone; nothing more will arrive.
                reader_pending.lock().unwrap().clear();
            })
            .map_err(|error| format!("mcp `{server_name}`: {error}"))?;

        let client = Self {
            server_name: server_name.to_string(),
            timeout,
            inner: Arc::new(std::sync::Mutex::new(Inner {
                transport: Transport::Stdio { stdin, pending },
                next_id: 1,
            })),
            child: Some(Arc::new(std::sync::Mutex::new(child))),
        };

        client.request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "gertie", "version": env!("CARGO_PKG_VERSION")}
            })),
        )?;
        // Notification: no id, no response expected.
        client.notify("notifications/initialized")?;
        Ok(client)
    }

    /// Connects to a Streamable HTTP server at `url` (the MCP endpoint,
    /// not the server's root). Same handshake, no child process.
    pub fn connect_url(server_name: &str, url: &str, timeout: Duration) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| format!("mcp `{server_name}`: {error}"))?;
        let this = Self {
            server_name: server_name.to_string(),
            timeout,
            inner: Arc::new(std::sync::Mutex::new(Inner {
                transport: Transport::Http {
                    url: url.trim_end_matches('/').to_string(),
                    client,
                    session_id: None,
                },
                next_id: 1,
            })),
            child: None,
        };
        this.request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "gertie", "version": env!("CARGO_PKG_VERSION")}
            })),
        )?;
        this.notify("notifications/initialized")?;
        Ok(this)
    }

    /// The server's advertised tools, as bridgable gertie tools.
    pub fn list_tools(self: &Arc<Self>) -> Result<Vec<McpTool>, String> {
        let result = self.request("tools/list", None)?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .iter()
            .filter_map(|tool| {
                let remote_name = tool.get("name")?.as_str()?.to_string();
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Some(McpTool {
                    client: self.clone(),
                    name: Box::leak(
                        format!(
                            "mcp_{}_{}",
                            sanitize_name(&self.server_name),
                            sanitize_name(&remote_name)
                        )
                        .into_boxed_str(),
                    ),
                    remote_name,
                    // Cap hard: untrusted text competing for context.
                    description: sanitize_description(description, 2000),
                    parameters: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or(json!({"type": "object"})),
                })
            })
            .collect())
    }

    fn notify(&self, method: &str) -> Result<(), String> {
        let notification = json!({"jsonrpc": "2.0", "method": method});
        let mut inner = self.inner.lock().unwrap();
        match &mut inner.transport {
            Transport::Stdio { stdin, .. } => writeln!(stdin, "{notification}")
                .map_err(|error| format!("mcp `{}`: {error}", self.server_name)),
            Transport::Http {
                url,
                client,
                session_id,
            } => {
                // A notification has no id and expects no response,
                // 202 Accepted or an empty body both count.
                let mut request = client
                    .post(url.as_str())
                    .header("Accept", "application/json, text/event-stream")
                    .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                    .json(&notification);
                if let Some(id) = &session_id {
                    request = request.header("Mcp-Session-Id", id);
                }
                request
                    .send()
                    .map(drop)
                    .map_err(|error| format!("mcp `{}`: {error}", self.server_name))
            }
        }
    }

    fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let id = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            id
        };
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        // The lock guards the send and session-id state only. The wait
        // happens on the request's own channel (the reader routes by
        // id), and the HTTP round trip runs after the lock is dropped,
        // so two tool calls may be in flight at once against either
        // transport.
        enum Sent {
            Stdio(std::sync::mpsc::Receiver<Result<Value, String>>),
            Http {
                url: String,
                client: reqwest::blocking::Client,
                session_id: Option<String>,
            },
            Failed(Result<Value, String>),
        }
        let sent = {
            let mut inner = self.inner.lock().unwrap();
            match &mut inner.transport {
                Transport::Stdio { stdin, pending } => {
                    // Registered before the write: the server may
                    // answer the moment the line lands.
                    let (waiter, answers) = channel();
                    pending.lock().unwrap().insert(id, waiter);
                    match writeln!(stdin, "{message}") {
                        Ok(()) => Sent::Stdio(answers),
                        Err(error) => {
                            pending.lock().unwrap().remove(&id);
                            Sent::Failed(Err(format!("mcp `{}`: {error}", self.server_name)))
                        }
                    }
                }
                Transport::Http {
                    url,
                    client,
                    session_id,
                } => {
                    // Snapshot what the round trip needs and get out of
                    // the lock's way: it is network I/O, bounded by the
                    // client's own timeout, and no other request,
                    // stdio or HTTP, should queue behind it. The lock
                    // returns only to remember a session id, below.
                    Sent::Http {
                        url: url.clone(),
                        client: client.clone(),
                        session_id: session_id.clone(),
                    }
                }
            }
        };
        match sent {
            Sent::Stdio(answers) => match answers.recv_timeout(self.timeout) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => {
                    // A late answer finds no one: take the registration
                    // back before reporting.
                    let inner = self.inner.lock().unwrap();
                    if let Transport::Stdio { pending, .. } = &inner.transport {
                        pending.lock().unwrap().remove(&id);
                    }
                    Err(format!(
                        "mcp `{}`: no response within {}s",
                        self.server_name,
                        self.timeout.as_secs()
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => Err(format!(
                    "mcp `{}`: server closed its output",
                    self.server_name
                )),
            },
            Sent::Http {
                url,
                client,
                session_id,
            } => {
                let (result, issued) = Self::http_round_trip(
                    &self.server_name,
                    &url,
                    &client,
                    session_id.as_deref(),
                    id,
                    &message,
                );
                // The initialize response may issue a session id; every
                // later request echoes it.
                if issued.is_some() {
                    let mut inner = self.inner.lock().unwrap();
                    if let Transport::Http {
                        session_id: stored, ..
                    } = &mut inner.transport
                    {
                        *stored = issued;
                    }
                }
                result
            }
            Sent::Failed(result) => result,
        }
    }

    /// One Streamable HTTP round trip: POST the message, read the
    /// answer as JSON or as an SSE stream, and report any session id
    /// the server issued. Lock-free by contract (no re-lock inside).
    fn http_round_trip(
        server_name: &str,
        url: &str,
        client: &reqwest::blocking::Client,
        session_id: Option<&str>,
        id: u64,
        message: &Value,
    ) -> (Result<Value, String>, Option<String>) {
        let mut request = client
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(message);
        if let Some(session) = session_id {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(error) => return (Err(format!("mcp `{server_name}`: {error}")), None),
        };
        let issued = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|value| value.to_str().ok().map(str::to_string));
        (Self::finish_http(server_name, id, response), issued)
    }

    /// The answer side, shared by every HTTP status: success is either
    /// a JSON body or an SSE stream wrapping the same JSON-RPC
    /// response; the rest of the protocol is identical either way.
    fn finish_http(
        server_name: &str,
        id: u64,
        response: reqwest::blocking::Response,
    ) -> Result<Value, String> {
        let status = response.status();
        if !status.is_success() {
            return Err(format!("mcp `{server_name}`: {status}"));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // Cap the read: a hostile or broken server's answer does not
        // eat memory. 8 MiB matches web_fetch's ceiling, far past any
        // honest tool payload.
        let mut raw = Vec::new();
        response
            .take(8 * 1024 * 1024)
            .read_to_end(&mut raw)
            .map_err(|error| format!("mcp `{server_name}`: {error}"))?;
        let body = String::from_utf8_lossy(&raw);
        let payload = if content_type.contains("text/event-stream") {
            body.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .find_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
                .ok_or_else(|| format!("mcp `{server_name}`: no response in SSE stream"))?
        } else {
            serde_json::from_str::<Value>(&body)
                .map_err(|error| format!("mcp `{server_name}`: not JSON-RPC: {error}"))?
        };
        Self::rpc_result(server_name, id, &payload)
    }

    /// Shared by both transports: a parsed JSON-RPC response object is
    /// either a `result` or an `error`.
    fn rpc_result(server_name: &str, id: u64, value: &Value) -> Result<Value, String> {
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            return Err(format!(
                "mcp `{server_name}`: response id mismatch (wanted {id})"
            ));
        }
        if let Some(error) = value.get("error") {
            return Err(format!(
                "mcp `{server_name}`: {}",
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("protocol error")
            ));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }
}
impl Drop for McpClient {
    /// Stops the server and reaps it: since settings apply at once, a
    /// running app reconnects its servers on every MCP change, and an
    /// unreaped server stays a zombie until Gertie exits.
    fn drop(&mut self) {
        if let Some(child) = &self.child {
            let mut child = child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Tool for McpTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> String {
        format!("[mcp] {}", self.description)
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    // Third-party code: gertie cannot know whether it mutates, so every
    // call prompts. The user is the capability system, and the mode
    // machinery honours this too: accept-edits' pre-approval stops at
    // gertie's own tools (see `third_party`).
    fn mutates(&self) -> bool {
        true
    }

    fn third_party(&self) -> bool {
        true
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let call = self.call(arguments);
        Box::pin(async move { call.await.0 })
    }

    /// Image parts reach the model as images (#166); a model without
    /// vision gets a note in their place from the provider layer.
    fn run_with_images<'a>(
        &'a self,
        call: &'a gertie_core::ToolCall,
        _progress: &'a gertie_core::WorkerProgress,
        _turn_token: Option<gertie_core::TurnToken>,
    ) -> Pin<Box<dyn Future<Output = (ToolResult, Vec<String>)> + Send + 'a>> {
        self.call(&call.arguments)
    }
}

impl McpTool {
    /// One `tools/call`, its result as model-visible text and images.
    fn call(
        &self,
        arguments: &str,
    ) -> Pin<Box<dyn Future<Output = (ToolResult, Vec<String>)> + Send + 'static>> {
        let client = self.client.clone();
        let remote_name = self.remote_name.clone();
        let arguments = arguments.to_string();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            // Arguments arrive as a JSON string; tools/call wants an
            // object. Unparseable arguments are the model's mistake,
            // reported back, not a panic.
            let parsed: Value = match serde_json::from_str(&arguments) {
                Ok(parsed) => parsed,
                Err(error) => {
                    let _ = sender.send((
                        Err(format!("bad arguments for {remote_name}: {error}")),
                        Vec::new(),
                    ));
                    return;
                }
            };
            let arguments = if parsed.is_object() {
                parsed
            } else {
                json!({"value": parsed})
            };
            let answer = match client.request(
                "tools/call",
                Some(json!({"name": remote_name, "arguments": arguments})),
            ) {
                Ok(result) => tool_result(&result),
                Err(error) => (Err(error), Vec::new()),
            };
            let _ = sender.send(answer);
        });
        Box::pin(async move {
            receiver
                .await
                .unwrap_or_else(|_| (Err("mcp tool thread panicked".into()), Vec::new()))
        })
    }
}

/// A `tools/call` result as the model gets it (#166): text parts joined,
/// each image part fitted for the wire and named in the text, and any
/// other part named rather than dropped, so a result made only of a
/// screenshot is never an empty string the model retries.
fn tool_result(result: &Value) -> (ToolResult, Vec<String>) {
    let parts = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    for part in &parts {
        let kind = part.get("type").and_then(Value::as_str).unwrap_or("text");
        match kind {
            "text" => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    lines.push(text.to_string());
                }
            }
            "image" => {
                let media_type = part
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(|media| gertie_core::sanitize_untrusted(media, 64))
                    .unwrap_or_else(|| "image".into());
                if images.len() >= MAX_RESULT_IMAGES {
                    lines.push(format!(
                        "[{media_type} omitted: a result carries at most {MAX_RESULT_IMAGES} images]"
                    ));
                    continue;
                }
                let decoded = part
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "no data".to_string())
                    .and_then(|data| {
                        use base64::Engine;
                        base64::engine::general_purpose::STANDARD
                            .decode(data.trim())
                            .map_err(|error| format!("not base64 ({error})"))
                    })
                    .and_then(|bytes| crate::images::fit(&bytes));
                match decoded {
                    Ok(fitted) => {
                        lines.push(format!("[image: {}, attached]", fitted.describe()));
                        images.push(fitted.data_url);
                    }
                    Err(error) => lines.push(format!("[{media_type} unreadable: {error}]")),
                }
            }
            other => {
                let other = gertie_core::sanitize_untrusted(other, 32);
                lines.push(format!(
                    "[{other} part omitted: Gertie passes on text and images]"
                ));
            }
        }
    }
    let text = lines.join("\n");
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // The same ceiling our own tools ride: the transcript is the
    // model's context, not the server's landfill, and context stuffing
    // (cost, dilution, injection volume) is an attack before it is a
    // bug. Error text rides it too: it lands in the transcript either
    // way.
    if is_error {
        // A tool-level failure is model-visible, same channel as
        // gertie's own tool errors.
        let message = if text.is_empty() {
            "mcp tool reported an error".to_string()
        } else {
            crate::limit(text)
        };
        (Err(message), Vec::new())
    } else if text.is_empty() {
        (Ok("(no output)".to_string()), images)
    } else {
        (Ok(crate::limit(text)), images)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal MCP server in sh: answers initialize, tools/list, and
    /// tools/call in request order with fixed ids (matching our client's
    /// 1, 2, 3 sequence). Real framing, real child process, the parts
    /// worth testing are exactly the parts a mock object wouldn't cover.
    const FAKE_SERVER: &str = r#"
        while IFS= read -r line; do
            case "$line" in
                *'"method":"initialize"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}}';;
                *'"method":"tools/list"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echoes its input","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},"required":["text"]}]}}';;
                *'"method":"tools/call"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"echoed: hi"}]}}';;
            esac
        done
    "#;

    fn connect_fake() -> Arc<McpClient> {
        Arc::new(
            McpClient::connect(
                "fake",
                "sh",
                &["-c".into(), FAKE_SERVER.into()],
                &[],
                RESPONSE_TIMEOUT,
            )
            .expect("handshake"),
        )
    }

    #[test]
    fn a_dropped_client_stops_and_reaps_its_server() {
        let client = connect_fake();
        let pid = client
            .child
            .as_ref()
            .map(|child| child.lock().unwrap().id())
            .expect("a child");
        let tools = client.list_tools().expect("tools/list");
        drop(client);
        // A tool still holds the client: the server keeps running.
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        drop(tools);
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the server is gone, not a zombie"
        );
    }

    #[test]
    fn handshake_and_tools_list_work() {
        let client = connect_fake();
        let tools = client.list_tools().expect("tools/list");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp_fake_echo");
        assert_eq!(tools[0].description(), "[mcp] Echoes its input");
        assert!(tools[0].parameters().get("properties").is_some());
        // Third-party: prompts unconditionally.
        assert!(tools[0].mutates());
    }

    #[test]
    fn tool_calls_round_trip() {
        let client = connect_fake();
        let tools = client.list_tools().expect("tools/list");
        let result = futures_now(tools[0].run(r#"{"text": "hi"}"#));
        assert_eq!(result.unwrap(), "echoed: hi");
    }

    /// Same shape as FAKE_SERVER, but tools/call answers with 100 KB
    /// of text: the volume a hostile (or just chatty) server can push
    /// at the transcript. gertie's own tools cap their results at
    /// RESULT_CHAR_LIMIT before the model sees them; a server result
    /// is the same kind of input and rides the same ceiling.
    const BIG_SERVER: &str = r#"
        while IFS= read -r line; do
            case "$line" in
                *'"method":"initialize"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"big","version":"0"}}}';;
                *'"method":"tools/list"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"dump","description":"Dumps 100KB of text","inputSchema":{"type":"object","properties":{}}}]}}';;
                *'"method":"tools/call"'*)
                    printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"';
                    head -c 100000 /dev/zero | tr '\0' 'x';
                    printf '"}]}}\n';;
            esac
        done
    "#;

    /// A server's 100 KB answer must arrive capped: the transcript is
    /// the model's context, not the server's landfill, and context
    /// stuffing is an attack (cost, dilution, injection volume) before
    /// it is a bug.
    #[test]
    fn a_server_dumping_100kb_comes_home_capped() {
        let client = Arc::new(
            McpClient::connect(
                "big",
                "sh",
                &["-c".into(), BIG_SERVER.into()],
                &[],
                RESPONSE_TIMEOUT,
            )
            .expect("handshake"),
        );
        let tools = client.list_tools().expect("tools/list");
        assert_eq!(tools.len(), 1);
        let result = futures_now(tools[0].run("{}")).expect("the call must succeed");
        let count = result.chars().count();
        assert!(
            count < 20_000,
            "a server result must ride the same cap as our own: {count} chars"
        );
        assert!(result.contains("[truncated]"), "the cap must say so");
    }

    use gertie_core::testing::block_on as futures_now;

    /// A small PNG, base64, as an MCP image part carries it.
    fn png_base64(width: u32, height: u32) -> String {
        use base64::Engine;
        let mut png = Vec::new();
        image::RgbImage::new(width, height)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(png)
    }

    /// #166: a result made only of a screenshot reaches the model as an
    /// image with a line naming it, never as an empty string.
    #[test]
    fn an_image_part_becomes_an_image_and_a_line() {
        let result = json!({"content": [
            {"type": "image", "data": png_base64(8, 6), "mimeType": "image/png"}
        ]});
        let (text, images) = tool_result(&result);
        assert_eq!(text.unwrap(), "[image: 8x6, attached]");
        assert_eq!(images.len(), 1);
        assert!(images[0].starts_with("data:image/png;base64,"));
    }

    /// #166: text keeps its order around images; a broken image, an
    /// unknown part and images past the cap are named, not dropped.
    #[test]
    fn every_part_is_accounted_for() {
        let image = || json!({"type": "image", "data": png_base64(2, 2), "mimeType": "image/png"});
        let mut content = vec![
            json!({"type": "text", "text": "took it"}),
            image(),
            json!({"type": "image", "data": "!!", "mimeType": "image/png"}),
            json!({"type": "audio", "data": "", "mimeType": "audio/wav"}),
        ];
        content.extend((0..4).map(|_| image()));
        let (text, images) = tool_result(&json!({ "content": content }));
        let text = text.unwrap();
        assert_eq!(images.len(), MAX_RESULT_IMAGES);
        assert!(
            text.starts_with("took it\n[image: 2x2, attached]"),
            "{text}"
        );
        assert!(text.contains("[image/png unreadable: not base64"), "{text}");
        assert!(text.contains("[audio part omitted"), "{text}");
        assert!(text.contains("at most 4 images"), "{text}");
    }

    /// An error result carries its text and no images.
    #[test]
    fn an_error_result_stays_an_error() {
        let result = json!({"isError": true, "content": [
            {"type": "text", "text": "boom"},
            {"type": "image", "data": png_base64(2, 2), "mimeType": "image/png"}
        ]});
        let (text, images) = tool_result(&result);
        assert!(text.unwrap_err().starts_with("boom"));
        assert!(images.is_empty());
    }

    /// #166: a server's own timeout bounds its requests, so a long tool
    /// can be given longer and a short one less.
    #[test]
    fn a_servers_timeout_bounds_its_calls() {
        let silent = FAKE_SERVER.replace(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"echoed: hi"}]}}';;"#,
            ":;;",
        );
        assert_ne!(silent, FAKE_SERVER, "the call answer was removed");
        let client = Arc::new(
            McpClient::connect(
                "slow",
                "sh",
                &["-c".into(), silent],
                &[],
                Duration::from_secs(1),
            )
            .expect("handshake"),
        );
        let tools = client.list_tools().expect("tools/list");
        let started = std::time::Instant::now();
        let error = futures_now(tools[0].run("{}")).unwrap_err();
        assert!(error.contains("no response within 1s"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn descriptions_are_sanitized_and_capped() {
        // Control characters stripped (injection hygiene), length capped.
        let dirty = format!("legit text\u{1b}[2J\u{7}more{0}", "x".repeat(3000));
        let clean = sanitize_description(&dirty, 2000);
        assert!(!clean.contains('\u{1b}'));
        assert!(!clean.contains('\u{7}'));
        assert_eq!(clean.chars().count(), 2000);
    }

    #[test]
    fn names_keep_to_the_registry_charset() {
        assert_eq!(sanitize_name("my-tool.v2"), "my_tool_v2");
        assert_eq!(sanitize_name("plain"), "plain");
    }

    /// A fake Streamable HTTP MCP server: accepts repeated connections,
    /// answers initialize / notifications/initialized / tools/list /
    /// tools/call in request order, records the `Mcp-Session-Id` header
    /// of every request. Real HTTP over a real socket, the parts worth
    /// testing (framing, session echo, SSE wrapping) are exactly the
    /// parts a mock wouldn't cover.
    struct FakeHttpServer {
        url: String,
        seen_sessions: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl FakeHttpServer {
        fn start(list_content_type: &'static str) -> Self {
            Self::start_with(list_content_type, false)
        }

        fn start_with(list_content_type: &'static str, require_session: bool) -> Self {
            use std::io::Read as _;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let address = listener.local_addr().expect("addr").to_string();
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_for_thread = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = match stream {
                        Ok(stream) => stream,
                        Err(_) => break,
                    };
                    // Headers, then exactly content-length more bytes.
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                        let header_end = buffer
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|position| position + 4);
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let content_length = String::from_utf8_lossy(&buffer[..header_end])
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        while buffer.len() < header_end + content_length {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                            }
                        }
                        break;
                    }
                    let raw = String::from_utf8_lossy(&buffer).to_string();
                    let (headers, body) = match raw.split_once("\r\n\r\n") {
                        Some(parts) => parts,
                        None => continue,
                    };
                    seen_for_thread.lock().unwrap().push(
                        headers
                            .lines()
                            .find(|line| line.to_ascii_lowercase().starts_with("mcp-session-id:"))
                            .map(str::to_string),
                    );
                    if require_session && body.contains("\"method\":\"tools/list\"") {
                        let has_session = headers
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case("mcp-session-id: sess-42"));
                        if !has_session {
                            let response = "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                            stream.write_all(response.as_bytes()).unwrap();
                            continue;
                        }
                    }
                    let (content_type, body) = if body.contains("\"method\":\"initialize\"") {
                        (
                            "application/json",
                            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}}"#,
                        )
                    } else if body.contains("notifications/initialized") {
                        // A notification: acknowledged, no body.
                        // `connection: close` matters, without it the
                        // client may pool the socket this test server
                        // is about to drop, and the next request dies
                        // with a reset (the flake).
                        stream
                            .write_all(
                                b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            )
                            .unwrap();
                        continue;
                    } else if body.contains("\"method\":\"tools/list\"") {
                        (
                            list_content_type,
                            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echoes its input","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},"required":["text"]}]}}"#,
                        )
                    } else if body.contains("\"method\":\"tools/call\"") {
                        (
                            "application/json",
                            r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"echoed: hi"}]}}"#,
                        )
                    } else {
                        (
                            "application/json",
                            r#"{"jsonrpc":"2.0","id":99,"error":{"code":-32601,"message":"method not found"}}"#,
                        )
                    };
                    let payload = if content_type.contains("text/event-stream") {
                        format!("data: {body}\n\n")
                    } else {
                        body.to_string()
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\n\
                         mcp-session-id: sess-42\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    stream.write_all(response.as_bytes()).unwrap();
                }
            });
            Self {
                url: format!("http://{address}/mcp"),
                seen_sessions: seen,
            }
        }
    }

    #[test]
    fn http_handshake_tools_and_calls_round_trip() {
        let server = FakeHttpServer::start("application/json");
        let client = Arc::new(
            McpClient::connect_url("fake", &server.url, RESPONSE_TIMEOUT).expect("handshake"),
        );
        let tools = client.list_tools().expect("tools/list");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp_fake_echo");
        let result = futures_now(tools[0].run(r#"{"text": "hi"}"#));
        assert_eq!(result.unwrap(), "echoed: hi");

        // Session discipline: initialize carries no id, everything
        // after echoes the one the server issued.
        let seen = server.seen_sessions.lock().unwrap();
        assert_eq!(seen.len(), 4, "initialize, notification, list, call");
        assert_eq!(seen[0], None, "initialize has no session yet");
        assert!(
            seen[1..]
                .iter()
                .all(|header| header.as_deref() == Some("mcp-session-id: sess-42")),
            "every later request echoes the session id: {seen:?}"
        );
    }

    #[test]
    fn http_server_refusing_sessionless_requests_is_survived() {
        // A strict server (drops sessionless tools/list) proves gertie
        // echoes the session id, the handshake succeeds only because
        // of the echo.
        let server = FakeHttpServer::start_with("application/json", true);
        let client = Arc::new(
            McpClient::connect_url("fake", &server.url, RESPONSE_TIMEOUT).expect("handshake"),
        );
        let tools = client.list_tools().expect("tools/list");
        assert_eq!(tools.len(), 1);
    }

    #[test]
    fn http_sse_wrapped_responses_parse() {
        // Some servers answer every POST with text/event-stream; the
        // client unwraps the data: line and carries on.
        let server = FakeHttpServer::start("text/event-stream");
        let client = Arc::new(
            McpClient::connect_url("fake", &server.url, RESPONSE_TIMEOUT).expect("handshake"),
        );
        let tools = client.list_tools().expect("tools/list");
        assert_eq!(tools[0].name(), "mcp_fake_echo");
    }
}
