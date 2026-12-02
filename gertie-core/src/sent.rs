//! What Gertie sent (#59): the exact request of a round, section by
//! section, so a person can see what the model saw and where the tokens
//! went.
//!
//! The loop builds one of these from the request it is about to send:
//! the framing it put in front of history (system prompt, session
//! instructions, memory index, repo map), the history itself, and the
//! tool definitions. Nothing here calls a provider; the token counts
//! come later, from the provider's own report, and are shared out over
//! the sections by size.

use crate::Role;
use crate::request::{Request, WireMessage};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A part of the request, in the order providers cache it: tool
/// definitions, then the framing, then history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionKind {
    Tools,
    SystemPrompt,
    Instructions,
    MemoryIndex,
    RepoMap,
    History,
}

impl SectionKind {
    pub fn title(self) -> &'static str {
        match self {
            SectionKind::Tools => "Tool definitions",
            SectionKind::SystemPrompt => "System prompt",
            SectionKind::Instructions => "Session instructions",
            SectionKind::MemoryIndex => "Memory index",
            SectionKind::RepoMap => "Repo map",
            SectionKind::History => "Conversation",
        }
    }
}

/// One message (or one tool definition) inside a section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentEntry {
    /// Who or what: "You", "Gertie", "read_file result", a tool's name.
    pub label: String,
    /// The text as sent.
    pub text: String,
    /// Its size in characters, the share the tokens are split by.
    pub chars: usize,
    /// What happened to it before it was sent, when something did: a
    /// pruned read, the compaction digest, attached images.
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentSection {
    pub kind: SectionKind,
    pub entries: Vec<SentEntry>,
}

impl SentSection {
    pub fn chars(&self) -> usize {
        self.entries.iter().map(|entry| entry.chars).sum()
    }
}

/// How much of a section the provider served from its cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cached {
    All,
    Part,
    None,
}

/// A section's share of the request's input tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionTokens {
    pub tokens: u64,
    pub cached: Cached,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRequest {
    pub sections: Vec<SentSection>,
    /// The whole request as JSON, in Gertie's own wire shape (the
    /// adapters translate it per provider). Attachments appear as
    /// their kind and size, not their bytes.
    pub wire_json: String,
}

/// What a chat keeps of what its last turn sent, across restarts:
/// that turn's last request and its token report. Earlier turns' are
/// held only while the app that ran them is open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSent {
    /// The turn's user message row.
    pub anchor: u64,
    pub request: SentRequest,
    /// The request's input tokens in total, cached ones included.
    pub input_tokens: Option<u64>,
    pub cached_tokens: u64,
}

/// The note on a read that pruning collapsed (#39), in characters.
pub type PrunedSizes = HashMap<String, usize>;

const DIGEST_OPENING: &str = "### Earlier history, selected from the record";
const POINTER_OPENING: &str = "[read_file ";

impl SentRequest {
    /// Splits a request into its sections. `framing` names the messages
    /// in front of history, in order; `pruned` holds the original size
    /// of each tool result pruning collapsed, by call id.
    pub fn build(request: &Request, framing: &[SectionKind], pruned: &PrunedSizes) -> Self {
        let mut sections = Vec::new();
        if !request.tools.is_empty() {
            sections.push(SentSection {
                kind: SectionKind::Tools,
                entries: request
                    .tools
                    .iter()
                    .map(|tool| {
                        let text = format!(
                            "{}\n\n{}",
                            tool.description,
                            serde_json::to_string_pretty(&tool.parameters).unwrap_or_default()
                        );
                        SentEntry {
                            label: tool.name.clone(),
                            chars: tool.name.len() + text.len(),
                            text,
                            note: None,
                        }
                    })
                    .collect(),
            });
        }
        let framed = framing.len().min(request.messages.len());
        for (kind, message) in framing.iter().zip(&request.messages[..framed]) {
            let text = message.content.clone().unwrap_or_default();
            sections.push(SentSection {
                kind: *kind,
                entries: vec![SentEntry {
                    label: kind.title().to_string(),
                    chars: text.len(),
                    text,
                    note: None,
                }],
            });
        }
        let history: Vec<SentEntry> = request.messages[framed..]
            .iter()
            .map(|message| history_entry(message, pruned))
            .collect();
        if !history.is_empty() {
            sections.push(SentSection {
                kind: SectionKind::History,
                entries: history,
            });
        }
        Self {
            sections,
            wire_json: wire_json(request),
        }
    }

    pub fn total_chars(&self) -> usize {
        self.sections.iter().map(SentSection::chars).sum()
    }

    /// Shares the provider's reported input tokens out over the
    /// sections by size, so they add up to its total exactly, and marks
    /// how much of each the cached prefix covered. Without a report,
    /// each section is estimated at four characters a token, uncached.
    pub fn apportion(&self, input_tokens: Option<u64>, cached_tokens: u64) -> Vec<SectionTokens> {
        let total_chars = self.total_chars().max(1) as u64;
        let Some(total) = input_tokens else {
            return self
                .sections
                .iter()
                .map(|section| SectionTokens {
                    tokens: (section.chars() as u64).div_ceil(4),
                    cached: Cached::None,
                })
                .collect();
        };
        let mut shares = Vec::with_capacity(self.sections.len());
        let mut handed_out = 0u64;
        let mut chars_so_far = 0u64;
        for section in &self.sections {
            chars_so_far += section.chars() as u64;
            // Cumulative rounding: the last section ends exactly on the
            // reported total, whatever the rounding did before it.
            let through = total * chars_so_far / total_chars;
            let tokens = through - handed_out;
            let cached = if through <= cached_tokens {
                Cached::All
            } else if handed_out < cached_tokens {
                Cached::Part
            } else {
                Cached::None
            };
            handed_out = through;
            shares.push(SectionTokens { tokens, cached });
        }
        shares
    }
}

fn history_entry(message: &WireMessage, pruned: &PrunedSizes) -> SentEntry {
    let mut text = message.content.clone().unwrap_or_default();
    for call in &message.tool_calls {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!("→ {}({})", call.name, call.arguments));
    }
    let label = match message.role {
        Role::User => "You".to_string(),
        Role::Assistant if message.tool_calls.is_empty() => "Gertie".to_string(),
        Role::Assistant => format!(
            "Gertie, calling {}",
            message
                .tool_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Role::Tool => format!("{} result", message.name.as_deref().unwrap_or("tool")),
        Role::System => "Gertie's note".to_string(),
    };
    let mut notes = Vec::new();
    if text.starts_with(DIGEST_OPENING) {
        notes.push(
            "compacted: older messages were replaced by this selection to fit the window"
                .to_string(),
        );
    }
    if text.starts_with(POINTER_OPENING)
        && let Some(original) = message.tool_call_id.as_ref().and_then(|id| pruned.get(id))
    {
        notes.push(format!(
            "pruned: was {original} characters; a later read of the same lines has them"
        ));
    }
    if text.starts_with(crate::failures::COLLAPSED_OPENING)
        && let Some(original) = message.tool_call_id.as_ref().and_then(|id| pruned.get(id))
    {
        notes.push(format!(
            "collapsed: was {original} characters of a failure a later call resolved"
        ));
    }
    if !message.attachments.is_empty() {
        notes.push(match message.attachments.len() {
            1 => "1 attachment (not counted in the characters)".to_string(),
            count => format!("{count} attachments (not counted in the characters)"),
        });
    }
    SentEntry {
        label,
        chars: text.len(),
        text,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

/// An attachment's stand-in in the JSON copy: its kind and size.
fn describe_attachment(url: &str) -> String {
    let kind = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split(';').next())
        .unwrap_or("file");
    format!("[{kind}, {} bytes as sent]", url.len())
}

fn wire_json(request: &Request) -> String {
    let role = |role: &Role| match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::System => "system",
    };
    let messages: Vec<serde_json::Value> = request
        .messages
        .iter()
        .map(|message| {
            let mut value = serde_json::json!({
                "role": role(&message.role),
                "content": message.content,
            });
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        serde_json::json!({
                            "id": call.id,
                            "name": call.name,
                            "arguments": call.arguments,
                        })
                    })
                    .collect();
            }
            if let Some(id) = &message.tool_call_id {
                value["tool_call_id"] = id.clone().into();
            }
            if let Some(name) = &message.name {
                value["name"] = name.clone().into();
            }
            if !message.attachments.is_empty() {
                value["attachments"] = message
                    .attachments
                    .iter()
                    .map(|url| describe_attachment(url))
                    .collect();
            }
            value
        })
        .collect();
    let tools: Vec<serde_json::Value> = request
        .tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "messages": messages,
        "tools": tools,
        "max_output_tokens": request.max_output_tokens,
    }))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{ToolCall, ToolSpec};

    fn request() -> Request {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        };
        Request {
            messages: vec![
                WireMessage {
                    role: Role::System,
                    content: Some("be useful".into()),
                    ..WireMessage::default()
                },
                WireMessage::user("[memory index]\nm1"),
                WireMessage::user("fix it"),
                WireMessage::assistant_with_tool_calls(None, vec![call.clone()]),
                WireMessage::tool_result(
                    &call,
                    "[read_file a.rs: this read succeeded; gertie removed this earlier copy]",
                ),
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Reads a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            max_output_tokens: None,
        }
    }

    #[test]
    fn a_request_splits_into_tools_framing_and_history() {
        let pruned = PrunedSizes::from([("c1".to_string(), 9000)]);
        let sent = SentRequest::build(
            &request(),
            &[SectionKind::SystemPrompt, SectionKind::MemoryIndex],
            &pruned,
        );
        let kinds: Vec<SectionKind> = sent.sections.iter().map(|section| section.kind).collect();
        assert_eq!(
            kinds,
            vec![
                SectionKind::Tools,
                SectionKind::SystemPrompt,
                SectionKind::MemoryIndex,
                SectionKind::History
            ]
        );
        let history = &sent.sections[3].entries;
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].label, "You");
        assert_eq!(history[1].label, "Gertie, calling read_file");
        assert_eq!(history[2].label, "read_file result");
        assert!(
            history[2]
                .note
                .as_deref()
                .is_some_and(|note| note.contains("pruned: was 9000 characters")),
            "{:?}",
            history[2].note
        );
        assert!(sent.wire_json.contains("\"tool_call_id\": \"c1\""));
    }

    #[test]
    fn reported_tokens_split_by_size_and_add_up_exactly() {
        let sent = SentRequest::build(
            &request(),
            &[SectionKind::SystemPrompt, SectionKind::MemoryIndex],
            &PrunedSizes::new(),
        );
        let shares = sent.apportion(Some(1001), 0);
        assert_eq!(shares.iter().map(|share| share.tokens).sum::<u64>(), 1001);
        assert!(shares.iter().all(|share| share.cached == Cached::None));

        // A cached prefix covering the first section and part of the
        // next.
        let first = shares[0].tokens;
        let shares = sent.apportion(Some(1001), first + 1);
        assert_eq!(shares[0].cached, Cached::All);
        assert_eq!(shares[1].cached, Cached::Part);
        assert_eq!(shares.last().unwrap().cached, Cached::None);

        // No report: four characters a token, per section.
        let estimated = sent.apportion(None, 0);
        assert_eq!(
            estimated[0].tokens,
            (sent.sections[0].chars() as u64).div_ceil(4)
        );
    }

    #[test]
    fn attachments_are_described_not_copied() {
        let mut message = WireMessage::user("look");
        message.attachments = vec!["data:image/png;base64,QUJD".into()];
        let request = Request {
            messages: vec![message],
            ..Request::default()
        };
        let sent = SentRequest::build(&request, &[], &PrunedSizes::new());
        assert!(!sent.wire_json.contains("QUJD"));
        assert!(sent.wire_json.contains("[image/png, 26 bytes as sent]"));
        assert!(
            sent.sections[0].entries[0]
                .note
                .as_deref()
                .is_some_and(|note| note.contains("1 attachment"))
        );
    }
}
