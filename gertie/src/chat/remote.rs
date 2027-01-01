//! Remote-access snapshots and command handlers for `ChatView` (#65).
//!
//! Every function here runs on GPUI's main thread. The axum server in
//! `crate::remote` never calls into `ChatView` directly: it reads the
//! hub snapshots and sends commands over the bridge channel.

use super::{ChatView, ToolStatus, Turn, mode_label};
use gertie_core::{PermissionDecision, PermissionMode, SessionId};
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
    /// Persisted session id once a message has been sent (None for a brand-new empty tab).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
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
    /// Names this one wait, and comes back with its answer. Some models use
    /// a call id again, so that alone could approve another call.
    pub ask_id: Option<String>,
    pub name: String,
    /// What a yes actually does (or a public-post warning), matching desktop.
    #[serde(default)]
    pub risk: String,
    pub label: String,
    pub kind: String,
    /// `pending`, `running` or `done`.
    pub status: String,
    pub failed: bool,
    /// What came back, cut to what an opened step shows.
    pub outcome: Option<String>,
    /// How it went, in a few words.
    pub summary: String,
    pub arguments: String,
    /// The exact command, path or prompt a yes runs, whole.
    pub exact: Option<String>,
    pub exact_is_command: bool,
    /// Its step's number.
    pub number: Option<usize>,
    /// A worker asks, not the chat itself.
    pub worker: bool,
    /// A caution above the buttons.
    pub note: Option<String>,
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
    /// The person crossed it out.
    pub crossed: bool,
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

#[derive(Clone, Debug, Serialize)]
pub struct RemoteChatDetail {
    #[serde(flatten)]
    pub extras: super::remote_feed::RemoteDetailExtras,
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
        ask_id: String,
        call_id: String,
        answer: RemoteAnswer,
    },
    SubmitText {
        chat_id: String,
        text: String,
        /// Sent to a chat with no conversation in it yet.
        new_chat: bool,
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

fn workspace_label(root: &std::path::Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_string())
}

/// A wait's name on the page. Ask ids start over with the app, so they
/// carry this run's own mark: a page left open across a restart answers
/// nothing by accident.
pub(crate) fn ask_key(id: u64) -> String {
    static RUN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let run = RUN.get_or_init(|| {
        let mut bytes = [0; 8];
        let _ = getrandom::fill(&mut bytes);
        u64::from_le_bytes(bytes)
    });
    format!("{run:x}-{id:x}")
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
            face: super::remote_feed::mood_name(seam.mood).to_string(),
            face_detail: if !self.activity.is_empty() {
                self.activity.clone()
            } else if self.streaming {
                // `seam.detail` carries a per-second clock while running;
                // the verb ("thinking", "reading", "answering") does not
                // tick, so summaries only change on real state changes.
                seam.verb.to_string()
            } else {
                seam.detail
            },
            streaming: self.is_streaming(),
            waiting_on_you: needs_you,
            limited: open_limited,
            needs_you,
            pending_asks,
            last_event_seq: 0,
            session_id: self.session_id.map(|id| id.0),
        }
    }

    /// Full one-chat snapshot: messages (with checkpoint markers), tool
    /// cards with diffs and answerability, reasoning token count, queue,
    /// and live plan.
    pub fn remote_detail(&self, chat_id: String) -> RemoteChatDetail {
        let summary = self.remote_summary(chat_id);
        let mut messages = Vec::new();
        let mut cards = Vec::new();
        // One broker read per snapshot pass, not one per card.
        let broker_pending: std::collections::HashSet<u64> = self
            .broker
            .pending_asks()
            .into_iter()
            .map(|ask| ask.id)
            .collect();
        let inputs = self.feed_inputs(&broker_pending);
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
                        mark: inputs.mark(index),
                    });
                }
                Turn::Tool { call, status, .. } => {
                    cards.push(super::remote_feed::build_card(&inputs, index, call, status));
                }
                Turn::LoadEarlier => {}
            }
        }
        RemoteChatDetail {
            extras: self.remote_extras(&inputs),
            summary,
            messages,
            cards,
            thinking_tokens: self.thinking,
            queued: self
                .queued
                .iter()
                .map(|draft| super::display_text(&draft.content))
                .collect(),
            plan: inputs.plan.as_ref().map(super::remote_feed::remote_plan),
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
            RemoteCommand::SubmitText { text, new_chat, .. } => {
                // The page wrote to an empty chat, and the tab has turned to
                // a conversation since.
                if new_chat && self.session_id.is_some() {
                    return Err(RemoteCommandError::new(
                        409,
                        "That tab shows another conversation now. Nothing was sent.",
                    ));
                }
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
                ask_id,
                call_id,
                answer,
                ..
            } => {
                // The wait itself is named, never a place in the list or a
                // call id alone: the page may be looking at an older card.
                let turn_index = self
                    .turns
                    .iter()
                    .rposition(|turn| {
                        matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(id), .. }
                            if call.id == call_id && ask_key(*id) == ask_id)
                    })
                    .unwrap_or(self.turns.len());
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
                let id = *id;
                let worker = *worker;
                let broker_pending: std::collections::HashSet<u64> = self
                    .broker
                    .pending_asks()
                    .into_iter()
                    .map(|ask| ask.id)
                    .collect();
                let (answerable, reason, expected_kind) = super::remote_feed::card_gate(
                    call,
                    status,
                    &broker_pending,
                    &self.pending_memory_apply.keys().cloned().collect(),
                    &self.pending_memory_undo.keys().cloned().collect(),
                    &self.tools,
                );
                // `reason` on an answerable card is the read-only display
                // fallback ("Answer in Gertie"), never a refusal text.
                if !answerable {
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
