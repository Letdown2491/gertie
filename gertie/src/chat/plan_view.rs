//! The Plan view (#69): the steps Gertie means to take, beside the work,
//! where they can be changed while it runs. And the card that asks for a
//! go before a plan starts.

use super::panes::{Flash, MarkState, WORK_PAD, WorkView, mark, pulsing};
use super::*;
use crate::ink::{self, Palette, ink_quiet_button, quiet_button};
use gertie_core::{Plan, PlanEdit, PlanStep, StepState};
use gpui_kit::component::input::Position;
use gpui_kit::{FontWeight, HighlightStyle, StyledText};

/// How many of a step's work numbers its row has room for: the latest.
const CHIPS: usize = 4;

/// What the work side shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkTab {
    #[default]
    Work,
    Plan,
    Slate,
    Issues,
}

impl WorkTab {
    /// What the tab is for, and how it differs from its neighbors.
    fn about(self) -> &'static str {
        match self {
            Self::Work => "What Gertie did in this chat",
            Self::Plan => "The steps of this chat's job",
            Self::Slate => "What's coming up in this project, each card a chat of its own",
            Self::Issues => "Everything open on GitHub",
        }
    }
}

/// A step on its way to another place in the list.
struct Dragged {
    id: u32,
    text: SharedString,
}

/// What follows the pointer while a step is dragged.
struct Ghost(SharedString);

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ghost(self.0.clone(), cx)
    }
}

/// A row on the move, as the pointer carries it.
pub(crate) fn ghost(words: SharedString, cx: &App) -> gpui_kit::Div {
    let pal = ink::palette(cx).on_ink();
    div()
        .max_w(px(360.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(8.))
        .border_1()
        .border_color(pal.edge)
        .bg(pal.ink_card)
        .font_family(ink::SANS)
        .text_size(px(12.5))
        .text_color(pal.ink_label)
        .truncate()
        .child(words)
}

/// How far a plan has come: what is done, and the step being worked on.
pub(crate) fn plan_bar(done: usize, all: usize, doing: bool, pal: Palette) -> gpui_kit::Div {
    let part = |count: usize| gpui_kit::relative(count as f32 / all.max(1) as f32);
    h_flex()
        .h(px(3.))
        .rounded_full()
        .overflow_hidden()
        .bg(pal.ink_line)
        .child(div().h_full().w(part(done)).bg(pal.ink_muted))
        .when(doing, |bar| {
            bar.child(div().h_full().w(part(1)).bg(pal.live))
        })
}

/// A step's words, its `code` in the exact-words color.
fn step_words(text: &str, color: gpui_kit::Hsla) -> StyledText {
    let (text, spans) = super::approval::spans_out(text);
    let mono = spans
        .clone()
        .into_iter()
        .map(|range| (range, ink::MONO.into()));
    StyledText::new(text)
        .with_font_family_overrides(mono.collect::<Vec<_>>())
        .with_highlights(spans.into_iter().map(|range| {
            (
                range,
                HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            )
        }))
}

fn count_words(plan: &Plan) -> String {
    let (done, all) = plan.count();
    match (plan.started, all) {
        (true, _) => format!("{done} of {all}"),
        (false, 1) => "1 step".into(),
        (false, _) => format!("{all} steps"),
    }
}

impl ChatView {
    /// The plan call waiting for a go, by row.
    pub(crate) fn plan_card(&self) -> Option<usize> {
        self.turns.iter().rposition(|turn| {
            matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(_), .. }
                if call.name == gertie_core::PLAN_TOOL)
        })
    }

    pub(crate) fn save_plan(&self) {
        if let Some(session) = self.session_id {
            let _ = self.store.save_plan(session, self.plan.get().as_ref());
        }
    }

    /// The chat's saved plan, in a handle of its own: a turn still
    /// holding the last one can't write to this chat's.
    pub(crate) fn load_plan(&mut self) {
        let plan = self.session_id.and_then(|session| self.store.plan(session));
        let open = plan.as_ref().is_some_and(|plan| !plan.finished());
        self.plan_headline = plan.as_ref().map(|plan| plan.headline.clone());
        self.plan = gertie_core::PlanHandle::default();
        self.plan.set(plan);
        self.plan_reword = None;
        self.work_tab = if open { WorkTab::Plan } else { WorkTab::Work };
    }

    /// The plan the rows on the way to `upto` leave: a rewind and a fork
    /// go back to it, with the person's own changes still in it.
    pub(crate) fn plan_at(&self, rows: &[gertie_core::Message]) -> Option<Plan> {
        let calls = rows.iter().filter_map(|row| {
            Some((
                row.tool_name.as_deref()?,
                row.tool_call_id.as_deref()?,
                row.tool_arguments.as_deref().unwrap_or("{}"),
                row.content.as_str(),
            ))
        });
        Plan::replay(self.plan.get().as_ref(), calls)
    }

    /// The model wrote the plan. Another plan than the one shown takes
    /// the work side's place; one moved along leaves the tab as it is.
    pub(crate) fn note_plan_written(&mut self, cx: &mut Context<Self>) {
        let headline = self.plan.get().map(|plan| plan.headline);
        if headline != self.plan_headline {
            self.plan_headline = headline;
            self.work_tab = WorkTab::Plan;
        }
        self.sync_composer_placeholder(cx);
        self.save_plan();
    }

    /// The person's change: made at once, and handed to the running
    /// turn. Between turns it rides their next message.
    pub fn edit_plan(&mut self, edit: PlanEdit, cx: &mut Context<Self>) {
        if let Some(message) = self.plan.edit(edit) {
            if self.streaming {
                self.steer(message);
            }
            self.save_plan();
        }
        cx.notify();
    }

    /// "Start the plan": the go, on its card or after a "not yet".
    pub(crate) fn start_plan(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.plan_card() {
            self.decide_tool(index, PermissionDecision::Approve, cx);
        } else {
            self.plan.start();
            self.save_plan();
            let words = "Start the plan.".to_string();
            if self.streaming {
                self.steer(words);
            } else if let Some(session) = self.session_id {
                self.deliver_message(session, words.clone(), words, Vec::new(), cx);
            }
        }
        cx.notify();
    }

    /// Makes the field that adds a step, once there is a plan.
    pub(crate) fn prepare_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plan_add.is_some() || !self.plan.exists() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add a step, or drag one to reorder")
        });
        cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let text = input.read(cx).value().to_string();
                    this.edit_plan(PlanEdit::Add(text), cx);
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
            },
        )
        .detach();
        self.plan_add = Some(input);
    }

    fn start_reword(&mut self, id: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self
            .plan
            .get()
            .and_then(|plan| plan.step(id).map(|step| step.text.clone()))
        else {
            return;
        };
        let end = text.chars().count() as u32;
        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            // The caret after the words, ready to add to them.
            input.set_cursor_position(Position::new(0, end), window, cx);
        });
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            // Clicking away keeps the words too; Escape drops them.
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.keep_reword(cx);
            }
        })
        .detach();
        self.plan_reword = Some((id, input));
        cx.notify();
    }

    fn keep_reword(&mut self, cx: &mut Context<Self>) {
        if let Some((id, input)) = self.plan_reword.take() {
            let text = input.read(cx).value().to_string();
            self.edit_plan(PlanEdit::Reword { id, text }, cx);
        }
    }

    /// Escape in a step being reworded leaves it as it was. True when
    /// there was one.
    pub(crate) fn drop_reword(&mut self, cx: &mut Context<Self>) -> bool {
        let dropped = self.plan_reword.take().is_some();
        if dropped {
            cx.notify();
        }
        dropped
    }

    /// Puts a dragged step where it was dropped: at that step's place,
    /// whichever way it came.
    fn drop_step(&mut self, id: u32, onto: Option<u32>, cx: &mut Context<Self>) {
        let Some(plan) = self.plan.get() else { return };
        let place = |id: u32| plan.steps.iter().position(|step| step.id == id);
        let before = match onto.and_then(place) {
            Some(to) if place(id).is_some_and(|from| from < to) => {
                plan.steps.get(to + 1).map(|step| step.id)
            }
            _ => onto,
        };
        self.edit_plan(PlanEdit::Move { id, before }, cx);
    }

    pub(crate) fn show_plan(&mut self, step: Option<u32>, cx: &mut Context<Self>) {
        self.open_work();
        self.work_tab = WorkTab::Plan;
        if let Some(step) = step {
            self.flash = Some((Flash::Step(step), Instant::now()));
            self.schedule_flash_end(cx);
        }
        cx.notify();
    }

    /// Whether the work side is showing the plan.
    pub(crate) fn plan_showing(&self) -> bool {
        self.work_shown && self.work_tab == WorkTab::Plan
    }

    pub(crate) fn slate_showing(&self) -> bool {
        self.work_shown && self.work_tab == WorkTab::Slate
    }

    /// What the work side can show: a plan once there is one, issues
    /// when the folder is a GitHub repo's.
    pub(crate) fn render_work_tabs(
        &self,
        view: &WorkView,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let plan = self.plan.get();
        let steps = view.shape.marks().len();
        let tab = |tab: WorkTab, name: &'static str, count: String, cx: &mut Context<Self>| {
            let on = self.work_tab == tab;
            h_flex()
                .id(SharedString::from(format!(
                    "work-tab-{}",
                    name.to_lowercase()
                )))
                .test_support()
                .h(px(37.))
                .px(px(10.))
                .gap(px(5.))
                .items_center()
                .border_b_2()
                .border_color(if on {
                    pal.ink_text
                } else {
                    gpui_kit::transparent_black()
                })
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tab.about()).build(window, cx))
                .text_color(if on { pal.ink_text } else { pal.ink_muted })
                .hover(|tab| tab.text_color(pal.ink_text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if tab == WorkTab::Issues {
                        this.show_issues(None, cx);
                    }
                    this.work_tab = tab;
                    cx.notify();
                }))
                .child(div().font_weight(FontWeight::MEDIUM).child(name))
                .child(div().text_color(pal.ink_muted).child(count))
        };
        let count = |count: usize| {
            if count == 0 {
                String::new()
            } else {
                count.to_string()
            }
        };
        h_flex()
            .flex_shrink_0()
            .w_full()
            .px(px(WORK_PAD - 8.))
            .border_b_1()
            .border_color(pal.ink_line)
            .font_family(ink::SANS)
            .text_size(px(12.))
            .child(tab(WorkTab::Work, "Work", count(steps), cx))
            .children(plan.map(|plan| tab(WorkTab::Plan, "Plan", count_words(&plan), cx)))
            .child(tab(WorkTab::Slate, "Slate", count(self.slate_count()), cx))
            .when(self.issues.repo.is_some(), |tabs| {
                tabs.child(tab(WorkTab::Issues, "Issues", self.issues.count(), cx))
            })
            .into_any_element()
    }

    /// The header's words over the plan: what it is for, and how far it
    /// has come.
    pub(crate) fn plan_header(&self, plan: &Plan) -> (String, String) {
        let headline = if plan.headline.is_empty() {
            "The plan".to_string()
        } else {
            plan.headline.clone()
        };
        let (done, all) = plan.count();
        let status = if !plan.started {
            if self.plan_card().is_some() {
                "Proposed, waiting for your go".to_string()
            } else {
                "Proposed, not started".to_string()
            }
        } else if plan.finished() {
            "All done".to_string()
        } else {
            format!("{done} of {all} done")
        };
        (headline, status)
    }

    /// Each step's work, as the numbers its cards carry: `(number, row,
    /// state)`, the latest last.
    fn step_chips(
        &self,
        plan: &Plan,
    ) -> std::collections::HashMap<u32, Vec<(usize, usize, MarkState)>> {
        let mut owner: std::collections::HashMap<&str, u32> = Default::default();
        for step in &plan.steps {
            for call in &step.calls {
                owner.insert(call, step.id);
            }
        }
        let mut chips: std::collections::HashMap<u32, Vec<(usize, usize, MarkState)>> =
            Default::default();
        // One shape for each turn, not one for each call.
        let mut span: Option<(usize, shape::Shape)> = None;
        for (index, turn) in self.turns.iter().enumerate() {
            let Turn::Tool { call, status, .. } = turn else {
                continue;
            };
            let Some(step) = owner.get(call.id.as_str()) else {
                continue;
            };
            if span.as_ref().is_none_or(|(end, _)| index >= *end) {
                let (start, end) = self.span_around(index);
                span = Some((end, self.shape_of(start, end)));
            }
            let Some(number) = span.as_ref().and_then(|(_, shape)| shape.number_at(index)) else {
                continue;
            };
            let state = match status {
                ToolStatus::Pending(_) => MarkState::Waiting,
                ToolStatus::Running => MarkState::Running,
                ToolStatus::Done(result) if crate::tools_ui::result_failed(result) => {
                    MarkState::Failed
                }
                ToolStatus::Done(_) => MarkState::Rest,
            };
            let row = chips.entry(*step).or_default();
            // Calls that share a card share its number.
            row.retain(|(known, _, _)| *known != number);
            row.push((number, index, state));
        }
        chips
    }

    /// The steps, each with its state, its work and what can be done to
    /// it, then a field for one more.
    pub(crate) fn render_plan(
        &self,
        plan: &Plan,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (done, all) = plan.count();
        let doing = plan.doing().map(|step| step.id);
        let mut chips = self.step_chips(plan);
        let bar = plan.started.then(|| {
            plan_bar(done, all, doing.is_some(), pal)
                .mx(px(WORK_PAD))
                .mt(px(16.))
        });
        let rows: Vec<AnyElement> = plan
            .steps
            .iter()
            .enumerate()
            .map(|(at, step)| {
                let chips = chips.remove(&step.id).unwrap_or_default();
                self.render_plan_step(plan, at, step, chips, pal, cx)
            })
            .collect();
        v_flex()
            .id("plan-body")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .font_family(ink::SANS)
            .children(bar)
            .child(v_flex().pt(px(8.)).children(rows))
            .children(self.plan_add.as_ref().map(|input| {
                h_flex()
                    .id("plan-add")
                    .test_support()
                    .mx(px(WORK_PAD))
                    .mt(px(10.))
                    .mb(px(18.))
                    .h(px(37.))
                    .px(px(12.))
                    .gap(px(8.))
                    .items_center()
                    .rounded(px(9.))
                    .border_1()
                    .border_dashed()
                    .border_color(pal.edge)
                    .drag_over::<Dragged>(move |field, _, _, _| field.border_color(pal.live))
                    .on_drop(cx.listener(|this, dragged: &Dragged, _, cx| {
                        this.drop_step(dragged.id, None, cx)
                    }))
                    .child(
                        Icon::new(IconName::Plus)
                            .size(px(14.))
                            .text_color(pal.ink_muted),
                    )
                    .child(
                        Input::new(input)
                            .small()
                            .appearance(false)
                            .w_full()
                            .text_size(px(12.5)),
                    )
            }))
            .into_any_element()
    }

    fn render_plan_step(
        &self,
        plan: &Plan,
        at: usize,
        step: &PlanStep,
        chips: Vec<(usize, usize, MarkState)>,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = step.id;
        let doing = step.state == StepState::Doing && !step.crossed && plan.started;
        let done = step.state == StepState::Done && !step.crossed;
        let blocked = step.state == StepState::Blocked && !step.crossed;
        let ring = |color| {
            div()
                .size(px(18.))
                .m(px(1.))
                .flex_shrink_0()
                .rounded_full()
                .border(px(1.5))
                .border_color(color)
                .flex()
                .items_center()
                .justify_center()
        };
        let icon = if step.crossed {
            ring(pal.ink_ring)
                .child(div().w(px(8.)).h(px(1.5)).bg(pal.ink_muted))
                .into_any_element()
        } else if done {
            div()
                .size(px(20.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(IconName::Check)
                        .size(px(14.))
                        .text_color(pal.pass),
                )
                .into_any_element()
        } else if blocked {
            ring(pal.wait)
                .text_size(px(10.))
                .text_color(pal.wait)
                .child("!")
                .into_any_element()
        } else if doing {
            ring(pal.live)
                .child(div().size(px(8.)).rounded_full().bg(pal.live))
                .into_any_element()
        } else if plan.started {
            ring(pal.ink_ring).into_any_element()
        } else {
            mark(at + 1, MarkState::Rest, true, pal).into_any_element()
        };
        let quiet = done || step.crossed;
        let color = if quiet { pal.ink_muted } else { pal.ink_text };
        let input = self
            .plan_reword
            .as_ref()
            .filter(|(editing, _)| *editing == id)
            .map(|(_, input)| input.clone());
        let editing = input.is_some();
        let words = match input {
            Some(input) => div()
                .on_action(
                    cx.listener(|this, _: &gpui_kit::component::input::Escape, _, cx| {
                        this.drop_reword(cx);
                    }),
                )
                .child(crate::settings_edit::well(&input, cx).bg(pal.well))
                .into_any_element(),
            None => div()
                .text_size(px(12.5))
                .line_height(gpui_kit::relative(1.55))
                .text_color(color)
                .when(step.crossed, |words| words.line_through())
                .child(step_words(
                    &step.text,
                    if quiet { color } else { pal.ink_em },
                ))
                .into_any_element(),
        };
        let group = SharedString::from(format!("plan-step-{id}"));
        let action = |name: &str, words: &'static str| {
            div()
                .id(SharedString::from(format!("plan-{name}-{id}")))
                .test_support()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|link| link.text_color(pal.ink_text))
                .child(words)
        };
        // What is done is done: only what lies ahead can change.
        let actions = (!done && !editing).then(|| {
            h_flex()
                .flex_shrink_0()
                .gap(px(12.))
                .items_center()
                .text_size(px(11.))
                .text_color(pal.ink_muted)
                .opacity(0.)
                .group_hover(group.clone(), |actions| actions.opacity(1.))
                .child(
                    Icon::new(IconName::GripVertical)
                        .size(px(12.))
                        .text_color(pal.ink_muted),
                )
                .when(!step.crossed, |row| {
                    row.child(action("edit", "Edit").on_click(
                        cx.listener(move |this, _, window, cx| this.start_reword(id, window, cx)),
                    ))
                })
                .child(
                    action(
                        "cross",
                        if step.crossed {
                            "Put back"
                        } else {
                            "Cross out"
                        },
                    )
                    .on_click(cx.listener({
                        let out = !step.crossed;
                        move |this, _, _, cx| this.edit_plan(PlanEdit::Cross { id, out }, cx)
                    })),
                )
        });
        let yours = if step.crossed {
            Some("you: not now")
        } else {
            step.yours.then_some("added by you")
        };
        let more = chips.len().saturating_sub(CHIPS);
        let chips: Vec<AnyElement> = chips
            .into_iter()
            .skip(more)
            .map(|(number, index, state)| {
                let chip = mark(number, state, true, pal)
                    .id(SharedString::from(format!(
                        "plan-work-{id}-{number}-{index}"
                    )))
                    .test_support()
                    .cursor_pointer()
                    .hover(|chip| chip.opacity(0.75))
                    .tooltip(|window, cx| Tooltip::new("Show this step's work").build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.reveal_card(index, number, cx);
                    }));
                if state.pulses() {
                    pulsing(
                        chip,
                        SharedString::from(format!("plan-blink-{index}")),
                        1100,
                    )
                } else {
                    chip.into_any_element()
                }
            })
            .collect();
        let lit = matches!(self.flash, Some((Flash::Step(lit), _)) if lit == id);
        let lifted = pal.ink_text.opacity(0.03);
        let row = h_flex()
            .id(group.clone())
            .test_support()
            .group(group)
            .w_full()
            .min_w_0()
            .items_start()
            .gap(px(12.))
            .px(px(WORK_PAD))
            .py(px(12.))
            .when(doing, |row| row.bg(lifted))
            .when(lit, |row| row.bg(pal.live.opacity(0.08)))
            .hover(|row| row.bg(lifted))
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(words)
                    .children(step.note.as_ref().map(|note| {
                        div()
                            .pt(px(3.))
                            .text_size(px(11.5))
                            .text_color(pal.ink_muted)
                            .child(note.clone())
                    })),
            )
            .children(actions)
            .children(yours.filter(|_| !editing).map(|words| {
                div()
                    .flex_shrink_0()
                    .text_size(px(11.))
                    .text_color(pal.ink_muted)
                    .child(words)
            }))
            .when(!chips.is_empty(), |row| {
                row.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap(px(4.))
                        .items_center()
                        .when(more > 0, |row| {
                            row.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(pal.ink_faint)
                                    .child(format!("+{more}")),
                            )
                        })
                        .children(chips),
                )
            });
        if done || editing {
            return row.into_any_element();
        }
        row.on_drag(
            Dragged {
                id,
                text: step.text.replace('`', "").into(),
            },
            |dragged, _, _, cx| cx.new(|_| Ghost(dragged.text.clone())),
        )
        .drag_over::<Dragged>(move |row, _, _, _| row.bg(pal.live.opacity(0.12)))
        .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| {
            this.drop_step(dragged.id, Some(id), cx)
        }))
        .into_any_element()
    }

    /// What becomes of an edit, and the go when no card is up to give it.
    pub(crate) fn render_plan_foot(
        &self,
        plan: &Plan,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let waiting = self.plan_card().is_some();
        let words = if !plan.started && waiting {
            "The plan stays editable while it runs"
        } else if self.streaming {
            "Your edits reach Gertie at its next step"
        } else {
            "Your edits reach Gertie with your next message"
        };
        // A plan laid over the words covers its card.
        let go = !plan.started && (!waiting || self.work_over_words);
        h_flex()
            .id("plan-foot")
            .test_support()
            .flex_shrink_0()
            .w_full()
            .min_h(px(44.))
            .px(px(WORK_PAD))
            .py(px(8.))
            .gap(px(14.))
            .items_center()
            .border_t_1()
            .border_color(pal.ink_line)
            .font_family(ink::SANS)
            .text_size(px(11.5))
            .text_color(pal.ink_muted)
            .child(div().flex_1().min_w_0().child(words))
            .when(go, |foot| {
                foot.child(
                    ink_quiet_button(Button::new("plan-start"), true, cx)
                        .label("Start the plan")
                        .on_click(cx.listener(|this, _, _, cx| this.start_plan(cx))),
                )
            })
            .into_any_element()
    }

    /// The card that asks for a go. With the plan beside it, it only
    /// asks; else it lists the steps, so none is started unseen.
    pub(crate) fn render_plan_card(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let Some(plan) = self.plan.get() else {
            return div().into_any_element();
        };
        let beside = self.plan_showing();
        let steps = plan.count().1;
        let steps = if steps == 1 {
            "1 step".to_string()
        } else {
            format!("{steps} steps")
        };
        let list = (!beside).then(|| {
            v_flex()
                .id("plan-card-steps")
                .test_support()
                .mt(px(9.))
                .gap(px(6.))
                .max_h(px(300.))
                .overflow_y_scroll()
                .children(plan.steps.iter().enumerate().map(|(at, step)| {
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap(px(9.))
                        .text_size(px(12.5))
                        .child(
                            div()
                                .w(px(16.))
                                .flex_shrink_0()
                                .text_color(pal.faint)
                                .child(format!("{}", at + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(if step.crossed {
                                    pal.text_muted
                                } else {
                                    pal.text
                                })
                                .when(step.crossed, |words| words.line_through())
                                .child(step.text.replace('`', "")),
                        )
                }))
        });
        let hint = div()
            .pt(px(4.))
            .text_size(px(12.))
            .text_color(pal.text_muted);
        let body = v_flex()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(pal.text)
                    .child("Start this plan?"),
            )
            .child(
                div()
                    .pt(px(4.))
                    .text_size(px(12.))
                    .text_color(pal.wait)
                    .child(format!("{steps}. Nothing has changed yet.")),
            )
            .map(|body| {
                if beside {
                    body.child(hint.child(
                        "Change, cross out or reorder steps on the right first, if you like.",
                    ))
                } else {
                    body.children(list).child(
                        hint.id("plan-card-open")
                            .test_support()
                            .cursor_pointer()
                            .hover(|link| link.text_color(pal.text))
                            .on_click(cx.listener(|this, _, _, cx| this.show_plan(None, cx)))
                            .child("Open the plan to change, cross out or reorder steps"),
                    )
                }
            })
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
                        .label("Start the plan")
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
                        .label("Not yet")
                        .tooltip("Nothing starts. The plan stays on the work side.")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide_tool(index, PermissionDecision::Deny { feedback: None }, cx)
                        })),
                    )
                    .when(self.answerable() == Some(index), |row| {
                        row.child(
                            div()
                                .text_size(px(11.))
                                .text_color(pal.faint)
                                .child("Enter starts it, Esc leaves it for later"),
                        )
                    }),
            )
            .children(self.approval_replies.get(&index).map(|reply| {
                h_flex()
                    .w_full()
                    .pt(px(9.))
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(crate::settings_edit::well(reply, cx)),
                    )
                    .child(
                        quiet_button(
                            Button::new(SharedString::from(format!("reply-{index}"))),
                            false,
                            cx,
                        )
                        .label("Reply")
                        .tooltip("Gertie changes the plan and asks again")
                        .on_click(cx.listener(move |this, _, _, cx| this.reply_tool(index, cx))),
                    )
            }));
        super::approval::asking_card(format!("approval-dot-{index}"), None, pal.card, pal)
            .max_w(px(640.))
            .child(body)
            .into_any_element()
    }

    /// The link from a step of the work back to the plan.
    pub(crate) fn plan_link(
        &self,
        index: usize,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(Turn::Tool { call, .. }) = self.turns.get(index) else {
            return None;
        };
        let (at, step) = self.plan.step_of(&call.id)?;
        Some(
            div()
                .id(SharedString::from(format!("plan-link-{index}")))
                .test_support()
                .flex_shrink_0()
                .pt(px(2.))
                .cursor_pointer()
                .font_family(ink::SANS)
                .text_size(px(11.))
                .text_color(pal.ink_faint)
                .hover(|link| link.text_color(pal.ink_text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.show_plan(Some(step), cx);
                }))
                .child(format!("plan step {}", at + 1))
                .into_any_element(),
        )
    }
}

/// "You edited the plan", where the edit reached the turn.
pub(crate) fn edit_row(words: &str, cx: &App) -> AnyElement {
    let pal = ink::palette(cx);
    v_flex()
        .w_full()
        .py_1()
        .items_end()
        .gap(px(3.))
        .font_family(ink::SANS)
        .text_size(px(12.))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text)
                .child("You edited the plan"),
        )
        .child(
            div()
                .max_w(px(super::transcript::BUBBLE_WIDTH))
                .text_color(pal.text_muted)
                .child(words.replace('`', "")),
        )
        .into_any_element()
}
