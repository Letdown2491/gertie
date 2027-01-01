//! gertie-providers: adapts model vendors to gertie's typed event stream.
//!
//! The [`Provider`] trait is gertie's most important API. It is designed
//! around an agent harness's needs (typed events, whole normalized tool
//! calls, usage accounting, cancellation), never around a vendor's wire
//! format. OpenAI's schema is just the first adapter.

use futures_core::stream::BoxStream;
use gertie_core::Event;
use gertie_core::request::{Request, WireMessage};
use std::time::Duration;

// The Provider trait and Request shape are core concepts (the loop drives
// them directly); this crate only implements them.
pub use gertie_core::{Provider, ToolCall, ToolSpec};

/// Which wire protocol an endpoint speaks. OpenAI's chat/completions
/// schema is the default and the most universal (ppq.ai, OpenRouter,
/// Ollama, vLLM); Anthropic's Messages API is the first second adapter:
/// the honest test of whether the Provider trait is really
/// vendor-neutral; Replay is the dev/test wire that streams scripted
/// scenarios through the real loop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Wire {
    #[default]
    OpenAI,
    Anthropic,
    Replay,
}

impl Wire {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "openai" => Some(Self::OpenAI),
            "anthropic" => Some(Self::Anthropic),
            "replay" => Some(Self::Replay),
            _ => None,
        }
    }

    /// The name [`parse`](Self::parse) reads back: the config's own
    /// spelling, so a wire that round-trips is the wire that was asked
    /// for.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Replay => "replay",
        }
    }
}

/// How hard the model reasons before it answers (#132): sent as
/// `reasoning_effort` on the OpenAI-compatible wire and as
/// `output_config.effort` on the Anthropic wire. An endpoint without
/// one sends nothing, so the provider's default applies and a server
/// that rejects the field never sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    /// Every level, lowest first: the order Settings offers them in.
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == name.trim().to_lowercase())
    }

    /// The value both wires send.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// One configured endpoint: where to POST, how to authenticate, what model
/// to ask for. Keys resolve from config values or the environment at
/// construction time, never stored in logs or events.
#[derive(Clone)]
pub struct Endpoint {
    pub name: String,
    /// e.g. `https://api.ppq.ai/v1`: the wire appends its own path
    /// (`/chat/completions`, `/v1/messages`).
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// Model context window in tokens; None disables compaction.
    pub context_window: Option<u64>,
    pub wire: Wire,
    /// Whether the model reads images (#50). Off: every image in the
    /// request (an attachment, a screenshot) is replaced by a note
    /// saying so, rather than pixels the endpoint rejects or the model
    /// silently ignores. The tools that make images name their files
    /// in the text, so the model still knows where they are.
    pub vision: bool,
    /// The longest silence a reply may keep (#91): no headers, or no
    /// bytes between two reads, for this long is a stalled reply. None
    /// is [`STALL_TIMEOUT`].
    pub stall_timeout: Option<Duration>,
    /// How hard the model reasons (#132). None sends nothing.
    pub reasoning_effort: Option<Effort>,
}

/// The default stall limit (#91). Long enough for a model that thinks
/// silently before its first token, short enough that a dead stream
/// fails in minutes, not after three five-minute waits.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(180);

/// How often a reply that is still arriving says so (#91).
pub(crate) const HEARD_EVERY: Duration = Duration::from_secs(5);

impl Endpoint {
    /// The stall limit in force.
    pub fn stall_limit(&self) -> Duration {
        self.stall_timeout.unwrap_or(STALL_TIMEOUT)
    }
}

// Debug is hand-rolled for one reason: the key. A struct that carries
// a secret must not print it because someone logged the request
// pipeline. No `{:?}` of an Endpoint ever shows more than the key's
// presence.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "…"))
            .field("context_window", &self.context_window)
            .field("wire", &self.wire)
            .field("vision", &self.vision)
            .field("stall_timeout", &self.stall_timeout)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

/// Retry policy per DESIGN.md: auto-retry transient failures with
/// exponential backoff + jitter; never auto-retry auth errors.
pub(crate) const MAX_ATTEMPTS: u32 = 3;
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

pub mod anthropic;
pub mod discover;
mod envelope;
pub mod log;
mod overflow;
pub mod replay;

pub use anthropic::Anthropic;
pub use replay::ReplayProvider;

/// The wire adapters, behind one type. The loop and UI take this;
/// which wire a given endpoint speaks is decided once, at construction.
pub enum AnyProvider {
    OpenAI(OpenAICompatible),
    Anthropic(Anthropic),
    Replay(ReplayProvider),
}

impl AnyProvider {
    /// The window compaction runs on: the one the user set, else the
    /// one the server reported loading (#68), else none.
    pub fn context_window(&self) -> Option<u64> {
        match self {
            Self::OpenAI(provider) => provider.context_window(),
            Self::Anthropic(provider) => provider.context_window(),
            Self::Replay(provider) => provider.context_window(),
        }
    }

    /// The preferred endpoint.
    pub fn endpoint(&self) -> Option<&Endpoint> {
        match self {
            Self::OpenAI(provider) => provider.endpoints.first(),
            Self::Anthropic(provider) => provider.endpoints.first(),
            Self::Replay(_) => None,
        }
    }

    /// Where the window comes from, for the settings page and the
    /// sent panel.
    pub fn window_source(&self) -> WindowSource {
        self.endpoint()
            .map_or(WindowSource::Unknown, WindowSource::of)
    }

    /// Checks the server's window again when the user set none, the
    /// endpoint is local, and the last check is missing or stale.
    /// Blocking: call it off the UI thread. A failed check changes
    /// nothing.
    pub fn refresh_window(&self) {
        if let Some(endpoint) = self.endpoint()
            && endpoint.context_window.is_none()
            && discover::is_local(&endpoint.base_url)
            && discover::needs_detection(&endpoint.base_url, &endpoint.model)
        {
            discover::detect_and_remember(
                &endpoint.base_url,
                &endpoint.model,
                endpoint.api_key.as_deref(),
            );
        }
    }

    pub fn with_endpoints(endpoints: Vec<Endpoint>) -> Result<Self, reqwest::Error> {
        match endpoints
            .first()
            .map(|endpoint| endpoint.wire.clone())
            .unwrap_or_default()
        {
            Wire::OpenAI => OpenAICompatible::with_endpoints(endpoints).map(Self::OpenAI),
            Wire::Anthropic => Anthropic::with_endpoints(endpoints).map(Self::Anthropic),
            Wire::Replay => ReplayProvider::with_endpoints(endpoints).map(Self::Replay),
        }
    }
}

impl gertie_core::Provider for AnyProvider {
    fn label(&self) -> Option<String> {
        self.endpoint()
            .map(|endpoint| format!("{}/{}", endpoint.name, endpoint.model))
    }

    fn stream(&self, request: Request) -> BoxStream<'static, Event> {
        match self {
            Self::OpenAI(provider) => provider.stream(request),
            Self::Anthropic(provider) => provider.stream(request),
            Self::Replay(provider) => provider.stream(request),
        }
    }
}

/// Any OpenAI-compatible chat/completions endpoint (ppq.ai, OpenRouter,
/// Ollama's OpenAI mode, LM Studio, vLLM, …), plus optional fallbacks.
pub struct OpenAICompatible {
    /// Ordered: [0] is preferred; the rest are tried in sequence when an
    /// endpoint dies before producing any content. Once an endpoint
    /// streams content the turn is committed to it. A model switch
    /// mid-reply would orphan what the user already saw.
    pub(crate) endpoints: Vec<Endpoint>,
}

impl OpenAICompatible {
    /// Configured context window (the preferred endpoint's), for the
    /// loop's compaction trigger.
    pub fn context_window(&self) -> Option<u64> {
        self.endpoints.first().and_then(Endpoint::window_in_force)
    }
}

/// Where an endpoint's context window comes from (#68).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSource {
    /// The user set it: it always wins.
    Set(u64),
    /// The server reported loading the model with it.
    Detected(u64),
    /// Only the model's advertised maximum is known: shown, not used.
    Advertised(u64),
    Unknown,
}

impl WindowSource {
    pub fn of(endpoint: &Endpoint) -> Self {
        if let Some(window) = endpoint.context_window {
            return Self::Set(window);
        }
        match discover::detected(&endpoint.base_url, &endpoint.model) {
            Some(discover::Window::Loaded(window)) => Self::Detected(window),
            Some(discover::Window::Advertised(window)) => Self::Advertised(window),
            _ => Self::Unknown,
        }
    }

    /// The window compaction uses: set or detected, never advertised.
    pub fn in_force(self) -> Option<u64> {
        match self {
            Self::Set(window) | Self::Detected(window) => Some(window),
            Self::Advertised(_) | Self::Unknown => None,
        }
    }
}

impl Endpoint {
    /// The user's window, else the detected loaded one.
    pub fn window_in_force(&self) -> Option<u64> {
        WindowSource::of(self).in_force()
    }
}

/// Per-request state: reqwest clients are cheap Arc handles; the endpoint
/// is small. Cloning sidesteps lifetime plumbing through the spawned task.
#[derive(Clone)]
pub(crate) struct RequestScoped {
    pub(crate) endpoint: Endpoint,
    pub(crate) client: reqwest::Client,
}

/// What one HTTP attempt decided.
pub(crate) enum Outcome {
    /// Stream completed (however it ended, errors were already sent).
    Done,
    /// Auth/config problem: never retried.
    Fatal(String),
    /// Worth retrying per the policy.
    Transient(String),
    /// The usage/rate limit refused the call (HTTP 429). Retried like a
    /// transient (brief blips recover), but the terminal outcome is
    /// Limited, not Error: the turn ends with a Resume affordance, not
    /// a failure report. `retry_after` is the wait the server asked
    /// for, when it named one (#132).
    Limited {
        message: String,
        retry_after: Option<Duration>,
    },
    /// The request was too big for the model's context window (#67).
    /// Never retried as is and never sent to a fallback: the loop
    /// shrinks the history and asks again.
    Overflow { message: String, limit: Option<u64> },
    /// Nothing arrived for the endpoint's stall limit (#91): retried
    /// once, a second stall ends the attempt.
    Stalled(String),
}

/// What a stall says, for the turn's error and the provider log.
pub(crate) fn stalled(endpoint: &Endpoint) -> Outcome {
    Outcome::Stalled(format!(
        "no reply from {} for {}s",
        endpoint.name,
        endpoint.stall_limit().as_secs()
    ))
}

/// Why the retry policy gave up. The distinction is the UI's: an error
/// is a report; a limit ends the turn in a persisted Limited state
/// with a manual Resume.
pub(crate) enum Terminal {
    Error(String),
    Limited(String),
    Overflow { message: String, limit: Option<u64> },
}

/// An unsuccessful response's outcome when it is not auth, a limit or
/// a server error: an overflow when the body says so (#67), else fatal.
pub(crate) fn client_error(status: reqwest::StatusCode, detail: &str) -> Outcome {
    match overflow::detect(detail) {
        Some((message, limit)) => Outcome::Overflow { message, limit },
        None => Outcome::Fatal(format!(
            "{status}: {}",
            gertie_core::text::prefix_chars(detail, 200)
        )),
    }
}

/// One partially accumulated tool call: OpenAI-compatible servers stream a
/// tool call as many small deltas keyed by index; gertie normalizes them
/// so the loop and UI only ever see whole calls.
#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    announced: Announced,
}

/// How far a call being written was last announced (#97).
#[derive(Default)]
pub(crate) struct Announced {
    name_len: usize,
    detail: bool,
    chars: usize,
}

/// Arguments grown by this much since the last announcement earn
/// another: enough to show progress, few enough not to flood the turn.
const WRITING_STEP: usize = 512;

/// Tells the turn a call is being written (#97), when something about
/// it changed enough to show: the name grew, the path became readable,
/// or the arguments grew by [`WRITING_STEP`].
pub(crate) fn announce_writing(
    index: usize,
    name: &str,
    arguments: &str,
    announced: &mut Announced,
    sender: &envelope::Sender,
) {
    if name.is_empty() {
        return;
    }
    let detail = gertie_core::text::partial_detail(arguments);
    let changed = name.len() != announced.name_len
        || (detail.is_some() && !announced.detail)
        || arguments.len() >= announced.chars + WRITING_STEP;
    if !changed {
        return;
    }
    announced.name_len = name.len();
    announced.detail |= detail.is_some();
    announced.chars = arguments.len();
    let _ = sender.send(Event::CallWriting {
        index,
        name: name.to_string(),
        detail,
        chars: arguments.len(),
    });
}

impl OpenAICompatible {
    pub fn new(endpoint: Endpoint) -> Result<Self, reqwest::Error> {
        Self::with_endpoints(vec![endpoint])
    }

    /// Preferred endpoint plus fallbacks. When an endpoint fails before
    /// producing any content (auth rejected, connection refused, 5xx
    /// after retries), the next endpoint is tried, invisibly: an
    /// Event::Error is terminal for the turn (the loop stops on the
    /// first one), so nothing is emitted until every endpoint is
    /// exhausted.
    pub fn with_endpoints(endpoints: Vec<Endpoint>) -> Result<Self, reqwest::Error> {
        Ok(Self { endpoints })
    }
}

impl Provider for OpenAICompatible {
    fn stream(&self, request: Request) -> BoxStream<'static, Event> {
        envelope::stream(
            self.endpoints.clone(),
            request,
            |scoped, request, sender| Box::pin(scoped.attempt_once(request, sender)),
        )
    }
}

impl RequestScoped {
    async fn attempt_once(&self, request: &Request, sender: &envelope::Sender) -> Outcome {
        let body = request_body(&self.endpoint, request);
        let mut request = self.client.post(endpoint_url(&self.endpoint)).json(&body);
        if let Some(key) = &self.endpoint.api_key {
            request = request.bearer_auth(key);
        }

        let response = match tokio::time::timeout(self.endpoint.stall_limit(), request.send()).await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Outcome::Transient(format!("connection failed: {error}")),
            Err(_) => return stalled(&self.endpoint),
        };

        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Outcome::Fatal(format!("auth rejected ({status}): check the API key"));
        }
        // The rate limit is a 4xx, not a server error, but it gets its
        // own outcome: retried like a transient, terminal as Limited.
        if status.as_u16() == 429 {
            return limited(response).await;
        }
        if status.is_server_error() {
            let detail = response.text().await.unwrap_or_default();
            return Outcome::Transient(format!(
                "{status}: {}",
                gertie_core::text::prefix_chars(&detail, 200)
            ));
        }
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return client_error(status, &detail);
        }

        parse_sse(response.bytes_stream(), sender, &self.endpoint).await
    }
}

/// The OpenAI-compatible request body for `request` on `endpoint`.
fn request_body(endpoint: &Endpoint, request: &Request) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": endpoint.model,
        "messages": wire_messages(&readable_by(endpoint, request).messages),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max) = request.max_output_tokens {
        body["max_tokens"] = serde_json::json!(max);
    }
    if let Some(effort) = endpoint.reasoning_effort {
        body["reasoning_effort"] = serde_json::json!(effort.as_str());
    }
    if !request.tools.is_empty() {
        body["tools"] = serde_json::json!(
            request
                .tools
                .iter()
                .map(|spec| serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    },
                }))
                .collect::<Vec<_>>()
        );
    }
    body
}

/// Names a file that gets every tool-call piece as the endpoint sent it, and
/// every chunk that could not be read (#189): the stored arguments only show
/// what the pieces made, not whether one went missing on the way.
const TOOL_LOG_ENV: &str = "GERTIE_TOOL_LOG";

/// Adds one chunk to the log. It holds what the calls hold, so only its owner
/// can read it. A log that fails never stops a reply.
fn log_tool_piece(path: &std::path::Path, payload: &str) {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(format!("{payload}\n").as_bytes());
    }
}

/// SSE parse: line-oriented `data:` events; `[DONE]` closes; usage arrives
/// on a final chunk when the server supports include_usage.
///
/// How the reply ended decides what the loop may do with it (#66):
/// `[DONE]`, or a final `finish_reason` and then a clean close (some
/// servers skip `[DONE]`), is a whole reply, unless that reason says
/// the output limit or a filter stopped it. A transport error, or a
/// close with neither signal, is a drop: tool calls still being
/// assembled are thrown away, and a drop before anything usable
/// arrived is retried like a failed connection.
async fn parse_sse(
    stream: impl futures_core::Stream<Item = Result<bytes::Bytes, reqwest::Error>>,
    sender: &envelope::Sender,
    endpoint: &Endpoint,
) -> Outcome {
    let mut stream = std::pin::pin!(stream);
    let mut lines = envelope::SseLines::default();
    let mut tool_calls: Vec<PartialToolCall> = Vec::new();
    let mut finish: Option<String> = None;
    let mut produced = false;
    let mut transport_error: Option<String> = None;
    let tool_log = std::env::var_os(TOOL_LOG_ENV).map(std::path::PathBuf::from);
    loop {
        match lines.read(&mut stream, endpoint, sender).await {
            envelope::Read::Lines => {}
            envelope::Read::Closed => break,
            envelope::Read::Dropped(error) => {
                transport_error = Some(error);
                break;
            }
            envelope::Read::Finished(outcome) => return outcome,
        }
        while let Some(line) = lines.next_line() {
            let Some(payload) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload == "[DONE]" {
                return finish_reply(finish.as_deref(), &tool_calls, sender);
            }
            let parsed = serde_json::from_str::<serde_json::Value>(payload);
            if let Some(log) = &tool_log
                && (parsed.is_err() || payload.contains("\"tool_calls\""))
            {
                log_tool_piece(log, payload);
            }
            let Ok(value) = parsed else {
                continue;
            };
            // An overflow reported in the stream, before any reply:
            // the loop can shrink and ask again (#67).
            if !produced
                && value.get("error").is_some()
                && let Some((message, limit)) = overflow::detect(payload)
            {
                return Outcome::Overflow { message, limit };
            }
            if let Some(message) = value.get("error").and_then(|error| error.get("message")) {
                let _ = sender.send(Event::Error {
                    message: message.as_str().unwrap_or("unknown error").to_string(),
                });
                return Outcome::Done;
            }
            produced |= emit_delta(&value, &mut tool_calls, sender);
            if let Some(reason) = value
                .pointer("/choices/0/finish_reason")
                .and_then(|reason| reason.as_str())
            {
                finish = Some(reason.to_string());
            }
            if let Some((input, output, cached)) = value.get("usage").and_then(read_usage) {
                let _ = sender.send(Event::Usage {
                    input_tokens: input,
                    output_tokens: output,
                    cached_input_tokens: cached,
                });
            }
        }
    }
    // A finish reason comes on the reply's last chunk, after every
    // piece of text and every tool-call fragment: once it arrived, the
    // reply is whole, whether the server then skipped [DONE] or the
    // connection dropped on the trailing usage chunk. Anything else is
    // a drop.
    if finish.is_some() {
        return finish_reply(finish.as_deref(), &tool_calls, sender);
    }
    let why = transport_error.unwrap_or_else(|| "the stream closed early".into());
    if !produced {
        // Nothing usable reached the caller: a retry, then the
        // fallback endpoints, can still answer in full.
        return Outcome::Transient(format!(
            "the reply was cut off before any of it arrived: {why}"
        ));
    }
    let _ = sender.send(Event::CutOff {
        reason: gertie_core::CutOff::Interrupted,
    });
    let _ = sender.send(Event::Done);
    Outcome::Done
}

/// The reply ended with its end signal: its tool calls go out whole,
/// unless the finish reason says it was stopped short, in which case
/// they are dropped and the cut-off is named.
fn finish_reply(
    finish: Option<&str>,
    tool_calls: &[PartialToolCall],
    sender: &envelope::Sender,
) -> Outcome {
    let cut_off = match finish {
        Some("length") => Some(gertie_core::CutOff::OutputLimit),
        Some("content_filter") => Some(gertie_core::CutOff::Other("content filter".into())),
        _ => None,
    };
    match cut_off {
        Some(reason) => {
            let _ = sender.send(Event::CutOff { reason });
        }
        None => flush_tool_calls(tool_calls, sender),
    }
    let _ = sender.send(Event::Done);
    Outcome::Done
}

/// Sends one chunk's text and reasoning, and collects its tool-call
/// pieces. True when it sent reply text: the part of a reply a retry
/// can't take back once the caller has seen it.
fn emit_delta(
    value: &serde_json::Value,
    tool_calls: &mut Vec<PartialToolCall>,
    sender: &envelope::Sender,
) -> bool {
    let Some(delta) = value
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("delta"))
    else {
        return false;
    };
    let mut sent_text = false;
    if let Some(content) = delta.get("content").and_then(|content| content.as_str())
        && !content.is_empty()
    {
        let _ = sender.send(Event::Token {
            delta: content.to_string(),
        });
        sent_text = true;
    }
    // A reasoning model's thinking rides its own field(s): GLM and
    // deepseek style APIs use `reasoning_content`, some relays send
    // `reasoning`. Dropped silently, it strands the request behind
    // reasoning the caller never sees (the empty-extraction bug):
    // surfaced as its own event, a thinking-only stream still proves
    // the endpoint is up, and text-only consumers see nothing.
    for key in ["reasoning_content", "reasoning"] {
        if let Some(text) = delta.get(key).and_then(|text| text.as_str())
            && !text.is_empty()
        {
            let _ = sender.send(Event::Reasoning {
                delta: text.to_string(),
            });
        }
    }
    if let Some(calls) = delta.get("tool_calls").and_then(|calls| calls.as_array()) {
        for call in calls {
            let id = call.get("id").and_then(|id| id.as_str()).unwrap_or("");
            // Some relays leave the index off a piece (#180). Skipping it
            // could leave arguments that still parse, with a field gone.
            // It belongs to the call being written, or starts the next.
            let function = call.get("function");
            let text_of = |key: &str| function.and_then(|function| function.get(key)?.as_str());
            let name = text_of("name").unwrap_or("");
            // Nor can a piece with no id and no name be a call of its own,
            // whatever number it carries (#189).
            let starts_nothing = |index: usize| {
                id.is_empty()
                    && name.is_empty()
                    && tool_calls
                        .get(index)
                        .is_none_or(|call| call.id.is_empty() && call.name.is_empty())
            };
            let begun = tool_calls.iter().rposition(|call| !call.name.is_empty());
            let index = match call.get("index").and_then(count) {
                Some(index) => match begun {
                    Some(begun) if starts_nothing(index as usize) => begun,
                    _ => index as usize,
                },
                None => match tool_calls.last() {
                    Some(last) if id.is_empty() || last.id.is_empty() || last.id == id => {
                        tool_calls.len() - 1
                    }
                    _ => tool_calls.len(),
                },
            };
            if tool_calls.len() <= index {
                tool_calls.resize_with(index + 1, PartialToolCall::default);
            }
            let slot = &mut tool_calls[index];
            // Sent again with a later piece, it is still one id.
            if slot.id != id {
                slot.id.push_str(id);
            }
            slot.name.push_str(name);
            match function.and_then(|function| function.get("arguments")) {
                Some(serde_json::Value::String(arguments)) => slot.arguments.push_str(arguments),
                // Sent whole, as the object itself.
                Some(arguments @ serde_json::Value::Object(_)) => {
                    slot.arguments.push_str(&arguments.to_string());
                }
                _ => {}
            }
            announce_writing(
                index,
                &slot.name,
                &slot.arguments,
                &mut slot.announced,
                sender,
            );
        }
    }
    sent_text
}

fn flush_tool_calls(tool_calls: &[PartialToolCall], sender: &envelope::Sender) {
    for call in tool_calls {
        if call.name.is_empty() {
            continue;
        }
        let _ = sender.send(Event::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
    }
}

/// The request as this endpoint can read it (#50): unchanged for a
/// model with vision, and for one without, every image swapped for a
/// note in the message's text. A request with no images borrows.
pub(crate) fn readable_by<'a>(
    endpoint: &Endpoint,
    request: &'a Request,
) -> std::borrow::Cow<'a, Request> {
    let is_image = |attachment: &String| {
        gertie_core::data_url_parts(attachment)
            .is_some_and(|(media_type, _)| media_type.starts_with("image/"))
    };
    let carries_images = request
        .messages
        .iter()
        .any(|message| message.attachments.iter().any(is_image));
    if endpoint.vision || !carries_images {
        return std::borrow::Cow::Borrowed(request);
    }
    let mut request = request.clone();
    for message in &mut request.messages {
        let before = message.attachments.len();
        message
            .attachments
            .retain(|attachment| !is_image(attachment));
        let dropped = before - message.attachments.len();
        if dropped > 0 {
            let note = format!(
                "[{dropped} image{} not sent: this model can't read images]",
                if dropped == 1 { "" } else { "s" }
            );
            let content = message.content.get_or_insert_with(String::new);
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&note);
        }
    }
    std::borrow::Cow::Owned(request)
}

fn wire_role(role: gertie_core::Role) -> &'static str {
    match role {
        gertie_core::Role::System => "system",
        gertie_core::Role::User => "user",
        gertie_core::Role::Assistant => "assistant",
        gertie_core::Role::Tool => "tool",
    }
}

/// Canonical → OpenAI wire. Three shapes matter beyond plain turns:
/// assistant-with-tool-calls (`tool_calls` array), tool results (keyed by
/// `tool_call_id`), and the tool definitions themselves.
fn wire_messages(messages: &[WireMessage]) -> Vec<serde_json::Value> {
    // A tool message carries text only on this wire, so a tool's
    // images (#50) ride in one user message after the run of tool
    // results: the results must follow their assistant message
    // unbroken, and a user message is where image parts are allowed.
    let mut wire = Vec::new();
    let mut pending: Vec<serde_json::Value> = Vec::new();
    for message in messages {
        if message.role != gertie_core::Role::Tool && !pending.is_empty() {
            wire.push(tool_images_message(std::mem::take(&mut pending)));
        }
        if message.role == gertie_core::Role::Tool {
            let images: Vec<&String> = message
                .attachments
                .iter()
                .filter(|attachment| {
                    gertie_core::data_url_parts(attachment)
                        .is_some_and(|(media_type, _)| media_type.starts_with("image/"))
                })
                .collect();
            if !images.is_empty() {
                pending.push(serde_json::json!({
                    "type": "text",
                    "text": format!(
                        "{} ({}):",
                        message.name.clone().unwrap_or_else(|| "tool".into()),
                        message.tool_call_id.clone().unwrap_or_default()
                    ),
                }));
                pending.extend(images.into_iter().map(|image| {
                    serde_json::json!({ "type": "image_url", "image_url": { "url": image } })
                }));
            }
        }
        wire.push(wire_message(message));
    }
    if !pending.is_empty() {
        wire.push(tool_images_message(pending));
    }
    wire
}

/// The user message that carries the images a run of tool results
/// returned, OpenAI's wire has no image part for a tool message.
fn tool_images_message(parts: Vec<serde_json::Value>) -> serde_json::Value {
    let mut content = vec![serde_json::json!({
        "type": "text",
        "text": "Images the tool calls above returned:",
    })];
    content.extend(parts);
    serde_json::json!({ "role": "user", "content": content })
}

fn wire_message(message: &WireMessage) -> serde_json::Value {
    {
        {
            let mut entry = serde_json::Map::new();
            entry.insert("role".into(), serde_json::json!(wire_role(message.role)));
            match message.role {
                gertie_core::Role::Tool => {
                    // The protocol answers one call id per tool message.
                    entry.insert(
                        "tool_call_id".into(),
                        serde_json::json!(message.tool_call_id.clone().unwrap_or_default()),
                    );
                    if let Some(name) = &message.name {
                        entry.insert("name".into(), serde_json::json!(name));
                    }
                    entry.insert(
                        "content".into(),
                        serde_json::json!(message.content.clone().unwrap_or_default()),
                    );
                }
                role => {
                    // Attachments ride only on user turns: the content
                    // becomes a parts array: text first, then one part
                    // per attachment, shaped by media type: images as
                    // `image_url` parts (data URLs pass through whole),
                    // PDFs as `file` parts. No attachments: the plain
                    // string the vast majority of messages are.
                    let has_images =
                        role == gertie_core::Role::User && !message.attachments.is_empty();
                    if has_images {
                        let mut parts = vec![serde_json::json!({
                            "type": "text",
                            "text": message.content.clone().unwrap_or_default(),
                        })];
                        parts.extend(message.attachments.iter().map(|attachment| {
                            match gertie_core::data_url_parts(attachment) {
                                Some((media_type, _)) if media_type.starts_with("image/") => {
                                    serde_json::json!({
                                        "type": "image_url",
                                        "image_url": { "url": attachment },
                                    })
                                }
                                // The one document format the endpoint
                                // reads natively; the name is cosmetic:
                                // the model sees the data.
                                Some(("application/pdf", _)) => serde_json::json!({
                                    "type": "file",
                                    "file": {
                                        "filename": "document.pdf",
                                        "file_data": attachment,
                                    },
                                }),
                                _ => serde_json::json!({
                                    "type": "text",
                                    "text": "[unreadable attachment]",
                                }),
                            }
                        }));
                        entry.insert("content".into(), serde_json::Value::Array(parts));
                    } else {
                        entry.insert(
                            "content".into(),
                            serde_json::json!(message.content.clone().unwrap_or_default()),
                        );
                    }
                    if role == gertie_core::Role::Assistant && !message.tool_calls.is_empty() {
                        entry.insert(
                            "tool_calls".into(),
                            serde_json::json!(
                                message
                                    .tool_calls
                                    .iter()
                                    .map(|call| serde_json::json!({
                                        "id": call.id,
                                        "type": "function",
                                        "function": {
                                            "name": call.name,
                                            "arguments": call.arguments,
                                        },
                                    }))
                                    .collect::<Vec<_>>()
                            ),
                        );
                    }
                }
            }
            serde_json::Value::Object(entry)
        }
    }
}

fn endpoint_url(endpoint: &Endpoint) -> String {
    let base = endpoint.base_url.trim_end_matches('/');
    format!("{base}/chat/completions")
}

/// A 429's outcome (#132): the body for the message, the wait the
/// server asked for from its headers.
pub(crate) async fn limited(response: reqwest::Response) -> Outcome {
    let status = response.status();
    let retry_after = retry_after(response.headers());
    let detail = response.text().await.unwrap_or_default();
    Outcome::Limited {
        message: format!(
            "{status}: {}",
            gertie_core::text::prefix_chars(&detail, 200)
        ),
        retry_after,
    }
}

/// The wait a response asks for (#132): `retry-after-ms` (OpenAI and
/// Anthropic send it), else `retry-after` in seconds. An HTTP date, or
/// anything else unreadable, is no ask: the schedule decides.
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let read = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    // try_: a server's "1e300" is a wait past any limit, not a panic
    // (from_secs_f64 panics when the value overflows; 2.2.0 audit).
    read("retry-after-ms")
        .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
        .or_else(|| read("retry-after").and_then(|secs| Duration::try_from_secs_f64(secs).ok()))
}

/// Tries a rate-limited request gets (#132): one more than a transient,
/// because a limit lifts with time and the waits below give it some.
pub(crate) const MAX_LIMITED_ATTEMPTS: u32 = 4;

/// The longest `Retry-After` worth waiting out inside a turn (#132).
/// A longer ask is a quota, not a blip: the turn ends limited at once
/// and the user resumes when it suits them.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The wait before retry `attempt` (1-based) of a rate-limited request
/// (#132): 2s, 8s, then 20s, each within a quarter either way so
/// clients limited together don't retry together. Never shorter than
/// what the server asked for.
pub(crate) fn limited_backoff(attempt: u32, asked: Option<Duration>) -> Duration {
    // In microseconds. Tests run the schedule in thousandths, so a
    // burnt-out limit costs milliseconds, not half a minute.
    const UNIT: u64 = if cfg!(test) { 1_000 } else { 1_000_000 };
    const STEPS: [u64; 3] = [2 * UNIT, 8 * UNIT, 20 * UNIT];
    let base = STEPS[(attempt.max(1) as usize - 1).min(STEPS.len() - 1)];
    let spread = base / 2; // a quarter either way
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        % (spread + 1);
    let scheduled = Duration::from_micros(base - spread / 2 + jitter);
    scheduled.max(asked.unwrap_or_default())
}

/// Full jitter: uniform in [0, 2^(attempt-1) * base). Clock-derived
/// randomness keeps this dependency-free; precision of the distribution
/// does not matter for a retry delay.
pub(crate) fn backoff(attempt: u32) -> Duration {
    let max = INITIAL_BACKOFF.as_millis() as u64 * (1 << (attempt - 1).min(16));
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        % (max + 1);
    Duration::from_millis(jitter)
}

/// A usage object as (input, output, cached), input counting the whole
/// prompt and cached a subset of it: the loop reads input as the
/// context size, so it must include what the cache served.
///
/// Two shapes reach this wire. The OpenAI one: `prompt_tokens`, which
/// already includes `prompt_tokens_details.cached_tokens`. The
/// Anthropic one, which relays such as ppq switched to: `input_tokens`
/// is only the uncached part, and cache reads and writes are counted
/// beside it, so the three add up to the prompt. Cached stays the
/// reads alone (writes bill at a premium, not a discount); absent
/// cache fields count 0.
fn read_usage(usage: &serde_json::Value) -> Option<(u64, u64, u64)> {
    let field = |name: &str| usage.get(name).and_then(count);
    if let (Some(input), Some(output)) = (field("prompt_tokens"), field("completion_tokens")) {
        let cached = usage
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(count)
            .unwrap_or(0);
        return Some((input, output, cached));
    }
    let (Some(uncached), Some(output)) = (field("input_tokens"), field("output_tokens")) else {
        return None;
    };
    let read = field("cache_read_input_tokens").unwrap_or(0);
    let written = field("cache_creation_input_tokens").unwrap_or(0);
    Some((uncached + read + written, output, read))
}

fn count(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().map(|n| n.max(0) as u64))
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared test harness: a fake HTTP server that answers one POST
    //! with raw bytes, and helpers to drain a provider stream on the
    //! current thread.

    use super::*;
    use futures_core::Stream as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::task::{Context as TaskContext, Poll, Waker};

    /// Drains a stream to completion on the current thread. The provider's
    /// tokio tasks run on their own runtime; this only polls the receiving
    /// end, so `Pending` here means "task still producing", not deadlock.
    /// The stream as the loop acts on it: calls being written (#97) and
    /// the restart that drops them are for showing only.
    pub fn drain_whole(stream: BoxStream<'static, Event>) -> Vec<Event> {
        drain(stream)
            .into_iter()
            .filter(|event| !matches!(event, Event::CallWriting { .. } | Event::Started))
            .collect()
    }

    pub fn drain(mut stream: BoxStream<'static, Event>) -> Vec<Event> {
        let started = std::time::Instant::now();
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);
        let mut events = Vec::new();
        loop {
            match std::pin::Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(event)) => events.push(event),
                Poll::Ready(None) => return events,
                Poll::Pending => {
                    // The hang guard: a task wedged mid-await must fail
                    // the test fast and by name, never spin politely
                    // forever.
                    if started.elapsed() > Duration::from_secs(10) {
                        panic!("the stream stayed Pending for 10s, an await never resolved");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// A fake OpenAI-compatible server: responds to one POST with raw
    /// bytes (already-shaped SSE, or an error status), then closes.
    pub struct FakeServer {
        pub address: String,
    }

    impl FakeServer {
        pub fn start(response: &str) -> Self {
            Self::with_status("200 OK", response)
        }

        pub fn with_status(status_line: &str, body: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let address = listener.local_addr().expect("addr").to_string();
            let response = format!(
                "HTTP/1.1 {status_line}\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            std::thread::spawn(move || {
                if let Ok((mut socket, _)) = listener.accept() {
                    let mut buffer = [0u8; 8192];
                    let _ = Read::read(&mut socket, &mut buffer);
                    socket.write_all(response.as_bytes()).unwrap();
                }
            });
            Self { address }
        }

        /// Sends the SSE body, then closes the connection while its
        /// content-length still promises more: the client sees a
        /// transport error mid-body, the way a dropped connection looks.
        pub fn truncated(body: &str) -> Self {
            Self::sequence(vec![truncated_response(body)])
        }

        /// Answers each connection with the next raw response in
        /// turn, so a test can script what a retry gets. Connections
        /// past the end are refused.
        pub fn sequence(responses: Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let address = listener.local_addr().expect("addr").to_string();
            std::thread::spawn(move || {
                for response in responses {
                    let Ok((mut socket, _)) = listener.accept() else {
                        return;
                    };
                    let mut buffer = [0u8; 8192];
                    let _ = Read::read(&mut socket, &mut buffer);
                    let _ = socket.write_all(response.as_bytes());
                }
            });
            Self { address }
        }

        pub fn endpoint(&self, wire: Wire) -> Endpoint {
            Endpoint {
                stall_timeout: None,
                reasoning_effort: None,
                name: "fake".into(),
                base_url: format!("http://{}", self.address),
                model: "fake-model".into(),
                api_key: Some("fake-key".into()),
                context_window: None,
                vision: true,
                wire,
            }
        }
    }

    /// A whole 200 response carrying `body` as an event stream.
    pub fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A 200 response that promises more bytes than it sends: the
    /// connection closes mid-body.
    pub fn truncated_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len() + 4096
        )
    }

    pub fn user_request() -> Request {
        Request {
            messages: vec![WireMessage::user("hi")],
            tools: Vec::new(),
            max_output_tokens: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeServer, drain, drain_whole, user_request};
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    /// A server that accepts every connection, sends `head` (nothing,
    /// or headers and a first event), then goes silent while holding
    /// the socket open. Returns its address and a connection counter.
    fn silent_server(
        head: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr").to_string();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { return };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 8192];
                    let _ = socket.read(&mut buffer);
                    let _ = socket.write_all(head.as_bytes());
                    std::thread::sleep(std::time::Duration::from_secs(20));
                });
            }
        });
        (address, accepted)
    }

    fn stalling_endpoint(address: &str, wire: Wire) -> Endpoint {
        Endpoint {
            name: "fake".into(),
            base_url: format!("http://{address}"),
            model: "fake-model".into(),
            api_key: Some("fake-key".into()),
            context_window: None,
            vision: true,
            wire,
            stall_timeout: Some(Duration::from_millis(300)),
            reasoning_effort: None,
        }
    }

    /// #91: a server that never answers is a stall, not a five-minute
    /// wait; it's retried once, and the second stall ends the stream
    /// with an error that names the endpoint.
    #[test]
    fn a_silent_endpoint_stalls_and_is_tried_once_more() {
        for wire in [Wire::OpenAI, Wire::Anthropic] {
            let (address, accepted) = silent_server("");
            let provider =
                AnyProvider::with_endpoints(vec![stalling_endpoint(&address, wire.clone())])
                    .unwrap();
            let started = std::time::Instant::now();
            let events = drain(gertie_core::Provider::stream(&provider, user_request()));
            let Some(Event::Error { message }) = events.last() else {
                panic!("{wire:?}: ends in an error: {events:?}");
            };
            assert!(
                message.contains("no reply from fake") && message.contains("twice"),
                "{wire:?}: {message}"
            );
            assert_eq!(
                accepted.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "{wire:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{wire:?}: no long wait"
            );
        }
    }

    /// A reply that starts and then goes silent is a stall too.
    #[test]
    fn a_reply_that_goes_silent_mid_stream_stalls() {
        let (address, accepted) = silent_server(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
             data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
        );
        let provider =
            AnyProvider::with_endpoints(vec![stalling_endpoint(&address, Wire::OpenAI)]).unwrap();
        let events = drain(gertie_core::Provider::stream(&provider, user_request()));
        assert!(
            events.iter().any(|event| matches!(event, Event::Error { message } if message.contains("no reply from fake"))),
            "{events:?}"
        );
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// An endpoint's own limit wins; without one, three minutes.
    #[test]
    fn the_stall_limit_defaults_to_three_minutes() {
        let mut endpoint = stalling_endpoint("127.0.0.1:1", Wire::OpenAI);
        assert_eq!(endpoint.stall_limit(), Duration::from_millis(300));
        endpoint.stall_timeout = None;
        assert_eq!(endpoint.stall_limit(), Duration::from_secs(180));
    }

    #[test]
    fn the_debug_of_an_endpoint_never_carries_the_key() {
        let endpoint = Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "the leak test".into(),
            base_url: "https://api.example.test".into(),
            model: "model-x".into(),
            api_key: Some("sk-super-secret-value-12345".into()),
            context_window: None,
            vision: true,
            wire: Wire::OpenAI,
        };
        let rendered = format!("{endpoint:?}");
        assert!(
            !rendered.contains("sk-super-secret-value-12345"),
            "Debug printed the key: {rendered}"
        );
        // The redaction is a presence marker, not an omission: the
        // rest of the endpoint still reads as an endpoint.
        assert!(rendered.contains("…"));
        assert!(rendered.contains("model-x"));
    }

    #[test]
    fn wire_translation_expresses_the_tool_protocol() {
        let call = ToolCall {
            id: "call_9".into(),
            name: "edit_file".into(),
            arguments: "{\"path\":\"x\"}".into(),
        };
        let messages = vec![
            WireMessage::user("fix it"),
            WireMessage::assistant_with_tool_calls(Some("on it".into()), vec![call.clone()]),
            WireMessage::tool_result(&call, "done"),
        ];

        let wire = wire_messages(&messages);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[1]["tool_calls"][0]["id"], "call_9");
        assert_eq!(wire[1]["tool_calls"][0]["function"]["name"], "edit_file");
        assert_eq!(wire[2]["role"], "tool");
        assert_eq!(wire[2]["tool_call_id"], "call_9");
        assert_eq!(wire[2]["name"], "edit_file");
        assert_eq!(wire[2]["content"], "done");
    }

    #[test]
    fn a_tools_images_follow_the_run_of_results_in_a_user_message() {
        let shot = ToolCall {
            id: "call_1".into(),
            name: "screenshot".into(),
            arguments: "{}".into(),
        };
        let grep = ToolCall {
            id: "call_2".into(),
            name: "grep".into(),
            arguments: "{}".into(),
        };
        let messages = vec![
            WireMessage::assistant_with_tool_calls(None, vec![shot.clone(), grep.clone()]),
            WireMessage::tool_result_with_images(
                &shot,
                "Screenshot saved to /c/shot.png.",
                vec!["data:image/png;base64,QUJD".into()],
            ),
            WireMessage::tool_result(&grep, "no matches"),
            WireMessage::assistant("the button is clipped"),
        ];
        let wire = wire_messages(&messages);

        assert_eq!(wire.len(), 5, "{wire:#?}");
        // The tool message stays text: the wire allows nothing else,
        // and both results follow their assistant message unbroken.
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["content"], "Screenshot saved to /c/shot.png.");
        assert_eq!(wire[2]["role"], "tool");
        // Then one user message carries the image, labeled by call.
        assert_eq!(wire[3]["role"], "user");
        let parts = wire[3]["content"].as_array().unwrap();
        assert_eq!(parts[1]["text"], "screenshot (call_1):");
        assert_eq!(parts[2]["type"], "image_url");
        assert_eq!(parts[2]["image_url"]["url"], "data:image/png;base64,QUJD");
        assert_eq!(wire[4]["role"], "assistant");
    }

    #[test]
    fn a_model_without_vision_gets_a_note_in_place_of_each_image() {
        let call = ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        let mut attached = WireMessage::user("what's this");
        attached.attachments = vec![
            "data:image/png;base64,QUJD".into(),
            "data:application/pdf;base64,JVBERi0".into(),
        ];
        let request = Request {
            messages: vec![
                attached,
                WireMessage::assistant_with_tool_calls(None, vec![call.clone()]),
                WireMessage::tool_result_with_images(
                    &call,
                    "logo.png: image, 40x30 (1 KB).",
                    vec!["data:image/png;base64,QUJD".into()],
                ),
            ],
            ..Request::default()
        };
        let mut endpoint = Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "blind".into(),
            base_url: "http://x".into(),
            model: "text-only".into(),
            api_key: None,
            context_window: None,
            wire: Wire::OpenAI,
            vision: true,
        };
        assert!(
            matches!(
                readable_by(&endpoint, &request),
                std::borrow::Cow::Borrowed(_)
            ),
            "a model with vision gets the request as it is"
        );

        endpoint.vision = false;
        let readable = readable_by(&endpoint, &request);
        let user = &readable.messages[0];
        assert_eq!(
            user.attachments,
            vec!["data:application/pdf;base64,JVBERi0".to_string()],
            "only images go, a PDF is not one"
        );
        assert_eq!(
            user.content.as_deref(),
            Some("what's this\n[1 image not sent: this model can't read images]")
        );
        let result = &readable.messages[2];
        assert!(result.attachments.is_empty());
        assert_eq!(
            result.content.as_deref(),
            Some(
                "logo.png: image, 40x30 (1 KB).\n\
                 [1 image not sent: this model can't read images]"
            ),
            "the tool's text still names the file"
        );
    }

    #[test]
    fn user_attachments_become_content_parts() {
        let mut message = WireMessage::user("what is in this picture");
        message.attachments = vec!["data:image/png;base64,QUJD".into()];
        let wire = wire_messages(&[message]);

        // Text and image ride as a parts array, text first.
        let content = &wire[0]["content"];
        assert!(content.is_array());
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "what is in this picture");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,QUJD");
        // Text-only messages stay plain strings. The overwhelmingly
        // common shape must not grow a parts wrapper.
        let plain = wire_messages(&[WireMessage::user("just words")]);
        assert_eq!(plain[0]["content"], "just words");
    }

    #[test]
    fn pdfs_become_file_parts() {
        let mut message = WireMessage::user("read this paper");
        message.attachments = vec!["data:application/pdf;base64,JVBERi0".into()];
        let wire = wire_messages(&[message]);

        let content = &wire[0]["content"];
        assert_eq!(content[1]["type"], "file");
        assert_eq!(
            content[1]["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0"
        );
    }

    #[test]
    fn streams_tokens_usage_and_done_from_sse() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":5}}}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "Hel".into()
        }));
        assert!(events.contains(&Event::Token { delta: "lo".into() }));
        assert!(events.contains(&Event::Usage {
            input_tokens: 7,
            output_tokens: 2,
            cached_input_tokens: 5,
        }));
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn anthropic_shaped_usage_on_the_openai_wire_counts_the_whole_prompt() {
        // ppq's relay (Dec 2026) streams Anthropic's usage fields on the
        // OpenAI wire: input_tokens excludes the cache, so the prompt is
        // the sum, and only reads count as cached.
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
             data: {\"choices\":[],\"usage\":{\"input_tokens\":4,\"output_tokens\":3,\
             \"cache_read_input_tokens\":9000,\"cache_creation_input_tokens\":13}}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Usage {
            input_tokens: 9017,
            output_tokens: 3,
            cached_input_tokens: 9000,
        }));
    }

    #[test]
    fn usage_shapes_read_the_same_without_cache_fields() {
        let openai = serde_json::json!({"prompt_tokens": 11, "completion_tokens": 5});
        let anthropic = serde_json::json!({"input_tokens": 11, "output_tokens": 5});
        assert_eq!(read_usage(&openai), Some((11, 5, 0)));
        assert_eq!(read_usage(&anthropic), Some((11, 5, 0)));
        assert_eq!(read_usage(&serde_json::json!({"total_tokens": 16})), None);
    }

    #[test]
    fn reasoning_deltas_surface_as_reasoning_events() {
        // GLM-style relays stream thinking under `reasoning_content`
        // (some under `reasoning`). Dropped, a reasoning-only stream
        // looks like a silent success; surfaced, a text-only consumer
        // still sees nothing, but the envelope can tell up from dead.
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"reasoning\":\"aha\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"[]\"}}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Reasoning {
            delta: "hmm".into()
        }));
        assert!(events.contains(&Event::Reasoning {
            delta: "aha".into()
        }));
        assert!(events.contains(&Event::Token { delta: "[]".into() }));
        assert_eq!(events.last(), Some(&Event::Done));
    }

    /// A 429 that answers every retry ends the turn Limited: its own
    /// event, not an error. The ask is "wait, then continue", so the UI
    /// must be able to tell the two apart without string-matching.
    #[test]
    fn an_exhausted_rate_limit_ends_limited_not_errored() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr").to_string();
        std::thread::spawn(move || {
            // Every attempt gets the same 429; the retry policy burns
            // out and reports Limited.
            for socket in listener.incoming().flatten() {
                let body = "rate limit exceeded";
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: text/plain\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut socket = socket;
                let mut buffer = [0u8; 8192];
                let _ = socket.read(&mut buffer);
                let _ = socket.write_all(response.as_bytes());
            }
        });
        let endpoint = Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "fake".into(),
            base_url: format!("http://{address}"),
            model: "fake-model".into(),
            api_key: Some("fake-key".into()),
            context_window: None,
            vision: true,
            wire: Wire::OpenAI,
        };
        let provider = OpenAICompatible::new(endpoint).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            events.iter().any(
                |event| matches!(event, Event::Limited { message } if message.contains("429"))
            ),
            "the exhausted limit surfaces as Event::Limited: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Done | Event::Error { .. })),
            "a limit is terminal: no Done, no Error riding along"
        );
    }

    #[test]
    fn split_tool_call_deltas_arrive_whole() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"rea\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"d_file\",\"arguments\":\"th\\\":\\\"x\\\"}\"}}]}}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![
                // Shown as it's written (#97): the name as far as it
                // got, then whole with its path once that is readable.
                Event::CallWriting {
                    index: 0,
                    name: "rea".into(),
                    detail: None,
                    chars: 4,
                },
                Event::CallWriting {
                    index: 0,
                    name: "read_file".into(),
                    detail: Some(("path".into(), "x".into())),
                    chars: 12,
                },
                Event::ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"x\"}".into(),
                },
                Event::Done,
            ]
        );
    }

    /// Some relays leave `index` off a piece (#180): its text still
    /// belongs to the call being written, and an id of its own starts
    /// the next one.
    #[test]
    fn tool_call_pieces_without_an_index_are_kept() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"remember\",\"arguments\":\"{\\\"action\\\":\\\"add\\\"\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"arguments\":\",\\\"text\\\":\\\"x\\\"\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_2\",\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]}}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let calls: Vec<_> = drain(provider.stream(user_request()))
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some((id, name, arguments)),
                _ => None,
            })
            .collect();
        let call =
            |id: &str, name: &str, arguments: &str| (id.into(), name.into(), arguments.into());
        assert_eq!(
            calls,
            [
                call("call_1", "remember", "{\"action\":\"add\",\"text\":\"x\"}"),
                call("call_2", "glob", "{}"),
            ]
        );
    }

    /// The log keeps a chunk as it came, one to a line, for its owner only.
    #[test]
    fn the_tool_log_keeps_pieces_as_they_came() {
        let dir = std::env::temp_dir().join(format!("gertie-tool-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        log_tool_piece(&path, "{\"a\": 1}");
        log_tool_piece(&path, "not json");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"a\": 1}\nnot json\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two more shapes that lost a field and left arguments that still
    /// parse (#189): a piece numbered as if it were a call of its own, with
    /// no name or id to be one, and arguments sent as an object.
    #[test]
    fn misnumbered_and_object_tool_call_pieces_are_kept() {
        let piece = |call: serde_json::Value| {
            let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [call]}}]});
            format!("data: {chunk}\n\n")
        };
        let body = [
            piece(serde_json::json!({"index": 0, "id": "call_1",
                "function": {"name": "remember", "arguments": "{\"action\":\"add\""}})),
            piece(serde_json::json!({"index": 1, "function": {"arguments": ",\"text\":\"x\""}})),
            piece(serde_json::json!({"index": 0, "function": {"arguments": "}"}})),
            piece(serde_json::json!({"index": 1, "id": "call_2",
                "function": {"name": "remember", "arguments": {"action": "add", "text": "y"}}})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let server = FakeServer::start(&body);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let calls: Vec<(String, serde_json::Value)> = drain(provider.stream(user_request()))
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolCall { id, arguments, .. } => {
                    Some((id, serde_json::from_str(&arguments).unwrap_or_default()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [
                (
                    "call_1".into(),
                    serde_json::json!({"action": "add", "text": "x"})
                ),
                (
                    "call_2".into(),
                    serde_json::json!({"action": "add", "text": "y"})
                ),
            ]
        );
    }

    #[test]
    fn auth_errors_are_terminal_in_one_message() {
        let server = FakeServer::with_status("401 Unauthorized", "{}");
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        // One error, not a Started + Error progression: the loop stops
        // on the first error, so anything before the last would be
        // noise the user never gets to act on.
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], Event::Error { message } if message.contains("auth rejected"))
        );
    }

    #[test]
    fn transient_errors_retry_then_report_the_exhausted_policy() {
        let server = FakeServer::with_status("503 Service Unavailable", "overloaded");
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        let errors: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                Event::Error { message } => Some(message),
                _ => None,
            })
            .collect();
        assert!(!errors.is_empty());
        assert!(errors.last().unwrap().contains("after 3 attempts"));
    }

    #[test]
    fn a_dead_endpoint_falls_back_to_the_next() {
        let bad = FakeServer::with_status("401 Unauthorized", "{}");
        let good = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        );
        let provider = OpenAICompatible::with_endpoints(vec![
            bad.endpoint(Wire::OpenAI),
            good.endpoint(Wire::OpenAI),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            matches!(events[0], Event::Token { .. }),
            "content flows from the fallback"
        );
        assert_eq!(events.last(), Some(&Event::Done));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. })),
            "the dead endpoint's 401 never reaches the turn"
        );
    }

    #[test]
    fn all_endpoints_failing_reports_once() {
        let first = FakeServer::with_status("401 Unauthorized", "{}");
        let second = FakeServer::with_status("401 Unauthorized", "{}");
        let provider = OpenAICompatible::with_endpoints(vec![
            first.endpoint(Wire::OpenAI),
            second.endpoint(Wire::OpenAI),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::Error { message }
                if message.contains("all endpoints failed") && message.contains("auth rejected")));
    }

    #[test]
    fn once_content_flows_the_turn_is_committed() {
        // A token, then an in-stream server error: the error passes
        // through. No silent model switch after the user has seen a
        // reply already forming.
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
             data: {\"error\":{\"message\":\"overloaded mid-stream\"}}\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "partial".into()
        }));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Error { message }
                    if message.contains("overloaded mid-stream")))
        );
    }

    // How a reply ends decides what may run (#66).

    /// Text, then a tool call, then the output limit: the text stands,
    /// the call never reaches the loop, and the cut-off is named.
    #[test]
    fn a_reply_stopped_by_the_output_limit_is_cut_off_and_runs_nothing() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Writing it\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "Writing it".into()
        }));
        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::OutputLimit
        }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ToolCall { .. })),
            "no call from a cut-off reply: {events:?}"
        );
        assert_eq!(events.last(), Some(&Event::Done));
    }

    /// Some servers end with a finish reason and a clean close, no
    /// [DONE]: that is a whole reply, and its calls go out.
    #[test]
    fn a_finish_reason_then_a_clean_close_is_a_whole_reply() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain_whole(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![
                Event::ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
                Event::Done,
            ]
        );
    }

    /// Text, a call still being assembled, then the server closes with
    /// neither a finish reason nor [DONE]: cut off, nothing runs.
    #[test]
    fn an_early_close_after_text_is_cut_off() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Let me\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"rm\"}}]}}]}\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain_whole(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![
                Event::Token {
                    delta: "Let me".into()
                },
                Event::CutOff {
                    reason: gertie_core::CutOff::Interrupted
                },
                Event::Done,
            ]
        );
    }

    /// The connection drops mid-body after some text: cut off.
    #[test]
    fn a_dropped_connection_after_text_is_cut_off() {
        let server =
            FakeServer::truncated("data: {\"choices\":[{\"delta\":{\"content\":\"Half a\"}}]}\n\n");
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "Half a".into()
        }));
        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::Interrupted
        }));
        assert_eq!(events.last(), Some(&Event::Done));
    }

    /// A drop before any text arrived is retried: the half-built call
    /// from the first try never runs, the retry answers in full.
    #[test]
    fn a_drop_before_any_text_is_retried() {
        let server = FakeServer::sequence(vec![
            test_support::truncated_response(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"comm\"}}]}}]}\n\n",
            ),
            test_support::sse_response(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
            ),
        ]);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain_whole(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![Event::Token { delta: "ok".into() }, Event::Done],
            "the retry's reply, nothing from the dropped try"
        );
    }

    /// #97: the dropped try's call was shown being written, so the
    /// retry's start passes, and the turn clears the row.
    #[test]
    fn a_retry_after_a_call_was_shown_says_so() {
        let server = FakeServer::sequence(vec![
            test_support::truncated_response(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"comm\"}}]}}]}\n\n",
            ),
            test_support::sse_response(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
            ),
        ]);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));
        let writing = events
            .iter()
            .position(|event| matches!(event, Event::CallWriting { name, .. } if name == "bash"))
            .expect("the call was shown");
        let restart = events
            .iter()
            .position(|event| matches!(event, Event::Started))
            .expect("the retry's start passed");
        let text = events
            .iter()
            .position(|event| matches!(event, Event::Token { .. }))
            .expect("the retry answered");
        assert!(writing < restart && restart < text, "{events:?}");
    }

    /// A long call is announced as it grows, not on every fragment.
    #[test]
    fn a_long_call_is_announced_in_steps() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut announced = Announced::default();
        let mut arguments = String::from("{\"path\":\"src/a.rs\",\"content\":\"");
        for _ in 0..400 {
            arguments.push('x');
            announce_writing(0, "write_file", &arguments, &mut announced, &sender);
        }
        let mut sent = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            sent.push(event);
        }
        assert_eq!(sent.len(), 1, "one announcement, then quiet under the step");
        for _ in 0..1200 {
            arguments.push('x');
            announce_writing(0, "write_file", &arguments, &mut announced, &sender);
        }
        while let Ok(event) = receiver.try_recv() {
            sent.push(event);
        }
        assert_eq!(sent.len(), 4, "{sent:?}");
        assert!(
            matches!(&sent[0], Event::CallWriting { detail: Some((_, path)), .. } if path == "src/a.rs")
        );
    }

    /// An endpoint that only ever drops before any text: the next
    /// endpoint answers. An empty reply is never taken as a success.
    #[test]
    fn a_drop_before_any_text_falls_back_to_the_next_endpoint() {
        let dropping = FakeServer::start("");
        let good = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        );
        let provider = OpenAICompatible::with_endpoints(vec![
            dropping.endpoint(Wire::OpenAI),
            good.endpoint(Wire::OpenAI),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![Event::Token { delta: "hi".into() }, Event::Done]
        );
    }

    /// An endpoint that thinks, then drops on every try: the stream
    /// ends in an error, never in a silent Done the loop would take as
    /// a finished, empty reply.
    #[test]
    fn thinking_then_dropping_on_every_try_ends_in_an_error() {
        let thinking = test_support::sse_response(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n",
        );
        let server = FakeServer::sequence(vec![thinking; MAX_ATTEMPTS as usize]);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            matches!(events.last(), Some(Event::Error { message })
                if message.contains("cut off before any of it arrived")),
            "{events:?}"
        );
        assert!(!events.contains(&Event::Done));
    }

    /// A reasoning model that spends its whole output limit thinking
    /// (the empty-extraction shape): an answer cut off by its limit,
    /// not a failure to retry.
    #[test]
    fn an_output_limit_spent_on_thinking_is_a_cut_off() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![
                Event::Reasoning {
                    delta: "hmm".into()
                },
                Event::CutOff {
                    reason: gertie_core::CutOff::OutputLimit
                },
                Event::Done,
            ]
        );
    }

    #[test]
    fn a_content_filter_is_a_named_cut_off() {
        let server = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Sure\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n\
             data: [DONE]\n\n",
        );
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::Other("content filter".into())
        }));
    }

    // A request too big for the model (#67).

    const OVERFLOW_400: &str = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9013 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;

    /// An overflow is the stream's one event, and the fallback endpoint
    /// is never asked: it would quietly change the model.
    #[test]
    fn an_overflow_is_reported_and_never_sent_to_a_fallback() {
        let too_big = FakeServer::with_status("400 Bad Request", OVERFLOW_400);
        let fallback = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"from the fallback\"}}]}\n\ndata: [DONE]\n\n",
        );
        let provider = OpenAICompatible::with_endpoints(vec![
            too_big.endpoint(Wire::OpenAI),
            fallback.endpoint(Wire::OpenAI),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            matches!(
                events.as_slice(),
                [Event::Overflow {
                    limit: Some(8192),
                    ..
                }]
            ),
            "{events:?}"
        );
    }

    /// Any other 400 is fatal for the endpoint as before, and the
    /// fallback answers.
    #[test]
    fn an_unrelated_400_still_falls_back() {
        let bad = FakeServer::with_status(
            "400 Bad Request",
            r#"{"error":{"message":"Invalid value for 'temperature'","code":"invalid_value"}}"#,
        );
        let good = FakeServer::start(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        );
        let provider = OpenAICompatible::with_endpoints(vec![
            bad.endpoint(Wire::OpenAI),
            good.endpoint(Wire::OpenAI),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(
            events,
            vec![Event::Token { delta: "hi".into() }, Event::Done]
        );
    }

    /// Some servers report the overflow inside a 200 stream.
    #[test]
    fn an_overflow_inside_the_stream_is_recognized() {
        let server = FakeServer::start(&format!("data: {OVERFLOW_400}\n\n"));
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            matches!(
                events.as_slice(),
                [Event::Overflow {
                    limit: Some(8192),
                    ..
                }]
            ),
            "{events:?}"
        );
    }

    /// #68: the window compaction runs on is the user's when set, else
    /// the detected loaded one; an advertised maximum is never used.
    #[test]
    fn a_detected_window_counts_and_a_set_one_wins() {
        let endpoint = |model: &str, window: Option<u64>| Endpoint {
            stall_timeout: None,
            reasoning_effort: None,
            name: "local".into(),
            base_url: "http://127.0.0.1:65001/v1".into(),
            model: model.into(),
            api_key: None,
            context_window: window,
            vision: true,
            wire: Wire::OpenAI,
        };
        discover::remember(
            "http://127.0.0.1:65001/v1",
            "loaded",
            discover::Window::Loaded(8192),
        );
        discover::remember(
            "http://127.0.0.1:65001/v1",
            "maximum",
            discover::Window::Advertised(131_072),
        );
        let window = |endpoint: Endpoint| {
            AnyProvider::with_endpoints(vec![endpoint])
                .unwrap()
                .context_window()
        };
        assert_eq!(window(endpoint("loaded", None)), Some(8192));
        assert_eq!(window(endpoint("loaded", Some(4096))), Some(4096));
        assert_eq!(window(endpoint("maximum", None)), None);
        assert_eq!(
            WindowSource::of(&endpoint("maximum", None)),
            WindowSource::Advertised(131_072)
        );
        assert_eq!(window(endpoint("never-checked", None)), None);
    }

    fn with_effort(effort: Option<Effort>) -> Endpoint {
        let mut endpoint = FakeServer::start("").endpoint(Wire::OpenAI);
        endpoint.reasoning_effort = effort;
        endpoint
    }

    /// #132: an endpoint with an effort sends it as `reasoning_effort`;
    /// one without sends no such field at all.
    #[test]
    fn reasoning_effort_rides_the_body_only_when_set() {
        let body = request_body(&with_effort(Some(Effort::Low)), &user_request());
        assert_eq!(body["reasoning_effort"], "low");
        let body = request_body(&with_effort(None), &user_request());
        assert!(body.get("reasoning_effort").is_none(), "{body}");
    }

    #[test]
    fn effort_names_parse_both_ways() {
        for effort in Effort::ALL {
            assert_eq!(Effort::parse(effort.as_str()), Some(effort));
        }
        assert_eq!(Effort::parse(" High "), Some(Effort::High));
        assert_eq!(Effort::parse("extreme"), None);
    }

    /// #132: `retry-after-ms` wins, `retry-after` seconds is next, and
    /// an HTTP date or junk asks for nothing.
    #[test]
    fn retry_after_reads_milliseconds_then_seconds() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = reqwest::header::HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, value.parse().unwrap());
            }
            map
        };
        assert_eq!(
            retry_after(&headers(&[
                ("retry-after-ms", "1500"),
                ("retry-after", "9")
            ])),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_after(&headers(&[("retry-after", "7")])),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            retry_after(&headers(&[(
                "retry-after",
                "Wed, 21 Oct 2026 07:28:00 GMT"
            )])),
            None
        );
        assert_eq!(retry_after(&headers(&[("retry-after", "-3")])), None);
        // Overflow reads as no usable wait, not a crash (2.2.0 audit).
        assert_eq!(retry_after(&headers(&[("retry-after", "1e300")])), None);
        assert_eq!(retry_after(&headers(&[("retry-after-ms", "1e300")])), None);
        assert_eq!(retry_after(&headers(&[])), None);
    }

    /// #132: the schedule grows 2, 8, 20 (thousandths in tests) within
    /// a quarter either way, holds at its last step, and never waits
    /// less than the server asked.
    #[test]
    fn the_limited_schedule_grows_and_honours_the_ask() {
        for (attempt, base) in [(1, 2u64), (2, 8), (3, 20), (9, 20)] {
            let wait = limited_backoff(attempt, None).as_micros() as u64;
            assert!(
                (base * 750..=base * 1250).contains(&wait),
                "attempt {attempt}: {wait}µs"
            );
        }
        assert_eq!(
            limited_backoff(1, Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
    }

    fn rate_limited(headers: &str) -> String {
        let body = "rate limit exceeded";
        format!(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-type: text/plain\r\n{headers}\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// #132: a limit that lifts is waited out, and the turn hears the
    /// wait start and end before the reply arrives.
    #[test]
    fn a_lifting_limit_is_waited_out_and_shown() {
        let server = FakeServer::sequence(vec![
            rate_limited(""),
            test_support::sse_response(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n",
            ),
        ]);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));
        let waits: Vec<&Option<String>> = events
            .iter()
            .filter_map(|event| match event {
                Event::Waiting { message } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(waits.len(), 2, "{events:?}");
        assert!(
            waits[0]
                .as_deref()
                .is_some_and(|message| message.starts_with("Rate limited, retrying in")),
            "{waits:?}"
        );
        assert!(waits[1].is_none());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Token { delta } if delta == "hi")),
            "{events:?}"
        );
    }

    /// #132: a server that asks for more than a minute is a quota: the
    /// turn ends limited after one try, naming the wait.
    #[test]
    fn a_long_retry_after_ends_limited_at_once() {
        let server = FakeServer::sequence(vec![rate_limited("retry-after: 120\r\n")]);
        let provider = OpenAICompatible::new(server.endpoint(Wire::OpenAI)).unwrap();
        let events = drain(provider.stream(user_request()));
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Limited { message } if message.contains("asks to wait 120s")
            )),
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Waiting { .. })),
            "no wait is started for a quota: {events:?}"
        );
    }
}
