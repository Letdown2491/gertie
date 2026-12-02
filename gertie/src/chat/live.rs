//! The work side while a turn runs (#101): a now line pinned in the
//! header, and below it the turn's steps in order, oldest first, in a
//! list that only grows. Every step gets its line the moment it shows
//! (as it is written, #97) and keeps it; only the line's ending
//! changes. Consecutive looking (reads, searches) folds into one line
//! that grows. Nothing jumps between kinds of element or places, so a
//! step that finishes in milliseconds still leaves something to read.

use super::panes::WorkView;
use super::shape::Kind;
use super::turn::Writing;
use super::*;
use crate::ink::{self, Palette};

/// How a line ends: the only part of it that changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// Being written by the model (#97).
    Writing,
    /// Written, waiting its turn to run.
    Next,
    Running,
    /// Waiting on the human: its card sits above the list.
    Waiting,
    Done(String),
    Failed(String),
}

/// One line of the running turn's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveLine {
    /// A stable id for the element: the first call's row, or the
    /// writing call's place for one not yet started.
    pub key: String,
    /// The step's number, the same as its card and its mark.
    pub number: Option<usize>,
    /// The call's row in the transcript, for opening its card.
    pub index: Option<usize>,
    pub label: String,
    pub ending: Ending,
}

impl LiveLine {
    /// The line as words, for tests and tooltips.
    pub fn text(&self) -> String {
        let number = self
            .number
            .map(|number| format!("{number}. "))
            .unwrap_or_default();
        let ending = match &self.ending {
            Ending::Writing => " (being written)".to_string(),
            Ending::Next => " (next)".to_string(),
            Ending::Running => " (running)".to_string(),
            Ending::Waiting => " (waiting on you)".to_string(),
            Ending::Done(summary) if summary.is_empty() => String::new(),
            Ending::Done(summary) => format!(": {summary}"),
            Ending::Failed(summary) => format!(": failed, {summary}"),
        };
        format!("{number}{}{ending}", self.label)
    }
}

/// Folded looking: the calls of one run of reads and searches.
#[derive(Default)]
struct Looking {
    key: String,
    labels: Vec<String>,
    /// The files read, by path, for the folded "Read N files" line.
    files: Vec<String>,
    reads: usize,
    live: bool,
    failed: usize,
}

impl Looking {
    fn line(self) -> LiveLine {
        let count = self.labels.len();
        let label = if self.reads == count && count > 1 {
            format!("Read {count} files: {}", shortened(&self.files))
        } else if self.reads == count && count == 1 {
            format!("Read {}", self.files[0])
        } else {
            shortened(&self.labels)
        };
        let ending = if self.live {
            Ending::Running
        } else if self.failed > 0 {
            Ending::Failed(format!("{} of {count}", self.failed))
        } else {
            Ending::Done(String::new())
        };
        LiveLine {
            key: self.key,
            number: None,
            index: None,
            label,
            ending,
        }
    }
}

/// The first few, then how many more.
fn shortened(items: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = items
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > SHOWN {
        text.push_str(&format!(" and {} more", items.len() - SHOWN));
    }
    text
}

impl ChatView {
    /// The running turn's lines, oldest first (#101).
    pub(crate) fn live_lines(&self, view: &WorkView) -> Vec<LiveLine> {
        let mut lines: Vec<LiveLine> = Vec::new();
        let mut looking: Option<Looking> = None;
        for item in &view.shape.items {
            let Some(Turn::Tool { call, status, .. }) = self.turns.get(item.index) else {
                continue;
            };
            // Asks and memory live in the words; bookkeeping nowhere.
            let pending = matches!(status, ToolStatus::Pending(_));
            if matches!(item.kind, Kind::Ask | Kind::Memory)
                || (item.kind == Kind::Quiet && !pending)
            {
                continue;
            }
            let running = matches!(status, ToolStatus::Running);
            if item.kind == Kind::Explore && !pending {
                let group = looking.get_or_insert_with(|| Looking {
                    key: format!("look-{}", item.index),
                    ..Looking::default()
                });
                group
                    .labels
                    .push(step_label(&call.name, &call.arguments, running));
                if call.name == "read_file" {
                    group.reads += 1;
                    group.files.push(
                        super::shape::path_of(&call.arguments)
                            .map(|path| gertie_core::strip_invisible(&path))
                            .unwrap_or_else(|| "a file".into()),
                    );
                }
                group.live |= running;
                if let ToolStatus::Done(result) = status
                    && crate::tools_ui::result_failed(result)
                {
                    group.failed += 1;
                }
                continue;
            }
            if let Some(group) = looking.take() {
                lines.push(group.line());
            }
            let ending = match status {
                ToolStatus::Pending(_) => Ending::Waiting,
                ToolStatus::Running => Ending::Running,
                ToolStatus::Done(result) if crate::tools_ui::result_failed(result) => {
                    Ending::Failed(crate::tools_ui::result_summary(&call.name, result))
                }
                // An edit says how much it changed, the same counts its
                // card's diff has.
                ToolStatus::Done(_) if item.kind == Kind::Edit => Ending::Done(
                    self.patch_for(item.index, call)
                        .map(|patch| format!("+{} −{}", patch.adds, patch.removes))
                        .unwrap_or_default(),
                ),
                ToolStatus::Done(result) => {
                    Ending::Done(crate::tools_ui::result_summary(&call.name, result))
                }
            };
            lines.push(LiveLine {
                key: format!("step-{}", item.index),
                number: item.number,
                index: Some(item.index),
                label: step_label(
                    &call.name,
                    &call.arguments,
                    !matches!(status, ToolStatus::Done(_)),
                ),
                ending,
            });
        }
        // Calls still being written go last, where they'll land: a read
        // joins the looking line it will fold into, so the line grows
        // rather than appearing twice.
        for (call, number) in self.writing_numbers(view) {
            if number.is_none() && self.writing_kind(&call) == Kind::Explore {
                let group = looking.get_or_insert_with(|| Looking {
                    key: format!("look-writing-{}", call.index),
                    ..Looking::default()
                });
                group.labels.push(writing_doing(&call));
                if call.name == "read_file" {
                    group.reads += 1;
                    group.files.push(
                        call.path
                            .as_deref()
                            .map(gertie_core::strip_invisible)
                            .unwrap_or_else(|| "a file".into()),
                    );
                }
                group.live = true;
                continue;
            }
            if let Some(group) = looking.take() {
                lines.push(group.line());
            }
            lines.push(LiveLine {
                key: format!("writing-{}", call.index),
                number,
                index: None,
                label: writing_doing(&call),
                ending: if call.written {
                    Ending::Next
                } else {
                    Ending::Writing
                },
            });
        }
        if let Some(group) = looking.take() {
            lines.push(group.line());
        }
        lines
    }

    fn writing_kind(&self, call: &Writing) -> Kind {
        self.kind_of_call(&ToolCall {
            id: String::new(),
            name: call.name.clone(),
            arguments: call.arguments(),
        })
    }

    /// The running list as words (#101), and the now line's.
    pub fn live_for_test(&self) -> (Vec<String>, String) {
        match self.work_view().filter(|view| view.running) {
            Some(view) => (
                self.live_lines(&view).iter().map(LiveLine::text).collect(),
                self.now_text(&view),
            ),
            None => (Vec::new(), String::new()),
        }
    }

    /// The work side's list as words, running or done (#101).
    pub fn work_lines_for_test(&self) -> Vec<String> {
        self.work_view()
            .map(|view| self.live_lines(&view).iter().map(LiveLine::text).collect())
            .unwrap_or_default()
    }

    /// The now line's words: the one thing happening, by precedence.
    pub(crate) fn now_text(&self, view: &WorkView) -> String {
        let span = &self.turns[view.start..view.end];
        let label = |call: &ToolCall, live: bool| step_label(&call.name, &call.arguments, live);
        if let Some(call) = span.iter().rev().find_map(|turn| match turn {
            Turn::Tool {
                call,
                status: ToolStatus::Pending(_),
                ..
            } => Some(call),
            _ => None,
        }) {
            return format!("Waiting on you: {}", label(call, true));
        }
        if let Some(call) = span.iter().rev().find_map(|turn| match turn {
            Turn::Tool {
                call,
                status: ToolStatus::Running,
                ..
            } => Some(call),
            _ => None,
        }) {
            let since = self
                .tool_starts
                .get(&call.id)
                .map(|at| format!(", {}", clock(at.elapsed())))
                .unwrap_or_default();
            return format!("{}{since}", label(call, true));
        }
        if let Some(call) = self.writing.iter().rev().find(|call| !call.written) {
            return call.label();
        }
        if self.streaming_assistant.is_some() {
            return "Writing its reply".into();
        }
        "Thinking about the next step".into()
    }

    /// The now line, in the header's chip row while the turn runs.
    pub(crate) fn render_now_line(&self, view: &WorkView, pal: Palette) -> AnyElement {
        h_flex()
            .id("work-now")
            .test_support()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .child(super::panes::pulsing(
                div().size(px(8.)).rounded_full().bg(pal.vermilion),
                SharedString::from("work-now-dot"),
                1400,
            ))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(ink::SANS)
                    .text_size(px(13.))
                    .text_color(pal.ink_text)
                    .child(self.now_text(view)),
            )
            .into_any_element()
    }

    /// The list, and a card under any line the user opened.
    pub(crate) fn render_live_lines(
        &mut self,
        view: &WorkView,
        mut waiting: std::collections::HashMap<usize, AnyElement>,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let lines = self.live_lines(view);
        // While the turn runs, follow the bottom as lines are added,
        // unless the user has scrolled up to read.
        if view.running {
            let at_bottom = {
                let offset = self.work_scroll.offset().y;
                let max = self.work_scroll.max_offset().y;
                offset <= -max + px(24.)
            };
            if lines.len() != self.live_seen && at_bottom {
                self.work_scroll.scroll_to_bottom();
            }
        }
        self.live_seen = lines.len();
        // A mark in the words asked for this step: open its line's card
        // and bring it into view.
        let wanted = self.pending_card_scroll.take().and_then(|number| {
            let index = lines
                .iter()
                .find(|line| line.number == Some(number))
                .and_then(|line| line.index)?;
            self.live_open.insert(index);
            Some(index)
        });
        let mut elements = Vec::new();
        let mut scroll_to = None;
        for line in lines {
            if line.index.is_some() && line.index == wanted {
                scroll_to = Some(elements.len());
            }
            elements.push(self.render_live_line(&line, pal, cx));
            let Some(index) = line.index else {
                continue;
            };
            // A card waiting on the human stands in its place, whole.
            if let Some(card) = waiting.remove(&index) {
                elements.push(card);
            } else if self.live_open.contains(&index) {
                let card = self.live_card(view, index, pal, cx);
                let flashing = line
                    .number
                    .is_some_and(|number| self.card_flashing(view.start, number));
                elements.push(if flashing {
                    div()
                        .flex_shrink_0()
                        .rounded(px(17.))
                        .border_2()
                        .border_color(pal.vermilion)
                        .child(card)
                        .into_any_element()
                } else {
                    card
                });
            }
        }
        if let Some(position) = scroll_to {
            self.work_scroll.scroll_to_item(position);
        }
        elements
    }

    fn render_live_line(&self, line: &LiveLine, pal: Palette, cx: &Context<Self>) -> AnyElement {
        let live = matches!(
            line.ending,
            Ending::Writing | Ending::Running | Ending::Waiting
        );
        let (ending, color) = match &line.ending {
            Ending::Writing => ("writing…".to_string(), pal.ink_muted),
            Ending::Next => ("next".to_string(), pal.ink_muted),
            Ending::Running => ("…".to_string(), pal.ink_muted),
            Ending::Waiting => ("waiting on you".to_string(), pal.vermilion),
            Ending::Done(summary) if summary.is_empty() => ("✓".to_string(), pal.ink_muted),
            Ending::Done(summary) => (format!("✓ {summary}"), pal.ink_muted),
            Ending::Failed(summary) => (format!("✗ {summary}"), pal.vermilion),
        };
        let mut row = h_flex()
            .id(SharedString::from(format!("live-{}", line.key)))
            .test_support()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_3()
            .items_center()
            .py(px(3.))
            .child(match line.number {
                Some(number) if live => super::panes::pulsing(
                    super::panes::mark(number, true, true, pal),
                    SharedString::from(format!("live-blink-{}", line.key)),
                    1100,
                ),
                Some(number) => super::panes::mark(number, false, true, pal).into_any_element(),
                // Looking has no number: a small dot keeps the column.
                None => div()
                    .w(px(20.))
                    .flex()
                    .justify_center()
                    .child(div().size(px(5.)).rounded_full().bg(pal.ink_muted))
                    .into_any_element(),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(ink::SANS)
                    .text_size(px(13.))
                    .text_color(pal.ink_text)
                    .child(line.label.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(px(220.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(ink::SANS)
                    .text_size(px(12.))
                    .text_color(color)
                    .child(ending),
            );
        if let (Some(index), Some(_)) = (line.index, line.number) {
            row = row
                .cursor_pointer()
                .hover(|style| style.opacity(0.8))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.live_open.remove(&index) {
                        this.live_open.insert(index);
                    }
                    cx.notify();
                }));
        }
        row.into_any_element()
    }

    /// A step's full card, opened from its line.
    fn live_card(
        &self,
        view: &WorkView,
        index: usize,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(item) = view.shape.items.iter().find(|item| item.index == index) else {
            return div().into_any_element();
        };
        let Some(number) = item.number else {
            return div().into_any_element();
        };
        let Some(Turn::Tool { call, status, .. }) = self.turns.get(index) else {
            return div().into_any_element();
        };
        match item.kind {
            Kind::Edit => {
                let group: Vec<usize> = view
                    .shape
                    .group(number)
                    .iter()
                    .map(|item| item.index)
                    .collect();
                self.render_edit_card(&group, number, true, pal, cx)
            }
            Kind::Check | Kind::Run => {
                self.render_run_card(index, number, item.kind, call, status, pal, cx)
            }
            _ => self.render_step_card(index, number, call, status, pal, cx),
        }
    }
}

/// What a call being written will do, before it has run.
fn writing_doing(call: &Writing) -> String {
    match &call.path {
        Some(_) => step_label(&call.name, &call.arguments(), true),
        None => format!("A call to {}", call.name),
    }
}

/// A step in words: present tense until it's done. The line's ending
/// shows the state, so no trailing ellipsis.
fn step_label(name: &str, arguments: &str, live: bool) -> String {
    crate::tools_ui::action_label(name, arguments, live)
        .replace('`', "")
        .trim_end_matches('…')
        .to_string()
}
