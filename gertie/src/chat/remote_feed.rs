//! Desktop-shaped remote payloads (#65): one builder for live and stored
//! conversations, so the browser page draws what desktop's words pane and
//! work pane show instead of a flat dump of tool calls.
//!
//! The builders read `FeedInputs`. A live chat hands in its `ChatView` too,
//! for what the view has already worked out (diffs, labels, pictures, lines
//! still being written); a stored chat is built from its rows alone.

use super::live::{self, Ending, LiveLine};
use super::panes::{self, Mood, WorkView};
use super::remote::{
    RemoteCard, RemoteChatSummary, RemoteDiffLine, RemoteLivePlan, RemoteMessage, RemotePlanStep,
    mode_key,
};
use super::shape::{self, Kind, Shape};
use super::transcript::{self, ask_face};
use super::{ChatView, ToolStatus, Turn, media, mode_label, skill_card};
use crate::chat::panes::proposal_lines;
use gertie_core::{MessageId, Plan, Role, SessionId, ToolCall};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// Desktop's initial page size (`RECENT_WINDOW` in `chat.rs`).
pub(crate) const STORED_PAGE_ROWS: usize = 400;

/// The last lines of an output a card carries, and the most characters.
/// The page refetches a running chat often, so a card never ships a whole
/// file; desktop has the rest.
const OUTPUT_LINES: usize = 60;
const OUTPUT_CHARS: usize = 2_000;
/// The most lines of a settled change's diff a card carries.
const DIFF_LINES: usize = 240;

/// One item in the words pane, matching `render_turn` in `transcript.rs`.
/// Every variant maps to something desktop renders on paper. `key` names
/// the item across refetches and pages, which `turn_index` does not: it
/// counts from the start of whichever page the item came in.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteFeedItem {
    User {
        key: String,
        turn_index: usize,
        text: String,
        checkpoint: bool,
    },
    Assistant {
        key: String,
        turn_index: usize,
        text: String,
        streaming: bool,
        /// Shown as it is, in the danger color, never as markdown.
        error: bool,
        marks: Vec<RemoteMark>,
    },
    Notice {
        key: String,
        turn_index: usize,
        /// Set for an edit to the plan, which reads from the right.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        text: String,
    },
    WorkTrace {
        key: String,
        turn_index: usize,
        parts: Vec<String>,
        failed: bool,
        live: bool,
        /// What the run is doing now, after its counts.
        #[serde(skip_serializing_if = "Option::is_none")]
        now: Option<String>,
        /// The step worth opening in the work pane.
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    /// Pictures a turn shows, under it. They stay when the work is open.
    Media {
        key: String,
        turn_index: usize,
        from_user: bool,
        images: Vec<RemoteImage>,
    },
    Seal {
        key: String,
        turn_index: usize,
        label: String,
        lines: Vec<String>,
        /// The memory entry's id, for one the work relied on.
        #[serde(skip_serializing_if = "Option::is_none")]
        badge: Option<String>,
        /// A file the entry cites changed since it was written.
        flagged: bool,
    },
    Card {
        key: String,
        turn_index: usize,
        card: Box<RemoteCard>,
    },
    LoadEarlier {
        key: String,
        before_message_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteImage {
    pub url: String,
    pub name: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteMark {
    pub number: usize,
    pub live: bool,
    pub tip: String,
    /// The step's first call, which names its row in the work pane.
    pub call_id: Option<String>,
}

/// One step in the Work pane's log, flattened from `LiveLine`.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkStep {
    pub key: String,
    pub number: Option<usize>,
    pub turn_index: Option<usize>,
    pub label: String,
    pub ending: String,
    pub state: String,
    pub detail: Option<String>,
    pub failed: bool,
    pub kind: String,
    /// Every call the step folds, oldest first: its cards, when opened.
    pub calls: Vec<String>,
    /// The rows of `calls`, which tell apart two calls with one id.
    pub rows: Vec<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkTurn {
    /// The question's feed item, or a name of its own for the steps of a
    /// turn whose question is on an earlier page.
    pub key: String,
    pub question: String,
    pub start_turn: usize,
    /// Oldest first.
    pub steps: Vec<RemoteWorkStep>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkPane {
    pub running: bool,
    /// The header's two lines (`work_headline` in `panes.rs`).
    pub headline: String,
    pub status: String,
    /// What is happening this moment, while the turn runs.
    pub now: Option<String>,
    pub verb: String,
    pub mood: String,
    /// The strip's words while the pane is folded.
    pub strip: String,
    /// The log, newest turn first, the running one included.
    pub turns: Vec<RemoteWorkTurn>,
    pub plan: Option<RemoteLivePlan>,
    pub plan_status: String,
}

/// Everything the page needs for one chat's words and work, layered beside
/// the `messages` and `cards` fields.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteDetailExtras {
    pub feed: Vec<RemoteFeedItem>,
    pub work: RemoteWorkPane,
    /// The transcript's last row while nothing else says what is going on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_row: Option<String>,
    pub has_earlier: bool,
    pub next_before_id: Option<u64>,
    /// Set for chats still only in the store: `session:<id>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    /// The files behind the feed's picture ids. The server serves these and
    /// nothing else, and the page never learns their paths.
    #[serde(skip)]
    pub media: Vec<(String, PathBuf)>,
}

/// `RemoteDetail` flattens these fields into the detail JSON itself so the
/// client reads `detail.feed`, `detail.work`, etc. alongside `detail.summary`.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteDetailEnvelope<T: Serialize> {
    #[serde(flatten)]
    pub inner: T,
    #[serde(flatten)]
    pub extras: RemoteDetailExtras,
}

/// One turn's rows, worked out once per build: its numbering, its lines in
/// the log, and the marks each of its paragraphs carries.
struct Span {
    start: usize,
    end: usize,
    shape: Shape,
    lines: Vec<LiveLine>,
    marks: HashMap<usize, Vec<(usize, bool)>>,
}

/// Inputs shared by live and stored chats.
pub(crate) struct FeedInputs<'a> {
    pub turns: &'a [Turn],
    /// The open chat these rows belong to. None for a stored one.
    pub view: Option<&'a ChatView>,
    pub workspace_root: &'a Path,
    pub verify: Option<&'a str>,
    pub streaming: bool,
    pub streaming_assistant: Option<usize>,
    pub steer_rows: &'a HashSet<MessageId>,
    pub tools: &'a gertie_core::agent_loop::ToolRegistry,
    pub broker_pending: &'a HashSet<u64>,
    pub pending_memory_apply: HashSet<String>,
    pub pending_memory_undo: HashSet<String>,
    pub plan: Option<Plan>,
    pub skill_changes: Option<&'a Arc<gertie_core::SkillChangeStore>>,
    /// Gertie's own check of the last turn, when it ran one.
    pub checked: Option<bool>,
    /// The pictures each turn shows.
    pub media: HashMap<usize, Vec<PathBuf>>,
    /// Memory the work relied on, by id: its words, and whether a file it
    /// cites has changed.
    pub memory: HashMap<String, (String, bool)>,
    pub has_earlier: bool,
    pub next_before_id: Option<u64>,
    spans: RefCell<HashMap<usize, Rc<Span>>>,
    patches: RefCell<HashMap<usize, Option<crate::diff::Patch>>>,
}

/// Pure twin of `ChatView::opens_turn`.
pub(crate) fn opens_turn(turn: &Turn, steer_rows: &HashSet<MessageId>) -> bool {
    match turn {
        Turn::Message {
            role: Role::User,
            db_id,
            text,
        } => {
            !db_id.is_some_and(|id| steer_rows.contains(&id))
                && gertie_core::plan::edit_words(text).is_none()
        }
        _ => false,
    }
}

/// Pure twin of `ChatView::span_around`: the rows after the question at or
/// before `index`, up to the next one.
pub(crate) fn span_around(
    turns: &[Turn],
    index: usize,
    steer_rows: &HashSet<MessageId>,
) -> (usize, usize) {
    let start = turns[..index.min(turns.len())]
        .iter()
        .rposition(|turn| opens_turn(turn, steer_rows))
        .map_or(0, |at| at + 1);
    let end = turns[start..]
        .iter()
        .position(|turn| opens_turn(turn, steer_rows))
        .map_or(turns.len(), |at| start + at);
    (start, end)
}

/// Pure twin of `ChatView::latest_span`.
fn latest_span(turns: &[Turn], streaming: bool, steer_rows: &HashSet<MessageId>) -> (usize, usize) {
    let live = turns.iter().rposition(|turn| {
        matches!(
            turn,
            Turn::Tool {
                status: ToolStatus::Running | ToolStatus::Pending(_),
                ..
            }
        )
    });
    match live {
        Some(index) if streaming => span_around(turns, index, steer_rows),
        _ => span_around(turns, turns.len(), steer_rows),
    }
}

/// Pure twin of `ChatView::numbered_shape`: a pending call takes a number
/// whatever its kind, unless it is answered in the words.
pub(crate) fn numbered_shape(
    turns: &[Turn],
    start: usize,
    end: usize,
    verify: Option<&str>,
) -> Shape {
    let mut numbering = shape::Numbering::default();
    let items = turns[start..end]
        .iter()
        .enumerate()
        .filter_map(|(offset, turn)| match turn {
            Turn::Tool { call, status, .. } => {
                let kind = shape::kind_of(&call.name, &call.arguments, verify);
                let pending = matches!(status, ToolStatus::Pending(_))
                    && !matches!(kind, Kind::Ask | Kind::Memory | Kind::Plan);
                let number = (kind.numbered() || pending)
                    .then(|| numbering.next(kind, shape::path_of(&call.arguments).as_deref()));
                Some(shape::Item {
                    index: start + offset,
                    kind,
                    number,
                })
            }
            _ => None,
        })
        .collect();
    Shape { items }
}

/// Pure twin of `ChatView::mark_anchor`, inside one span.
fn mark_anchor(turns: &[Turn], start: usize, end: usize, call: usize) -> Option<usize> {
    let has_words = |index: &usize| {
        matches!(
            &turns[*index],
            Turn::Message { role: Role::Assistant, text, .. } if !text.trim().is_empty()
        )
    };
    (start..call)
        .rev()
        .find(has_words)
        .or_else(|| (call + 1..end).find(has_words))
}

/// A name for a row that holds across refetches and pages.
fn turn_key(index: usize, turn: &Turn) -> String {
    match turn {
        Turn::Message {
            db_id: Some(id), ..
        } => format!("m{}", id.0),
        Turn::Tool { call, db_id, .. } => match db_id {
            Some(id) => format!("m{}", id.0),
            None => format!("c{}-{index}", call.id),
        },
        _ => format!("t{index}"),
    }
}

/// A picture's id in `/api/media/{id}`: its path, unreadable.
pub(crate) fn media_id(path: &Path) -> String {
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl FeedInputs<'_> {
    fn is_waiting(&self) -> bool {
        self.turns.iter().any(|turn| {
            matches!(
                turn,
                Turn::Tool {
                    status: ToolStatus::Pending(_),
                    ..
                }
            )
        })
    }

    /// The diff a write or edit card shows. A stored write has no
    /// before-content to compare with, so its file reads as all new, never
    /// against a file that has moved on since.
    fn patch(&self, index: usize, call: &ToolCall) -> Option<crate::diff::Patch> {
        if call.name != "edit_file" && call.name != "write_file" {
            return None;
        }
        if let Some(view) = self.view {
            return view.patch_for(index, call);
        }
        self.patches
            .borrow_mut()
            .entry(index)
            .or_insert_with(|| transcript::diff_data(call, None))
            .clone()
    }

    /// The span's lines in the log, as desktop words them.
    fn lines(&self, start: usize, end: usize, shape: &Shape) -> Vec<LiveLine> {
        if let Some(view) = self.view {
            let (live_start, _) = latest_span(self.turns, self.streaming, self.steer_rows);
            return view.live_lines(&WorkView {
                start,
                end,
                shape: shape.clone(),
                running: self.streaming && start == live_start,
            });
        }
        live::live_lines_for(
            self.turns,
            shape,
            self.verify,
            &[],
            &|_, call, live, waiting| live::step_label(&call.name, &call.arguments, live, waiting),
            &|_, kind, name, result| {
                if name == "bash" {
                    live::command_ending(kind, result)
                } else {
                    crate::tools_ui::result_summary(name, result)
                }
            },
            &|index, call| {
                self.patch(index, call)
                    .map(|patch| format!("+{} −{}", patch.adds, patch.removes))
            },
            &|index| {
                self.turns[start..index]
                    .iter()
                    .rev()
                    .find_map(|turn| match turn {
                        Turn::Message {
                            role: Role::Assistant,
                            text,
                            ..
                        } if !text.trim().is_empty() && !text.contains("[error]") => {
                            let sentence = shape::first_sentence(text);
                            (!sentence.is_empty()).then_some(sentence)
                        }
                        _ => None,
                    })
                    .map(|why| why.trim_end_matches(['.', ':']).to_string())
            },
            &|_| None,
        )
    }

    /// The turn around `index`, worked out once.
    fn span(&self, index: usize) -> Rc<Span> {
        let (start, end) = span_around(self.turns, index, self.steer_rows);
        if let Some(span) = self.spans.borrow().get(&start) {
            return span.clone();
        }
        let shape = numbered_shape(self.turns, start, end, self.verify);
        let mut marks: HashMap<usize, Vec<(usize, bool)>> = HashMap::new();
        for item in &shape.items {
            let Some(number) = item.number else { continue };
            let Some(anchor) = mark_anchor(self.turns, start, end, item.index) else {
                continue;
            };
            let live = matches!(
                &self.turns[item.index],
                Turn::Tool {
                    status: ToolStatus::Running | ToolStatus::Pending(_),
                    ..
                }
            );
            let marks = marks.entry(anchor).or_default();
            match marks.iter_mut().find(|(seen, _)| *seen == number) {
                Some((_, was_live)) => *was_live |= live,
                None => marks.push((number, live)),
            }
        }
        let span = Rc::new(Span {
            start,
            end,
            lines: self.lines(start, end, &shape),
            shape,
            marks,
        });
        self.spans.borrow_mut().insert(start, span.clone());
        span
    }

    /// Pure twin of `ChatView::work_view`: the running turn, else the latest
    /// that did work.
    fn work_span(&self) -> Rc<Span> {
        let (latest, _) = latest_span(self.turns, self.streaming, self.steer_rows);
        let span = self.span(latest);
        if self.streaming || !span.shape.chat_only() {
            return span;
        }
        let mut cursor = span.start;
        while cursor > 1 {
            // Its question is the row before it; the turn before that one
            // ends there.
            let earlier = self.span(cursor - 2);
            if !earlier.shape.chat_only() {
                return earlier;
            }
            if earlier.start == 0 {
                break;
            }
            cursor = earlier.start;
        }
        span
    }

    fn call_id(&self, index: usize) -> Option<String> {
        match self.turns.get(index) {
            Some(Turn::Tool { call, .. }) => Some(call.id.clone()),
            _ => None,
        }
    }

    /// The marks that end a paragraph, each with its step's words as a tip.
    /// The number a row's call carries.
    pub(crate) fn mark(&self, index: usize) -> Option<usize> {
        self.span(index).shape.number_at(index)
    }

    fn marks(&self, index: usize) -> Vec<RemoteMark> {
        let span = self.span(index);
        let Some(marks) = span.marks.get(&index) else {
            return Vec::new();
        };
        marks
            .iter()
            .map(|&(number, live)| {
                let words: Vec<String> = span
                    .lines
                    .iter()
                    .filter(|line| line.number == Some(number))
                    .map(LiveLine::words)
                    .collect();
                RemoteMark {
                    number,
                    live,
                    tip: format!("{number}. {}", words.join("; ")),
                    call_id: span
                        .shape
                        .group(number)
                        .first()
                        .and_then(|item| self.call_id(item.index)),
                }
            })
            .collect()
    }

    fn images(&self, index: usize) -> Vec<RemoteImage> {
        let Some(paths) = self.media.get(&index) else {
            return Vec::new();
        };
        paths
            .iter()
            .map(|path| {
                // The time it changed is part of the address: a drawing
                // that is redrawn in place is fetched again.
                let changed = std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |at| at.as_millis());
                let size = match self.view {
                    Some(view) => view.media_size(path),
                    None => gertie_tools::show::image_size(path),
                };
                RemoteImage {
                    url: format!("/api/media/{}?v={changed}", media_id(path)),
                    name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    width: size.map(|size| size.0),
                    height: size.map(|size| size.1),
                }
            })
            .collect()
    }

    /// The files behind the feed's pictures.
    fn media_files(&self) -> Vec<(String, PathBuf)> {
        self.media
            .values()
            .flatten()
            .map(|path| (media_id(path), path.clone()))
            .collect()
    }
}

/// An output as an opened step shows it (`output_lines` in `live.rs`): its
/// last lines, without the tool's own exit line, which the step says.
fn kept_output(result: &str) -> String {
    let lines: Vec<&str> = result
        .lines()
        .enumerate()
        .filter(|(at, line)| *at > 0 || !line.starts_with("exit exit "))
        .map(|(_, line)| line)
        .collect();
    // From the end, and only what is kept is cleaned: this runs for every
    // finished call of a long chat, on the thread that draws.
    let mut skipped = lines.len();
    let mut chars = 0;
    let mut tail = Vec::new();
    for line in lines.iter().rev().take(OUTPUT_LINES) {
        let line = gertie_core::strip_invisible(line);
        chars += line.chars().count() + 1;
        if chars > OUTPUT_CHARS + 1 && !tail.is_empty() {
            break;
        }
        tail.push(line);
        skipped -= 1;
    }
    tail.reverse();
    let mut kept = tail.join("\n");
    // One line longer than the cap: its start says what it is.
    if kept.chars().count() > OUTPUT_CHARS {
        kept = kept.chars().take(OUTPUT_CHARS).collect::<String>() + "…";
    }
    match skipped {
        0 => kept,
        1 => format!("… 1 earlier line\n{kept}"),
        skipped => format!("… {skipped} earlier lines\n{kept}"),
    }
}

/// What a question's answer was, from the words the loop hands the model.
fn ask_outcome(result: &str) -> String {
    if result.starts_with("the user dismissed the question") {
        "Dismissed".into()
    } else if result == "the user did not answer" || result == "the ask went unanswered" {
        "Not answered".into()
    } else {
        gertie_core::strip_invisible(result)
    }
}

/// Pure card gate. Identical rules to `ChatView::remote_card_gate`, with the
/// two local state sets passed in so stored sessions (empty sets) never claim
/// a local-only card is answerable.
pub fn card_gate(
    call: &ToolCall,
    status: &ToolStatus,
    broker_pending: &HashSet<u64>,
    pending_memory_apply: &HashSet<String>,
    pending_memory_undo: &HashSet<String>,
    tools: &gertie_core::agent_loop::ToolRegistry,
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
            if *id < 0x8000_0000_0000_0000 && broker_pending.contains(id) {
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
            if pending_memory_apply.contains(&call.id) || pending_memory_undo.contains(&call.id) {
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
            if *id < 0x8000_0000_0000_0000 && broker_pending.contains(id) {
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
            let Some(tool) = tools.get(&call.name) else {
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
            if broker_pending.contains(id) {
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

/// A diff's lines. What is being approved shows whole; a settled change is a
/// reminder, cut in both directions, and says so.
fn patch_lines(
    patch: Option<crate::diff::Patch>,
    settled: bool,
) -> (Vec<RemoteDiffLine>, usize, usize, usize) {
    let Some(patch) = patch else {
        return (Vec::new(), 0, 0, 0);
    };
    let adds = patch.adds;
    let removes = patch.removes;
    let shown = if settled { DIFF_LINES } else { usize::MAX };
    let omitted = patch.omitted + patch.lines.len().saturating_sub(shown);
    let lines = patch
        .lines
        .into_iter()
        .take(shown)
        .map(|line| {
            let (kind, text) = match line {
                crate::diff::Line::Add(t) => ("add", t),
                crate::diff::Line::Remove(t) => ("remove", t),
                crate::diff::Line::Same(t) => ("same", t),
            };
            RemoteDiffLine {
                kind: kind.to_string(),
                text: if settled && text.chars().count() > 400 {
                    gertie_core::agent::sanitize_untrusted(&text, 400) + "…"
                } else {
                    gertie_core::agent::sanitize_untrusted(&text, usize::MAX)
                },
            }
        })
        .collect();
    (lines, adds, removes, omitted)
}

/// A plan card's steps: the plan as it stands, with the person's edits, or
/// what the call wrote when there is none.
fn plan_steps(arguments: &str, plan: Option<&Plan>) -> Vec<RemotePlanStep> {
    if let Some(plan) = plan {
        return remote_plan(plan).steps;
    }
    Plan::replay(None, [(gertie_core::PLAN_TOOL, "", arguments, "")])
        .map(|plan| remote_plan(&plan).steps)
        .unwrap_or_default()
}

/// The change a call proposed, when it did: `ChatView::skill_change_at`.
fn skill_change_id(turn: &Turn) -> Option<gertie_core::ChangeId> {
    match turn {
        Turn::Tool {
            call,
            status: ToolStatus::Done(result),
            ..
        } if call.name == gertie_tools::skills::PROPOSE_SKILL => {
            gertie_tools::skills::proposed_change(result)
        }
        _ => None,
    }
}

/// A proposed skill as `render_skill_card` shows it: a card while it waits,
/// one quiet line once answered. Reading the card's diffs would mark them
/// as reviewed, which only desktop's card may do, so this names the files.
fn skill_item(inputs: &FeedInputs<'_>, index: usize, id: gertie_core::ChangeId) -> RemoteFeedItem {
    let turn = &inputs.turns[index];
    let notice = |text: String| RemoteFeedItem::Notice {
        key: turn_key(index, turn),
        turn_index: index,
        title: None,
        text,
    };
    let Some(store) = inputs.skill_changes else {
        return notice("A proposed skill. Gertie on your computer has it.".into());
    };
    let Some(change) = store.change(id).ok().flatten() else {
        return notice("A proposed skill, no longer on record".into());
    };
    let Turn::Tool { call, status, .. } = turn else {
        return notice(String::new());
    };
    if !skill_card::waits(&change) {
        let name = &change.skill;
        return notice(if change.outcome == gertie_core::Outcome::Rejected {
            format!("Skill let go: {name}")
        } else if change.is_rolled_back() {
            format!("Skill saved, then undone: {name}")
        } else {
            format!("Skill saved: {name}. {}", skill_card::destination(&change))
        });
    }
    let mut card = build_card(inputs, index, call, status);
    card.label = if skill_card::refines(&change) {
        format!("Gertie wants to change the skill {}", change.skill)
    } else {
        format!("Gertie wants to keep a new skill, {}", change.skill)
    };
    card.status = "pending".into();
    card.outcome = None;
    card.summary = String::new();
    card.arguments = String::new();
    card.lines = [
        Some(change.reason.clone()),
        Some(skill_card::destination(&change)),
        skill_card::source(&change),
        (change.source_kind == gertie_core::SourceKind::Url)
            .then(|| "This came from the web, so read it closely.".to_string()),
    ]
    .into_iter()
    .flatten()
    .chain(change.files.iter().map(|file| file.path.clone()))
    .collect();
    RemoteFeedItem::Card {
        key: turn_key(index, turn),
        turn_index: index,
        card: Box::new(card),
    }
}

pub(crate) fn build_card(
    inputs: &FeedInputs<'_>,
    index: usize,
    call: &ToolCall,
    status: &ToolStatus,
) -> RemoteCard {
    let kind = shape::kind_of(&call.name, &call.arguments, inputs.verify);
    let settled = matches!(status, ToolStatus::Done(_));
    let action = crate::tools_ui::action_label(&call.name, &call.arguments, !settled);
    let label = match (call.name.as_str(), status) {
        (gertie_core::PLAN_TOOL, ToolStatus::Pending(_)) => "Start this plan?".to_string(),
        ("memory_proposal", _) => "Gertie wants to remember".to_string(),
        (_, ToolStatus::Pending(_)) => action.trim_end_matches('…').to_string(),
        _ => action,
    };
    let (status_name, result) = match status {
        ToolStatus::Pending(_) => ("pending", None),
        ToolStatus::Running => ("running", None),
        ToolStatus::Done(result) => ("done", Some(result)),
    };
    let failed = result.is_some_and(|result| panes::result_failed(result));
    let outcome = result.map(|result| {
        if call.name == "ask_user" {
            ask_outcome(result)
        } else {
            kept_output(result)
        }
    });
    let summary = match result {
        Some(result) if call.name == "bash" => live::command_ending(kind, result),
        Some(result) => crate::tools_ui::result_summary(&call.name, result),
        None => String::new(),
    };
    // A change that did not land changed nothing: no diff to show.
    let patch = (!failed).then(|| inputs.patch(index, call)).flatten();
    let (diff, diff_adds, diff_removes, diff_omitted) = patch_lines(patch, settled);
    let ask = (call.name == "ask_user").then(|| ask_face(call)).flatten();
    let (ask_question, ask_options, ask_allow_custom) = match ask {
        Some(face) => (Some(face.question), face.options, face.allow_custom),
        None => (None, Vec::new(), false),
    };
    let memory = call.name == "memory_proposal";
    let memory_lines = if memory {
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
        plan_steps(&call.arguments, inputs.plan.as_ref().filter(|_| !settled))
    } else {
        Vec::new()
    };
    let (remote_answerable, read_only_reason, card_kind) = card_gate(
        call,
        status,
        inputs.broker_pending,
        &inputs.pending_memory_apply,
        &inputs.pending_memory_undo,
        inputs.tools,
    );
    let risk = match call.name.as_str() {
        "nostr_post" => transcript::NOSTR_WARNING.to_string(),
        gertie_core::PLAN_TOOL if !settled => match plan_steps.len() {
            1 => "1 step. Nothing has changed yet.".to_string(),
            steps => format!("{steps} steps. Nothing has changed yet."),
        },
        "memory_proposal" if inputs.pending_memory_undo.contains(&call.id) => {
            "Already kept. Letting it go takes it back out.".to_string()
        }
        "memory_proposal" if call.arguments.contains("untrusted web content") => {
            "This chat read the web, so read it closely.".to_string()
        }
        "memory_proposal"
        | "propose_skill"
        | "ask_user"
        | "mode_confirm"
        | gertie_core::PLAN_TOOL => String::new(),
        _ if inputs
            .tools
            .get(call.name.as_str())
            .is_some_and(|tool| tool.mutates() || tool.asks()) =>
        {
            super::approval::what_it_does(call).to_string()
        }
        _ => String::new(),
    };
    let cards = inputs.view.and_then(|view| view.cards_to_start(call));
    let words = super::approval::exact_words(call, cards);
    // Only what is being approved ships whole.
    let cut = |text: String| {
        if settled && text.chars().count() > OUTPUT_CHARS {
            text.chars().take(OUTPUT_CHARS).collect::<String>() + "…"
        } else {
            text
        }
    };
    let lines = match transcript::nostr_post_words(call) {
        Some((what, text)) => std::iter::once(what).chain(text).collect(),
        None => Vec::new(),
    };
    let stale = inputs
        .view
        .is_some_and(|view| view.stale_calls.contains(&call.id));
    RemoteCard {
        turn_index: index,
        call_id: call.id.clone(),
        ask_id: match status {
            ToolStatus::Pending(id) => Some(super::remote::ask_key(*id)),
            _ => None,
        },
        name: call.name.clone(),
        risk,
        label: gertie_core::strip_invisible(&label),
        kind: format!("{kind:?}").to_lowercase(),
        status: status_name.into(),
        failed,
        outcome,
        summary,
        arguments: words.rest.filter(|_| !settled).unwrap_or_default(),
        exact: words.text.map(cut),
        exact_is_command: words.command,
        number: inputs.span(index).shape.number_at(index),
        worker: matches!(
            inputs.turns.get(index),
            Some(Turn::Tool { worker: true, .. })
        ),
        note: match (stale, !settled && super::approval::hides_characters(call)) {
            (true, _) => Some(
                "This file changed after Gertie proposed this, while the app was closed. Check \
                 the change still makes sense."
                    .to_string(),
            ),
            (_, true) => Some(super::approval::HIDDEN_CHARACTERS.to_string()),
            _ => None,
        },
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
        remote_answerable,
        read_only_reason,
        card_kind,
    }
}

/// An answered proposal, in the words (`render_proposal_seal`). One still
/// waiting is a card instead.
fn proposal_seal(
    index: usize,
    turn: &Turn,
    call: &ToolCall,
    status: &ToolStatus,
) -> RemoteFeedItem {
    let label = match status {
        ToolStatus::Done(result) if result == panes::PROPOSAL_KEPT => "Remembered:",
        ToolStatus::Done(result) if result == panes::PROPOSAL_LET_GO => "Let go:",
        _ => "Worth remembering:",
    };
    RemoteFeedItem::Seal {
        key: turn_key(index, turn),
        turn_index: index,
        label: label.to_string(),
        lines: proposal_lines(&call.arguments)
            .into_iter()
            .take(6)
            .map(|line| line.text)
            .collect(),
        badge: None,
        flagged: false,
    }
}

/// What the work relied on, the first time it shows up
/// (`render_memory_seals`).
fn memory_seals(
    inputs: &FeedInputs<'_>,
    index: usize,
    result: &str,
    seen: &mut HashSet<String>,
) -> Vec<RemoteFeedItem> {
    const SHOWN: usize = 3;
    let key = turn_key(index, &inputs.turns[index]);
    let fresh: Vec<(String, &(String, bool))> = super::status::memory_hit_ids(result)
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .filter_map(|id| inputs.memory.get(&id).map(|row| (id, row)))
        .collect();
    let more = fresh.len().saturating_sub(SHOWN);
    let mut items: Vec<RemoteFeedItem> = fresh
        .into_iter()
        .take(SHOWN)
        .map(|(id, (text, flagged))| RemoteFeedItem::Seal {
            key: format!("{key}-{id}"),
            turn_index: index,
            label: "remembered, and relied on".into(),
            lines: vec![text.clone()],
            badge: Some(id),
            flagged: *flagged,
        })
        .collect();
    if more > 0 {
        items.push(RemoteFeedItem::Notice {
            key: format!("{key}-more"),
            turn_index: index,
            title: None,
            text: format!("and {more} more remembered"),
        });
    }
    items
}

/// The words' trace of a run of steps (`render_work_line`), or None when
/// the row does not start one.
fn work_trace(inputs: &FeedInputs<'_>, index: usize) -> Option<RemoteFeedItem> {
    let turns = inputs.turns;
    let run = match inputs.view {
        Some(view) => view.step_run(index),
        None => live::step_run_in(turns, index, &|call| {
            shape::kind_of(&call.name, &call.arguments, inputs.verify)
        }),
    }?;
    let counts = match inputs.view {
        Some(view) => view.step_counts(run.clone()),
        None => live::step_counts_in(turns, run.clone(), inputs.verify),
    };
    let failed = counts.failed > 0;
    let mut parts: Vec<String> = counts.parts().into_iter().map(|(text, _)| text).collect();
    let now = inputs.view.and_then(|view| view.work_line_doing(&run));
    if parts.is_empty() && now.is_none() {
        parts.push("Working…".into());
    }
    // What failed, else the first step that did something, else the first.
    let step = |wanted: &dyn Fn(Kind, &ToolStatus) -> bool| {
        turns[run.clone()].iter().find_map(|turn| match turn {
            Turn::Tool { call, status, .. } => {
                let kind = shape::kind_of(&call.name, &call.arguments, inputs.verify);
                (kind.numbered() && wanted(kind, status)).then(|| call.id.clone())
            }
            _ => None,
        })
    };
    let call_id = step(
        &|_, status| matches!(status, ToolStatus::Done(result) if panes::result_failed(result)),
    )
    .or_else(|| step(&|kind, _| kind != Kind::Explore))
    .or_else(|| step(&|_, _| true));
    Some(RemoteFeedItem::WorkTrace {
        key: format!("{}-run", turn_key(index, &turns[index])),
        turn_index: index,
        parts,
        failed,
        live: now.is_some(),
        now,
        call_id,
    })
}

/// The words pane, in `render_turn`'s order of cases.
pub(crate) fn build_feed(inputs: &FeedInputs<'_>) -> Vec<RemoteFeedItem> {
    let mut feed = Vec::new();
    if inputs.has_earlier
        && let Some(before) = inputs.next_before_id
    {
        feed.push(RemoteFeedItem::LoadEarlier {
            key: "earlier".into(),
            before_message_id: before,
        });
    }
    let mut seen_memory = HashSet::new();
    for (index, turn) in inputs.turns.iter().enumerate() {
        let key = turn_key(index, turn);
        let images = inputs.images(index);
        let mut from_user = false;
        match turn {
            Turn::LoadEarlier => {}
            Turn::Message {
                role: Role::User,
                text,
                ..
            } => {
                if let Some(words) = gertie_core::plan::edit_words(text) {
                    feed.push(RemoteFeedItem::Notice {
                        key,
                        turn_index: index,
                        title: Some("You edited the plan".into()),
                        text: words.replace('`', ""),
                    });
                    continue;
                }
                from_user = true;
                let mut words = super::display_text(text);
                // The pictures say what was attached.
                if !images.is_empty()
                    && words.ends_with(']')
                    && let Some(at) = words.rfind("[attached: ")
                {
                    words.truncate(at);
                    words.truncate(words.trim_end().len());
                }
                if !words.is_empty() {
                    feed.push(RemoteFeedItem::User {
                        key,
                        turn_index: index,
                        text: crate::issues::folded(&words),
                        checkpoint: opens_turn(turn, inputs.steer_rows),
                    });
                }
            }
            Turn::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                let streaming = inputs.streaming_assistant == Some(index);
                if text.trim().is_empty() && !streaming {
                    continue;
                }
                let words = media::reply_images(text, inputs.workspace_root).0;
                let marks = inputs.marks(index);
                if streaming || !marks.is_empty() || !words.trim().is_empty() {
                    feed.push(RemoteFeedItem::Assistant {
                        key,
                        turn_index: index,
                        text: gertie_core::strip_invisible(&words),
                        streaming,
                        error: text.contains("[error]"),
                        marks,
                    });
                }
            }
            Turn::Message {
                role: Role::System,
                text,
                ..
            } => feed.push(RemoteFeedItem::Notice {
                key,
                turn_index: index,
                title: None,
                text: gertie_core::strip_invisible(text),
            }),
            Turn::Message { .. } => {}
            Turn::Tool { call, status, .. } => {
                if let Some(id) = skill_change_id(turn) {
                    feed.push(skill_item(inputs, index, id));
                    continue;
                }
                let card = || RemoteFeedItem::Card {
                    key: key.clone(),
                    turn_index: index,
                    card: Box::new(build_card(inputs, index, call, status)),
                };
                let pending = matches!(status, ToolStatus::Pending(_));
                match shape::kind_of(&call.name, &call.arguments, inputs.verify) {
                    Kind::Ask => feed.push(card()),
                    Kind::Plan if !pending => {}
                    Kind::Memory if call.name == "memory_proposal" && !pending => {
                        feed.push(proposal_seal(index, turn, call, status));
                    }
                    Kind::Memory if call.name != "memory_proposal" => {
                        if let ToolStatus::Done(result) = status {
                            feed.extend(memory_seals(inputs, index, result, &mut seen_memory));
                        }
                    }
                    _ if pending => feed.push(card()),
                    _ => feed.extend(work_trace(inputs, index)),
                }
            }
        }
        if !images.is_empty() {
            feed.push(RemoteFeedItem::Media {
                key: format!("{}-media", turn_key(index, turn)),
                turn_index: index,
                from_user,
                images,
            });
        }
    }
    feed
}

fn work_step(inputs: &FeedInputs<'_>, span: &Span, line: &LiveLine) -> RemoteWorkStep {
    let (state, ending) = match &line.ending {
        Ending::Writing => ("writing", "writing…".to_string()),
        Ending::Next => ("next", "next".to_string()),
        Ending::Running => ("running", "running…".to_string()),
        Ending::Waiting => ("waiting", "waiting on you".to_string()),
        Ending::Done(summary) => ("done", summary.clone()),
        Ending::Failed(summary) => ("failed", summary.clone()),
    };
    let own = line.index.and_then(|index| inputs.call_id(index));
    // A file's earlier edits and a run of looking share one number, and
    // open together.
    let rows: Vec<usize> = match (line.number, line.index) {
        (Some(number), Some(_)) => span
            .shape
            .group(number)
            .iter()
            .map(|item| item.index)
            .collect(),
        _ => line.index.into_iter().collect(),
    };
    let calls = rows
        .iter()
        .filter_map(|index| inputs.call_id(*index))
        .collect();
    let kind = line
        .index
        .and_then(|index| span.shape.items.iter().find(|item| item.index == index))
        .map(|item| format!("{:?}", item.kind).to_lowercase())
        .unwrap_or_default();
    RemoteWorkStep {
        key: own.unwrap_or_else(|| line.key.clone()),
        number: line.number,
        turn_index: line.index,
        label: line.label.clone(),
        ending,
        state: state.into(),
        detail: line.detail.clone(),
        failed: state == "failed",
        kind,
        calls,
        rows,
    }
}

/// Pure twin of `ChatView::check_verdict`, past Gertie's own check.
fn check_verdict(inputs: &FeedInputs<'_>, shape: &Shape) -> Option<bool> {
    if let Some(passed) = inputs.checked {
        return Some(passed);
    }
    let last_edit = shape
        .items
        .iter()
        .filter(|item| item.kind == Kind::Edit)
        .map(|item| item.index)
        .max()
        .unwrap_or(0);
    let mut verdict = None;
    for item in &shape.items {
        if item.kind != Kind::Check || item.index <= last_edit {
            continue;
        }
        if let Some(Turn::Tool {
            status: ToolStatus::Done(result),
            ..
        }) = inputs.turns.get(item.index)
        {
            let failed = panes::result_failed(result)
                || panes::test_counts(result).is_some_and(|(_, failed)| failed > 0);
            verdict = Some(verdict.unwrap_or(false) || !failed);
        }
    }
    verdict
}

/// Files a span changed and read (`ChatView::touch_counts`).
fn touch_counts(inputs: &FeedInputs<'_>, span: &Span) -> (usize, usize) {
    if let Some(view) = inputs.view {
        return view.touch_counts(span.start, span.end);
    }
    let mut facts = super::status::StatusFacts::default();
    for turn in &inputs.turns[span.start..span.end] {
        if let Turn::Tool {
            call,
            status: ToolStatus::Done(result),
            ..
        } = turn
        {
            facts.fold_tool(&call.name, &call.arguments, result, inputs.workspace_root);
        }
    }
    let changed = facts
        .touched
        .iter()
        .filter(|(_, touch)| *touch == super::status::Touch::Edited)
        .count();
    (changed, facts.touched.len() - changed)
}

/// The work pane's two header lines, as `work_headline` words them.
fn headline(inputs: &FeedInputs<'_>, span: &Span, changed: usize, read: usize) -> (String, String) {
    let waiting = |memory: bool, turns: &[Turn]| {
        turns
            .iter()
            .filter(|turn| match turn {
                Turn::Tool {
                    call,
                    status: ToolStatus::Pending(_),
                    ..
                } if memory => call.name == "memory_proposal",
                Turn::Tool {
                    call,
                    status: ToolStatus::Pending(_),
                    ..
                } => !matches!(
                    shape::kind_of(&call.name, &call.arguments, inputs.verify),
                    Kind::Ask | Kind::Memory | Kind::Plan
                ),
                _ => false,
            })
            .count()
    };
    match waiting(false, &inputs.turns[span.start..span.end]) {
        0 => {}
        1 => {
            return (
                "Waiting on you".into(),
                "1 step needs an answer before the turn continues".into(),
            );
        }
        steps => {
            return (
                "Waiting on you".into(),
                format!("{steps} steps need an answer before the turn continues"),
            );
        }
    }
    if !inputs.streaming {
        match waiting(true, inputs.turns) {
            0 => {}
            1 => {
                return (
                    "Waiting on you".into(),
                    "1 memory needs an answer before it is kept".into(),
                );
            }
            memories => {
                return (
                    "Waiting on you".into(),
                    format!("{memories} memories need an answer before they are kept"),
                );
            }
        }
    }
    let verdict = check_verdict(inputs, &span.shape);
    let steps = span.shape.marks().len();
    let first = if (steps, changed) != (0, 0) {
        let words = panes::step_words(steps, changed).join(", ");
        if changed > 0 {
            format!("{words} changed")
        } else {
            words
        }
    } else {
        match (verdict, read) {
            (Some(true), _) => "The check passed.".into(),
            (Some(false), _) => "The check failed.".into(),
            (None, 0) => "A reply, no work.".into(),
            (None, 1) => "1 file read.".into(),
            (None, read) => format!("{read} files read."),
        }
    };
    let mut status = Vec::new();
    if let Some(passed) = verdict {
        status.push(format!(
            "check {}",
            if passed { "passed" } else { "failed" }
        ));
    }
    let failed = span
        .shape
        .items
        .iter()
        .filter(|item| matches!(item.kind, Kind::Check | Kind::Run))
        .filter(|item| {
            matches!(&inputs.turns[item.index], Turn::Tool { status: ToolStatus::Done(result), .. }
                if panes::result_failed(result))
        })
        .count();
    match failed {
        0 => {}
        1 => status.push("1 command failed".into()),
        failed => status.push(format!("{failed} commands failed")),
    }
    (first, status.join(" · "))
}

/// A stored chat's face: how its last turn ended (`ChatView::seam_state`).
fn resting_mood(inputs: &FeedInputs<'_>) -> (Mood, &'static str) {
    if inputs.turns.is_empty() {
        return (Mood::Ready, "ready");
    }
    let span = inputs.span(inputs.turns.len());
    let ended_on = |mark: &str| {
        inputs.turns[span.start..span.end].iter().any(|turn| {
            matches!(turn, Turn::Message { role: Role::Assistant, text, .. } if text.contains(mark))
        })
    };
    if ended_on("[error]") {
        (Mood::Sad, "stopped")
    } else if ended_on("[cut off]") {
        (Mood::Sad, "cut off")
    } else if ended_on(&format!(
        "[paused] {}",
        gertie_core::failures::STUCK_OPENING
    )) {
        (Mood::Sad, "stuck")
    } else if check_verdict(inputs, &span.shape) == Some(false) {
        (Mood::Sad, "check failed")
    } else {
        (Mood::Happy, "done")
    }
}

pub(crate) fn remote_plan(plan: &Plan) -> RemoteLivePlan {
    RemoteLivePlan {
        headline: plan.headline.clone(),
        steps: plan
            .steps
            .iter()
            .map(|step| RemotePlanStep {
                text: step.text.clone(),
                state: step.state.words().to_string(),
                crossed: step.crossed,
            })
            .collect(),
    }
}

/// The work pane: `session_log` and the header over it.
pub(crate) fn build_work_pane(inputs: &FeedInputs<'_>) -> RemoteWorkPane {
    let turns = inputs.turns;
    let span = inputs.work_span();
    let (changed, read) = touch_counts(inputs, &span);
    let (headline, status) = headline(inputs, &span, changed, read);
    let steps_of = |span: &Span| {
        span.lines
            .iter()
            .map(|line| work_step(inputs, span, line))
            .collect::<Vec<_>>()
    };
    let mut log = Vec::new();
    // The tail of a turn whose question is on an earlier page.
    if !turns
        .first()
        .is_some_and(|turn| opens_turn(turn, inputs.steer_rows))
    {
        let head = inputs.span(0);
        let steps = steps_of(&head);
        if let Some(first) = steps.first() {
            log.push(RemoteWorkTurn {
                key: format!("before-{}", first.key),
                question: String::new(),
                start_turn: 0,
                steps,
            });
        }
    }
    for (question, turn) in turns.iter().enumerate() {
        if !opens_turn(turn, inputs.steer_rows) {
            continue;
        }
        let Turn::Message { text, .. } = turn else {
            continue;
        };
        let words = super::display_text(text);
        log.push(RemoteWorkTurn {
            key: turn_key(question, turn),
            question: words
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(160)
                .collect(),
            start_turn: question,
            steps: steps_of(&inputs.span(question + 1)),
        });
    }
    log.reverse();
    // Some models number their calls anew each run, so an id can come back
    // in a later turn. Each row still needs a name of its own.
    let mut seen: HashMap<String, usize> = HashMap::new();
    for step in log.iter_mut().rev().flat_map(|turn| &mut turn.steps) {
        let times = seen.entry(step.key.clone()).or_default();
        *times += 1;
        if *times > 1 {
            step.key = format!("{}-{times}", step.key);
        }
    }

    let (mood, verb) = match inputs.view {
        Some(view) => {
            let seam = view.seam_state();
            (seam.mood, seam.verb)
        }
        None => resting_mood(inputs),
    };
    let now = inputs.view.filter(|_| inputs.streaming).map(|view| {
        view.now_text(&WorkView {
            start: span.start,
            end: span.end,
            shape: span.shape.clone(),
            running: true,
        })
    });
    RemoteWorkPane {
        running: inputs.streaming,
        headline,
        status,
        now: now.filter(|_| !inputs.is_waiting()),
        verb: verb.to_string(),
        mood: mood_name(mood).to_string(),
        strip: panes::step_words(span.shape.marks().len(), changed).join(" · "),
        turns: log,
        plan: inputs.plan.as_ref().map(remote_plan),
        plan_status: inputs
            .plan
            .as_ref()
            .map(|plan| {
                let asking = turns.iter().any(|turn| {
                    matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(_), .. }
                        if call.name == gertie_core::PLAN_TOOL)
                });
                plan_status(plan, asking)
            })
            .unwrap_or_default(),
    }
}

/// How far the plan is (`ChatView::plan_header`).
fn plan_status(plan: &Plan, asking: bool) -> String {
    let (done, all) = plan.count();
    if !plan.started && asking {
        "Proposed, waiting for your go".into()
    } else if !plan.started {
        "Proposed, not started".into()
    } else if plan.finished() {
        "All done".into()
    } else {
        format!("{done} of {all} done")
    }
}

fn extras(
    inputs: &FeedInputs<'_>,
    activity_row: Option<String>,
    session_key: Option<String>,
) -> RemoteDetailExtras {
    RemoteDetailExtras {
        feed: build_feed(inputs),
        work: build_work_pane(inputs),
        activity_row,
        has_earlier: inputs.has_earlier,
        next_before_id: inputs.next_before_id,
        session_key,
        media: inputs.media_files(),
    }
}

pub fn mood_name(mood: Mood) -> &'static str {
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

impl ChatView {
    /// The desktop-shaped feed and work pane for this live chat.
    pub(crate) fn remote_extras(&self, inputs: &FeedInputs<'_>) -> RemoteDetailExtras {
        let row = self.show_activity_row().then(|| {
            if self.thinking.is_some() || self.activity.ends_with('…') {
                self.activity.clone()
            } else {
                "Thinking…".to_string()
            }
        });
        extras(inputs, row, None)
    }

    /// What the live run is doing, as `work_line_now` says it but without
    /// its clock: the page is not redrawn every second, so a time on it
    /// would stand still.
    fn work_line_doing(&self, run: &std::ops::Range<usize>) -> Option<String> {
        let now = self.work_line_now(run)?;
        Some(match now.rsplit_once(" · ") {
            Some((words, _)) => words.to_string(),
            None => now,
        })
    }

    pub(crate) fn feed_inputs<'a>(&'a self, broker_pending: &'a HashSet<u64>) -> FeedInputs<'a> {
        let first_db = self.turns.iter().find_map(|turn| match turn {
            Turn::Message { db_id, .. } | Turn::Tool { db_id, .. } => *db_id,
            Turn::LoadEarlier => None,
        });
        let shown = (0..self.turns.len())
            .filter_map(|index| {
                let shown = self.shown_media(index);
                (!shown.is_empty())
                    .then(|| (index, shown.into_iter().map(|shown| shown.path).collect()))
            })
            .collect();
        FeedInputs {
            turns: &self.turns,
            view: Some(self),
            workspace_root: &self.workspace_root,
            verify: self.verify.as_deref(),
            streaming: self.streaming,
            streaming_assistant: self.streaming_assistant,
            steer_rows: &self.steer_rows,
            tools: &self.tools,
            broker_pending,
            pending_memory_apply: self.pending_memory_apply.keys().cloned().collect(),
            pending_memory_undo: self.pending_memory_undo.keys().cloned().collect(),
            plan: self.plan.get(),
            skill_changes: self.skill_changes.as_ref(),
            checked: self.turn_checked,
            media: shown,
            memory: self
                .ground_rows()
                .into_iter()
                .map(|row| {
                    let flagged = !row.changed.is_empty();
                    (row.id, (row.text, flagged))
                })
                .collect(),
            has_earlier: matches!(self.turns.first(), Some(Turn::LoadEarlier)),
            next_before_id: first_db.map(|id| id.0),
            spans: Default::default(),
            patches: Default::default(),
        }
    }
}

/// The pictures a page of stored rows shows, by turn: what
/// `note_rows_media` and `shown_media` work out for an open chat.
fn stored_media(
    turns: &[Turn],
    rows: &[&gertie_core::Message],
    session: SessionId,
    root: &Path,
) -> HashMap<usize, Vec<PathBuf>> {
    let mut subjects: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut all: HashMap<usize, Vec<PathBuf>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let found = match row.role {
            Role::User => media::message_media(&row.content),
            Role::Assistant => media::reply_images(&row.content, root).1,
            Role::Tool => {
                let name = row.tool_name.as_deref().unwrap_or_default();
                let arguments = row.tool_arguments.as_deref().unwrap_or_default();
                let saved: Vec<PathBuf> = row.images.iter().map(PathBuf::from).collect();
                let key = media::render_key(
                    Some(session),
                    row.id,
                    row.tool_call_id.as_deref().unwrap_or_default(),
                );
                let (images, page) =
                    media::tool_media(name, arguments, &row.content, &saved, root, key.as_deref());
                if let Some(subject) =
                    page.or_else(|| media::screenshot_subject(name, arguments, root))
                {
                    for image in &images {
                        subjects.insert(image.clone(), subject.clone());
                    }
                }
                images
            }
            _ => Vec::new(),
        };
        if !found.is_empty() {
            all.insert(index, found);
        }
    }
    let of = |index: usize| all.get(&index).cloned().unwrap_or_default();
    let subject = |image: &Path| {
        subjects
            .get(image)
            .cloned()
            .unwrap_or_else(|| image.to_path_buf())
    };
    all.keys()
        .filter_map(|&index| {
            let shown = media::shown_in(turns, index, &of, &subject);
            (!shown.is_empty())
                .then(|| (index, shown.into_iter().map(|shown| shown.path).collect()))
        })
        .collect()
}

/// Stored detail straight from SQLite, shaped exactly like a live chat.
/// Never runs tools or touches a window. For an open session we prefer the
/// live bridge, so this is the fallback for closed sessions.
pub fn stored_detail(
    store: &gertie_core::SessionStore,
    tools: &gertie_core::agent_loop::ToolRegistry,
    skill_changes: Option<&Arc<gertie_core::SkillChangeStore>>,
    session_id: SessionId,
    before_message_id: Option<u64>,
) -> Result<RemoteDetailEnvelope<StoredInner>, String> {
    let summary_row = store
        .list_sessions()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|s| s.id == session_id)
        .ok_or_else(|| "That conversation is no longer in the archive.".to_string())?;

    let mut rows = match before_message_id {
        Some(before) => {
            store.load_messages_before(session_id, MessageId(before), STORED_PAGE_ROWS + 1)
        }
        None => store.load_recent_messages(session_id, STORED_PAGE_ROWS + 1),
    }
    .map_err(|e| e.to_string())?;
    let has_earlier = rows.len() > STORED_PAGE_ROWS;
    if has_earlier {
        rows.remove(0);
    }

    let (turns, kept): (Vec<Turn>, Vec<&gertie_core::Message>) = rows
        .iter()
        .filter_map(|row| super::turn_from_row(row).map(|turn| (turn, row)))
        .unzip();
    let workspace_root = PathBuf::from(
        summary_row
            .workspace_root
            .clone()
            .or_else(|| store.session_workspace(session_id))
            .unwrap_or_default(),
    );
    let broker_pending = HashSet::new();
    let steer_rows = HashSet::new();
    let inputs = FeedInputs {
        turns: &turns,
        view: None,
        workspace_root: &workspace_root,
        verify: None,
        streaming: false,
        streaming_assistant: None,
        steer_rows: &steer_rows,
        tools,
        broker_pending: &broker_pending,
        pending_memory_apply: HashSet::new(),
        pending_memory_undo: HashSet::new(),
        // Saved with the session, whichever page its calls are on.
        plan: store.plan(session_id),
        skill_changes,
        checked: None,
        media: stored_media(&turns, &kept, session_id, &workspace_root),
        // What was relied on is looked up once the chat is open.
        memory: HashMap::new(),
        has_earlier,
        next_before_id: rows.first().filter(|_| has_earlier).map(|row| row.id.0),
        spans: Default::default(),
        patches: Default::default(),
    };

    let mut messages = Vec::new();
    let mut cards = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        match turn {
            Turn::Message { role, text, .. } => {
                let role = match role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::System | Role::Tool => continue,
                };
                messages.push(RemoteMessage {
                    role: role.into(),
                    text: text.clone(),
                    checkpoint: opens_turn(turn, &steer_rows),
                    streaming: false,
                    turn_index: index,
                    mark: None,
                });
            }
            Turn::Tool { call, status, .. } => {
                cards.push(build_card(&inputs, index, call, status));
            }
            Turn::LoadEarlier => {}
        }
    }

    let key = format!("session:{}", session_id.0);
    let summary = RemoteChatSummary {
        id: key.clone(),
        title: summary_row.title.clone(),
        workspace: workspace_root
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "workspace".to_string()),
        mode: mode_label(summary_row.mode).to_string(),
        mode_key: mode_key(summary_row.mode).to_string(),
        face: mood_name(resting_mood(&inputs).0).to_string(),
        face_detail: String::new(),
        streaming: false,
        waiting_on_you: false,
        limited: summary_row.limited,
        needs_you: false,
        pending_asks: 0,
        last_event_seq: 0,
        session_id: Some(session_id.0),
    };
    Ok(RemoteDetailEnvelope {
        inner: StoredInner {
            summary,
            messages,
            cards,
            thinking_tokens: None,
            queued: Vec::new(),
            plan: inputs.plan.as_ref().map(remote_plan),
        },
        extras: extras(&inputs, None, Some(key)),
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct StoredInner {
    pub summary: RemoteChatSummary,
    pub messages: Vec<RemoteMessage>,
    pub cards: Vec<RemoteCard>,
    pub thinking_tokens: Option<u64>,
    pub queued: Vec<String>,
    pub plan: Option<RemoteLivePlan>,
}

impl RemoteDetailExtras {
    pub fn empty() -> Self {
        Self {
            feed: Vec::new(),
            work: RemoteWorkPane {
                running: false,
                headline: String::new(),
                status: String::new(),
                now: None,
                verb: "ready".into(),
                mood: "ready".into(),
                strip: String::new(),
                turns: Vec::new(),
                plan: None,
                plan_status: String::new(),
            },
            activity_row: None,
            has_earlier: false,
            next_before_id: None,
            session_key: None,
            media: Vec::new(),
        }
    }
}

/// One row in the phone's sidebar: a conversation, open or stored, grouped
/// exactly the way desktop's sidebar groups sessions.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteConversationRow {
    /// Chat id to open: `tab-{n}` when already open in a window, else `session:{id}`.
    pub id: String,
    pub session_id: u64,
    pub title: String,
    pub workspace: String,
    pub project_id: Option<i64>,
    pub project_name: Option<String>,
    pub folder: String,
    pub mode: String,
    pub mode_key: String,
    pub open: bool,
    pub streaming: bool,
    pub needs_you: bool,
    pub pending_asks: usize,
    pub limited: bool,
    pub settled: bool,
    pub today: bool,
    pub ended: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteSidebarGroup {
    /// `"chats"` (no projects / flat list), `"project"`, `"other"`, or `"settled"`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    pub label: String,
    pub collapsed: bool,
    pub rows: Vec<RemoteConversationRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RemoteSidebar {
    pub groups: Vec<RemoteSidebarGroup>,
    pub total: usize,
}

pub fn sidebar_from(
    open: &[RemoteChatSummary],
    sessions: Vec<gertie_core::SessionSummary>,
    projects: Vec<gertie_core::Project>,
    other_collapsed: bool,
) -> RemoteSidebar {
    let mut open_by_session: HashMap<u64, &RemoteChatSummary> = HashMap::new();
    for chat in open {
        if let Some(sid) = chat.session_id {
            open_by_session.entry(sid).or_insert(chat);
        }
    }
    let owner = |summary: &gertie_core::SessionSummary| {
        gertie_core::project_of(&projects, summary).map(|project| project.id)
    };
    let folder_name = |path: &str| {
        std::path::Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| path.to_string())
    };
    let row_for = |summary: &gertie_core::SessionSummary| -> RemoteConversationRow {
        let open_chat = open_by_session.get(&summary.id.0).copied();
        let ws_path = summary.workspace_root.as_deref().unwrap_or("");
        let id = open_chat
            .map(|c| c.id.clone())
            .unwrap_or_else(|| format!("session:{}", summary.id.0));
        RemoteConversationRow {
            id,
            session_id: summary.id.0,
            title: open_chat
                .map(|c| c.title.clone())
                .unwrap_or_else(|| summary.title.clone()),
            workspace: open_chat.map(|c| c.workspace.clone()).unwrap_or_else(|| {
                if ws_path.is_empty() {
                    String::new()
                } else {
                    folder_name(ws_path)
                }
            }),
            project_id: summary.project_id,
            project_name: summary
                .project_id
                .and_then(|pid| projects.iter().find(|p| p.id == pid))
                .map(|p| p.name.clone()),
            folder: if ws_path.is_empty() {
                String::new()
            } else {
                folder_name(ws_path)
            },
            mode: open_chat
                .map(|c| c.mode.clone())
                .unwrap_or_else(|| mode_label(summary.mode).to_string()),
            mode_key: open_chat
                .map(|c| c.mode_key.clone())
                .unwrap_or_else(|| mode_key(summary.mode).to_string()),
            open: open_chat.is_some(),
            streaming: open_chat.is_some_and(|c| c.streaming),
            needs_you: open_chat.is_some_and(|c| c.needs_you),
            pending_asks: open_chat.map_or(0, |c| c.pending_asks),
            limited: open_chat.map_or(summary.limited, |c| c.limited || summary.limited),
            settled: summary.settled,
            today: summary.today,
            ended: summary.ended.clone(),
        }
    };

    let active: Vec<&gertie_core::SessionSummary> =
        sessions.iter().filter(|s| !s.settled).collect();
    let settled: Vec<&gertie_core::SessionSummary> =
        sessions.iter().filter(|s| s.settled).collect();
    let total = sessions.len();

    let mut groups = Vec::new();
    if projects.is_empty() {
        let rows = active.iter().map(|s| row_for(s)).collect();
        groups.push(RemoteSidebarGroup {
            kind: "chats".into(),
            project_id: None,
            label: "Chats".into(),
            collapsed: false,
            rows,
        });
    } else {
        for project in &projects {
            let rows: Vec<_> = active
                .iter()
                .filter(|s| owner(s) == Some(project.id))
                .map(|s| row_for(s))
                .collect();
            groups.push(RemoteSidebarGroup {
                kind: "project".into(),
                project_id: Some(project.id),
                label: project.name.clone(),
                collapsed: project.collapsed,
                rows,
            });
        }
        let others: Vec<_> = active
            .iter()
            .filter(|s| owner(s).is_none())
            .map(|s| row_for(s))
            .collect();
        if !others.is_empty() {
            groups.push(RemoteSidebarGroup {
                kind: "other".into(),
                project_id: None,
                label: "Other".into(),
                collapsed: other_collapsed,
                rows: others,
            });
        }
    }
    // A new chat has no stored session yet. It belongs to no project, so it
    // leads the unfiled chats, which then stay open: nothing just started is
    // hidden in a fold.
    let mut unsaved = Vec::new();
    let known_session_ids: HashSet<u64> = sessions.iter().map(|s| s.id.0).collect();
    for chat in open {
        if let Some(sid) = chat.session_id
            && known_session_ids.contains(&sid)
        {
            continue;
        }
        let row = RemoteConversationRow {
            id: chat.id.clone(),
            session_id: chat.session_id.unwrap_or(0),
            title: chat.title.clone(),
            workspace: chat.workspace.clone(),
            project_id: None,
            project_name: None,
            folder: chat.workspace.clone(),
            mode: chat.mode.clone(),
            mode_key: chat.mode_key.clone(),
            open: true,
            streaming: chat.streaming,
            needs_you: chat.needs_you,
            pending_asks: chat.pending_asks,
            limited: chat.limited,
            settled: false,
            today: true,
            ended: None,
        };
        unsaved.push(row);
    }
    if !unsaved.is_empty() {
        match groups.iter_mut().find(|group| group.kind != "project") {
            Some(group) => {
                group.collapsed = false;
                group.rows.splice(0..0, unsaved);
            }
            None => groups.push(RemoteSidebarGroup {
                kind: "other".into(),
                project_id: None,
                label: "Other".into(),
                collapsed: false,
                rows: unsaved,
            }),
        }
    }
    if !settled.is_empty() {
        groups.push(RemoteSidebarGroup {
            kind: "settled".into(),
            project_id: None,
            label: "Settled".into(),
            collapsed: true,
            rows: settled.iter().map(|s| row_for(s)).collect(),
        });
    }
    RemoteSidebar { groups, total }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn stored_detail_shapes_prose_runs_and_marks_like_desktop_paper() {
        let dir = tempfile::tempdir().expect("dir");
        let store = gertie_core::SessionStore::open(&dir.path().join("s.db")).expect("store");
        let sid = store.create_session("stored chat").expect("session");
        store.set_session_workspace(sid, std::path::Path::new("/tmp/myproj"));
        let u1 = store
            .append_message(
                sid,
                None,
                gertie_core::Role::User,
                "please read a.txt and b.txt",
            )
            .expect("user row");
        let t1 = store
            .append_tool_result(
                sid,
                Some(u1),
                "c1",
                "read_file",
                r#"{"path":"a.txt"}"#,
                "alpha",
            )
            .expect("tool 1");
        store
            .append_tool_result(
                sid,
                Some(t1),
                "c2",
                "read_file",
                r#"{"path":"b.txt"}"#,
                "beta",
            )
            .expect("tool 2");
        store
            .append_message(
                sid,
                Some(t1),
                gertie_core::Role::Assistant,
                "Both files are read.",
            )
            .expect("assistant row");

        let tools: gertie_core::ToolRegistry = Arc::new(Default::default());
        let env = stored_detail(&store, &tools, None, sid, None).expect("detail");

        // Paper feed holds the user bubble, the quiet run line, and prose.
        // Tool cards live in `cards` and `work`, never cluttering the words.
        let kinds: Vec<&str> = env
            .extras
            .feed
            .iter()
            .map(|item| match item {
                RemoteFeedItem::User { .. } => "user",
                RemoteFeedItem::Assistant { .. } => "assistant",
                RemoteFeedItem::WorkTrace { .. } => "work_trace",
                RemoteFeedItem::Card { .. } => "card",
                _ => "other",
            })
            .collect();
        assert!(kinds.contains(&"user"), "feed has user bubble: {kinds:?}");
        assert!(
            kinds.contains(&"work_trace"),
            "feed folds step run: {kinds:?}"
        );
        assert!(kinds.contains(&"assistant"), "feed has prose: {kinds:?}");
        assert!(
            !kinds.contains(&"card"),
            "finished reads stay off paper: {kinds:?}"
        );

        assert_eq!(
            env.inner.cards.len(),
            1,
            "folded read run stays in cards once for compat"
        );
        assert_eq!(env.extras.work.turns.len(), 1);
        assert_eq!(
            env.extras.work.turns[0].steps.len(),
            1,
            "two reads are one step"
        );
        let summary = &env.inner.summary;
        assert_eq!(summary.id, format!("session:{}", sid.0));
        assert_eq!(summary.session_id, Some(sid.0));
        assert!(!summary.streaming);
    }

    #[test]
    fn sidebar_groups_sessions_like_desktop_and_dedupes_open_chats() {
        let dir = tempfile::tempdir().expect("dir");
        let store = gertie_core::SessionStore::open(&dir.path().join("s.db")).expect("store");
        let proj = store
            .add_project("Gertie")
            .expect("add project")
            .expect("project");
        let s_proj = store.create_session("project chat").expect("s1");
        store
            .set_session_project(s_proj, Some(proj.id))
            .expect("set project");
        let s_other = store.create_session("loose chat").expect("s2");
        let s_settled = store.create_session("old chat").expect("s3");
        store.set_session_settled(s_settled, true).expect("settle");

        let sessions = store.list_sessions().expect("list");
        let projects = store.list_projects().expect("projects");
        let open = vec![RemoteChatSummary {
            id: "tab-7".into(),
            title: "project chat".into(),
            workspace: "gertie".into(),
            mode: "Ask".into(),
            mode_key: "ask".into(),
            face: "ready".into(),
            face_detail: String::new(),
            streaming: false,
            waiting_on_you: false,
            limited: false,
            needs_you: false,
            pending_asks: 0,
            last_event_seq: 1,
            session_id: Some(s_proj.0),
        }];
        let sb = sidebar_from(&open, sessions, projects, false);
        assert_eq!(sb.total, 3);
        let kinds: Vec<&str> = sb.groups.iter().map(|g| g.kind.as_str()).collect();
        assert_eq!(kinds, vec!["project", "other", "settled"]);
        let proj_row = &sb.groups[0].rows[0];
        assert_eq!(
            proj_row.id, "tab-7",
            "open chat uses live tab id, no duplicate"
        );
        assert!(proj_row.open);
        assert_eq!(sb.groups[1].rows[0].id, format!("session:{}", s_other.0));
        assert!(!sb.groups[1].rows[0].open);
        assert_eq!(sb.groups[2].label, "Settled");
    }

    #[test]
    fn stored_paging_splits_large_transcripts_cleanly() {
        let dir = tempfile::tempdir().expect("dir");
        let store = gertie_core::SessionStore::open(&dir.path().join("s.db")).expect("store");
        let sid = store.create_session("long chat").expect("session");
        for i in 0..(STORED_PAGE_ROWS + 5) {
            store
                .append_message(sid, None, gertie_core::Role::User, &format!("message {i}"))
                .expect("append");
        }
        let tools: gertie_core::ToolRegistry = Arc::new(Default::default());
        let first = stored_detail(&store, &tools, None, sid, None).expect("page 1");
        assert!(first.extras.has_earlier);
        let before = first.extras.next_before_id.expect("next_before_id");
        let second = stored_detail(&store, &tools, None, sid, Some(before)).expect("page 2");
        assert!(!second.extras.has_earlier);
        assert!(second.inner.messages.len() <= STORED_PAGE_ROWS);
        let first_texts: std::collections::HashSet<&str> = first
            .inner
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect();
        for m in &second.inner.messages {
            assert!(
                !first_texts.contains(m.text.as_str()),
                "pages do not overlap"
            );
        }
    }

    fn stored(rows: &[(Role, &str, &str, &str, &str)]) -> RemoteDetailEnvelope<StoredInner> {
        let dir = tempfile::tempdir().unwrap();
        let store = gertie_core::SessionStore::open(&dir.path().join("s.db")).unwrap();
        let sid = store.create_session("Chat").unwrap();
        store.set_session_workspace(sid, dir.path());
        let mut parent = None;
        for (role, text, id, name, arguments) in rows {
            parent = Some(if *role == Role::Tool {
                store
                    .append_tool_result(sid, parent, id, name, arguments, text)
                    .unwrap()
            } else {
                store.append_message(sid, parent, *role, text).unwrap()
            });
        }
        let tools = Arc::new(std::collections::BTreeMap::new());
        stored_detail(&store, &tools, None, sid, None).unwrap()
    }

    /// Step numbers start over with each question, marks sit under the words
    /// that led to them, and the log reads newest turn first.
    #[test]
    fn each_turn_numbers_its_own_steps_and_the_log_is_newest_first() {
        let env = stored(&[
            (Role::User, "first", "", "", ""),
            (Role::Assistant, "Running one.", "", "", ""),
            (Role::Tool, "ok", "a", "bash", r#"{"command":"ls"}"#),
            (Role::User, "second", "", "", ""),
            (Role::Assistant, "Running two.", "", "", ""),
            (Role::Tool, "ok", "b", "bash", r#"{"command":"pwd"}"#),
            (Role::Tool, "ok", "c", "bash", r#"{"command":"date"}"#),
            (Role::User, "third", "", "", ""),
            (Role::Assistant, "Just words.", "", "", ""),
        ]);
        let log: Vec<(String, Vec<Vec<String>>)> = env
            .extras
            .work
            .turns
            .iter()
            .map(|turn| {
                let calls = turn.steps.iter().map(|step| step.calls.clone()).collect();
                (turn.question.clone(), calls)
            })
            .collect();
        let calls = |ids: &[&str]| {
            ids.iter()
                .map(|id| vec![id.to_string()])
                .collect::<Vec<_>>()
        };
        assert_eq!(
            log,
            vec![
                ("third".into(), calls(&[])),
                ("second".into(), calls(&["b", "c"])),
                ("first".into(), calls(&["a"])),
            ]
        );
        let marks: Vec<Vec<usize>> = env
            .extras
            .feed
            .iter()
            .filter_map(|item| match item {
                RemoteFeedItem::Assistant { marks, .. } => {
                    Some(marks.iter().map(|mark| mark.number).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(marks, vec![vec![1], vec![1, 2], vec![]]);
        assert!(
            env.extras.work.headline.starts_with("2 steps"),
            "{}",
            env.extras.work.headline
        );

        // Every item has its own name, or the page would mix them up.
        let feed = serde_json::to_value(&env.extras.feed).unwrap();
        let keys: Vec<&str> = feed
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["key"].as_str().unwrap())
            .collect();
        assert_eq!(
            keys.iter().collect::<HashSet<_>>().len(),
            keys.len(),
            "{keys:?}"
        );
    }

    /// An answered question stays a card, an answered memory is a seal, and
    /// neither ships the tool's raw result.
    #[test]
    fn answered_questions_and_memories_read_as_desktop_shows_them() {
        let env = stored(&[
            (Role::User, "go", "", "", ""),
            (
                Role::Tool,
                "the user dismissed the question without answering",
                "q",
                "ask_user",
                r#"{"question":"Which?","options":["A","B"]}"#,
            ),
            (
                Role::Tool,
                panes::PROPOSAL_LET_GO,
                "m",
                "memory_proposal",
                "{}",
            ),
            (Role::Assistant, "[error] it broke", "", "", ""),
        ]);
        let feed = &env.extras.feed;
        assert!(
            feed.iter()
                .any(|item| matches!(item, RemoteFeedItem::Card { card, .. }
            if card.outcome.as_deref() == Some("Dismissed") && !card.remote_answerable))
        );
        assert!(
            feed.iter()
                .any(|item| matches!(item, RemoteFeedItem::Seal { label, .. }
            if label == "Let go:"))
        );
        assert!(
            feed.iter()
                .any(|item| matches!(item, RemoteFeedItem::Assistant { error: true, .. }))
        );
        assert_eq!(env.extras.work.mood, "sad");
    }

    /// An output keeps its end, which is where a failure says why, and says
    /// how much came before.
    #[test]
    fn a_long_output_keeps_its_last_lines() {
        let long: String = (0..500).map(|n| format!("line {n}\n")).collect();
        let kept = kept_output(&long);
        assert!(kept.ends_with("line 499"), "{kept}");
        assert!(kept.starts_with("… 440 earlier lines"), "{kept}");
        assert!(kept_output(&"x".repeat(9_000)).chars().count() <= OUTPUT_CHARS + 1);
    }
}
