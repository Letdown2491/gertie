//! The work side while a turn runs (#101): a now line pinned in the
//! header, and below it the turn's steps, newest first, in a list that
//! only grows. Every step gets its line the moment it shows
//! (as it is written, #97) and keeps it; only the line's ending
//! changes. Consecutive looking (reads, searches) folds into one line
//! that grows. Nothing jumps between kinds of element or places, so a
//! step that finishes in milliseconds still leaves something to read.

use super::panes::{WORK_PAD, WorkView};
use super::shape::Kind;
use super::turn::Writing;
use super::*;
use crate::ink::{self, Palette};
use gpui_kit::{HighlightStyle, StyledText};

/// One turn in the session's log (#98): its question and its steps.
/// The work log's rows as last built (#113): what each list item is,
/// and the key that says it is the same row as last frame's.
#[derive(Default)]
pub(crate) struct WorkRows {
    log: Vec<LogTurn>,
    rows: Vec<LogRow>,
    keys: Vec<(usize, usize)>,
}

/// What changed between two frames' row keys, as a splice at the
/// front: the old rows replaced and how many new ones take their place.
/// The rows both end with are kept, with their measured heights. None
/// when nothing changed.
fn front_splice(
    old: &[(usize, usize)],
    new: &[(usize, usize)],
) -> Option<(std::ops::Range<usize>, usize)> {
    if old == new {
        return None;
    }
    let same = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    Some((0..old.len() - same, new.len() - same))
}

/// One row of the work log.
enum LogRow {
    /// A memory proposal waiting on you, by transcript row.
    Proposal(usize),
    /// A step: its turn in the log, its line in the turn, and whether
    /// it is the turn's oldest (drawn last, closing the thread).
    Step {
        turn: usize,
        line: usize,
        last: bool,
    },
    /// The question that opened a turn.
    Question { turn: usize, latest: bool },
}

pub(crate) struct LogTurn {
    /// The question's row in the transcript.
    pub question: usize,
    /// The question's first line.
    pub text: String,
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
    /// What else is known about it: how long it took, how much it read,
    /// why a file changed.
    pub detail: Option<String>,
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
    number: Option<usize>,
    /// The first call's row.
    index: Option<usize>,
    /// Lines that came back, over every finished call.
    lines: usize,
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
            number: self.number,
            index: self.index,
            label,
            ending,
            detail: match self.lines {
                0 => None,
                1 => Some("1 line".into()),
                lines => Some(format!("{lines} lines")),
            },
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
    /// Pictures generate_image drew.
    pub drew: usize,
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
            count(self.drew, "drew", "picture", "pictures"),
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
        let writing = self.writing_numbers(view);
        live_lines_for(
            &self.turns,
            &view.shape,
            self.verify.as_deref(),
            &writing,
            &|index, call, live, waiting| self.step_label_at(index, call, live, waiting),
            &|index, kind, name, result| self.done_summary(index, kind, name, result),
            &|index, call| {
                self.patch_for(index, call)
                    .map(|patch| format!("+{} −{}", patch.adds, patch.removes))
            },
            &|index| {
                self.why_for(index)
                    .map(|why| why.trim_end_matches(['.', ':']).to_string())
            },
            &|call_id| self.tool_times.get(call_id).map(|took| clock(*took)),
        )
    }

    /// The running list as words (#101), and the now line's.
    pub fn live_for_test(&self) -> (Vec<String>, String) {
        match self.work_view() {
            view if view.running => (
                self.live_lines(&view).iter().map(LiveLine::text).collect(),
                self.now_text(&view),
            ),
            _ => (Vec::new(), String::new()),
        }
    }

    /// The work side's list for the latest turn as words, running or
    /// done (#101).
    pub fn work_lines_for_test(&self) -> Vec<String> {
        let view = self.work_view();
        self.live_lines(&view).iter().map(LiveLine::text).collect()
    }

    /// The log's questions, by their rows (#98).
    pub fn log_questions_for_test(&self) -> Vec<usize> {
        self.session_log(&self.work_view())
            .iter()
            .map(|turn| turn.question)
            .collect()
    }

    /// The session's log as words (#98): "§ question" for a separator,
    /// then its turn's lines.
    pub fn session_log_for_test(&self) -> Vec<String> {
        self.session_log(&self.work_view())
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
            .filter_map(|(index, turn)| self.opens_turn(turn).then_some(index))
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
                let text = match &self.turns[question] {
                    Turn::Message { text, .. } => {
                        text.lines().next().unwrap_or_default().to_string()
                    }
                    _ => String::new(),
                };
                LogTurn {
                    question,
                    text,
                    lines: self.live_lines(&view),
                    view,
                }
            })
            .collect()
    }

    /// Remembers when the running turn's question was asked, for "you
    /// asked, 2m ago" in the log.
    pub(crate) fn note_question(&mut self) {
        let Some(started) = self.run_started else {
            return;
        };
        let asked = self.turns.iter().rev().find_map(|turn| match turn {
            Turn::Message {
                role: Role::User,
                db_id: Some(id),
                ..
            } => Some(*id),
            _ => None,
        });
        if let Some(id) = asked {
            self.asked_at.entry(id).or_insert(started);
        }
    }

    /// A checkpoint dot was clicked (#98): the log opens and scrolls to
    /// its separator. Returning is the separator's own button.
    pub fn find_checkpoint(&mut self, question: usize, cx: &mut Context<Self>) {
        self.scroll_to_checkpoint = Some(question);
        self.work_turn = Some(question);
        self.open_work();
        cx.notify();
    }

    /// The whole log, newest first: a memory to keep, then a turn's
    /// steps, then the question they answered, then the turn before it.
    /// Virtualized (#113): this builds the row list and tells the list
    /// what changed; only the rows on screen are laid out, by
    /// [`Self::render_work_row`].
    ///
    /// The log stays at its newest row, its top, while the reader is
    /// there. Scrolled down to read, it stays on what is being read as
    /// new rows arrive above (the list moves its anchor past them);
    /// scrolled back to the top, it follows again.
    pub(crate) fn render_session_log(
        &mut self,
        live: &WorkView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let log = self.session_log(live);
        if self.work_scrolled.replace(false) {
            let top = self.work_list.logical_scroll_top();
            self.work_stuck = top.item_ix == 0 && top.offset_in_item <= px(2.);
        }
        // A mark in the words asked for a step: open it.
        let wanted_call = self
            .scroll_to_call
            .take()
            .map(|call| self.line_call(&log, call));
        if let Some(call) = wanted_call {
            self.live_open.insert(call);
        }
        let wanted_question = self.scroll_to_checkpoint.take();
        let latest = log.last().map(|turn| turn.question);
        let mut rows = Vec::new();
        let mut keys = Vec::new();
        // What waits on you here is a memory to keep: an approval is in
        // the words, where the call was announced.
        for index in self.proposals_waiting() {
            rows.push(LogRow::Proposal(index));
            keys.push((usize::MAX, index));
        }
        let mut scroll_to = None;
        for (at_turn, turn) in log.iter().enumerate().rev() {
            // `at` counts from the turn's oldest line, which is drawn
            // last and closes its thread.
            for (at, line) in turn.lines.iter().enumerate().rev() {
                if line.index.is_some() && line.index == wanted_call {
                    scroll_to = Some(rows.len());
                }
                rows.push(LogRow::Step {
                    turn: at_turn,
                    line: at,
                    last: at == 0,
                });
                keys.push((turn.question, at));
            }
            // The turn's question closes it: finding a checkpoint shows
            // the question and what came of it.
            if Some(turn.question) == wanted_question {
                scroll_to = Some(rows.len());
            }
            rows.push(LogRow::Question {
                turn: at_turn,
                latest: Some(turn.question) == latest,
            });
            keys.push((turn.question, usize::MAX));
        }
        // Rows are keyed by their turn and place in it, so the older
        // rows at the end keep their measured heights: only what is new
        // (or gone) at the front is spliced.
        let old = &self.work_rows.keys;
        if let Some((replaced, added)) = front_splice(old, &keys) {
            if self.work_list.item_count() == old.len() {
                self.work_list.splice(replaced, added);
            } else {
                self.work_list.reset(keys.len());
            }
        }
        self.work_rows = std::rc::Rc::new(WorkRows { log, rows, keys });
        if let Some(position) = scroll_to {
            self.work_stuck = false;
            self.work_list.scroll_to(gpui_kit::ListOffset {
                item_ix: position,
                offset_in_item: px(0.),
            });
        } else if self.work_stuck {
            let top = self.work_list.logical_scroll_top();
            if top.item_ix != 0 || top.offset_in_item != px(0.) {
                self.work_list.scroll_to(gpui_kit::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
            }
        }
        let view = cx.entity().downgrade();
        gpui_kit::list(self.work_list.clone(), move |index, _, cx| {
            view.update(cx, |view, cx| view.render_work_row(index, cx))
                .unwrap_or_else(|_| div().into_any_element())
        })
        .size_full()
        .py(px(14.))
        .into_any_element()
    }

    /// One row of the work log, laid out only when it is on screen.
    fn render_work_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let work = self.work_rows.clone();
        let pal = ink::palette(cx).on_ink();
        let row = match work.rows.get(index) {
            Some(LogRow::Proposal(at)) => div().pb_3().child(self.render_proposal(*at, true, cx)),
            Some(LogRow::Step { turn, line, last }) => {
                let turn = &work.log[*turn];
                div().child(self.render_step(turn, &turn.lines[*line], *last, pal, cx))
            }
            Some(LogRow::Question { turn, latest }) => {
                div().child(self.render_separator(&work.log[*turn], *latest, pal, cx))
            }
            None => div(),
        };
        row.px(px(WORK_PAD)).into_any_element()
    }

    /// The row a call's line hangs on: its own, or for a call folded
    /// into a line of looking or a file's earlier edit, that line's.
    fn line_call(&self, log: &[LogTurn], call: usize) -> usize {
        let number = self.mark_of(call);
        log.iter()
            .filter(|turn| (turn.view.start..turn.view.end).contains(&call))
            .flat_map(|turn| &turn.lines)
            .find(|line| {
                line.index == Some(call) || (line.number.is_some() && line.number == number)
            })
            .and_then(|line| line.index)
            .unwrap_or(call)
    }

    /// The run of steps that starts at `index`: its rows up to the next
    /// words. `None` when the row is not the first of one. Bookkeeping
    /// calls and empty replies neither start nor end a run.
    pub(crate) fn step_run(&self, index: usize) -> Option<std::ops::Range<usize>> {
        step_run_in(&self.turns, index, &|call| self.kind_of_call(call))
    }

    /// What the finished steps of a run did. Memoized until another one
    /// finishes: a long run's arguments are not parsed on every frame.
    pub(crate) fn step_counts(&self, run: std::ops::Range<usize>) -> StepCounts {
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
        let start = run.start;
        let counts = step_counts_in(&self.turns, run, self.verify.as_deref());
        self.step_counts
            .borrow_mut()
            .insert(start, (key, counts.clone()));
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
        // The run still going on: what is happening now, after the
        // counts, so the words say the work goes on after a step ends
        // (a second picture drawing, a think between steps).
        let now = self.work_line_now(&run);
        if parts.is_empty() && now.is_none() {
            parts.push(("Working…".to_string(), false));
        }
        let pal = ink::palette(cx);
        // The step worth opening: what failed, else the first that did
        // something, else the first look.
        let step = |wanted: &dyn Fn(Kind, &ToolStatus) -> bool| {
            self.turns[run.clone()]
                .iter()
                .position(|turn| {
                    matches!(turn, Turn::Tool { call, status, .. }
                        if self.kind_of_call(call).numbered()
                            && wanted(self.kind_of_call(call), status))
                })
                .map(|at| run.start + at)
        };
        let numbered = step(&|_, status| {
            matches!(status, ToolStatus::Done(result) if super::panes::result_failed(result))
        })
        .or_else(|| step(&|kind, _| kind != Kind::Explore))
        .or_else(|| step(&|_, _| true));
        let mut line = h_flex()
            .id(SharedString::from(format!("work-line-{index}")))
            .test_support()
            .flex_wrap()
            .gap(px(9.))
            .items_center()
            .cursor_pointer()
            .font_family(ink::SANS)
            .text_size(px(12.))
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
            .child(super::panes::disclosure(false, pal.faint));
        let counted = !parts.is_empty();
        for (at, (text, failed)) in parts.into_iter().enumerate() {
            if at > 0 {
                line = line.child(div().text_color(pal.faint).child("·"));
            }
            line = line.child(if failed {
                div().text_color(pal.danger).child(text)
            } else {
                // The count and its noun stand out from the verb.
                let verb = text.find(' ').map_or(0, |at| at + 1);
                let count = HighlightStyle {
                    color: Some(pal.count),
                    ..Default::default()
                };
                let end = text.len();
                div().child(StyledText::new(text).with_highlights([(verb..end, count)]))
            });
        }
        if let Some(now) = now {
            if counted {
                line = line.child(div().text_color(pal.faint).child("·"));
            }
            line = line.child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .child(self.live_dot(pal.count))
                    .child(now),
            );
        }
        Some(line.into_any_element())
    }

    /// The words' live row before any step: the same dot and words as
    /// a work line's live part, alone.
    pub(crate) fn render_now_row(&self, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let activity = if self.thinking.is_some() || self.activity.starts_with("Thinking") {
            self.activity.as_str()
        } else if self.activity.ends_with('…') {
            // A rate-limit wait, a compaction: what it says.
            self.activity.as_str()
        } else {
            "Thinking…"
        };
        h_flex()
            .id("now-row")
            .test_support()
            .gap(px(6.))
            .items_center()
            .font_family(ink::SANS)
            .text_size(px(12.))
            .text_color(pal.text_muted)
            .child(self.live_dot(pal.count))
            .child(now_words(activity, self.activity_at.elapsed()))
            .into_any_element()
    }

    /// The live dot: one 2s breath, time-derived on the working tick
    /// (2 fps), so nothing animates at rest.
    fn live_dot(&self, color: gpui_kit::Hsla) -> gpui_kit::Div {
        const PULSE: [f32; 4] = [1.0, 0.65, 0.3, 0.65];
        let pulse = PULSE[(self.activity_at.elapsed().as_millis() as usize / 500) % PULSE.len()];
        div()
            .size(px(6.))
            .flex_shrink_0()
            .rounded_full()
            .bg(color)
            .opacity(pulse)
    }

    /// What the run is doing now, when it is the turn's live run: the
    /// latest steps, nothing after them yet but a reply still empty,
    /// and the turn running. None while an ask waits on you (its card
    /// says so) and once the reply's words start.
    pub(crate) fn work_line_now(&self, run: &std::ops::Range<usize>) -> Option<String> {
        if !self.streaming || self.waiting_on_human() || run.end < self.turns.len() {
            return None;
        }
        let running = self.turns[run.clone()].iter().any(|turn| {
            matches!(
                turn,
                Turn::Tool {
                    status: ToolStatus::Running,
                    ..
                }
            )
        });
        // A step running, or a think with its count: the activity says
        // it. Between steps the activity is the last step's done label
        // ("Drew a picture"), which would read as idle: the model is
        // thinking, timed from when that step ended.
        let activity = if running || self.thinking.is_some() {
            self.activity.as_str()
        } else {
            "Thinking…"
        };
        Some(now_words(activity, self.activity_at.elapsed()))
    }

    /// The words' live part of the work lines, for tests.
    pub fn work_line_now_for_test(&self) -> Option<String> {
        (0..self.turns.len())
            .filter_map(|index| self.step_run(index))
            .find_map(|run| self.work_line_now(&run))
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

    /// A question between two turns' steps: "you asked", how long ago
    /// when this run of the app saw it. A click picks its turn, for the
    /// actions at the foot.
    fn render_separator(
        &self,
        turn: &LogTurn,
        latest: bool,
        pal: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let question = turn.question;
        let chosen = self.work_turn == Some(question);
        let ago = match &self.turns[question] {
            Turn::Message {
                db_id: Some(id), ..
            } => self
                .asked_at
                .get(id)
                .map(|at| format!(" · {} ago", clock(at.elapsed()))),
            _ => None,
        };
        let tip = SharedString::from(display_text(&turn.text));
        h_flex()
            .id(SharedString::from(format!("log-question-{question}")))
            .test_support()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap(px(10.))
            .pt(px(14.))
            .pb(px(6.))
            .items_center()
            .cursor_pointer()
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.work_turn = (this.work_turn != Some(question)).then_some(question);
                cx.notify();
            }))
            .child(
                div()
                    .size(px(7.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(if latest { pal.live } else { pal.ink_ring }),
            )
            .child(div().flex_1().h(px(1.)).bg(pal.ink_line))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(ink::SANS)
                    .text_size(px(11.))
                    .text_color(if chosen { pal.ink_text } else { pal.ink_muted })
                    .child(format!("you asked{}", ago.unwrap_or_default())),
            )
            .into_any_element()
    }

    /// One step: its number, what it did, and under it how it went. A
    /// click opens what it ran or changed, in place.
    fn render_step(
        &self,
        turn: &LogTurn,
        line: &LiveLine,
        last: bool,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use super::panes::MarkState;
        let state = match &line.ending {
            Ending::Writing | Ending::Running => MarkState::Running,
            Ending::Waiting => MarkState::Waiting,
            Ending::Failed(_) => MarkState::Failed,
            Ending::Next | Ending::Done(_) => MarkState::Rest,
        };
        let (ending, color) = match &line.ending {
            Ending::Writing => ("writing…".to_string(), pal.ink_faint),
            Ending::Next => ("next".to_string(), pal.ink_faint),
            Ending::Running => ("running…".to_string(), pal.ink_faint),
            Ending::Waiting => ("waiting on you".to_string(), pal.wait),
            Ending::Done(summary) => (summary.clone(), pal.ink_faint),
            Ending::Failed(summary) => (summary.clone(), pal.danger),
        };
        let meta = [Some(ending), line.detail.clone()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let number = line.number.unwrap_or_default();
        let dot = match line.index {
            Some(index) => self.mark_link(number, state, true, index, "step", cx),
            None if state.pulses() => super::panes::pulsing(
                super::panes::mark(number, state, true, pal),
                SharedString::from(format!("live-blink-{}", line.key)),
                1100,
            ),
            None => super::panes::mark(number, state, true, pal).into_any_element(),
        };
        let opened = line
            .index
            .filter(|index| self.live_open.contains(index))
            .map(|index| self.render_opened(&turn.view, line, index, pal, cx));
        let flashing = self.card_flashing(turn.view.start, number);
        let em = HighlightStyle {
            color: Some(pal.ink_em),
            ..Default::default()
        };
        let mut row = h_flex()
            .id(SharedString::from(format!("live-{}", line.key)))
            .test_support()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap(px(11.))
            .py(px(11.))
            .items_start()
            .when(!last, |row| row.border_b_1().border_color(pal.ink_line))
            .when(flashing, |row| row.bg(pal.live.opacity(0.08)))
            .child(div().pt(px(1.)).child(dot))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .font_family(ink::SANS)
                    .child(
                        div()
                            .w_full()
                            .text_size(px(12.5))
                            .line_height(gpui_kit::relative(1.5))
                            .text_color(pal.ink_label)
                            .child(
                                StyledText::new(line.label.clone()).with_highlights(
                                    exact_words(&line.label)
                                        .into_iter()
                                        .map(|range| (range, em)),
                                ),
                            ),
                    )
                    .when(!meta.is_empty(), |body| {
                        body.child(
                            div()
                                .pt(px(3.))
                                .truncate()
                                .font_family(ink::MONO)
                                .text_size(px(11.))
                                .text_color(color)
                                .child(meta),
                        )
                    })
                    .children(opened),
            )
            .children(line.index.and_then(|index| self.plan_link(index, pal, cx)));
        if let Some(index) = line.index {
            let question = turn.question;
            row = row
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.live_open.remove(&index) {
                        if this.live_open.is_empty() {
                            this.work_turn = None;
                        }
                    } else {
                        this.live_open.insert(index);
                        // Its turn's actions take the foot, and the log
                        // stays where it is being read.
                        this.work_turn = Some(question);
                        this.work_stuck = false;
                    }
                    cx.notify();
                }));
        }
        row.into_any_element()
    }

    /// An opened step: the exact command or file over what came of it.
    fn render_opened(
        &self,
        view: &WorkView,
        line: &LiveLine,
        index: usize,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = view.shape.items.iter().find(|item| item.index == index);
        let (Some(item), Some(Turn::Tool { call, status, .. })) = (item, self.turns.get(index))
        else {
            return div().into_any_element();
        };
        let group: Vec<usize> = line
            .number
            .map(|number| {
                view.shape
                    .group(number)
                    .iter()
                    .map(|item| item.index)
                    .collect()
            })
            .unwrap_or_default();
        let frame = |id: String, head: AnyElement, body: Vec<AnyElement>| {
            v_flex()
                .id(SharedString::from(id))
                .test_support()
                .mt(px(8.))
                .w_full()
                .min_w_0()
                .rounded(px(8.))
                .border_1()
                .border_color(pal.ink_line)
                .bg(pal.ink_raised)
                .overflow_hidden()
                .font_family(ink::MONO)
                .text_size(px(11.))
                // Reading or selecting in here doesn't fold the step.
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .w_full()
                        .px(px(10.))
                        .py(px(7.))
                        .when(!body.is_empty(), |head| {
                            head.border_b_1().border_color(pal.ink_line)
                        })
                        .text_color(pal.ink_body)
                        .child(head),
                )
                .when(!body.is_empty(), |card| {
                    card.child(
                        v_flex()
                            .id(SharedString::from(format!("opened-{index}")))
                            .w_full()
                            .px(px(10.))
                            .py(px(9.))
                            .max_h(px(OPENED_HEIGHT))
                            .overflow_y_scroll()
                            .line_height(gpui_kit::relative(1.6))
                            .text_color(pal.ink_muted)
                            .children(body),
                    )
                })
                .into_any_element()
        };
        let result = match status {
            ToolStatus::Done(result) => Some(gertie_core::strip_invisible(result)),
            _ => None,
        };
        match item.kind {
            Kind::Edit => {
                let path = super::shape::path_of(&call.arguments).unwrap_or_default();
                let path =
                    super::status::normalize_path(&self.workspace_root, &path).unwrap_or(path);
                let mut spans = Vec::new();
                let mut body = Vec::new();
                for &at in &group {
                    let Some(Turn::Tool { call, status, .. }) = self.turns.get(at) else {
                        continue;
                    };
                    if let ToolStatus::Done(result) = status
                        && super::panes::result_failed(result)
                    {
                        body.extend(output_lines(result, pal));
                        continue;
                    }
                    spans.extend(self.change_spans(at, call));
                    if let Some(patch) = self.patch_for(at, call) {
                        body.push(super::transcript::diff_element(
                            &patch,
                            pal.ink_muted,
                            pal,
                            cx,
                        ));
                    }
                }
                let head = v_flex()
                    .gap_2()
                    .child(gertie_core::strip_invisible(&path))
                    .children(self.render_overview(index, &spans, pal))
                    .into_any_element();
                frame(format!("edit-card-{index}"), head, body)
            }
            Kind::Check | Kind::Run if call.name == "bash" => {
                let command = super::shape::command_of(&call.arguments).unwrap_or_default();
                let head = h_flex()
                    .items_start()
                    .gap(px(6.))
                    .child(div().flex_shrink_0().text_color(pal.ink_faint).child("$"))
                    .child(div().flex_1().min_w_0().child(gertie_core::strip_invisible(
                        &super::panes::strip_cd(
                            &command,
                            &self.workspace_root.display().to_string(),
                        ),
                    )))
                    .into_any_element();
                let body = result
                    .map(|result| output_lines(&result, pal))
                    .unwrap_or_default();
                frame(format!("run-card-{index}"), head, body)
            }
            // A line of looking opens to what it looked at.
            Kind::Explore if group.len() > 1 => {
                let body = group
                    .iter()
                    .filter_map(|&at| match self.turns.get(at) {
                        Some(Turn::Tool { call, status, .. }) => {
                            let mut words = self.step_label_at(at, call, false, false);
                            if let ToolStatus::Done(result) = status {
                                words.push_str(&format!(
                                    " · {}",
                                    self.done_summary(at, Kind::Explore, &call.name, result)
                                ));
                            }
                            Some(div().child(words).into_any_element())
                        }
                        _ => None,
                    })
                    .collect();
                let head = div()
                    .child(format!("{} lookups", group.len()))
                    .into_any_element();
                frame(format!("step-card-{index}"), head, body)
            }
            _ => {
                let (_, label, _) = self.tool_face_for(index, call);
                let head = div().child(label.replace('`', "")).into_any_element();
                let body = result
                    .map(|result| output_lines(&result, pal))
                    .unwrap_or_default();
                frame(format!("step-card-{index}"), head, body)
            }
        }
    }

    /// Where in the file: a thin track the file's length, a block per
    /// change at its place.
    fn render_overview(
        &self,
        index: usize,
        spans: &[(f32, f32)],
        pal: Palette,
    ) -> Option<AnyElement> {
        (!spans.is_empty()).then(|| {
            div()
                .id(SharedString::from(format!("edit-overview-{index}")))
                .test_support()
                .relative()
                .w_full()
                .h(px(3.))
                .rounded_full()
                .bg(pal.ink_line)
                .children(spans.iter().map(|(from, to)| {
                    div()
                        .absolute()
                        .top_0()
                        .h_full()
                        .rounded_full()
                        .left(gpui_kit::relative(from.clamp(0., 0.99)))
                        .w(gpui_kit::relative((to - from).max(0.012)))
                        .bg(pal.live)
                }))
                .into_any_element()
        })
    }

    /// The log's foot: the diff and the commit, with the checkpoints at
    /// the right. With a turn picked, or a step of it open, that turn's
    /// own actions instead.
    pub(crate) fn render_work_foot(
        &self,
        view: &WorkView,
        changed: usize,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let link = |id: String, words: &'static str| {
            div()
                .id(SharedString::from(id))
                .test_support()
                .flex_shrink_0()
                .cursor_pointer()
                .text_color(pal.ink_muted)
                .hover(|link| link.text_color(pal.ink_text))
                .child(words)
        };
        let foot = h_flex()
            .id("work-foot")
            .test_support()
            .flex_shrink_0()
            .w_full()
            .px(px(WORK_PAD))
            .py(px(12.))
            .gap(px(14.))
            .items_center()
            .border_t_1()
            .border_color(pal.ink_line)
            .font_family(ink::SANS)
            .text_size(px(11.5));
        let chosen = self.work_turn.filter(|&question| {
            matches!(
                self.turns.get(question),
                Some(Turn::Message {
                    role: Role::User,
                    ..
                })
            )
        });
        let Some(question) = chosen else {
            let review = (!view.running && self.snapshots.is_some())
                .then(|| view.shape.touched())
                .flatten();
            let commit = !view.running
                && changed > 0
                && self
                    .templates
                    .iter()
                    .any(|template| template.name == "commit");
            return foot
                .children(review.map(|index| {
                    link("work-review".into(), "Review the diff").on_click(cx.listener(
                        move |this, _, window, cx| this.open_turn_diff(index, window, cx),
                    ))
                }))
                .when(commit, |foot| {
                    foot.child(
                        link("work-commit".into(), "Commit")
                            .tooltip(|window, cx| {
                                Tooltip::new(
                                    "Put the commit command in the composer, ready to send",
                                )
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(template) = this
                                    .templates
                                    .iter()
                                    .find(|template| template.name == "commit")
                                {
                                    let text = template.render("");
                                    this.accept_slash_text(false, text, window, cx);
                                }
                            })),
                    )
                })
                .child(div().flex_1())
                .child(self.render_checkpoints(pal, cx))
                .into_any_element();
        };
        let start = question + 1;
        let (_, end) = self.span_around(start);
        let saved = matches!(&self.turns[question], Turn::Message { db_id: Some(_), .. });
        let review = self
            .shape_of(start, end.max(start))
            .touched()
            .filter(|_| self.snapshots.is_some());
        foot.when(saved && !self.streaming, |foot| {
            foot.child(
                link(format!("return-{question}"), "Return to here")
                    .tooltip(|window, cx| {
                        Tooltip::new("Put the workspace back to before this message")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.begin_rewind(question, cx))),
            )
        })
        .when(self.has_sent(start), |foot| {
            foot.child(
                link(format!("sent-{question}"), "What Gertie sent")
                    .tooltip(|window, cx| {
                        Tooltip::new("The exact request, section by section, with its tokens")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.open_sent(start, cx))),
            )
        })
        .children(review.map(|index| {
            link(format!("review-{question}"), "Review the diff").on_click(
                cx.listener(move |this, _, window, cx| this.open_turn_diff(index, window, cx)),
            )
        }))
        .into_any_element()
    }
}

/// The most of an opened step that shows at once; the rest scrolls.
const OPENED_HEIGHT: f32 = 260.;
/// The last lines of an output an opened step keeps.
const OUTPUT_LINES: usize = 200;

/// A command's output, its errors red and its passes green.
fn output_lines(result: &str, pal: Palette) -> Vec<AnyElement> {
    // The tool's own first line says the exit code, which the step does.
    let lines: Vec<&str> = result
        .lines()
        .enumerate()
        .filter(|(at, line)| *at > 0 || !line.starts_with("exit exit "))
        .map(|(_, line)| line)
        .collect();
    let skipped = lines.len().saturating_sub(OUTPUT_LINES);
    let mut rows: Vec<AnyElement> = Vec::new();
    if skipped > 0 {
        rows.push(
            div()
                .child(format!("… {skipped} earlier lines"))
                .into_any_element(),
        );
    }
    rows.extend(lines[skipped..].iter().map(|line| {
        let style = |color| HighlightStyle {
            color: Some(color),
            ..Default::default()
        };
        let mark = said(line)
            .map(|(range, failed)| (range, style(if failed { pal.danger } else { pal.pass })));
        div()
            .min_h(px(17.))
            .child(StyledText::new(line.to_string()).with_highlights(mark))
            .into_any_element()
    }));
    rows
}

/// The part of an output line that says how it went, and whether it
/// went badly: "error[E0308]", "test result: ok".
fn said(line: &str) -> Option<(std::ops::Range<usize>, bool)> {
    let start = line.len() - line.trim_start().len();
    let words = &line[start..];
    if words.starts_with("error") {
        let end = words.find(':').unwrap_or("error".len());
        return Some((start..start + end, true));
    }
    for (said, failed) in [("test result: ok", false), ("test result: FAILED", true)] {
        if words.starts_with(said) {
            return Some((start..start + said.len(), failed));
        }
    }
    None
}

/// The words of a step that name something exactly, a path or a file:
/// drawn a shade brighter than the sentence around them.
fn exact_words(label: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut at = 0;
    for word in label.split(' ') {
        let name = word.trim_end_matches([',', ':']);
        let inside = name.trim_matches('.');
        if inside.contains('/') || inside.contains('.') {
            ranges.push(at..at + name.len());
        }
        at += word.len() + 1;
    }
    ranges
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
                let tip = format!("{number}. {}", words.join("; "));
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
                        "{}⁻{}",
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
pub(crate) fn command_ending(kind: Kind, result: &str) -> String {
    if let Some(rest) = result.strip_prefix(gertie_tools::jobs::STARTED) {
        let id = rest.split_whitespace().next().unwrap_or_default();
        return format!("job {id}, in the background");
    }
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
pub(crate) fn writing_doing(call: &Writing) -> String {
    call.doing()
}

/// A step in words: present tense until it's done. The line's ending
/// shows the state, so no trailing ellipsis. A command reads as what
/// it does (#141), except while it waits on the human: then the line
/// names the command itself.
pub(crate) fn step_label(name: &str, arguments: &str, live: bool, waiting: bool) -> String {
    if waiting {
        crate::tools_ui::action_label(name, arguments, live)
    } else {
        crate::tools_ui::step_words(name, arguments, live)
    }
    .replace('`', "")
    .trim_end_matches('…')
    .to_string()
}

/// The live part's words: the activity and how long it has gone on,
/// "Drawing a picture · 14s" or "Thinking… 1,200 tokens · 8s".
pub(crate) fn now_words(activity: &str, elapsed: std::time::Duration) -> String {
    format!("{activity} · {}", super::clock(elapsed))
}

/// Free-function twin of `ChatView::live_lines`, shared with the remote page
/// for stored conversations.
#[allow(clippy::too_many_arguments)]
pub(crate) fn live_lines_for(
    turns: &[Turn],
    shape: &super::shape::Shape,
    verify: Option<&str>,
    writing: &[(Writing, Option<usize>)],
    label_of: &dyn Fn(usize, &ToolCall, bool, bool) -> String,
    done_summary: &dyn Fn(usize, Kind, &str, &str) -> String,
    patch_label: &dyn Fn(usize, &ToolCall) -> Option<String>,
    why_label: &dyn Fn(usize) -> Option<String>,
    took_label: &dyn Fn(&str) -> Option<String>,
) -> Vec<LiveLine> {
    let mut lines: Vec<LiveLine> = Vec::new();
    let mut looking: Option<Looking> = None;
    for item in &shape.items {
        let Some(Turn::Tool { call, status, .. }) = turns.get(item.index) else {
            continue;
        };
        let pending = matches!(status, ToolStatus::Pending(_));
        if matches!(item.kind, Kind::Ask | Kind::Memory | Kind::Plan)
            || (item.kind == Kind::Quiet && !pending)
        {
            continue;
        }
        let running = matches!(status, ToolStatus::Running);
        if item.kind == Kind::Explore && !pending {
            let group = looking.get_or_insert_with(|| Looking {
                key: format!("look-{}", item.index),
                number: item.number,
                index: Some(item.index),
                ..Looking::default()
            });
            group
                .labels
                .push(label_of(item.index, call, running, false));
            if call.name == "read_file" {
                group.reads += 1;
                group.files.push(
                    super::shape::path_of(&call.arguments)
                        .map(|path| gertie_core::strip_invisible(&path))
                        .unwrap_or_else(|| "a file".into()),
                );
            }
            group.live |= running;
            if let ToolStatus::Done(result) = status {
                if crate::tools_ui::result_failed(result) {
                    group.failed += 1;
                } else {
                    group.lines += result.lines().count();
                }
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
                Ending::Failed(done_summary(item.index, item.kind, &call.name, result))
            }
            ToolStatus::Done(_) if item.kind == Kind::Edit => {
                Ending::Done(patch_label(item.index, call).unwrap_or_default())
            }
            ToolStatus::Done(result) => {
                Ending::Done(done_summary(item.index, item.kind, &call.name, result))
            }
        };
        let detail = match status {
            ToolStatus::Done(_) if item.kind == Kind::Edit => why_label(item.index),
            ToolStatus::Done(_) => took_label(&call.id),
            _ => None,
        };
        lines.push(LiveLine {
            detail,
            key: format!("step-{}", item.index),
            number: item.number,
            index: Some(item.index),
            label: label_of(
                item.index,
                call,
                !matches!(status, ToolStatus::Done(_)),
                pending,
            ),
            ending,
        });
    }
    for (call, number) in writing {
        if shape::kind_of(&call.name, &call.arguments(), verify) == Kind::Explore {
            let group = looking.get_or_insert_with(|| Looking {
                key: format!("look-writing-{}", call.index),
                number: *number,
                ..Looking::default()
            });
            group.labels.push(writing_doing(call));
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
            detail: None,
            key: format!("writing-{}", call.index),
            number: *number,
            index: None,
            label: writing_doing(call),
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

/// Pure twin of `ChatView::step_run`.
pub(crate) fn step_run_in(
    turns: &[Turn],
    index: usize,
    kind_of: &dyn Fn(&ToolCall) -> Kind,
) -> Option<std::ops::Range<usize>> {
    // Some(true): a step. Some(false): the run ends. None: neither.
    let step = |turn: &Turn| {
        match turn {
            Turn::Tool { call, status, .. } => {
                match kind_of(call) {
                    // A plan moved along says nothing here; one that asks does.
                    Kind::Plan => matches!(status, ToolStatus::Pending(_)).then_some(false),
                    Kind::Quiet => None,
                    kind => Some(!matches!(kind, Kind::Ask | Kind::Memory)),
                }
            }
            Turn::Message {
                role: Role::Assistant,
                text,
                ..
            } if text.trim().is_empty() => None,
            _ => Some(false),
        }
    };
    if step(turns.get(index)?) != Some(true)
        || turns[..index].iter().rev().find_map(step) == Some(true)
    {
        return None;
    }
    let end = turns[index..]
        .iter()
        .position(|turn| step(turn) == Some(false))
        .map_or(turns.len(), |length| index + length);
    Some(index..end)
}

/// Pure twin of `ChatView::step_counts`.
pub(crate) fn step_counts_in(
    turns: &[Turn],
    run: std::ops::Range<usize>,
    verify: Option<&str>,
) -> StepCounts {
    let mut counts = StepCounts::default();
    let mut read = std::collections::HashSet::new();
    let mut changed = std::collections::HashSet::new();
    for turn in &turns[run.clone()] {
        let Turn::Tool {
            call,
            status: ToolStatus::Done(result),
            ..
        } = turn
        else {
            continue;
        };
        let kind = shape::kind_of(&call.name, &call.arguments, verify);
        let failed = super::panes::result_failed(result);
        if failed && !matches!(kind, Kind::Quiet | Kind::Plan) {
            counts.failed += 1;
        }
        let path = super::shape::path_of(&call.arguments);
        if call.name == "generate_image" {
            if !failed {
                counts.drew += 1;
            }
            continue;
        }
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
    counts
}

#[cfg(test)]
mod tests {
    /// The work line's live part: the activity and its clock.
    #[test]
    fn the_live_part_names_the_activity_and_its_time() {
        use std::time::Duration;
        assert_eq!(
            super::now_words("Drawing a picture", Duration::from_secs(14)),
            "Drawing a picture · 14s"
        );
        assert_eq!(
            super::now_words("Thinking… 1,200 tokens", Duration::from_secs(75)),
            "Thinking… 1,200 tokens · 1m 15s"
        );
    }

    /// A test run started in the background has not passed.
    #[test]
    fn a_background_run_never_reads_as_passed() {
        use super::super::shape::kind_of;
        let started = "Started job 7 in the background. Call the job tool with id 7 and a \
                       wait (seconds) to wait for it and see its output.";
        assert!(started.starts_with(gertie_tools::jobs::STARTED));
        let run = r#"{"command": "cargo test", "background": true}"#;
        assert_eq!(kind_of("bash", run, None), super::Kind::Run);
        for kind in [super::Kind::Run, super::Kind::Check] {
            assert_eq!(
                super::command_ending(kind, started),
                "job 7, in the background"
            );
        }
    }

    /// Drawings count as made, never as looks.
    #[test]
    fn drawings_count_as_pictures() {
        let counts = super::StepCounts {
            read: 1,
            drew: 2,
            ..Default::default()
        };
        let parts: Vec<String> = counts.parts().into_iter().map(|(text, _)| text).collect();
        assert_eq!(parts, ["Read 1 file", "drew 2 pictures"]);
        assert_eq!(
            crate::chat::shape::kind_of("generate_image", "{}", None),
            crate::chat::shape::Kind::Run
        );
    }

    use super::{Kind, command_ending, front_splice};

    /// #113: a new step arrives above the rest, newest first; only it is
    /// spliced in, and the older rows keep their measured heights.
    #[test]
    fn only_the_new_rows_at_the_front_are_spliced() {
        let question = (4, usize::MAX);
        let old = [(4, 1), (4, 0), question];
        assert_eq!(front_splice(&old, &old), None, "nothing changed");
        let grown = [(4, 2), (4, 1), (4, 0), question];
        assert_eq!(front_splice(&old, &grown), Some((0..0, 1)));
        // A new turn: its question and step above the old turn.
        let next = [(9, 0), (9, usize::MAX), (4, 1), (4, 0), question];
        assert_eq!(front_splice(&old, &next), Some((0..0, 2)));
        // A proposal answered: the row above goes, nothing new comes.
        let with_card = [(usize::MAX, 7), (4, 1), (4, 0), question];
        assert_eq!(front_splice(&with_card, &old), Some((0..1, 0)));
        // A different chat: everything is replaced.
        assert_eq!(
            front_splice(&old, &[(2, 0), (2, usize::MAX)]),
            Some((0..3, 2))
        );
    }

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
