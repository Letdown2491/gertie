//! "What Gertie sent" (#59): a turn's last request, section by section,
//! with each section's share of the input tokens and how much of it the
//! provider served from its cache. Read-only: built from the snapshot
//! the loop emitted as it sent the request, never a new network call.

use super::*;
use gertie_core::sent::{Cached, LastSent, SentRequest};

/// What a turn sent, as the chat keeps it.
#[derive(Clone)]
pub(crate) struct SentSnapshot {
    pub request: Arc<SentRequest>,
    /// The request's input tokens in total, cached included, once the
    /// provider reported them.
    pub input_tokens: Option<u64>,
    pub cached_tokens: u64,
}

/// The open panel: which turn, and which sections are expanded.
pub(crate) struct SentPanel {
    pub anchor: MessageId,
    pub expanded: std::collections::HashSet<usize>,
    pub scroll: gpui_kit::ScrollHandle,
}

/// The most of one entry's text the panel shows; the copy has it all.
const PREVIEW_CHARS: usize = 2_000;

impl ChatView {
    /// The turn's user message row: what a turn's snapshot is kept by.
    pub(crate) fn turn_anchor(&self, index: usize) -> Option<MessageId> {
        let end = (index + 1).min(self.turns.len());
        self.turns[..end].iter().rev().find_map(|turn| match turn {
            Turn::Message {
                role: Role::User,
                db_id: Some(db_id),
                ..
            } => Some(*db_id),
            _ => None,
        })
    }

    /// The loop is about to send a round's request: it becomes the
    /// turn's snapshot (the last round's wins).
    pub(crate) fn on_sent(&mut self, request: Arc<SentRequest>) {
        let Some(anchor) = self.turn_anchor(self.turns.len().saturating_sub(1)) else {
            return;
        };
        self.sent.insert(
            anchor,
            SentSnapshot {
                request,
                input_tokens: None,
                cached_tokens: 0,
            },
        );
        self.sent_latest = Some(anchor);
    }

    /// The provider's report for the request just sent. Anthropic
    /// counts cache reads apart from its input tokens; the other wires
    /// count them inside. The snapshot keeps the total either way.
    pub(crate) fn on_sent_usage(&mut self, input_tokens: u64, cached_tokens: u64) {
        let separate = matches!(self.provider.as_deref(), Some(AnyProvider::Anthropic(_)));
        if let Some(snapshot) = self
            .sent_latest
            .and_then(|anchor| self.sent.get_mut(&anchor))
        {
            snapshot.input_tokens = Some(if separate {
                input_tokens + cached_tokens
            } else {
                input_tokens
            });
            snapshot.cached_tokens = cached_tokens;
        }
    }

    /// The turn ended: its snapshot is the one the chat keeps across a
    /// restart.
    pub(crate) fn keep_last_sent(&mut self) {
        let (Some(session_id), Some(anchor)) = (self.session_id, self.sent_latest) else {
            return;
        };
        if let Some(snapshot) = self.sent.get(&anchor) {
            let _ = self.store.save_last_sent(
                session_id,
                &LastSent {
                    anchor: anchor.0,
                    request: (*snapshot.request).clone(),
                    input_tokens: snapshot.input_tokens,
                    cached_tokens: snapshot.cached_tokens,
                },
            );
        }
    }

    /// A chat opened: the last turn's snapshot comes back with it.
    pub(crate) fn load_last_sent(&mut self) {
        self.sent.clear();
        self.sent_latest = None;
        self.sent_panel = None;
        let Some(kept) = self
            .session_id
            .and_then(|session_id| self.store.last_sent(session_id))
        else {
            return;
        };
        let anchor = MessageId(kept.anchor);
        self.sent.insert(
            anchor,
            SentSnapshot {
                request: Arc::new(kept.request),
                input_tokens: kept.input_tokens,
                cached_tokens: kept.cached_tokens,
            },
        );
        self.sent_latest = Some(anchor);
    }

    pub(crate) fn has_sent(&self, index: usize) -> bool {
        self.turn_anchor(index)
            .is_some_and(|anchor| self.sent.contains_key(&anchor))
    }

    pub(crate) fn open_sent(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(anchor) = self
            .turn_anchor(index)
            .filter(|anchor| self.sent.contains_key(anchor))
        else {
            self.push_notice(
                "Gertie keeps what it sent for turns run since it started, and for each \
                 chat's last turn.",
                cx,
            );
            return;
        };
        // One modal at a time.
        self.palette_open = false;
        self.turn_diff = None;
        self.sent_panel = Some(SentPanel {
            anchor,
            expanded: std::collections::HashSet::new(),
            scroll: gpui_kit::ScrollHandle::new(),
        });
        cx.notify();
    }

    pub(crate) fn close_sent(&mut self, cx: &mut Context<Self>) {
        if self.sent_panel.take().is_some() {
            cx.notify();
        }
    }

    fn toggle_sent_section(&mut self, section: usize, cx: &mut Context<Self>) {
        if let Some(panel) = self.sent_panel.as_mut()
            && !panel.expanded.remove(&section)
        {
            panel.expanded.insert(section);
        }
        cx.notify();
    }

    /// The panel, over everything like the turn diff.
    pub(crate) fn render_sent(&self, panel: &SentPanel, cx: &Context<Self>) -> AnyElement {
        let Some(snapshot) = self.sent.get(&panel.anchor) else {
            return div().into_any_element();
        };
        let request = snapshot.request.clone();
        let shares = request.apportion(snapshot.input_tokens, snapshot.cached_tokens);
        let total: u64 = shares.iter().map(|share| share.tokens).sum();
        let muted = cx.theme().muted_foreground;
        let estimated = snapshot.input_tokens.is_none();
        let summary = {
            let mut words = format!(
                "{}{} tokens in",
                if estimated { "about " } else { "" },
                group_digits(total)
            );
            if snapshot.cached_tokens > 0 {
                words.push_str(&format!(
                    ", {} of them from the cache",
                    group_digits(snapshot.cached_tokens)
                ));
            }
            if let Some(window) = self.context_window {
                words.push_str(&format!(", of a {} window", group_digits(window)));
            }
            if estimated {
                words.push_str(" (estimated: the provider sent no count)");
            }
            words.push('.');
            words
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, (section, share)) in request.sections.iter().zip(&shares).enumerate() {
            let open = panel.expanded.contains(&index);
            let percent = (share.tokens * 100).checked_div(total).unwrap_or(0);
            let cache = match share.cached {
                Cached::All => "cached",
                Cached::Part => "partly cached",
                Cached::None => "",
            };
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("sent-section-{index}")))
                    .w_full()
                    .px_4()
                    .py_2()
                    .gap_3()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().muted))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_sent_section(index, cx)),
                    )
                    .child(super::panes::disclosure(open, muted))
                    .child(div().flex_1().text_size(px(13.)).child(format!(
                        "{}{}",
                        section.kind.title(),
                        match section.entries.len() {
                            1 => String::new(),
                            count => format!(" ({count})"),
                        }
                    )))
                    .child(div().text_size(px(12.)).text_color(muted).child(cache))
                    .child(
                        div()
                            .w(px(110.))
                            .text_size(px(12.))
                            .text_right()
                            .child(format!("{} · {percent}%", group_digits(share.tokens))),
                    )
                    .into_any_element(),
            );
            if open {
                for entry in &section.entries {
                    let preview: String = entry.text.chars().take(PREVIEW_CHARS).collect();
                    let more = entry.text.chars().count().saturating_sub(PREVIEW_CHARS);
                    rows.push(
                        v_flex()
                            .w_full()
                            .pl(px(44.))
                            .pr_4()
                            .py_1()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_size(px(12.))
                                    .child(
                                        div()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(entry.label.clone()),
                                    )
                                    .child(div().text_color(muted).child(format!(
                                        "{} characters",
                                        group_digits(entry.chars as u64)
                                    ))),
                            )
                            .children(entry.note.clone().map(|note| {
                                div()
                                    .text_size(px(12.))
                                    .text_color(cx.theme().warning)
                                    .child(note)
                            }))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_family(crate::ink::MONO)
                                    .text_color(muted)
                                    .child(if more > 0 {
                                        format!(
                                            "{preview}\n… {} more characters",
                                            group_digits(more as u64)
                                        )
                                    } else {
                                        preview
                                    }),
                            )
                            .into_any_element(),
                    );
                }
            }
        }
        let json = request.wire_json.clone();
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(cx.theme().overlay)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_sent(cx)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_12()
                    .bottom_12()
                    .flex()
                    .justify_center()
                    .child(
                        v_flex()
                            .w(px(760.))
                            .max_h_full()
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .bg(crate::ink::palette(cx).sheet)
                            .border_1()
                            .border_color(crate::ink::palette(cx).control)
                            .rounded(px(14.))
                            .shadow_lg()
                            // As tall as what it lists, up to the room.
                            .self_start()
                            .child(
                                h_flex()
                                    .px_4()
                                    .py_3()
                                    .border_b_1()
                                    .border_color(crate::ink::palette(cx).line)
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div().text_size(px(14.)).child("What Gertie sent"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(muted)
                                                    .child(summary),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                crate::ink::quiet_button(
                                                    Button::new("sent-copy"),
                                                    false,
                                                    cx,
                                                )
                                                .label("Copy as JSON")
                                                .tooltip(
                                                    "The whole request, in Gertie's wire shape",
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        gpui_kit::ClipboardItem::new_string(
                                                            json.clone(),
                                                        ),
                                                    );
                                                    this.push_notice("Copied the request.", cx);
                                                })),
                                            )
                                            .child(
                                                crate::ink::quiet_button(
                                                    Button::new("sent-close"),
                                                    false,
                                                    cx,
                                                )
                                                .label("Close")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_sent(cx)
                                                })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sent-body")
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .track_scroll(&panel.scroll)
                                    .pb_2()
                                    .children(rows),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// 48200 → "48,200".
fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::group_digits;

    #[test]
    fn token_counts_read_with_thousands_separators() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(48_200), "48,200");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }
}
