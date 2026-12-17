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

/// One turn in the session's log (#98): its question, the checkpoint,
/// and its steps.
pub(crate) struct LogTurn {
    /// The question's row in the transcript.
    pub question: usize,
    /// The question's first line.
    pub text: String,
    /// A saved question, so a place the workspace can return to.
    pub checkpoint: bool,
    pub view: WorkView,
    pub lines: Vec<LiveLine>,
}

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
    /// The line as words, for tests: its number, then [`Self::words`].
    pub fn text(&self) -> String {
        let number = self
            .number
            .map(|number| format!("{number}. "))
            .unwrap_or_default();
        format!("{number}{}", self.words())
    }

    /// What the step was and how it ended, as its footnote's tip says.
    pub fn words(&self) -> String {
        let ending = match &self.ending {
            Ending::Writing => " (being written)".to_string(),
            Ending::Next => " (next)".to_string(),
            Ending::Running => " (running)".to_string(),
            Ending::Waiting => " (waiting on you)".to_string(),
            Ending::Done(summary) if summary.is_empty() => String::new(),
            Ending::Done(summary) => format!(": {summary}"),
            Ending::Failed(summary) => format!(": failed, {summary}"),
        };
        format!("{}{ending}", self.label)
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

/// What a run of steps between two paragraphs did, in counts: the line
/// the words carry while the work side is folded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StepCounts {
    pub read: usize,
    pub searched: usize,
    pub changed: usize,
    /// Edits that did not land: they changed nothing, but were tried.
    pub missed: usize,
    pub commands: usize,
    pub agents: usize,
    pub failed: usize,
}

impl StepCounts {
    /// The parts in order, the failures last and marked as such.
    pub fn parts(&self) -> Vec<(String, bool)> {
        let count = |count: usize, verb: &str, one: &str, many: &str| {
            (count > 0).then(|| {
                let noun = if count == 1 { one } else { many };
                (format!("{verb} {count} {noun}"), false)
            })
        };
        let mut parts: Vec<(String, bool)> = [
            count(self.read, "read", "file", "files"),
            count(self.searched, "looked", "time", "times"),
            count(self.changed, "changed", "file", "files"),
            count(self.missed, "tried", "edit", "edits"),
            count(self.commands, "ran", "command", "commands"),
            count(self.agents, "sent", "agent", "agents"),
            (self.failed > 0).then(|| (format!("{} failed", self.failed), true)),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some((first, _)) = parts.first_mut() {
            *first = format!("{}{}", first[..1].to_uppercase(), &first[1..]);
        }
        parts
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
    /// A finished call's summary, worked out once: its result never
    /// changes, and the log redraws with every streamed word.
    fn done_summary(&self, index: usize, kind: Kind, name: &str, result: &str) -> String {
        if let Some(summary) = self.done_summaries.borrow().get(&index) {
            return summary.clone();
        }
        let summary = if name == "bash" {
            command_ending(kind, result)
        } else {
            crate::tools_ui::result_summary(name, result)
        };
        self.done_summaries
            .borrow_mut()
            .insert(index, summary.clone());
        summary
    }

    /// [`step_label`] for the call on row `index`, worked out once per
    /// state: a command's words come from parsing it.
    fn step_label_at(&self, index: usize, call: &ToolCall, live: bool, waiting: bool) -> String {
        let key = (index, live, waiting);
        if let Some(label) = self.step_labels.borrow().get(&key) {
            return label.clone();
        }
        let label = step_label(&call.name, &call.arguments, live, waiting);
        self.step_labels.borrow_mut().insert(key, label.clone());
        label
    }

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
                    .push(self.step_label_at(item.index, call, running, false));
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
                    Ending::Failed(self.done_summary(item.index, item.kind, &call.name, result))
                }
                // An edit says how much it changed, the same counts its
                // card's diff has.
                ToolStatus::Done(_) if item.kind == Kind::Edit => Ending::Done(
                    self.patch_for(item.index, call)
                        .map(|patch| format!("+{} −{}", patch.adds, patch.removes))
                        .unwrap_or_default(),
                ),
                ToolStatus::Done(result) => {
                    Ending::Done(self.done_summary(item.index, item.kind, &call.name, result))
                }
            };
            lines.push(LiveLine {
                key: format!("step-{}", item.index),
                number: item.number,
                index: Some(item.index),
                label: self.step_label_at(
                    item.index,
                    call,
                    !matches!(status, ToolStatus::Done(_)),
                    pending,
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
                        call.path()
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

    /// The work side's list for the latest turn as words, running or
    /// done (#101).
    pub fn work_lines_for_test(&self) -> Vec<String> {
        self.work_view()
            .map(|view| self.live_lines(&view).iter().map(LiveLine::text).collect())
            .unwrap_or_default()
    }

    /// The log's questions, by their rows (#98).
    pub fn log_questions_for_test(&self) -> Vec<usize> {
        self.work_view()
            .map(|view| {
                self.session_log(&view)
                    .iter()
                    .map(|turn| turn.question)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The session's log as words (#98): "§ question" for a separator,
    /// then its turn's lines.
    pub fn session_log_for_test(&self) -> Vec<String> {
        let Some(view) = self.work_view() else {
            return Vec::new();
        };
        self.session_log(&view)
            .iter()
            .flat_map(|turn| {
                std::iter::once(format!("§ {}", turn.text))
                    .chain(turn.lines.iter().map(LiveLine::text))
            })
            .collect()
    }

    /// The now line's words: the one thing happening, by precedence.
    pub(crate) fn now_text(&self, view: &WorkView) -> String {
        let span = &self.turns[view.start..view.end];
        let label =
            |call: &ToolCall, live: bool| step_label(&call.name, &call.arguments, live, false);
        if let Some(call) = span.iter().rev().find_map(|turn| match turn {
            Turn::Tool {
                call,
                status: ToolStatus::Pending(_),
                ..
            } => Some(call),
            _ => None,
        }) {
            // An approval names the command itself, never words about it.
            return format!(
                "Waiting on you: {}",
                step_label(&call.name, &call.arguments, true, true)
            );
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
                div()
                    .size(px(8.))
                    .rounded_full()
                    .bg(if self.waiting_on_human() {
                        pal.wait
                    } else {
                        pal.live
                    }),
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

    /// The session's turns as the log shows them (#98): each question
    /// a checkpoint, its turn's steps under it, oldest first. The live
    /// turn is `live`'s span, the only one with calls being written.
    pub(crate) fn session_log(&self, live: &WorkView) -> Vec<LogTurn> {
        let questions: Vec<usize> = self
            .turns
            .iter()
            .enumerate()
            .filter_map(|(index, turn)| {
                matches!(
                    turn,
                    Turn::Message {
                        role: Role::User,
                        ..
                    }
                )
                .then_some(index)
            })
            .collect();
        questions
            .iter()
            .enumerate()
            .map(|(at, &question)| {
                let start = question + 1;
                let end = questions.get(at + 1).copied().unwrap_or(self.turns.len());
                let running = live.running && live.start == start;
                let view = WorkView {
                    start,
                    end,
                    shape: if running {
                        live.shape.clone()
                    } else {
                        self.shape_of(start, end)
                    },
                    running,
                };
                let (text, checkpoint) = match &self.turns[question] {
                    Turn::Message { text, db_id, .. } => (
                        text.lines().next().unwrap_or_default().to_string(),
                        db_id.is_some(),
                    ),
                    _ => (String::new(), false),
                };
                LogTurn {
                    question,
                    text,
                    checkpoint,
                    lines: self.live_lines(&view),
                    view,
                }
            })
            .collect()
    }

    /// A checkpoint dot was clicked (#98): the log opens and scrolls to
    /// its separator. Returning is the separator's own button.
    pub fn find_checkpoint(&mut self, question: usize, cx: &mut Context<Self>) {
        self.scroll_to_checkpoint = Some(question);
        self.open_work();
        cx.notify();
    }

    /// Keeps the log at its bottom while the user is there: as lines
    /// arrive, when the turn's summary and actions join, and when the
    /// column itself changes height (the header growing back as the
    /// conversation returns to its end moves the bottom a frame after
    /// any one-off scroll, which left the last lines below the fold).
    /// Scrolling up lets go; scrolling back to the bottom holds again.
    fn follow_work_bottom(&mut self) {
        // Last frame's layout: the offset and how far it could go.
        let offset = self.work_scroll.offset().y;
        let max = self.work_scroll.max_offset().y;
        let (last_offset, last_max) = self.work_last;
        // Only the user moves the offset while the extent stays put;
        // a layout change moves both, and must not let go.
        if max == last_max && offset != last_offset {
            self.work_stuck = offset <= -max + px(2.);
        }
        if self.work_stuck {
            self.work_scroll.scroll_to_bottom();
        }
        self.work_last = (offset, max);
    }

    /// The whole log: a separator per question, the lines under it, a
    /// card waiting on the human in its own line's place, and an opened
    /// card under its line.
    pub(crate) fn render_session_log(
        &mut self,
        live: &WorkView,
        mut waiting: std::collections::HashMap<usize, AnyElement>,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let log = self.session_log(live);
        self.follow_work_bottom();
        // A mark in the words asked for a step: open its card.
        let wanted_call = self.scroll_to_call.take();
        if let Some(call) = wanted_call {
            self.live_open.insert(call);
        }
        let wanted_question = self.scroll_to_checkpoint.take();
        let latest = log.last().map(|turn| turn.question);
        let mut elements = Vec::new();
        let mut scroll_to = None;
        for turn in log {
            if Some(turn.question) == wanted_question {
                scroll_to = Some(elements.len());
            }
            elements.push(self.render_separator(&turn, Some(turn.question) == latest, pal, cx));
            for line in &turn.lines {
                if line.index.is_some() && line.index == wanted_call {
                    scroll_to = Some(elements.len());
                }
                elements.push(self.render_live_line(line, pal, cx));
                let Some(index) = line.index else {
                    continue;
                };
                // A card waiting on the human stands in its place, whole.
                if let Some(card) = waiting.remove(&index) {
                    elements.push(card);
                } else if self.live_open.contains(&index) {
                    let card = self.live_card(&turn.view, index, pal, cx);
                    let flashing = line
                        .number
                        .is_some_and(|number| self.card_flashing(turn.view.start, number));
                    elements.push(if flashing {
                        div()
                            .flex_shrink_0()
                            .rounded(px(17.))
                            .border_2()
                            .border_color(pal.live)
                            .child(card)
                            .into_any_element()
                    } else {
                        card
                    });
                }
            }
        }
        if let Some(position) = scroll_to {
            self.work_stuck = false;
            self.work_scroll.scroll_to_item(position);
        }
        elements
    }

    /// The run of steps that starts at `index`: its rows up to the next
    /// words. `None` when the row is not the first of one. Bookkeeping
    /// calls and empty replies neither start nor end a run.
    fn step_run(&self, index: usize) -> Option<std::ops::Range<usize>> {
        // Some(true): a step. Some(false): the run ends. None: neither.
        let step = |turn: &Turn| match turn {
            Turn::Tool { call, .. } => match self.kind_of_call(call) {
                Kind::Quiet => None,
                kind => Some(!matches!(kind, Kind::Ask | Kind::Memory)),
            },
            Turn::Message {
                role: Role::Assistant,
                text,
                ..
            } if text.trim().is_empty() => None,
            _ => Some(false),
        };
        if step(self.turns.get(index)?) != Some(true)
            || self.turns[..index].iter().rev().find_map(step) == Some(true)
        {
            return None;
        }
        let end = self.turns[index..]
            .iter()
            .position(|turn| step(turn) == Some(false))
            .map_or(self.turns.len(), |length| index + length);
        Some(index..end)
    }

    /// What the finished steps of a run did. Memoized until another one
    /// finishes: a long run's arguments are not parsed on every frame.
    fn step_counts(&self, run: std::ops::Range<usize>) -> StepCounts {
        let finished = self.turns[run.clone()]
            .iter()
            .filter(|turn| {
                matches!(
                    turn,
                    Turn::Tool {
                        status: ToolStatus::Done(_),
                        ..
                    }
                )
            })
            .count();
        let key = (run.end, finished);
        if let Some((at, counts)) = self.step_counts.borrow().get(&run.start)
            && *at == key
        {
            return counts.clone();
        }
        let mut counts = StepCounts::default();
        let mut read = std::collections::HashSet::new();
        let mut changed = std::collections::HashSet::new();
        for turn in &self.turns[run.clone()] {
            let Turn::Tool {
                call,
                status: ToolStatus::Done(result),
                ..
            } = turn
            else {
                continue;
            };
            let kind = self.kind_of_call(call);
            let failed = super::panes::result_failed(result);
            if failed && kind != Kind::Quiet {
                counts.failed += 1;
            }
            let path = super::shape::path_of(&call.arguments);
            match kind {
                Kind::Explore if call.name == "read_file" => {
                    read.extend(path);
                }
                Kind::Explore => counts.searched += 1,
                // A change that failed changed nothing.
                Kind::Edit if !failed => {
                    changed.extend(path);
                }
                Kind::Edit => counts.missed += 1,
                Kind::Check | Kind::Run => counts.commands += 1,
                Kind::Worker => counts.agents += 1,
                _ => {}
            }
        }
        counts.read = read.len();
        counts.changed = changed.len();
        self.step_counts
            .borrow_mut()
            .insert(run.start, (key, counts.clone()));
        counts
    }

    /// The words' own trace of the work while its side is folded: "Read
    /// 4 files · ran 2 commands · 1 failed". A click opens the log
    /// there. Beside an open work side it would only repeat it.
    pub(crate) fn render_work_line(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        if self.work_split {
            return None;
        }
        let run = self.step_run(index)?;
        let mut parts = self.step_counts(run.clone()).parts();
        if parts.is_empty() {
            parts.push(("Working…".to_string(), false));
        }
        let pal = ink::palette(cx);
        let numbered = self.turns[run.clone()]
            .iter()
            .position(|turn| {
                matches!(turn, Turn::Tool { call, .. } if self.kind_of_call(call).numbered())
            })
            .map(|at| run.start + at);
        let mut line = h_flex()
            .id(SharedString::from(format!("work-line-{index}")))
            .test_support()
            .flex_wrap()
            .gap_2()
            .py_1()
            .items_center()
            .cursor_pointer()
            .font_family(ink::SANS)
            .text_size(px(12.5))
            .text_color(pal.text_muted)
            .hover(|line| line.text_color(pal.text))
            .tooltip(|window, cx| Tooltip::new("Open the work here").build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                match numbered {
                    Some(call) => this.scroll_to_call = Some(call),
                    None => {
                        let (start, _) = this.span_around(index);
                        this.scroll_to_checkpoint = start.checked_sub(1);
                    }
                }
                this.open_work();
                cx.notify();
            }))
            .child(
                Icon::new(IconName::ChevronRight)
                    .size(px(12.))
                    .text_color(pal.text_past),
            );
        for (at, (text, failed)) in parts.into_iter().enumerate() {
            if at > 0 {
                line = line.child(div().text_color(pal.text_past).child("·"));
            }
            line = line.child(
                div()
                    .when(failed, |part| part.text_color(pal.danger))
                    .child(text),
            );
        }
        Some(line.into_any_element())
    }

    /// The words' work lines as text, for tests.
    pub fn step_lines_for_test(&self) -> Vec<String> {
        (0..self.turns.len())
            .filter_map(|index| self.step_run(index))
            .map(|run| {
                self.step_counts(run)
                    .parts()
                    .into_iter()
                    .map(|(text, _)| text)
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .collect()
    }

    /// A question's separator: its first line, the turn in a sentence,
    /// and for an earlier turn its diff and what was sent; "Return to
    /// here" on any saved question, through the rewind's confirm.
    fn render_separator(
        &self,
        turn: &LogTurn,
        latest: bool,
        pal: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let question = turn.question;
        let start = turn.view.start;
        let summary = (!turn.view.running)
            .then(|| self.turn_summary(start, turn.view.end, &turn.view.shape).0);
        let review = turn
            .view
            .shape
            .work()
            .last()
            .map(|item| item.index)
            .filter(|_| !latest && self.snapshots.is_some());
        let sent = !latest && self.has_sent(start);
        v_flex()
            .id(SharedString::from(format!("log-question-{question}")))
            .test_support()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_1()
            .pt_3()
            .pb_1()
            .border_t_1()
            .border_color(pal.ink_line)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(ink::SERIF)
                            .text_size(px(15.))
                            .text_color(pal.ink_text)
                            .child(display_text(&turn.text)),
                    )
                    .when(turn.checkpoint && !self.streaming, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("return-{question}")))
                                .label("Return to here")
                                .xsmall()
                                .custom(pal.ink_button(false, cx))
                                .tooltip("Put the workspace back to before this message")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.begin_rewind(question, cx)
                                })),
                        )
                    }),
            )
            .when(summary.is_some() || sent || review.is_some(), |column| {
                column.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .children(summary.map(|summary| {
                            div()
                                .font_family(ink::SANS)
                                .text_size(px(12.))
                                .text_color(pal.ink_muted)
                                .child(summary)
                        }))
                        .when(sent, |row| {
                            row.child(
                                Button::new(SharedString::from(format!("sent-{question}")))
                                    .label("What Gertie sent")
                                    .xsmall()
                                    .custom(pal.ink_button(false, cx))
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.open_sent(start, cx)
                                        }),
                                    ),
                            )
                        })
                        .when_some(review, |row, index| {
                            row.child(
                                Button::new(SharedString::from(format!("review-{question}")))
                                    .label("Review the diff")
                                    .xsmall()
                                    .custom(pal.ink_button(false, cx))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_turn_diff(index, window, cx)
                                    })),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn render_live_line(&self, line: &LiveLine, pal: Palette, cx: &Context<Self>) -> AnyElement {
        use super::panes::MarkState;
        let state = match &line.ending {
            Ending::Writing | Ending::Running => MarkState::Running,
            Ending::Waiting => MarkState::Waiting,
            Ending::Failed(_) => MarkState::Failed,
            Ending::Next | Ending::Done(_) => MarkState::Rest,
        };
        let (ending, color) = match &line.ending {
            Ending::Writing => ("writing…".to_string(), pal.ink_muted),
            Ending::Next => ("next".to_string(), pal.ink_muted),
            Ending::Running => ("…".to_string(), pal.ink_muted),
            Ending::Waiting => ("waiting on you".to_string(), pal.wait),
            Ending::Done(summary) if summary.is_empty() => ("✓".to_string(), pal.ink_muted),
            Ending::Done(summary) => (format!("✓ {summary}"), pal.ink_muted),
            Ending::Failed(summary) => (format!("✗ {summary}"), pal.danger),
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
                Some(number) if state.pulses() => super::panes::pulsing(
                    super::panes::mark(number, state, true, pal),
                    SharedString::from(format!("live-blink-{}", line.key)),
                    1100,
                ),
                Some(number) => super::panes::mark(number, state, true, pal).into_any_element(),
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
                        // Reading a step: its card opens where it is,
                        // the log doesn't jump to the bottom under it.
                        this.work_stuck = false;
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
            // A post is a numbered step, not a command (#108).
            Kind::Check | Kind::Run if call.name != "nostr_post" => {
                self.render_run_card(index, number, item.kind, call, status, pal, cx)
            }
            _ => self.render_step_card(index, number, call, status, pal, cx),
        }
    }
}

/// Four or more steps after one paragraph read as a range (#99).
const FOOTNOTE_RANGE: usize = 4;

impl ChatView {
    /// The steps an assistant paragraph announced (#99), each with its
    /// call's row, whether it is still running, and its footnote's tip:
    /// its number and its work log line's words.
    fn announced_steps(&self, index: usize) -> Vec<(usize, Option<usize>, bool, String)> {
        let marks = self.marks_after(index);
        if marks.is_empty() {
            return Vec::new();
        }
        let (start, end) = self.span_around(index);
        let view = WorkView {
            start,
            end,
            shape: self.shape_of(start, end),
            running: self.streaming && end == self.turns.len(),
        };
        let lines = self.live_lines(&view);
        marks
            .into_iter()
            .map(|(number, live)| {
                let words: Vec<String> = lines
                    .iter()
                    .filter(|line| line.number == Some(number))
                    .map(LiveLine::words)
                    .collect();
                let call = view.shape.group(number).first().map(|item| item.index);
                let tip = format!("{} {}", crate::markdown::circled(number), words.join("; "));
                (number, call, live, tip)
            })
            .collect()
    }

    /// The footnotes that end an assistant paragraph (#99): the numbers
    /// of the steps it announced, a range from four up, each with its
    /// tip and a click that opens the step in the log. None when it
    /// announced none.
    pub(crate) fn footnotes_for(
        &self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<crate::markdown::Footnotes> {
        let steps = self.announced_steps(index);
        let (first, last) = (steps.first()?, steps.last()?);
        let (markers, targets) = if steps.len() >= FOOTNOTE_RANGE {
            (
                vec![crate::markdown::Footnote {
                    label: format!(
                        "{}–{}",
                        crate::markdown::circled(first.0),
                        crate::markdown::circled(last.0)
                    ),
                    tip: steps
                        .iter()
                        .map(|step| step.3.clone())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    live: steps.iter().any(|step| step.2),
                }],
                vec![(first.1, first.0)],
            )
        } else {
            (
                steps
                    .iter()
                    .map(|(number, _, live, tip)| crate::markdown::Footnote {
                        label: crate::markdown::circled(*number),
                        tip: tip.clone(),
                        live: *live,
                    })
                    .collect(),
                steps
                    .iter()
                    .map(|step| (step.1, step.0))
                    .collect::<Vec<_>>(),
            )
        };
        let entity = cx.entity().downgrade();
        Some(crate::markdown::Footnotes {
            id: SharedString::from(format!("footnotes-{index}")),
            markers,
            on_click: std::rc::Rc::new(move |marker, _window, cx| {
                if let Some((Some(call), number)) = targets.get(marker).copied()
                    && let Some(view) = entity.upgrade()
                {
                    view.update(cx, |this, cx| this.reveal_card(call, number, cx));
                }
            }),
        })
    }

    /// A paragraph's footnote tips (#99), one per step it announced.
    pub fn footnotes_for_test(&self, index: usize) -> Vec<String> {
        self.announced_steps(index)
            .into_iter()
            .map(|step| step.3)
            .collect()
    }
}

/// How a command went, in words (#141): a check's counts, a short
/// one-line answer as it is, else how much it printed. The first line
/// of a long output said little and often looked like noise.
fn command_ending(kind: Kind, result: &str) -> String {
    let failed = crate::tools_ui::result_failed(result);
    if kind == Kind::Check
        && let Some((passed, failures)) = super::panes::test_counts(result)
    {
        if failures > 0 {
            return format!("{failures} of {} tests", passed + failures);
        }
        if !failed {
            return format!("{passed} passed");
        }
    }
    if failed {
        return crate::tools_ui::result_summary("bash", result);
    }
    let lines: Vec<&str> = result
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    match lines.as_slice() {
        [] | ["(no output)"] => "no output".into(),
        [only] if only.chars().count() <= 60 => only.to_string(),
        _ if kind == Kind::Check => "passed".into(),
        more => format!("{} lines of output", more.len()),
    }
}

/// What a call being written will do, before it has run.
fn writing_doing(call: &Writing) -> String {
    call.doing()
}

/// A step in words: present tense until it's done. The line's ending
/// shows the state, so no trailing ellipsis. A command reads as what
/// it does (#141), except while it waits on the human: then the line
/// names the command itself.
fn step_label(name: &str, arguments: &str, live: bool, waiting: bool) -> String {
    if waiting {
        crate::tools_ui::action_label(name, arguments, live)
    } else {
        crate::tools_ui::step_words(name, arguments, live)
    }
    .replace('`', "")
    .trim_end_matches('…')
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::{Kind, command_ending};

    /// #141: an ending says how a command went, not its first line.
    #[test]
    fn a_command_ends_in_how_it_went() {
        assert_eq!(command_ending(Kind::Run, "(no output)"), "no output");
        assert_eq!(command_ending(Kind::Run, "main\n"), "main");
        let long = "2026-12-04 turn started\nmore\nand more\n";
        assert_eq!(command_ending(Kind::Run, long), "3 lines of output");
        let tests = "running 3 tests\ntest result: ok. 98 passed; 0 failed; 0 ignored\n";
        assert_eq!(command_ending(Kind::Check, tests), "98 passed");
    }
}
