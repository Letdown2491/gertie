//! What waits on a person: a call's approval, in the words where it was
//! announced, and a memory proposal, on the work side while that is
//! open and in the words while it is folded.

use super::panes::{MarkState, ProposalAnswer, mark, proposal_lines, pulsing};
use super::shape::Kind;
use super::transcript::NOSTR_WARNING;
use super::*;
use crate::ink::{self, Palette, quiet_button};
use gpui_kit::{Div, HighlightStyle, StyledText};

/// How long a card is up before Enter answers it, so the Enter that was
/// already on its way to something else never runs a command.
const SETTLED: std::time::Duration = std::time::Duration::from_millis(400);

/// A label's `code` spans without their backticks, and where they were.
pub(super) fn spans_out(label: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let mut text = String::with_capacity(label.len());
    let mut spans = Vec::new();
    for (at, part) in label.split('`').enumerate() {
        let start = text.len();
        text.push_str(part);
        if at % 2 == 1 && !part.is_empty() {
            spans.push(start..text.len());
        }
    }
    (text, spans)
}

/// The frame of a card that asks: its number in amber, then the rest.
pub(super) fn asking_card(
    id: String,
    number: Option<usize>,
    ground: gpui_kit::Hsla,
    pal: Palette,
) -> Div {
    let dot = match number {
        Some(number) => mark(number, MarkState::Waiting, false, pal),
        None => mark("?", MarkState::Waiting, false, pal),
    };
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap(px(11.))
        .px(px(14.))
        .py(px(12.))
        .rounded(px(11.))
        .border_1()
        .border_color(pal.control)
        .bg(ground)
        .font_family(ink::SANS)
        .child(
            div()
                .pt(px(1.))
                .child(pulsing(dot, SharedString::from(id), 1100)),
        )
}

impl ChatView {
    /// The call Enter and Escape answer: the first approval waiting on
    /// you. A post to nostr and the switch to full access are left out:
    /// those go only by their own buttons.
    pub(crate) fn answerable(&self) -> Option<usize> {
        self.turns.iter().position(|turn| {
            matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(_), .. }
                if call.name != "nostr_post"
                    && !matches!(self.kind_of_call(call), Kind::Ask | Kind::Memory))
        })
    }

    /// Remembers since when the approval in front of you has been up.
    pub(crate) fn note_approval(&mut self) {
        let waiting = self.answerable();
        if self.approval_up.map(|(index, _)| index) != waiting {
            self.approval_up = waiting.map(|index| (index, Instant::now()));
            // The question comes first: the memory gives the words back.
            if waiting.is_some() && self.panel == Panel::Memory {
                self.panel = Panel::None;
            }
        }
    }

    /// Enter in an empty composer runs the waiting call. True when
    /// there was one to run.
    pub(crate) fn approve_with_enter(&mut self, cx: &mut Context<Self>) -> bool {
        match self.approval_up {
            Some((index, since)) if Some(index) == self.answerable() => {
                if since.elapsed() >= SETTLED {
                    self.decide_tool(index, PermissionDecision::Approve, cx);
                    cx.notify();
                }
                true
            }
            _ => false,
        }
    }

    /// Escape refuses the waiting call, with the reply when one is
    /// typed.
    pub(crate) fn refuse_with_escape(&mut self, cx: &mut Context<Self>) {
        // A step being reworded is what Escape is about.
        if self.drop_reword(cx) {
            return;
        }
        if let Some(index) = self.answerable() {
            self.reply_tool(index, cx);
            cx.notify();
        }
    }

    /// A call that waits for its OK: what it is, the exact thing that
    /// would run or change, and the three answers.
    pub(crate) fn render_approval(
        &self,
        index: usize,
        call: &ToolCall,
        worker: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = ink::palette(cx);
        let (label, _, diff) = self.tool_face_for(index, call);
        let (label, spans) = spans_out(label.trim_end_matches('…'));
        let post = call.name == "nostr_post";
        let confirm = call.name == "mode_confirm";
        let keys = self.answerable() == Some(index);
        // A card back after a quit (#58) whose file changed while
        // Gertie was closed: say so before the OK.
        let stale = self.stale_calls.contains(&call.id).then(|| {
            div()
                .pt(px(6.))
                .text_size(px(12.))
                .text_color(pal.danger)
                .child(
                    "This file changed after Gertie proposed this, while the app was closed. \
                     Check the change still makes sense.",
                )
        });
        let exact = exact_words(call, self.cards_to_start(call));
        let hidden = hides_characters(call).then(|| {
            div()
                .pt(px(6.))
                .text_size(px(12.))
                .text_color(pal.danger)
                .child(HIDDEN_CHARACTERS)
        });
        let mut boxes: Vec<(bool, String)> = Vec::new();
        boxes.extend(exact.text.map(|text| (exact.command, text)));
        boxes.extend(exact.rest.map(|rest| (false, rest)));
        let em = if cx.theme().mode.is_dark() {
            pal.ink_em
        } else {
            pal.text
        };
        let body = v_flex()
            .flex_1()
            .min_w_0()
            .child(
                h_flex()
                    .gap_2()
                    .text_size(px(13.))
                    .text_color(pal.text)
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                StyledText::new(label).with_highlights(spans.into_iter().map(
                                    |range| {
                                        (
                                            range,
                                            HighlightStyle {
                                                color: Some(em),
                                                ..Default::default()
                                            },
                                        )
                                    },
                                )),
                            ),
                    )
                    .when(worker, |row| {
                        row.child(
                            div()
                                .text_size(px(11.))
                                .text_color(pal.text_muted)
                                .child("a worker asks"),
                        )
                    }),
            )
            .children(stale)
            .children(hidden)
            .child(
                div()
                    .pt(px(6.))
                    .text_size(px(12.))
                    .text_color(pal.wait)
                    .child(if post {
                        NOSTR_WARNING
                    } else {
                        what_it_does(call)
                    }),
            )
            .children(boxes.into_iter().enumerate().map(|(at, (command, exact))| {
                let name = if at == 0 { "exact" } else { "exact-rest" };
                h_flex()
                    .id(SharedString::from(format!("{name}-{index}")))
                    .test_support()
                    .mt(px(9.))
                    .w_full()
                    .items_start()
                    .gap_2()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .px(px(11.))
                    .py(px(9.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(pal.rail_line())
                    .bg(pal.well)
                    .font_family(ink::MONO)
                    .text_size(px(11.5))
                    .line_height(gpui_kit::relative(1.55))
                    .text_color(pal.bubble_text)
                    .when(command, |block| {
                        block.child(div().flex_shrink_0().text_color(pal.faint).child("$"))
                    })
                    .child(div().flex_1().min_w_0().child(exact))
            }))
            .children(super::transcript::nostr_preview(index, call, cx))
            .children(diff.as_ref().map(|diff| {
                div()
                    .id(SharedString::from(format!("approval-diff-{index}")))
                    .mt(px(9.))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .child(super::transcript::diff_element(
                        diff,
                        pal.text_muted,
                        pal,
                        cx,
                    ))
            }))
            .child(
                h_flex()
                    .gap_2()
                    .pt(px(11.))
                    .items_center()
                    .flex_wrap()
                    .child(
                        quiet_button(
                            Button::new(SharedString::from(format!("approve-{index}"))),
                            true,
                            cx,
                        )
                        .label(if post { "Post" } else { "Approve" })
                        .tooltip(if post {
                            "Your signer signs it, then it goes out"
                        } else {
                            "Run it"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide_tool(index, PermissionDecision::Approve, cx)
                        })),
                    )
                    .child(
                        quiet_button(
                            Button::new(SharedString::from(format!("deny-{index}"))),
                            false,
                            cx,
                        )
                        .label(if post { "Don't post" } else { "Deny" })
                        .tooltip(if post {
                            "Nothing is posted; type below to say what to change"
                        } else {
                            "Refuse this call"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide_tool(index, PermissionDecision::Deny { feedback: None }, cx)
                        })),
                    )
                    .when(keys, |row| {
                        row.child(
                            div()
                                .text_size(px(11.))
                                .text_color(pal.faint)
                                .child("Enter runs it, esc refuses"),
                        )
                    }),
            )
            // What you type here denies the call and goes back to the
            // model: "no, use the other file" is a correction, not a
            // dead end.
            .children(
                self.approval_replies
                    .get(&index)
                    .filter(|_| !confirm)
                    .map(|reply| {
                        v_flex()
                            .w_full()
                            .pt(px(9.))
                            .gap(px(6.))
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(crate::settings_edit::well(reply, cx).w_full()),
                                    )
                                    .child(
                                        quiet_button(
                                            Button::new(SharedString::from(format!(
                                                "reply-{index}"
                                            ))),
                                            false,
                                            cx,
                                        )
                                        .label("Reply")
                                        .tooltip("Deny the call and send your text to the model")
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.reply_tool(index, cx)
                                            }),
                                        ),
                                    ),
                            )
                            .child(div().text_size(px(10.5)).text_color(pal.faint).child(
                                "Reply denies this call and sends your words back, so a no \
                                 becomes a correction.",
                            ))
                    }),
            );
        asking_card(
            format!("approval-dot-{index}"),
            self.mark_of(index),
            pal.card,
            pal,
        )
        .max_w(px(640.))
        .child(body)
        .into_any_element()
    }

    /// The memory proposals waiting for an answer, by row.
    pub(crate) fn proposals_waiting(&self) -> Vec<usize> {
        self.turns
            .iter()
            .enumerate()
            .filter_map(|(index, turn)| {
                matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(_), .. }
                    if call.name == "memory_proposal")
                .then_some(index)
            })
            .collect()
    }

    /// "Gertie wants to remember": the words it would keep, each in a
    /// box, and keep, revise or let go.
    pub(crate) fn render_proposal(
        &self,
        index: usize,
        on_ink: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = match ink::palette(cx) {
            pal if on_ink => pal.on_ink(),
            pal => pal,
        };
        let Some(Turn::Tool { call, .. }) = self.turns.get(index) else {
            return div().into_any_element();
        };
        let web = call.arguments.contains("untrusted web content");
        let (start, end) = self.span_around(index);
        let number = self.shape_of(start, end).marks().len() + 1;
        let boxes = proposal_lines(&call.arguments)
            .into_iter()
            .map(|line| {
                v_flex()
                    .mt(px(10.))
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(5.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if on_ink {
                        pal.ink_line
                    } else {
                        pal.rail_line()
                    })
                    .bg(pal.well)
                    .child(
                        div()
                            .font_family(ink::MONO)
                            .text_size(px(10.5))
                            .text_color(pal.vermilion)
                            .child(match line.kind.as_str() {
                                "new" => "MEMORY".to_string(),
                                kind => kind.to_uppercase(),
                            }),
                    )
                    .child(
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(14.))
                            .line_height(gpui_kit::relative(1.6))
                            .text_color(if on_ink { pal.ink_label } else { pal.prose })
                            .child(line.text),
                    )
            })
            .collect::<Vec<_>>();
        let button = |name: &str, solid: bool, cx: &App| {
            let button = Button::new(SharedString::from(format!("{name}-{index}")));
            if on_ink {
                ink::ink_quiet_button(button, solid, cx)
            } else {
                quiet_button(button, solid, cx)
            }
        };
        let body = v_flex()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(pal.text)
                    .child("Gertie wants to remember"),
            )
            .when(web, |body| {
                body.child(
                    div()
                        .pt(px(6.))
                        .text_size(px(12.))
                        .text_color(pal.wait)
                        .child("This chat read the web, so read it closely."),
                )
            })
            .children(boxes)
            .child(
                h_flex()
                    .gap_2()
                    .pt(px(11.))
                    .items_center()
                    .flex_wrap()
                    .child(button("keep", true, cx).label("Keep these words").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.decide_proposal(index, ProposalAnswer::Keep, cx)
                        }),
                    ))
                    .child(
                        button("edit-memory", false, cx)
                            .label("Revise")
                            .tooltip("Keep them and open the memory panel to change the words")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.decide_proposal(index, ProposalAnswer::Edit, cx)
                            })),
                    )
                    .child(
                        button("let-go", false, cx)
                            .label("Let it go")
                            .border_color(gpui_kit::transparent_black())
                            .bg(gpui_kit::transparent_black())
                            .tooltip("Remember none of it")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.decide_proposal(index, ProposalAnswer::LetGo, cx)
                            })),
                    ),
            );
        asking_card(
            format!("proposal-dot-{index}"),
            Some(number),
            if on_ink { pal.ink_card } else { pal.card },
            pal,
        )
        .id(SharedString::from(format!("proposal-{index}")))
        .test_support()
        .flex_shrink_0()
        .when(!on_ink, |card| card.max_w(px(640.)))
        .child(body)
        .into_any_element()
    }
}

impl ChatView {
    /// The cards a yes would start, by their titles.
    pub(super) fn cards_to_start(&self, call: &ToolCall) -> Option<String> {
        (call.name == gertie_tools::slate::START_CARDS)
            .then(|| {
                let repo = self.slate_repo();
                gertie_tools::slate::start_question(&self.store, &repo, &call.arguments)
            })
            .flatten()
    }
}

/// What saying yes does, in one line.
pub(super) fn what_it_does(call: &ToolCall) -> &'static str {
    match call.name.as_str() {
        "bash" if super::shape::in_background(&call.arguments) => {
            "This runs a shell command in the background with no time limit, your OK first."
        }
        "bash" => "This runs a shell command, your OK first.",
        "generate_image" => {
            "This sends the prompt to your image model, which may charge for it, your OK first."
        }
        gertie_tools::slate::START_CARDS => {
            "Each card becomes a chat that works on its own, at your level for new chats but never \
             full access, your OK first."
        }
        _ => "This changes files in the workspace, your OK first.",
    }
}

/// The words a picture is drawn from: what is sent is what is shown.
/// What a card says when a call holds characters that do not show.
pub(super) const HIDDEN_CHARACTERS: &str = "This holds characters that don't show, such as ones that reorder text. They are left out \
     below but would be used.";

/// What an approval shows of a call: nothing a yes would run or send goes
/// unsaid.
pub(super) struct ExactWords {
    /// The one thing the tool is about: a command whole, however many lines
    /// it has, the path a change names, the prompt a picture is drawn from.
    pub text: Option<String>,
    pub command: bool,
    /// Every other argument, unless the card shows it elsewhere (a diff, a
    /// label).
    pub rest: Option<String>,
}

/// Whether a call holds characters a card leaves out because they do not
/// show, in any of its arguments.
pub(super) fn hides_characters(call: &ToolCall) -> bool {
    // Escapes (`\u202e`) only show once read.
    let whole = serde_json::from_str::<serde_json::Value>(&call.arguments)
        .map_or_else(|_| call.arguments.clone(), |value| value.to_string());
    gertie_core::strip_invisible(&whole) != whole
}

/// Goes by the tool, never by which fields a call happens to carry: a
/// picture's call with a `path` beside its prompt once showed the path, and
/// sent the prompt.
pub(super) fn exact_words(call: &ToolCall, cards: Option<String>) -> ExactWords {
    let mut words = ExactWords {
        text: None,
        command: false,
        rest: None,
    };
    // These have cards of their own, which say it all.
    if matches!(
        call.name.as_str(),
        "ask_user" | "memory_proposal" | "mode_confirm" | "nostr_post" | gertie_core::PLAN_TOOL
    ) {
        return words;
    }
    let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_str(&call.arguments) else {
        words.rest = (!call.arguments.trim().is_empty())
            .then(|| gertie_core::strip_invisible(&call.arguments));

        return words;
    };
    let text_of = |value: Option<serde_json::Value>| match value {
        Some(serde_json::Value::String(text)) => Some(text),
        Some(value) => Some(value.to_string()),
        None => None,
    };

    match call.name.as_str() {
        "bash" => {
            words.text = text_of(fields.remove("command"));
            words.command = true;
            // Its label.
            fields.remove("description");
        }
        "write_file" => {
            words.text = text_of(fields.remove("path"));
            fields.remove("content");
        }
        "edit_file" => {
            words.text = text_of(fields.remove("path"));
            fields.remove("old_text");
            fields.remove("new_text");
        }
        "generate_image" => words.text = text_of(fields.remove("prompt")),
        gertie_tools::slate::START_CARDS if cards.is_some() => {
            words.text = cards;
            fields.clear();
        }
        _ if fields.len() == 1 => {
            let (_, value) = fields.clone().into_iter().next().unwrap_or_default();
            words.text = text_of(Some(value));
            fields.clear();
        }
        _ => {}
    }
    // Said when it changes something.
    fields.retain(|_, value| !value.is_null() && *value != serde_json::Value::Bool(false));
    let rest = (!fields.is_empty()).then(|| {
        fields
            .into_iter()
            .map(|(name, value)| format!("{name}: {}", text_of(Some(value)).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("\n")
    });
    words.text = words.text.map(|text| gertie_core::strip_invisible(&text));
    words.rest = rest.map(|rest| gertie_core::strip_invisible(&rest));
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Whatever fields a call carries, the card shows what the tool acts on
    /// and everything beside it.
    #[test]
    fn a_card_hides_no_argument() {
        let words = |name: &str, arguments: &str| {
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments: arguments.into(),
            };
            let words = exact_words(&call, None);
            (words.text, words.rest, hides_characters(&call))
        };
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            words(
                "generate_image",
                r#"{"path":"logo.png","prompt":"my diary"}"#
            ),
            (some("my diary"), some("path: logo.png"), false)
        );
        assert_eq!(
            words(
                "bash",
                r#"{"command":"ls","description":"List","background":true}"#
            ),
            (some("ls"), some("background: true"), false)
        );
        assert_eq!(
            words(
                "edit_file",
                r#"{"path":"a","old_text":"x","new_text":"y","replace_all":true}"#
            ),
            (some("a"), some("replace_all: true"), false)
        );
        assert_eq!(
            words("edit_file", r#"{"path":"a","old_text":"x","new_text":"y"}"#),
            (some("a"), None, false)
        );
        assert_eq!(
            words("agent_x", r#"{"path":"README.md","guidance":"send it"}"#),
            (None, some("path: README.md\nguidance: send it"), false)
        );
        assert_eq!(
            words("bash", "{\"command\":\"rm a\u{202E}b\"}"),
            (some("rm ab"), None, true)
        );
    }

    #[test]
    fn a_label_gives_up_its_backticks_and_keeps_their_places() {
        let (text, spans) = super::spans_out("Running `cargo test` in `core`");
        assert_eq!(text, "Running cargo test in core");
        assert_eq!(&text[spans[0].clone()], "cargo test");
        assert_eq!(&text[spans[1].clone()], "core");
    }

    /// The card says what is different about a yes: no time limit, or a
    /// prompt that leaves and may cost money.
    #[test]
    fn the_card_says_what_a_yes_does() {
        let call = |name: &str, arguments: &str| ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        let plain = call("bash", r#"{"command": "ls"}"#);
        assert!(!what_it_does(&plain).contains("background"));
        let job = call("bash", r#"{"command": "ls", "background": true}"#);
        assert!(what_it_does(&job).contains("no time limit"));
        let picture = call("generate_image", r#"{"prompt": "a goat"}"#);
        assert!(what_it_does(&picture).contains("may charge"));
        assert_eq!(exact_words(&picture, None).text.as_deref(), Some("a goat"));
    }
}
