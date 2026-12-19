//! Asking another model the same question: a link under the latest
//! reply, for when the chat's model refuses. The other model answers
//! that one request, asking before every change whatever the chat's
//! mode; the next message goes back to the chat's own model.

use super::*;

/// The latest request, asked again of another model.
pub(super) struct Retry {
    provider: Arc<AnyProvider>,
    /// "endpoint · model", the shape of the chat's own label.
    label: String,
    /// Supervised for this request, until a mode is picked by hand.
    pub(super) asks: bool,
}

impl ChatView {
    /// The model "Retry with…" asks. None hides the link.
    pub fn set_retry_endpoint(&mut self, endpoint: Option<gertie_providers::Endpoint>) {
        self.retry_endpoint = endpoint;
    }

    /// Who answers the request under way, or the next resume of it.
    pub(super) fn turn_provider(&self) -> Option<Arc<AnyProvider>> {
        match &self.retry {
            Some(retry) => Some(retry.provider.clone()),
            None => self.provider.clone(),
        }
    }

    /// The mode the request runs under.
    pub(super) fn turn_mode(&self) -> PermissionMode {
        match &self.retry {
            Some(retry) if retry.asks => PermissionMode::Supervised,
            _ => self.mode,
        }
    }

    /// The mode the chip shows: what holds while a retry runs, the
    /// chat's own the moment it ends.
    pub(super) fn shown_mode(&self) -> PermissionMode {
        if self.streaming {
            self.turn_mode()
        } else {
            self.mode
        }
    }

    /// The label of the model that answered, or is answering, the
    /// latest request.
    pub(super) fn shown_model(&self) -> &str {
        self.retry
            .as_ref()
            .map_or(self.endpoint_label.as_str(), |retry| retry.label.as_str())
    }

    /// The model button's words: the chat's model by its own name, a
    /// retry's by the name you gave it, as its link said.
    pub(super) fn shown_model_name(&self) -> &str {
        match &self.retry {
            Some(retry) => retry
                .label
                .split_once(" · ")
                .map_or(retry.label.as_str(), |(name, _)| name),
            None => super::pill::model_name(&self.endpoint_label),
        }
    }

    /// The link's words, for tests.
    pub fn retry_words_for_test(&self) -> Option<String> {
        self.retry_words()
    }

    fn retry_words(&self) -> Option<String> {
        // The name you gave it: the link offers one of your models.
        let endpoint = self.retry_endpoint.as_ref()?;
        Some(format!("Retry with {}", endpoint.name))
    }

    /// The latest reply and the saved message it answers, when that
    /// message can be asked of the other model.
    fn retry_target(&self) -> Option<(usize, usize, MessageId)> {
        if self.streaming || self.retry.is_some() || self.retry_endpoint.is_none() {
            return None;
        }
        let question = self.turns.iter().rposition(|turn| {
            matches!(
                turn,
                Turn::Message {
                    role: Role::User,
                    ..
                }
            )
        })?;
        let Turn::Message {
            db_id: Some(db_id), ..
        } = &self.turns[question]
        else {
            return None;
        };
        let reply = self.turns[question + 1..]
            .iter()
            .rposition(|turn| matches!(turn, Turn::Message { text, .. } if !text.trim().is_empty()))
            .map(|at| question + 1 + at)?;
        Some((reply, question, *db_id))
    }

    /// The link under the latest reply.
    pub(super) fn render_retry(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let (reply, ..) = self.retry_target()?;
        if reply != index {
            return None;
        }
        let pal = crate::ink::palette(cx);
        let words = self.retry_words()?;
        Some(
            h_flex()
                .pt(px(8.))
                .child(
                    div()
                        .id("retry-with")
                        .test_support()
                        .cursor_pointer()
                        .font_family(crate::ink::SANS)
                        .text_size(px(11.5))
                        .text_color(pal.text_muted)
                        .hover(|link| link.text_color(pal.text))
                        .tooltip(|window, cx| {
                            Tooltip::new(
                                "Ask this model the same thing. Its reply replaces this one, \
                                 files stay as they are, and it asks before every change",
                            )
                            .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            window.focus(&this.input.read(cx).focus_handle(cx), cx);
                            this.retry_with_other(cx);
                        }))
                        .child(words),
                )
                .into_any_element(),
        )
    }

    /// Asks the other model the latest message again. The message keeps
    /// its row (and its pictures); what came after leaves the chat, so
    /// the refusal is not there to be repeated. Files are untouched.
    fn retry_with_other(&mut self, cx: &mut Context<Self>) {
        let (Some((_, question, db_id)), Some(session_id), Some(endpoint)) = (
            self.retry_target(),
            self.session_id,
            self.retry_endpoint.clone(),
        ) else {
            return;
        };
        let label = format!("{} · {}", endpoint.name, endpoint.model);
        // Alone, with no fallback: this model was asked for by name.
        let provider = match AnyProvider::with_endpoints(vec![endpoint]) {
            Ok(provider) => Arc::new(provider),
            Err(error) => {
                self.push_notice(format!("{label} could not be reached: {error}"), cx);
                return;
            }
        };
        let rows = match self.store.load_messages(session_id) {
            Ok(rows) => rows,
            Err(error) => {
                self.push_notice(format!("Could not read this chat back: {error}"), cx);
                return;
            }
        };
        let kept: Vec<_> = rows.into_iter().filter(|row| row.id <= db_id).collect();
        *self.history.blocking_lock() = SessionStore::wire_history_from_rows(&kept);
        self.last_db_id = Some(db_id);
        self.turns.truncate(question + 1);
        self.forget_rows();
        self.expanded_tools.clear();
        self.expanded_runs.clear();
        self.approval_replies.clear();
        self.pending_rewind = None;
        self.snoozed = None;
        let _ = self.store.set_session_limited(session_id, false);
        self.reload_lists();
        self.retry = Some(Retry {
            provider,
            label,
            asks: true,
        });
        self.drive_turn(None, Vec::new(), cx);
    }
}
