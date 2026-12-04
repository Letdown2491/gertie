//! Anthropic Messages API adapter, the second wire, and the honest
//! test of whether the [`Provider`] trait is vendor-neutral. Everything
//! vendor-specific dies here: the request body (system is top-level,
//! `max_tokens` is required, tool results ride user messages), the SSE
//! event shapes (content blocks with `input_json_delta` fragments), and
//! the auth header (`x-api-key`, not a bearer token).
//!
//! The retry + fallback envelope is the shared one in `envelope`: this
//! wire supplies only its single attempt.

use crate::envelope;
use crate::{Endpoint, Outcome, RequestScoped};
use futures_core::stream::BoxStream;
use gertie_core::Event;
use gertie_core::request::Request;

/// Anthropic requires max_tokens on every request; the loop fills it
/// when it knows better, this is the floor.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8192;
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct Anthropic {
    pub(crate) endpoints: Vec<Endpoint>,
}

impl Anthropic {
    pub fn context_window(&self) -> Option<u64> {
        self.endpoints
            .first()
            .and_then(crate::Endpoint::window_in_force)
    }
}

impl Anthropic {
    pub fn new(endpoint: Endpoint) -> Result<Self, reqwest::Error> {
        Self::with_endpoints(vec![endpoint])
    }

    pub fn with_endpoints(endpoints: Vec<Endpoint>) -> Result<Self, reqwest::Error> {
        Ok(Self { endpoints })
    }
}

/// One partially accumulated tool call: Anthropic streams a tool use as
/// a `tool_use` block start plus `input_json_delta` fragments.
#[derive(Default)]
struct PartialToolUse {
    id: String,
    name: String,
    arguments: String,
    /// Its place among the reply's calls, not its content block (#97).
    position: usize,
    announced: crate::Announced,
}

/// The canonical conversation in Anthropic's shape: system text pulled
/// out top-level, tool results expressed as user-message blocks.
pub(crate) fn wire_messages(request: &Request) -> (Option<String>, serde_json::Value) {
    let mut system: Vec<String> = Vec::new();
    let mut messages: Vec<serde_json::Value> = Vec::new();
    for message in &request.messages {
        match message.role {
            gertie_core::Role::System => {
                if let Some(content) = &message.content {
                    system.push(content.clone());
                }
            }
            gertie_core::Role::User => {
                // Attachments ride as typed blocks, text first,
                // Anthropic's multimodal order. Images go as image
                // blocks, PDFs as document blocks. A data URL that
                // doesn't parse (shouldn't happen; the UI builds them)
                // degrades to a text note rather than a 400 from the
                // endpoint.
                let mut content = vec![serde_json::json!({
                    "type": "text",
                    "text": message.content.clone().unwrap_or_default(),
                })];
                for attachment in &message.attachments {
                    match gertie_core::data_url_parts(attachment) {
                        Some((media_type, data)) if media_type.starts_with("image/") => content
                            .push(serde_json::json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data,
                                },
                            })),
                        Some(("application/pdf", data)) => content.push(serde_json::json!({
                            "type": "document",
                            "source": {
                                "type": "base64",
                                "media_type": "application/pdf",
                                "data": data,
                            },
                        })),
                        Some((media_type, _)) => content.push(serde_json::json!({
                            "type": "text",
                            "text": format!("[attachment the endpoint can't read: {media_type}]"),
                        })),
                        None => content.push(serde_json::json!({
                            "type": "text",
                            "text": "[unreadable attachment]",
                        })),
                    }
                }
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": content,
                }));
            }
            gertie_core::Role::Assistant => {
                let mut content: Vec<serde_json::Value> = Vec::new();
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    content.push(serde_json::json!({ "type": "text", "text": text }));
                }
                for call in &message.tool_calls {
                    // `input` must be an object; an unparseable arguments
                    // string is the model's mistake. Hand it through as
                    // an empty one rather than inventing content.
                    let input = serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .ok()
                        .unwrap_or(serde_json::json!({}));
                    content.push(serde_json::json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                messages.push(serde_json::json!({ "role": "assistant", "content": content }));
            }
            gertie_core::Role::Tool => {
                // Anthropic speaks results as user messages. A
                // result with images (#50) becomes a block list: the
                // text, then one image block per image, inside the
                // tool_result itself.
                let text = message.content.clone().unwrap_or_default();
                let images: Vec<serde_json::Value> = message
                    .attachments
                    .iter()
                    .filter_map(|attachment| gertie_core::data_url_parts(attachment))
                    .filter(|(media_type, _)| media_type.starts_with("image/"))
                    .map(|(media_type, data)| {
                        serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data,
                            },
                        })
                    })
                    .collect();
                let content = if images.is_empty() {
                    serde_json::json!(text)
                } else {
                    let mut blocks = vec![serde_json::json!({ "type": "text", "text": text })];
                    blocks.extend(images);
                    serde_json::Value::Array(blocks)
                };
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                        "content": content,
                    }],
                }));
            }
        }
    }
    let system = if system.is_empty() {
        None
    } else {
        Some(system.join("\n\n"))
    };
    (system, serde_json::json!(messages))
}

fn endpoint_url(endpoint: &Endpoint) -> String {
    let base = endpoint.base_url.trim_end_matches('/');
    format!("{base}/v1/messages")
}

/// The Messages API request body for `request` on `endpoint`.
fn request_body(endpoint: &Endpoint, request: &Request) -> serde_json::Value {
    let request = crate::readable_by(endpoint, request);
    let (system, messages) = wire_messages(&request);
    let mut body = serde_json::json!({
        "model": endpoint.model,
        "max_tokens": request
            .max_output_tokens
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
        "stream": true,
        "messages": messages,
    });
    if let Some(system) = system {
        body["system"] = serde_json::json!(system);
    }
    if let Some(effort) = endpoint.reasoning_effort {
        body["output_config"] = serde_json::json!({ "effort": effort.as_str() });
    }
    if !request.tools.is_empty() {
        body["tools"] = serde_json::json!(
            request
                .tools
                .iter()
                .map(|spec| serde_json::json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.parameters,
                }))
                .collect::<Vec<_>>()
        );
    }
    body
}

impl Anthropic {
    async fn attempt_once(
        scoped: &RequestScoped,
        request: &Request,
        sender: &envelope::Sender,
    ) -> Outcome {
        let body = request_body(&scoped.endpoint, request);

        let mut request = scoped
            .client
            .post(endpoint_url(&scoped.endpoint))
            .json(&body);
        if let Some(key) = &scoped.endpoint.api_key {
            request = request.header("x-api-key", key);
        }
        request = request.header("anthropic-version", ANTHROPIC_VERSION);

        let response =
            match tokio::time::timeout(scoped.endpoint.stall_limit(), request.send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    return Outcome::Transient(format!("connection failed: {error}"));
                }
                Err(_) => return crate::stalled(&scoped.endpoint),
            };

        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Outcome::Fatal(format!("auth rejected ({status}): check the API key"));
        }
        // 429 is the rate limit: own outcome, terminal as Limited. 529
        // is Anthropic's overloaded signal (a server blip), retried as
        // a transient.
        if status.as_u16() == 429 {
            return crate::limited(response).await;
        }
        if status.is_server_error() || status.as_u16() == 529 {
            let detail = response.text().await.unwrap_or_default();
            return Outcome::Transient(format!(
                "{status}: {}",
                gertie_core::text::prefix_chars(&detail, 200)
            ));
        }
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return crate::client_error(status, &detail);
        }

        parse_sse(response.bytes_stream(), sender, &scoped.endpoint).await
    }
}

impl gertie_core::Provider for Anthropic {
    fn stream(&self, request: Request) -> BoxStream<'static, Event> {
        envelope::stream(
            self.endpoints.clone(),
            request,
            |scoped, request, sender| Box::pin(Anthropic::attempt_once(scoped, request, sender)),
        )
    }
}

/// Anthropic's SSE: the event type is in the data payload's `type`
/// field (the `event:` line is redundant), so one line-oriented `data:`
/// parser dispatches on it. Tool calls arrive as a `tool_use` block
/// start plus `input_json_delta` fragments; gertie normalizes them to
/// whole calls, same contract as the OpenAI path.
async fn parse_sse(
    stream: impl futures_core::Stream<Item = Result<bytes::Bytes, reqwest::Error>>,
    sender: &envelope::Sender,
    endpoint: &crate::Endpoint,
) -> Outcome {
    let mut stream = std::pin::pin!(stream);
    let mut lines = envelope::SseLines::default();
    let mut partials: Vec<(usize, PartialToolUse)> = Vec::new();
    let mut calls_started = 0usize;
    // Whole tool calls wait here until message_stop proves the reply
    // complete (#66): a reply cut off after one call finished but
    // before the next did must run neither.
    let mut finished_calls: Vec<Event> = Vec::new();
    let mut stop_reason: Option<String> = None;
    let mut produced = false;
    let mut transport_error: Option<String> = None;
    let mut input_tokens: Option<u64> = None;
    let mut cache_read: Option<u64> = None;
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
            let Ok(value) = serde_json::from_str::<serde_json::Value>(payload.trim()) else {
                continue;
            };
            match value.get("type").and_then(|kind| kind.as_str()) {
                Some("message_start") => {
                    input_tokens = value
                        .pointer("/message/usage/input_tokens")
                        .and_then(|count| count.as_u64());
                    // Cache reads are the honest "saved" number (billed
                    // near-zero); cache_creation_input_tokens is a write
                    // cost at a different multiplier and is deliberately
                    // not folded into this counter.
                    cache_read = value
                        .pointer("/message/usage/cache_read_input_tokens")
                        .and_then(|count| count.as_u64());
                }
                Some("content_block_start") => {
                    let index = value
                        .get("index")
                        .and_then(|index| index.as_u64())
                        .unwrap_or(0) as usize;
                    let block = value.pointer("/content_block").cloned().unwrap_or_default();
                    if block.get("type").and_then(|kind| kind.as_str()) == Some("tool_use") {
                        let position = calls_started;
                        calls_started += 1;
                        partials.push((
                            index,
                            PartialToolUse {
                                id: block
                                    .get("id")
                                    .and_then(|id| id.as_str())
                                    .unwrap_or_default()
                                    .into(),
                                name: block
                                    .get("name")
                                    .and_then(|name| name.as_str())
                                    .unwrap_or_default()
                                    .into(),
                                arguments: String::new(),
                                position,
                                announced: crate::Announced::default(),
                            },
                        ));
                        if let Some((_, partial)) = partials.last_mut() {
                            crate::announce_writing(
                                partial.position,
                                &partial.name,
                                &partial.arguments,
                                &mut partial.announced,
                                sender,
                            );
                        }
                    }
                }
                Some("content_block_delta") => {
                    let index = value
                        .get("index")
                        .and_then(|index| index.as_u64())
                        .unwrap_or(0) as usize;
                    let delta = value.get("delta").cloned().unwrap_or_default();
                    match delta.get("type").and_then(|kind| kind.as_str()) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(|text| text.as_str()) {
                                produced |= !text.is_empty();
                                let _ = sender.send(Event::Token { delta: text.into() });
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(fragment) =
                                delta.get("partial_json").and_then(|json| json.as_str())
                                && let Some(partial) =
                                    partials.iter_mut().find(|(block, _)| *block == index)
                            {
                                partial.1.arguments.push_str(fragment);
                                let partial = &mut partial.1;
                                crate::announce_writing(
                                    partial.position,
                                    &partial.name,
                                    &partial.arguments,
                                    &mut partial.announced,
                                    sender,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Some("content_block_stop") => {
                    let index = value
                        .get("index")
                        .and_then(|index| index.as_u64())
                        .unwrap_or(0) as usize;
                    if let Some(position) = partials.iter().position(|(block, _)| *block == index) {
                        let partial = partials.remove(position).1;
                        finished_calls.push(Event::ToolCall {
                            id: partial.id,
                            name: partial.name,
                            arguments: partial.arguments,
                        });
                    }
                }
                Some("message_delta") => {
                    if let Some(reason) = value
                        .pointer("/delta/stop_reason")
                        .and_then(|reason| reason.as_str())
                    {
                        stop_reason = Some(reason.to_string());
                    }
                    let output_tokens = value
                        .pointer("/usage/output_tokens")
                        .and_then(|count| count.as_u64())
                        .unwrap_or(0);
                    let _ = sender.send(Event::Usage {
                        input_tokens: input_tokens.unwrap_or(0),
                        output_tokens,
                        cached_input_tokens: cache_read.unwrap_or(0),
                    });
                }
                Some("message_stop") => {
                    let cut_off = match stop_reason.as_deref() {
                        Some("max_tokens") => Some(gertie_core::CutOff::OutputLimit),
                        Some("refusal") => Some(gertie_core::CutOff::Other("refusal".into())),
                        Some("model_context_window_exceeded") => Some(gertie_core::CutOff::Other(
                            "the context window is full".into(),
                        )),
                        _ => None,
                    };
                    match cut_off {
                        Some(reason) => {
                            let _ = sender.send(Event::CutOff { reason });
                        }
                        None => {
                            for call in finished_calls {
                                let _ = sender.send(call);
                            }
                        }
                    }
                    let _ = sender.send(Event::Done);
                    return Outcome::Done;
                }
                Some("error") => {
                    if !produced
                        && let Some((message, limit)) = crate::overflow::detect(payload.trim())
                    {
                        return Outcome::Overflow { message, limit };
                    }
                    let message = value
                        .pointer("/error/message")
                        .and_then(|message| message.as_str())
                        .unwrap_or("unknown error")
                        .to_string();
                    let _ = sender.send(Event::Error { message });
                    return Outcome::Done;
                }
                _ => {} // ping and anything unrecognized
            }
        }
    }
    // No message_stop: the reply was cut off. Its tool calls, whole
    // or not, are dropped. If no text reached the caller either, a
    // retry (then the fallback endpoints) can still answer in full.
    let why = transport_error.unwrap_or_else(|| "the stream closed early".into());
    if !produced {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Wire;
    use crate::test_support::{FakeServer, drain, user_request};
    use gertie_core::Provider as _;
    use gertie_core::request::WireMessage;
    use gertie_core::{Role, ToolCall};

    #[test]
    fn user_attachments_become_base64_source_blocks() {
        let mut message = WireMessage::user("what is in this picture");
        message.attachments = vec!["data:image/jpeg;base64,QUJD".into()];
        let request = Request {
            messages: vec![message],
            ..Request::default()
        };
        let (system, wire) = wire_messages(&request);

        assert!(system.is_none());
        // Text and image ride as blocks, text first, base64 source split
        // back into media type + payload.
        let content = &wire[0]["content"];
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "what is in this picture");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(content[1]["source"]["data"], "QUJD");
        // An unparseable data URL degrades to a text note, not a 400.
        let mut broken = WireMessage::user("look");
        broken.attachments = vec!["not a data url".into()];
        let request = Request {
            messages: vec![broken],
            ..Request::default()
        };
        let (_, wire) = wire_messages(&request);
        assert_eq!(wire[0]["content"][1]["type"], "text");
        assert_eq!(wire[0]["content"][1]["text"], "[unreadable attachment]");
    }

    #[test]
    fn pdfs_become_document_blocks() {
        let mut message = WireMessage::user("read this paper");
        message.attachments = vec!["data:application/pdf;base64,JVBERi0".into()];
        let request = Request {
            messages: vec![message],
            ..Request::default()
        };
        let (_, wire) = wire_messages(&request);

        assert_eq!(wire[0]["content"][1]["type"], "document");
        assert_eq!(wire[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(
            wire[0]["content"][1]["source"]["media_type"],
            "application/pdf"
        );
        assert_eq!(wire[0]["content"][1]["source"]["data"], "JVBERi0");
    }

    #[test]
    fn streams_text_usage_and_done_from_sse() {
        let server = FakeServer::start(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":15}}}\n\n\
             data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n\
             data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
             data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
             data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "Hel".into()
        }));
        assert!(events.contains(&Event::Token { delta: "lo".into() }));
        assert!(events.contains(&Event::Usage {
            input_tokens: 25,
            output_tokens: 2,
            cached_input_tokens: 15
        }));
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn tool_use_blocks_arrive_whole() {
        let server = FakeServer::start(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n\
             data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n\
             data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n\
             data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\\\"x\\\"}\"}}\n\n\
             data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
             data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n\
             data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(
            events,
            // The call waits for message_stop, which proves the reply
            // whole (#66), so it lands after the usage.
            vec![
                Event::CallWriting {
                    index: 0,
                    name: "read_file".into(),
                    detail: None,
                    chars: 0,
                },
                Event::CallWriting {
                    index: 0,
                    name: "read_file".into(),
                    detail: Some(("path".into(), "x".into())),
                    chars: 12,
                },
                Event::Usage {
                    input_tokens: 10,
                    output_tokens: 7,
                    cached_input_tokens: 0
                },
                Event::ToolCall {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"x\"}".into(),
                },
                Event::Done,
            ]
        );
    }

    #[test]
    fn wire_translation_pulls_system_out_and_rides_results_on_user() {
        let call = ToolCall {
            id: "toolu_9".into(),
            name: "edit_file".into(),
            arguments: "{\"path\":\"x\"}".into(),
        };
        let request = Request {
            messages: vec![
                WireMessage {
                    role: Role::System,
                    content: Some("be terse".into()),
                    ..Default::default()
                },
                WireMessage::user("fix it"),
                WireMessage::assistant_with_tool_calls(Some("on it".into()), vec![call.clone()]),
                WireMessage::tool_result(&call, "done"),
            ],
            tools: Vec::new(),
            max_output_tokens: None,
        };
        let (system, messages) = wire_messages(&request);

        assert_eq!(
            system.as_deref(),
            Some("be terse"),
            "system is top-level, not a message"
        );
        assert_eq!(messages.as_array().unwrap().len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"][0]["type"], "text");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[1]["content"][1]["id"], "toolu_9");
        assert_eq!(messages[1]["content"][1]["input"]["path"], "x");
        assert_eq!(
            messages[2]["role"], "user",
            "tool results ride user messages"
        );
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_9");
        assert_eq!(messages[2]["content"][0]["content"], "done");
    }

    #[test]
    fn a_tools_images_ride_inside_its_tool_result() {
        let call = ToolCall {
            id: "toolu_1".into(),
            name: "screenshot".into(),
            arguments: "{}".into(),
        };
        let request = Request {
            messages: vec![
                WireMessage::assistant_with_tool_calls(None, vec![call.clone()]),
                WireMessage::tool_result_with_images(
                    &call,
                    "Screenshot saved to /c/shot.png.",
                    vec!["data:image/png;base64,QUJD".into()],
                ),
            ],
            ..Request::default()
        };
        let (_, messages) = wire_messages(&request);
        let result = &messages[1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(
            result["content"][0]["text"],
            "Screenshot saved to /c/shot.png."
        );
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(result["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(result["content"][1]["source"]["data"], "QUJD");
    }

    #[test]
    fn a_dead_endpoint_falls_back_to_the_next() {
        let bad = FakeServer::with_status("401 Unauthorized", "{}");
        let good = FakeServer::start(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
             data: {\"type\":\"message_stop\"}\n\n",
        );
        let provider = Anthropic::with_endpoints(vec![
            bad.endpoint(Wire::Anthropic),
            good.endpoint(Wire::Anthropic),
        ])
        .unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token { delta: "hi".into() }));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
    }

    // How a reply ends decides what may run (#66).

    const START: &str =
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n";
    const TEXT: &str = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"On it\"}}\n\n";
    const WHOLE_CALL: &str = "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n\
         data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
         data: {\"type\":\"content_block_stop\",\"index\":1}\n\n";
    const HALF_CALL: &str = "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"bash\",\"input\":{}}}\n\n\
         data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"comm\"}}\n\n";

    fn stop(reason: &str) -> String {
        format!(
            "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":9}}}}\n\n\
             data: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    fn calls(events: &[Event]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, Event::ToolCall { .. }))
            .count()
    }

    #[test]
    fn max_tokens_cuts_off_the_reply_and_runs_no_call() {
        let body = format!("{START}{TEXT}{WHOLE_CALL}{}", stop("max_tokens"));
        let server = FakeServer::start(&body);
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::Token {
            delta: "On it".into()
        }));
        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::OutputLimit
        }));
        assert_eq!(calls(&events), 0, "{events:?}");
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn a_refusal_is_a_named_cut_off() {
        let body = format!("{START}{TEXT}{}", stop("refusal"));
        let server = FakeServer::start(&body);
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::Other("refusal".into())
        }));
    }

    /// A whole call, then half of the next, then the server closes:
    /// neither runs, not even the whole one.
    #[test]
    fn an_early_close_runs_neither_the_whole_call_nor_the_half_one() {
        let body = format!("{START}{TEXT}{WHOLE_CALL}{HALF_CALL}");
        let server = FakeServer::start(&body);
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(calls(&events), 0, "{events:?}");
        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::Interrupted
        }));
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn a_dropped_connection_after_text_is_cut_off() {
        let body = format!("{START}{TEXT}");
        let server = FakeServer::truncated(&body);
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(events.contains(&Event::CutOff {
            reason: gertie_core::CutOff::Interrupted
        }));
        assert_eq!(calls(&events), 0);
    }

    /// Calls but no text, then a drop: nothing the caller saw needs
    /// taking back, so the request is retried and the retry answers.
    #[test]
    fn a_drop_before_any_text_is_retried() {
        let server = FakeServer::sequence(vec![
            crate::test_support::truncated_response(&format!("{START}{WHOLE_CALL}{HALF_CALL}")),
            crate::test_support::sse_response(&format!("{START}{WHOLE_CALL}{}", stop("tool_use"))),
        ]);
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert_eq!(calls(&events), 1, "only the retry's one call: {events:?}");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::CutOff { .. }))
        );
        assert_eq!(events.last(), Some(&Event::Done));
    }

    #[test]
    fn a_prompt_too_long_is_an_overflow_with_its_limit() {
        let server = FakeServer::with_status(
            "400 Bad Request",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 208437 tokens > 200000 maximum"}}"#,
        );
        let provider = Anthropic::new(server.endpoint(Wire::Anthropic)).unwrap();
        let events = drain(provider.stream(user_request()));

        assert!(
            matches!(
                events.as_slice(),
                [Event::Overflow {
                    limit: Some(200_000),
                    ..
                }]
            ),
            "{events:?}"
        );
    }

    /// #132: effort rides as `output_config.effort`, and only when set.
    #[test]
    fn effort_rides_output_config_only_when_set() {
        let mut endpoint = FakeServer::start("").endpoint(Wire::Anthropic);
        assert!(
            request_body(&endpoint, &user_request())
                .get("output_config")
                .is_none()
        );
        endpoint.reasoning_effort = Some(crate::Effort::Medium);
        let body = request_body(&endpoint, &user_request());
        assert_eq!(body["output_config"]["effort"], "medium");
    }
}
