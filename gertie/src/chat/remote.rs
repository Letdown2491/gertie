//! Remote-access snapshots and command handlers for `ChatView` (#65).
//!
//! Every function here runs on GPUI's main thread. The axum server in
//! `crate::remote` never calls into `ChatView` directly: it reads the
//! hub snapshots and sends commands over the bridge channel.

use super::{ChatView, ToolStatus, Turn, mode_label, transcript::ask_face};
use crate::chat::panes::proposal_lines;
use gertie_core::{PermissionDecision, PermissionMode, SessionId, ToolCall};
use gpui_kit::Context;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteChatSummary {
    /// Window-local chat id (`tabs.rs` tab id, stringified).
    pub id: String,
    pub title: String,
    /// Display label of the workspace (folder name only, never a home path).
    pub workspace: String,
    /// Permission-mode label, read-only on the phone.
    pub mode: String,
    pub mode_key: String,
    pub face: String,
    pub face_detail: String,
    pub streaming: bool,
    pub waiting_on_you: bool,
    pub limited: bool,
    pub needs_you: bool,
    pub pending_asks: usize,
    pub last_event_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteDiffLine {
    pub kind: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteCard {
    /// Position in `ChatView.turns` on the desktop right now.
    pub turn_index: usize,
    pub call_id: String,
    pub name: String,
    /// What a yes actually does (or a public-post warning), matching desktop.
    #[serde(default)]
    pub risk: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub outcome: Option<String>,
    pub arguments: String,
    pub diff: Vec<RemoteDiffLine>,
    pub diff_adds: usize,
    pub diff_removes: usize,
    pub diff_omitted: usize,
    pub lines: Vec<String>,
    pub ask_question: Option<String>,
    pub ask_options: Vec<String>,
    pub ask_allow_custom: bool,
    pub memory_lines: Vec<String>,
    pub plan_steps: Vec<RemotePlanStep>,
    pub remote_answerable: bool,
    pub read_only_reason: Option<String>,
    /// Local `ChatView` card kind tag used to validate a POST matches the
    /// card the phone thinks it is answering (`permission`, `ask_user`,
    /// `plan`, `memory`, `read_only`).
    pub card_kind: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemotePlanStep {
    pub text: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteMessage {
    pub role: String,
    pub text: String,
    pub checkpoint: bool,
    pub streaming: bool,
    pub turn_index: usize,
    pub mark: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteLivePlan {
    pub headline: String,
    pub steps: Vec<RemotePlanStep>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteChatDetail {
    pub summary: RemoteChatSummary,
    pub messages: Vec<RemoteMessage>,
    pub cards: Vec<RemoteCard>,
    pub thinking_tokens: Option<u64>,
    pub queued: Vec<String>,
    pub plan: Option<RemoteLivePlan>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkspaceSummary {
    pub chats: Vec<RemoteChatSummary>,
}

#[derive(Debug, Clone)]
pub enum RemoteAnswer {
    /// Approve or Dismiss (`PermissionDecision::Approve`).
    Approve,
    /// Deny, optionally with feedback.
    Deny { feedback: Option<String> },
}

#[derive(Debug, Clone)]
pub enum RemoteCommand {
    AnswerCard {
        chat_id: String,
        turn_index: usize,
        call_id: String,
        card_kind: String,
        answer: RemoteAnswer,
    },
    SubmitText {
        chat_id: String,
        text: String,
    },
}

/// Result of a main-thread command, mapped to HTTP status by the server.
#[derive(Debug, Clone)]
pub struct RemoteCommandError {
    pub status: u16,
    pub message: String,
}

impl RemoteCommandError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

pub fn mode_key(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Supervised => "supervised",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Auto => "auto",
        PermissionMode::FullAccess => "full_access",
    }
}

fn mood_word(mood: crate::chat::panes::Mood) -> &'static str {
    use crate::chat::panes::Mood;
    match mood {
        Mood::Ready => "ready",
        Mood::Thinking => "thinking",
        Mood::Curious => "curious",
        Mood::Focused => "focused",
        Mood::Checking => "checking",
        Mood::Concerned => "needs you",
        Mood::Happy => "happy",
        Mood::Sad => "sad",
    }
}

fn workspace_label(root: &std::path::Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_string())
}

fn patch_lines(patch: Option<crate::diff::Patch>) -> (Vec<RemoteDiffLine>, usize, usize, usize) {
    let Some(patch) = patch else {
        return (Vec::new(), 0, 0, 0);
    };
    let lines = patch
        .lines
        .into_iter()
        .map(|line| match line {
            crate::diff::Line::Same(text) => RemoteDiffLine {
                kind: "same".into(),
                text,
            },
            crate::diff::Line::Add(text) => RemoteDiffLine {
                kind: "add".into(),
                text,
            },
            crate::diff::Line::Remove(text) => RemoteDiffLine {
                kind: "remove".into(),
                text,
            },
        })
        .collect();
    (lines, patch.adds, patch.removes, patch.omitted)
}

impl ChatView {
    pub fn mode_for_remote(&self) -> PermissionMode {
        self.shown_mode()
    }

    /// Read-only summary of this open chat for the remote chat list.
    pub fn remote_summary(&self, chat_id: String) -> RemoteChatSummary {
        let mode = self.mode_for_remote();
        let seam = self.seam_state();
        let mut pending_asks = 0usize;
        let mut needs_you = false;
        for turn in &self.turns {
            if matches!(
                turn,
                Turn::Tool {
                    status: ToolStatus::Pending(_),
                    ..
                }
            ) {
                pending_asks += 1;
                needs_you = true;
            }
        }
        let open_limited = self.open_session_limited();
        RemoteChatSummary {
            id: chat_id,
            title: self.tab_title().to_string(),
            workspace: workspace_label(&self.workspace_root),
            mode: mode_label(mode).to_string(),
            mode_key: mode_key(mode).to_string(),
            face: mood_word(seam.mood).to_string(),
            face_detail: if self.activity.is_empty() {
                seam.detail
            } else {
                self.activity.clone()
            },
            streaming: self.is_streaming(),
            waiting_on_you: needs_you,
            limited: open_limited,
            needs_you,
            pending_asks,
            last_event_seq: 0,
        }
    }

    /// Full one-chat snapshot: messages (with checkpoint markers), tool
    /// cards with diffs and answerability, reasoning token count, queue,
    /// and live plan.
    pub fn remote_detail(&self, chat_id: String) -> RemoteChatDetail {
        let summary = self.remote_summary(chat_id);
        let mut messages = Vec::new();
        let mut cards = Vec::new();
        let live_plan = self.plan.get();
        // One broker read per snapshot pass, not one per card.
        let broker_pending: std::collections::HashSet<u64> = self
            .broker
            .pending_asks()
            .into_iter()
            .map(|ask| ask.id)
            .collect();
        for (index, turn) in self.turns.iter().enumerate() {
            match turn {
                Turn::Message {
                    role,
                    text,
                    db_id: _,
                } => {
                    let role_str = match role {
                        gertie_core::Role::User => "user",
                        gertie_core::Role::Assistant => "assistant",
                        gertie_core::Role::System => "system",
                        gertie_core::Role::Tool => continue,
                    };
                    if role_str == "system" {
                        continue;
                    }
                    let checkpoint = role_str == "user" && self.opens_turn(turn);
                    messages.push(RemoteMessage {
                        role: role_str.into(),
                        text: text.clone(),
                        checkpoint,
                        streaming: self.streaming_assistant == Some(index),
                        turn_index: index,
                        mark: self.mark_of(index),
                    });
                }
                Turn::Tool { call, status, .. } => {
                    cards.push(self.remote_card(index, call, status, &broker_pending));
                }
                Turn::LoadEarlier => {}
            }
        }
        let plan = live_plan.map(|plan| RemoteLivePlan {
            headline: plan.headline,
            steps: plan
                .steps
                .into_iter()
                .map(|step| RemotePlanStep {
                    text: step.text,
                    state: step.state.words().to_string(),
                })
                .collect(),
        });
        RemoteChatDetail {
            summary,
            messages,
            cards,
            thinking_tokens: self.thinking,
            queued: self
                .queued
                .iter()
                .map(|draft| draft.content.clone())
                .collect(),
            plan,
        }
    }

    fn remote_card(
        &self,
        index: usize,
        call: &ToolCall,
        status: &ToolStatus,
        broker_pending: &std::collections::HashSet<u64>,
    ) -> RemoteCard {
        let kind = self.kind_of_call(call);
        let kind_name = format!("{kind:?}").to_lowercase();
        let (label_running, label_done, patch) = self.tool_face_for(index, call);
        let pending_title = match call.name.as_str() {
            gertie_core::PLAN_TOOL => Some("Approve plan".to_string()),
            "memory_proposal" => {
                if self.pending_memory_undo.contains_key(&call.id) {
                    Some("Memory applied automatically".to_string())
                } else {
                    Some("Gertie wants to remember".to_string())
                }
            }
            _ => None,
        };
        let (status_name, outcome, label) = match status {
            ToolStatus::Pending(_) => (
                "pending",
                None,
                pending_title.unwrap_or_else(|| label_running.clone()),
            ),
            ToolStatus::Running => ("running", None, label_running.clone()),
            ToolStatus::Done(result) => ("done", Some(result.clone()), label_done.clone()),
        };
        let (diff, diff_adds, diff_removes, diff_omitted) = patch_lines(patch);
        let mut ask_question = None;
        let mut ask_options = Vec::new();
        let mut ask_allow_custom = false;
        if call.name == "ask_user"
            && let Some(face) = ask_face(call)
        {
            ask_question = Some(face.question);
            ask_options = face.options;
            ask_allow_custom = face.allow_custom;
        }
        let memory_lines = if call.name == "memory_proposal" {
            proposal_lines(&call.arguments)
                .into_iter()
                .map(|line| {
                    if line.kind.is_empty() {
                        line.text
                    } else {
                        format!("{}: {}", line.kind, line.text)
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let plan_steps = if call.name == gertie_core::PLAN_TOOL {
            let mut out: Vec<RemotePlanStep> = Vec::new();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                && let Some(steps) = value.get("steps").and_then(|s| s.as_array())
            {
                for step in steps {
                    if let Some(text) = step.get("text").and_then(|t| t.as_str()) {
                        let state = match step
                            .get("state")
                            .and_then(|s| s.as_str())
                            .unwrap_or("to do")
                        {
                            "todo" | "to do" | "to_do" | "pending" => "to do".to_string(),
                            "doing" | "in_progress" => "doing".to_string(),
                            "done" | "completed" => "done".to_string(),
                            "blocked" => "blocked".to_string(),
                            other => other.to_string(),
                        };
                        out.push(RemotePlanStep {
                            text: text.to_string(),
                            state,
                        });
                    } else if let Some(text) = step.as_str() {
                        out.push(RemotePlanStep {
                            text: text.to_string(),
                            state: "to do".to_string(),
                        });
                    }
                }
            }
            if out.is_empty()
                && let Some(live) = &self.plan.get()
            {
                for step in &live.steps {
                    out.push(RemotePlanStep {
                        text: step.text.clone(),
                        state: step.state.words().to_string(),
                    });
                }
            }
            out
        } else {
            Vec::new()
        };

        // `/learn` skill proposals render their own card while `Done`:
        // surface the proposal summary and outcome on the phone too.
        let mut lines = Vec::new();
        let mut skill_outcome = outcome.clone();
        if call.name == gertie_tools::skills::PROPOSE_SKILL {
            if let Some(change_id) = self.skill_change_at(index)
                && let Some(store) = &self.skill_changes
                && let Ok(Some(change)) = store.change(change_id)
            {
                use gertie_core::skill_changes::Outcome;
                lines.push(format!("Skill: {}", change.skill));
                lines.push(change.reason.clone());
                for file in &change.files {
                    lines.push(format!("file: {}", file.path));
                }
                match change.outcome {
                    Outcome::Proposed => {
                        skill_outcome = None;
                    }
                    Outcome::Approved => {
                        skill_outcome = Some("approved".into());
                    }
                    Outcome::Edited => {
                        skill_outcome = Some("approved with edits".into());
                    }
                    Outcome::Rejected => {
                        skill_outcome = Some("not saved".into());
                    }
                }
                if change.is_rolled_back() {
                    skill_outcome = Some("rolled back".into());
                }
            } else if matches!(status, ToolStatus::Done(_)) {
                skill_outcome = Some("proposed (answer in Gertie)".into());
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.arguments) {
                    for key in ["name", "reason"] {
                        if let Some(text) = value.get(key).and_then(|v| v.as_str()) {
                            lines.push(text.to_string());
                        }
                    }
                }
            }
        }

        let (answerable, read_only_reason, card_kind) =
            self.remote_card_gate(index, call, status, broker_pending);

        let risk = match call.name.as_str() {
            "nostr_post" => super::transcript::NOSTR_WARNING.to_string(),
            _ if matches!(
                call.name.as_str(),
                "memory_proposal" | "propose_skill" | "ask_user" | "mode_confirm"
            ) || call.name == gertie_core::PLAN_TOOL =>
            {
                String::new()
            }
            _ if self
                .tools
                .get(call.name.as_str())
                .is_some_and(|t| t.mutates() || t.asks()) =>
            {
                super::approval::what_it_does(call).to_string()
            }
            _ => String::new(),
        };
        RemoteCard {
            turn_index: index,
            call_id: call.id.clone(),
            name: call.name.clone(),
            risk,
            label,
            kind: kind_name,
            status: status_name.into(),
            outcome: skill_outcome,
            arguments: remote_card_arguments(call),
            diff,
            diff_adds,
            diff_removes,
            diff_omitted,
            lines,
            ask_question,
            ask_options,
            ask_allow_custom,
            memory_lines,
            plan_steps,
            remote_answerable: answerable,
            read_only_reason,
            card_kind,
        }
    }

    /// `(remote_answerable, reason_if_not, card_kind)`. Gates on both the
    /// desktop's `Pending` card state and, for broker-backed asks, the
    /// broker still holding the ask, so a card answered on the other
    /// surface is never offered a second time.
    fn remote_card_gate(
        &self,
        _index: usize,
        call: &ToolCall,
        status: &ToolStatus,
        broker_pending: &std::collections::HashSet<u64>,
    ) -> (bool, Option<String>, String) {
        if call.name == gertie_tools::skills::PROPOSE_SKILL {
            return (
                false,
                Some("Answer in Gertie (Save or No).".into()),
                "read_only".into(),
            );
        }
        let ToolStatus::Pending(id) = status else {
            return (false, None, "read_only".into());
        };
        // Restored rows never reach ToolStatus::Pending, but also verify
        // any broker id against the live broker pending list so an ask
        // resolved elsewhere (or before a reconnect) is never stale.
        let broker_ids = broker_pending;
        match call.name.as_str() {
            "mode_confirm" => (
                false,
                Some("Answer in Gertie (Full access switch).".into()),
                "read_only".into(),
            ),
            "nostr_post" => (
                false,
                Some("Answer in Gertie (Nostr posts stay on this computer).".into()),
                "read_only".into(),
            ),
            "ask_user" => {
                if *id < 0x8000_0000_0000_0000 && broker_ids.contains(id) {
                    (true, None, "ask_user".into())
                } else {
                    (
                        false,
                        Some("This question was already answered or is no longer live.".into()),
                        "read_only".into(),
                    )
                }
            }
            "memory_proposal" => {
                if self.pending_memory_apply.contains_key(&call.id)
                    || self.pending_memory_undo.contains_key(&call.id)
                {
                    (true, None, "memory".into())
                } else {
                    (
                        false,
                        Some("Answer in Gertie (this proposal is no longer waiting).".into()),
                        "read_only".into(),
                    )
                }
            }
            gertie_core::PLAN_TOOL => {
                if *id < 0x8000_0000_0000_0000 && broker_ids.contains(id) {
                    (true, None, "plan".into())
                } else {
                    (false, Some("Answer in Gertie".into()), "read_only".into())
                }
            }
            _ => {
                if *id >= 0x8000_0000_0000_0000 {
                    return (
                        false,
                        Some("Answer in Gertie (local-only card).".into()),
                        "read_only".into(),
                    );
                }
                let Some(tool) = self.tools.get(&call.name) else {
                    return (
                        false,
                        Some("Answer in Gertie (this tool's effects are not known here).".into()),
                        "read_only".into(),
                    );
                };
                if tool.third_party() {
                    return (
                        false,
                        Some(
                            "Answer in Gertie (MCP and third-party tools stay on this computer)."
                                .into(),
                        ),
                        "read_only".into(),
                    );
                }
                if broker_ids.contains(id) {
                    (true, None, "permission".into())
                } else {
                    (
                        false,
                        Some("Answer in Gertie (not a live permission ask).".into()),
                        "read_only".into(),
                    )
                }
            }
        }
    }

    /// Executes a remote command on GPUI's main thread and returns Ok
    /// only when it took effect. First answer wins: once another surface
    /// settles the card, a second answer returns 409.
    pub fn run_remote_command(
        &mut self,
        command: RemoteCommand,
        cx: &mut Context<Self>,
    ) -> Result<(), RemoteCommandError> {
        match command {
            RemoteCommand::SubmitText { chat_id, text } => {
                let _ = chat_id;
                if let Err(message) = self.submit_remote_text(text, cx) {
                    let status = if message == "Slash commands are desktop-only"
                        || message == "Message is empty."
                    {
                        400
                    } else {
                        409
                    };
                    return Err(RemoteCommandError::new(status, message));
                }
                Ok(())
            }
            RemoteCommand::AnswerCard {
                turn_index,
                call_id,
                card_kind,
                answer,
                ..
            } => {
                let Some(Turn::Tool {
                    call,
                    status: status @ ToolStatus::Pending(id),
                    worker,
                    ..
                }) = self.turns.get(turn_index)
                else {
                    return Err(RemoteCommandError::new(
                        409,
                        "That card is no longer waiting for an answer.",
                    ));
                };
                if call.id != call_id {
                    return Err(RemoteCommandError::new(
                        409,
                        "The chat moved on; refresh and try again.",
                    ));
                }
                let id = *id;
                let worker = *worker;
                let broker_pending: std::collections::HashSet<u64> = self
                    .broker
                    .pending_asks()
                    .into_iter()
                    .map(|ask| ask.id)
                    .collect();
                let (answerable, reason, expected_kind) =
                    self.remote_card_gate(turn_index, call, status, &broker_pending);
                // `reason` on an answerable card is the read-only display
                // fallback ("Answer in Gertie"), never a refusal text.
                if !answerable || (!card_kind.is_empty() && card_kind != expected_kind) {
                    return Err(RemoteCommandError::new(
                        409,
                        reason.unwrap_or_else(|| "Answer this card in Gertie.".into()),
                    ));
                }
                if expected_kind == "ask_user" && matches!(&answer, RemoteAnswer::Approve) {
                    // Allowed: Dismiss on an ask_user card.
                } else if expected_kind == "ask_user"
                    && let RemoteAnswer::Deny { feedback } = &answer
                    && feedback.as_deref().unwrap_or("").trim().is_empty()
                {
                    return Err(RemoteCommandError::new(
                        400,
                        "Type a reply or pick an option (or Dismiss).",
                    ));
                }
                // Confirm the broker ask is still live right before we
                // settle, so a card answered on the desktop moments ago
                // never runs twice.
                if matches!(expected_kind.as_str(), "permission" | "ask_user" | "plan") {
                    let still_pending = self
                        .broker
                        .pending_asks()
                        .into_iter()
                        .any(|ask| ask.id == id);
                    if !still_pending {
                        self.reconcile_broker_asks(&self.broker.pending_asks(), cx);
                        return Err(RemoteCommandError::new(409, "Already answered."));
                    }
                }
                let decision = match answer {
                    RemoteAnswer::Approve => PermissionDecision::Approve,
                    RemoteAnswer::Deny { feedback } => PermissionDecision::Deny { feedback },
                };
                if worker {
                    if !self.answer_worker_ask(id, decision, cx) {
                        return Err(RemoteCommandError::new(409, "Already answered."));
                    }
                } else {
                    self.decide_tool(turn_index, decision, cx);
                    // decide_tool leaves non-broker local cards settled on
                    // their own maps; verify it actually settled.
                    if matches!(
                        self.turns.get(turn_index),
                        Some(Turn::Tool {
                            status: ToolStatus::Pending(_),
                            ..
                        })
                    ) {
                        return Err(RemoteCommandError::new(
                            409,
                            "That card could not be answered from here. Answer in Gertie.",
                        ));
                    }
                }
                cx.notify();
                Ok(())
            }
        }
    }

    pub fn session_id_for_remote(&self) -> Option<SessionId> {
        self.session_id
    }
}

fn remote_card_arguments(call: &ToolCall) -> String {
    if call.name == "memory_proposal" {
        return String::new();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
        return gertie_core::agent::sanitize_untrusted(&call.arguments, 16_000);
    };
    if let Some(obj) = value.as_object() {
        if obj.len() == 1 {
            if let Some(command) = obj.get("command").and_then(|v| v.as_str()) {
                return gertie_core::agent::sanitize_untrusted(command, 16_000);
            }
            if let Some(path) = obj.get("path").and_then(|v| v.as_str()) {
                return gertie_core::agent::sanitize_untrusted(path, 4_000);
            }
        }
        // Multi-field call: show every field so nothing rides along hidden behind `path` or `command`.
        let pretty = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        return gertie_core::agent::sanitize_untrusted(&pretty, 16_000);
    }
    gertie_core::agent::sanitize_untrusted(&call.arguments, 16_000)
}
