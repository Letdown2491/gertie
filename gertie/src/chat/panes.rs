//! The two panes (issue #54): paper for words, ink for work, and
//! Gertie's face on the seam between them. This module owns the work
//! pane, the folded strip, the seam (the face, its progress ring, the
//! thread of numbered marks), the words header, and the small shared
//! pieces (marks, density bars). The words pane's rows stay in
//! transcript.rs; they read the thread from here.

use super::shape::{self, Kind, Shape, Stage};
use super::transcript::diff_element;
use super::*;
use crate::ink::{self, Palette};
use gpui_kit::{
    Div, Hsla, LineCap, PathBuilder, PathStyle, Pixels, StrokeOptions, canvas, point, relative, rgb,
};

/// The face's disc on the seam: the face and its ring, no words (the
/// label under it carries those).
const FACE_DISC: f32 = 96.;
/// The face's distance from the top of the window.
const FACE_TOP: f32 = 11.;
/// The status label under the face: its height, and the gap above it.
const LABEL: f32 = 26.;
const LABEL_GAP: f32 = 6.;
/// The header band both panes share. Its divider runs through the
/// middle of the status label under the face, so the face and its
/// label straddle the line and the columns keep the height below it.
pub(crate) const HEADER_HEIGHT: f32 = FACE_TOP + FACE_DISC + LABEL_GAP + LABEL / 2.;
/// The header scrolled up into the conversation (#105): one row, the
/// small face centred on it, no label.
const SLIM_HEADER: f32 = 56.;
const SLIM_FACE: f32 = 40.;
/// How far from the bottom the header slims, and how close it must come
/// back to grow again: apart, so the height it hands over can't flip it.
const SLIM_AFTER: f32 = 160.;
const FULL_WITHIN: f32 = 8.;
/// The face's disc when the work side is folded to its strip.
const FACE_DISC_SMALL: f32 = 80.;
/// How long a mark's target stays highlighted after a click.
const FLASH: std::time::Duration = std::time::Duration::from_millis(1600);
/// The folded work side.
pub(crate) const STRIP_WIDTH: f32 = 64.;
/// The work overlay's widest, in a narrow window.
const OVERLAY_MAX: f32 = 620.;
/// The least the words pane keeps beside the work: below it the work
/// side opens over the words instead.
const WORDS_MIN: f32 = 420.;

/// The open work side's share of the window, and its bounds: a side
/// panel, never an equal half.
const WORK_SHARE: f32 = 0.38;
const WORK_MIN: f32 = 420.;
const WORK_MAX: f32 = 620.;
/// The work side's margins below its header, where the face no longer
/// needs the room.
const WORK_PAD: f32 = 28.;

/// The words' width under which the composer keeps its two rows.
const COMPOSER_SLIM_MIN: f32 = 580.;

/// The split while the work side is open: it takes its share and the
/// sidebar its own, the words keep the rest. The words' width, or
/// `None` when that would leave them under a readable width (the work
/// side then opens over the words).
pub(crate) fn words_share(viewport: f32, sidebar: f32) -> Option<f32> {
    let work = (viewport * WORK_SHARE).clamp(WORK_MIN, WORK_MAX);
    let words = viewport - sidebar - work;
    (words >= WORDS_MIN).then_some(words)
}

/// Gertie's expression on the seam: the face says what the turn is
/// doing, the way GERTY's screen does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    /// Nothing has happened yet.
    Ready,
    /// The model is thinking or writing, no tool yet.
    Thinking,
    /// Reading and searching.
    Curious,
    /// Changing files.
    Focused,
    /// A check is running.
    Checking,
    /// An ask or a permission waits on the human.
    Concerned,
    /// The turn settled and nothing failed.
    Happy,
    /// The turn settled on a failed check or an error.
    Sad,
}

/// What the seam shows: the face, the ring, and the caption.
#[derive(Clone, Debug, PartialEq)]
pub struct SeamState {
    pub mood: Mood,
    /// The ring's fill, 0 to 1.
    pub fill: f32,
    /// The blue head on the ring: the turn is live.
    pub live: bool,
    pub verb: &'static str,
    pub detail: String,
}

/// What a clicked mark lights for a moment: a card on the work side,
/// or a paragraph in the words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flash {
    Card { start: usize, number: usize },
    Paragraph(usize),
}

/// A memory proposal seal's three answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProposalAnswer {
    Keep,
    Edit,
    LetGo,
}

/// Where the work pane's content comes from, and how it shows.
pub(crate) struct WorkView {
    /// The span of transcript rows the pane describes.
    pub start: usize,
    pub end: usize,
    pub shape: Shape,
    /// The span is the running turn.
    pub running: bool,
}

/// A numbered mark: outlined when done, filled blue while live.
pub(crate) fn mark(number: usize, state: MarkState, on_ink: bool, pal: Palette) -> Div {
    let color = match state {
        MarkState::Rest if on_ink => pal.ink_muted,
        MarkState::Rest => pal.text_muted,
        MarkState::Running => pal.live,
        MarkState::Waiting => pal.wait,
        MarkState::Failed => pal.danger,
    };
    let base = div()
        .flex_shrink_0()
        .size(px(20.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .font_family(ink::SANS)
        .text_size(px(11.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .child(number.to_string());
    base.border_1().border_color(color).text_color(color)
}

/// What a step's number says about it, in the palette's one meaning
/// per hue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkState {
    Rest,
    Running,
    Waiting,
    Failed,
}

impl MarkState {
    /// Whether the number pulses: something is happening, or asked.
    pub fn pulses(self) -> bool {
        matches!(self, MarkState::Running | MarkState::Waiting)
    }
}

/// "4 steps", "2 files": what a turn did, the parts that are zero left
/// out.
fn step_words(steps: usize, changed: usize) -> Vec<String> {
    let count = |count: usize, one: &str, many: &str| {
        (count > 0).then(|| format!("{count} {}", if count == 1 { one } else { many }))
    };
    [
        count(steps, "step", "steps"),
        count(changed, "file", "files"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The +/- density bar: blue blocks added, red blocks removed.
pub(crate) fn density_bar(adds: usize, removes: usize, pal: Palette) -> Div {
    let (add_blocks, remove_blocks) = shape::density(adds, removes);
    let block = |color: Hsla| div().w(px(4.)).h(px(12.)).bg(color);
    h_flex()
        .gap(px(2.))
        .children((0..add_blocks).map(move |_| block(pal.live)))
        .children((0..remove_blocks).map(move |_| block(pal.danger)))
}

/// Whether a tool result reads as a failure: the cards' own rule.
pub(crate) fn result_failed(result: &str) -> bool {
    result.starts_with("error:")
        || result.starts_with("exit ")
        || result.starts_with("blocked by policy")
        || result.ends_with("denied by user")
}

/// A settled memory proposal's outcome, kept on its row so the seal
/// and the work header can say which way it went.
pub(crate) const PROPOSAL_KEPT: &str = "kept";
pub(crate) const PROPOSAL_LET_GO: &str = "let go";

/// One proposed memory change, as the seal shows it: what kind of
/// change, and its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProposedLine {
    pub kind: String,
    pub text: String,
}

/// A proposal card's lines, from its arguments (one JSON field holding
/// the summary, a change per line). The evidence tail is the panel's
/// detail; the seal shows the rule.
pub(crate) fn proposal_lines(arguments: &str) -> Vec<ProposedLine> {
    let value: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let summary = value
        .as_object()
        .and_then(|object| object.values().next())
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    summary
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| match line.split_once(" :: ") {
            Some((head, text)) => {
                let text = match text.rfind(" (evidence: ") {
                    Some(at) if text.ends_with(')') => &text[..at],
                    _ => text,
                };
                let kind = if head.starts_with("add correction") {
                    "a correction"
                } else if head.starts_with("update") {
                    "an update"
                } else {
                    "new"
                };
                ProposedLine {
                    kind: kind.to_string(),
                    text: text.to_string(),
                }
            }
            None => ProposedLine {
                kind: "tidy".to_string(),
                text: line.to_string(),
            },
        })
        .collect()
}

/// The test counts a check printed, summed over its result lines
/// ("test result: ok. 98 passed; 0 failed", "12 passed, 1 failed").
pub(crate) fn test_counts(result: &str) -> Option<(usize, usize)> {
    let mut passed = 0;
    let mut failed = 0;
    let mut seen = false;
    for line in result.lines() {
        let words: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ';' || c == ',')
            .filter(|word| !word.is_empty())
            .collect();
        for pair in words.windows(2) {
            let Ok(count) = pair[0].parse::<usize>() else {
                continue;
            };
            match pair[1] {
                "passed" => {
                    passed += count;
                    seen = true;
                }
                "failed" => {
                    failed += count;
                    seen = true;
                }
                _ => {}
            }
        }
    }
    seen.then_some((passed, failed))
}

/// A shell command without its `cd <workspace> && ` lead: every call
/// runs there already, the prefix is noise on a card.
pub(crate) fn strip_cd(command: &str, root: &str) -> String {
    let trimmed = command.trim();
    for prefix in [
        format!("cd {root} && "),
        format!("cd {root}; "),
        format!("cd \"{root}\" && "),
    ] {
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

/// Points around a pill (a rounded rect whose short side is round),
/// for a filled eye.
fn pill(center_x: f32, center_y: f32, width: f32, height: f32) -> Vec<gpui_kit::Point<Pixels>> {
    let radius = width.min(height) / 2.;
    let half_w = width / 2. - radius;
    let half_h = height / 2. - radius;
    let mut points = Vec::new();
    let arc = |points: &mut Vec<_>, ox: f32, oy: f32, from: f32| {
        for step in 0..=8 {
            let angle = (from + step as f32 * 90. / 8.).to_radians();
            points.push(point(
                px(ox + radius * angle.cos()),
                px(oy + radius * angle.sin()),
            ));
        }
    };
    arc(&mut points, center_x + half_w, center_y + half_h, 0.);
    arc(&mut points, center_x - half_w, center_y + half_h, 90.);
    arc(&mut points, center_x - half_w, center_y - half_h, 180.);
    arc(&mut points, center_x + half_w, center_y - half_h, 270.);
    points
}

pub(super) fn round_stroke(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        ..Default::default()
    }))
}

/// Where the ring's head sits for a fill, relative to the face's box.
fn ring_head(size: f32, fill: f32) -> (f32, f32) {
    let ring_radius = size / 2. - 9.;
    let angle = (fill.clamp(0., 0.985) * 360. - 90.).to_radians();
    (
        size / 2. + ring_radius * angle.cos(),
        size / 2. + ring_radius * angle.sin(),
    )
}

/// An element that pulses while motion is on: the breathing of a live
/// thing. gpui renders it still when reduce-motion is set.
pub(crate) fn pulsing<E>(
    element: E,
    id: impl Into<gpui_kit::ElementId>,
    period_ms: u64,
) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    use gpui_kit::{Animation, AnimationExt as _, pulsating_between};
    element
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(period_ms))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.0))
                .with_max_fps(30.),
            |element, delta| element.opacity(delta),
        )
        .into_any_element()
}

/// The face plate's colors, the launcher icon's own.
const PLATE: u32 = 0x11163F;
const MINT: u32 = 0x7CF5E0;

/// Gertie's face with its progress ring, drawn on one canvas: the ring
/// around the disc, the icon's face plate, eyes and mouth by mood.
fn face(size: f32, seam: &SeamState, pal: Palette) -> impl IntoElement {
    let seam = seam.clone();
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let ox: f32 = bounds.origin.x.into();
            let oy: f32 = bounds.origin.y.into();
            let center = (ox + size / 2., oy + size / 2.);
            let ring_radius = size / 2. - 9.;
            let at = |fraction: f32| {
                let angle = (fraction * 360. - 90.).to_radians();
                (
                    center.0 + ring_radius * angle.cos(),
                    center.1 + ring_radius * angle.sin(),
                )
            };
            // The track: the whole circle, faint, so the filled part
            // reads as how far.
            let mut track = round_stroke(1.5);
            for step in 0..=72 {
                let (x, y) = at(step as f32 / 72.);
                if step == 0 {
                    track.move_to(point(px(x), px(y)));
                } else {
                    track.line_to(point(px(x), px(y)));
                }
            }
            if let Ok(path) = track.build() {
                window.paint_path(path, pal.line);
            }
            // The ring: from the top, clockwise, as far as the turn got.
            let fill = seam.fill.clamp(0., 0.985);
            if fill > 0.005 {
                let mut ring = round_stroke(6.);
                let steps = ((fill * 120.).ceil() as usize).max(2);
                for step in 0..=steps {
                    let (x, y) = at(fill * step as f32 / steps as f32);
                    if step == 0 {
                        ring.move_to(point(px(x), px(y)));
                    } else {
                        ring.line_to(point(px(x), px(y)));
                    }
                }
                if let Ok(path) = ring.build() {
                    window.paint_path(path, pal.text);
                }
            }
            // The stage notches: small cuts in the ring at the
            // boundaries between understand, change and verify. The
            // live head is its own element over the canvas, so it can
            // pulse (see `ring_head`).
            for boundary in [0.25, 0.5, 0.75] {
                let angle = (boundary * 360. - 90.0f32).to_radians();
                let (cos, sin) = (angle.cos(), angle.sin());
                let mut notch = round_stroke(2.);
                notch.move_to(point(
                    px(center.0 + (ring_radius - 5.) * cos),
                    px(center.1 + (ring_radius - 5.) * sin),
                ));
                notch.line_to(point(
                    px(center.0 + (ring_radius + 5.) * cos),
                    px(center.1 + (ring_radius + 5.) * sin),
                ));
                if let Ok(path) = notch.build() {
                    window.paint_path(path, pal.disc);
                }
            }
            // The face plate: the icon's dark screen, centered; the
            // words live in the label under the disc.
            let plate_w = size * 0.56;
            let plate_h = size * 0.4;
            let plate_center = center;
            let mut plate = PathBuilder::fill();
            plate.add_polygon(
                &rounded_rect(plate_center.0, plate_center.1, plate_w, plate_h, size * 0.1),
                true,
            );
            if let Ok(path) = plate.build() {
                window.paint_path(path, rgb(PLATE));
            }
            let mint: Hsla = rgb(MINT).into();
            let eye_dx = plate_w * 0.2;
            let eye_y = plate_center.1 - plate_h * 0.08;
            let eye_w = plate_w * 0.17;
            let eye_h = plate_h * 0.42;
            let mouth_y = plate_center.1 + plate_h * 0.28;
            let mouth_w = plate_w * 0.22;
            // Eyes, by mood: open pills, shifted when looking, short
            // when focused, arcs when happy.
            let eyes: Option<(f32, f32, f32)> = match seam.mood {
                Mood::Ready | Mood::Concerned | Mood::Sad => Some((0., 0., eye_h)),
                Mood::Thinking => Some((eye_w * 0.35, -eye_h * 0.22, eye_h)),
                Mood::Curious => Some((eye_w * 0.4, 0., eye_h * 1.05)),
                Mood::Focused => Some((0., eye_h * 0.12, eye_h * 0.55)),
                Mood::Checking => Some((0., eye_h * 0.18, eye_h * 0.8)),
                Mood::Happy => None,
            };
            match eyes {
                Some((dx, dy, height)) => {
                    for side in [-1., 1.] {
                        let mut eye = PathBuilder::fill();
                        // A concerned face: one eye a little larger.
                        let height = if seam.mood == Mood::Concerned && side > 0. {
                            height * 1.15
                        } else {
                            height
                        };
                        eye.add_polygon(
                            &pill(
                                plate_center.0 + side * eye_dx + dx,
                                eye_y + dy,
                                eye_w,
                                height,
                            ),
                            true,
                        );
                        if let Ok(path) = eye.build() {
                            window.paint_path(path, mint);
                        }
                    }
                }
                None => {
                    for side in [-1., 1.] {
                        let x = plate_center.0 + side * eye_dx;
                        let mut arc = round_stroke(2.6);
                        arc.move_to(point(px(x - eye_w * 0.7), px(eye_y + eye_h * 0.12)));
                        arc.curve_to(
                            point(px(x + eye_w * 0.7), px(eye_y + eye_h * 0.12)),
                            point(px(x), px(eye_y - eye_h * 0.45)),
                        );
                        if let Ok(path) = arc.build() {
                            window.paint_path(path, mint);
                        }
                    }
                }
            }
            // The mouth: a smile at rest and when happy, a flat line
            // at work, a small curve up for a question, a frown when sad.
            let lift = match seam.mood {
                Mood::Ready | Mood::Curious => plate_h * 0.1,
                Mood::Happy => plate_h * 0.16,
                Mood::Thinking | Mood::Focused | Mood::Checking => 0.,
                Mood::Concerned => -plate_h * 0.04,
                Mood::Sad => -plate_h * 0.12,
            };
            let mut mouth = round_stroke(2.4);
            mouth.move_to(point(px(plate_center.0 - mouth_w), px(mouth_y)));
            mouth.curve_to(
                point(px(plate_center.0 + mouth_w), px(mouth_y)),
                point(px(plate_center.0), px(mouth_y + lift * 2.)),
            );
            if let Ok(path) = mouth.build() {
                window.paint_path(path, mint);
            }
        },
    )
    .size(px(size))
}

fn rounded_rect(
    center_x: f32,
    center_y: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> Vec<gpui_kit::Point<Pixels>> {
    let radius = radius.min(width / 2.).min(height / 2.);
    let half_w = width / 2. - radius;
    let half_h = height / 2. - radius;
    let mut points = Vec::new();
    for (ox, oy, from) in [
        (center_x + half_w, center_y + half_h, 0.),
        (center_x - half_w, center_y + half_h, 90.),
        (center_x - half_w, center_y - half_h, 180.),
        (center_x + half_w, center_y - half_h, 270.),
    ] {
        for step in 0..=6 {
            let angle = (from + step as f32 * 15.0f32).to_radians();
            points.push(point(
                px(ox + radius * angle.cos()),
                px(oy + radius * angle.sin()),
            ));
        }
    }
    points
}

impl ChatView {
    /// A call's kind, memoized by call id: the arguments never change
    /// once a card exists, and the panes ask every frame.
    pub(crate) fn kind_of_call(&self, call: &ToolCall) -> Kind {
        if let Some(kind) = self.call_kinds.borrow().get(&call.id) {
            return *kind;
        }
        let kind = shape::kind_of(&call.name, &call.arguments, self.verify.as_deref());
        self.call_kinds.borrow_mut().insert(call.id.clone(), kind);
        kind
    }

    /// The span of rows a turn covers: after the user message at or
    /// before `index`, up to the next user message.
    pub(crate) fn span_around(&self, index: usize) -> (usize, usize) {
        // A steer is the human's words inside a running turn, not the
        // start of a new one: the turn's work spans across it.
        let is_user = |turn: &Turn| match turn {
            Turn::Message {
                role: Role::User,
                db_id,
                ..
            } => !db_id.is_some_and(|id| self.steer_rows.contains(&id)),
            _ => false,
        };
        let start = self.turns[..index.min(self.turns.len())]
            .iter()
            .rposition(is_user)
            .map(|at| at + 1)
            .unwrap_or(0);
        let end = self.turns[start..]
            .iter()
            .position(is_user)
            .map(|at| start + at)
            .unwrap_or(self.turns.len());
        (start, end)
    }

    pub(crate) fn shape_of(&self, start: usize, end: usize) -> Shape {
        self.numbered_shape(start, end).0
    }

    /// The span's shape, and the numbering as it stands after it: the
    /// next call's number comes from it, so a call still being written
    /// (#97) carries the number its card will have.
    fn numbered_shape(&self, start: usize, end: usize) -> (Shape, shape::Numbering) {
        // A call waiting on the human is work whatever its kind (a
        // fetch's permission, a worker's question): it needs a card
        // and a mark, or the decision has nowhere to live.
        // Asks and memory proposals are answered in the words.
        let mut numbering = shape::Numbering::default();
        let items = self.turns[start..end]
            .iter()
            .enumerate()
            .filter_map(|(offset, turn)| match turn {
                Turn::Tool { call, status, .. } => {
                    let kind = self.kind_of_call(call);
                    let pending = matches!(status, ToolStatus::Pending(_))
                        && !matches!(kind, Kind::Ask | Kind::Memory);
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
        (Shape { items }, numbering)
    }

    /// The live turn's calls still being written (#97), each with the
    /// number its card will carry (None for looking, which has chips,
    /// not cards).
    pub(crate) fn writing_numbers(
        &self,
        view: &WorkView,
    ) -> Vec<(super::turn::Writing, Option<usize>)> {
        if !view.running {
            return Vec::new();
        }
        let (_, mut numbering) = self.numbered_shape(view.start, view.end);
        self.writing
            .iter()
            .map(|call| {
                let probe = ToolCall {
                    id: String::new(),
                    name: call.name.clone(),
                    arguments: call.arguments(),
                };
                let kind = self.kind_of_call(&probe);
                let number = kind.numbered().then(|| numbering.next(kind, call.path()));
                (call.clone(), number)
            })
            .collect()
    }

    /// The paragraph a call's mark sits on: the last assistant paragraph
    /// with words before it in its turn, else (the turn went straight
    /// to tools) the first one after it. Empty replies never carry
    /// marks, they render nothing.
    pub(crate) fn mark_anchor(&self, call: usize) -> Option<usize> {
        let (start, end) = self.span_around(call);
        let has_words = |index: &usize| {
            matches!(
                &self.turns[*index],
                Turn::Message { role: Role::Assistant, text, .. } if !text.trim().is_empty()
            )
        };
        (start..call)
            .rev()
            .find(has_words)
            .or_else(|| (call + 1..end).find(has_words))
    }

    /// The marks an assistant paragraph carries: every numbered call in
    /// its turn anchored to it, each with whether it is still live.
    pub(crate) fn marks_after(&self, index: usize) -> Vec<(usize, bool)> {
        let (start, end) = self.span_around(index);
        let shape = self.shape_of(start, end);
        self.merge_marks(
            shape.items.iter().filter(|item| {
                item.number.is_some() && self.mark_anchor(item.index) == Some(index)
            }),
        )
    }

    /// A clickable mark: in the words it opens the work side on its
    /// card; on a card it scrolls the words to its paragraph (#54).
    pub(crate) fn mark_link(
        &self,
        number: usize,
        state: MarkState,
        on_ink: bool,
        call: usize,
        scope: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pal = match ink::palette(cx) {
            pal if on_ink => pal.on_ink(),
            pal => pal,
        };
        let target = if on_ink {
            "Show the words that led here"
        } else {
            "Show this step's work"
        };
        let base = mark(number, state, on_ink, pal)
            .id(SharedString::from(format!("mark-{scope}-{call}-{number}")))
            .test_support()
            .cursor_pointer()
            .hover(|style| style.opacity(0.75))
            .tooltip(move |window, cx| Tooltip::new(target).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if on_ink {
                    this.reveal_paragraph(call, cx);
                } else {
                    this.reveal_card(call, number, cx);
                }
            }));
        if state.pulses() {
            pulsing(
                base,
                SharedString::from(format!("blink-{scope}-{call}-{number}")),
                1100,
            )
        } else {
            base.into_any_element()
        }
    }

    /// Opens the work side. The memory panel has its place while it
    /// shows, so it gives it back.
    pub(crate) fn open_work(&mut self) {
        self.work_open = true;
        if self.panel == Panel::Memory {
            self.panel = Panel::None;
        }
    }

    /// A words mark was clicked: the work side shows that turn, opens if
    /// it was folded, scrolls to the card and lights it briefly.
    pub fn reveal_card(&mut self, call: usize, number: usize, cx: &mut Context<Self>) {
        let (start, _) = self.span_around(call);
        self.scroll_to_call = Some(call);
        self.open_work();
        self.flash = Some((Flash::Card { start, number }, std::time::Instant::now()));
        self.schedule_flash_end(cx);
        cx.notify();
    }

    /// A card's mark was clicked: the words scroll to the paragraph
    /// that announced it, which lights briefly.
    pub(crate) fn reveal_paragraph(&mut self, call: usize, cx: &mut Context<Self>) {
        if let Some(anchor) = self.mark_anchor(call) {
            self.list_state.scroll_to_reveal_item(anchor);
            self.flash = Some((Flash::Paragraph(anchor), std::time::Instant::now()));
            self.schedule_flash_end(cx);
            cx.notify();
        }
    }

    fn schedule_flash_end(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FLASH).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .flash
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= FLASH)
                {
                    this.flash = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether a paragraph is lit by a card's mark.
    pub(crate) fn paragraph_flashing(&self, index: usize) -> bool {
        matches!(self.flash, Some((Flash::Paragraph(at), _)) if at == index)
    }

    /// Whether a card is lit by a words mark.
    pub(crate) fn card_flashing(&self, start: usize, number: usize) -> bool {
        matches!(
            self.flash,
            Some((Flash::Card { start: at, number: lit }, _)) if at == start && lit == number
        )
    }

    /// Calls folded to their marks, in first-seen order: a mark is live
    /// while any of its calls runs or waits on the human.
    fn merge_marks<'a>(&self, items: impl Iterator<Item = &'a shape::Item>) -> Vec<(usize, bool)> {
        let mut marks: Vec<(usize, bool)> = Vec::new();
        for item in items {
            let Some(number) = item.number else { continue };
            let live = matches!(
                &self.turns[item.index],
                Turn::Tool {
                    status: ToolStatus::Running | ToolStatus::Pending(_),
                    ..
                }
            );
            match marks.iter_mut().find(|(seen, _)| *seen == number) {
                Some((_, was_live)) => *was_live |= live,
                None => marks.push((number, live)),
            }
        }
        marks
    }

    /// The thread mark of the call at `index`, within its turn.
    pub(crate) fn mark_of(&self, index: usize) -> Option<usize> {
        let (start, end) = self.span_around(index);
        self.shape_of(start, end).number_at(index)
    }

    /// The words side of an approval: one amber line pointing at
    /// the card on the work side, where its diff and buttons are.
    pub(crate) fn render_waiting_pointer(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let what = match &self.turns[index] {
            Turn::Tool { call, .. } if call.name == "bash" => "wants to run a command",
            _ => "wants to change a file",
        };
        h_flex()
            .gap_2()
            .items_center()
            .children(self.mark_of(index).map(|number| {
                self.mark_link(number, MarkState::Waiting, false, index, "pointer", cx)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(ink::SERIF)
                    .text_size(px(16.))
                    .text_color(pal.wait)
                    .child(format!("Gertie {what}. Your OK is on the work side.")),
            )
            .into_any_element()
    }

    /// The seal notes for a memory consult (#54): each entry the call
    /// returned that the session relies on, first time it shows up,
    /// with the evidence flag and its two answers when a cited file
    /// moved.
    pub(crate) fn render_memory_seals(
        &self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pal = ink::palette(cx);
        let ids_of = |turn: &Turn| match turn {
            Turn::Tool {
                status: ToolStatus::Done(result),
                ..
            } => status::memory_hit_ids(result),
            _ => Vec::new(),
        };
        let ids = ids_of(&self.turns[index]);
        if ids.is_empty() {
            return None;
        }
        let seen_before: std::collections::HashSet<String> = self.turns[..index]
            .iter()
            .filter(|turn| match turn {
                Turn::Tool { call, .. } => self.kind_of_call(call) == Kind::Memory,
                _ => false,
            })
            .flat_map(ids_of)
            .collect();
        let rows = self.ground_rows();
        let fresh: Vec<status::GroundRow> = ids
            .iter()
            .filter(|id| !seen_before.contains(*id))
            .filter_map(|id| rows.iter().find(|row| &row.id == id).cloned())
            .collect();
        if fresh.is_empty() {
            return None;
        }
        const SHOWN: usize = 3;
        let more = fresh.len().saturating_sub(SHOWN);
        Some(
        v_flex()
            .gap_4()
            .pb_1()
            .children(fresh.into_iter().take(SHOWN).map(|row| {
                let id = row.id.clone();
                let flagged = !row.changed.is_empty();
                let revise_id = id.clone();
                h_flex()
                    .items_start()
                    .gap_3p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .min_w(px(34.))
                            .h(px(34.))
                            .px_1()
                            .rounded(px(6.))
                            .bg(pal.seal)
                            .text_color(pal.seal_text)
                            .font_family(ink::MONO)
                            .text_size(px(11.5))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(id.clone()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .font_family(ink::SERIF)
                                    .text_size(px(13.5))
                                    .text_color(pal.text_muted)
                                    .child("remembered, and relied on"),
                            )
                            .child(
                                div()
                                    .font_family(ink::SERIF)
                                    .text_size(px(14.5))
                                    .line_height(relative(1.55))
                                    .text_color(pal.text)
                                    .child(row.text.clone()),
                            )
                            .when(flagged, |note| {
                                note.child(
                                    h_flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .pt_1()
                                        .child(
                                            div()
                                                .font_family(ink::SANS)
                                                .text_size(px(12.))
                                                .text_color(pal.wait)
                                                .child("A file it cites changed. Still true?"),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!("seal-true-{index}-{id}")))
                                                .label("still true")
                                                .xsmall()
                                                .outline()
                                                .tooltip("Re-record its evidence: the entry holds as written")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(store) = this.memory_store.as_ref() {
                                                        let _ = store.reverify_evidence(&id);
                                                    }
                                                    this.invalidate_grounding();
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "seal-revise-{index}-{revise_id}"
                                            )))
                                            .label("revise")
                                            .xsmall()
                                            .outline()
                                            .tooltip("Open it in the memory panel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.panel != Panel::Memory {
                                                    this.toggle_memory(cx);
                                                }
                                            })),
                                        ),
                                )
                            }),
                    )
            }))
            .when(more > 0, |seals| {
                seals.child(
                    div()
                        .pl(px(48.))
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .text_color(pal.text_muted)
                        .child(format!("and {more} more remembered")),
                )
            })
            .into_any_element(),
        )
    }

    /// The settle's memory proposal as a seal in the words (#54): the
    /// outlined "new" seal, each proposed rule in serif, and keep / edit
    /// / let it go (the inbox's accept, accept then open the panel to
    /// edit, reject). The ▲/▼ votes stay the panel's; these never
    /// touch them.
    pub(crate) fn render_proposal_seal(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let Some(Turn::Tool { call, status, .. }) = self.turns.get(index) else {
            return div().into_any_element();
        };
        let lines = proposal_lines(&call.arguments);
        let pending = matches!(status, ToolStatus::Pending(_));
        let outcome = match status {
            ToolStatus::Done(result) if result == PROPOSAL_KEPT => Some("kept"),
            ToolStatus::Done(result) if result == PROPOSAL_LET_GO => Some("let go"),
            _ => None,
        };
        let flagged = call.arguments.contains("untrusted web content");
        let caption = match (pending, outcome) {
            (true, _) if flagged => {
                "worth remembering? (this session read the web; read closely)".to_string()
            }
            (true, _) => "worth remembering?".to_string(),
            (false, Some(outcome)) => format!("worth remembering, {outcome}"),
            (false, None) => "worth remembering".to_string(),
        };
        let faded = !pending;
        h_flex()
            .id(SharedString::from(format!("proposal-{index}")))
            .test_support()
            .items_start()
            .gap_3p5()
            .when(faded, |row| row.opacity(0.7))
            .child(
                div()
                    .flex_shrink_0()
                    .min_w(px(34.))
                    .h(px(34.))
                    .px_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if pending { pal.wait } else { pal.text_muted })
                    .text_color(if pending { pal.wait } else { pal.text_muted })
                    .font_family(ink::SERIF)
                    .text_size(px(12.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child("new"),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(13.5))
                            .text_color(pal.text_muted)
                            .child(caption),
                    )
                    .children(lines.into_iter().take(6).map(|line| {
                        h_flex()
                            .items_baseline()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(ink::SANS)
                                    .text_size(px(11.5))
                                    .text_color(pal.text_muted)
                                    .child(line.kind),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .font_family(ink::SERIF)
                                    .text_size(px(14.5))
                                    .line_height(relative(1.55))
                                    .text_color(pal.text)
                                    .child(line.text),
                            )
                    }))
                    .when(pending, |note| {
                        note.child(
                            h_flex()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new(SharedString::from(format!("keep-{index}")))
                                        .label("keep")
                                        .xsmall()
                                        .primary()
                                        .tooltip("Remember these")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide_proposal(index, ProposalAnswer::Keep, cx)
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("edit-memory-{index}")))
                                        .label("edit")
                                        .xsmall()
                                        .outline()
                                        .tooltip("Keep them and open the memory panel to change the words")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide_proposal(index, ProposalAnswer::Edit, cx)
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("let-go-{index}")))
                                        .label("let it go")
                                        .xsmall()
                                        .ghost()
                                        .tooltip("Remember none of it")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide_proposal(index, ProposalAnswer::LetGo, cx)
                                        })),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    /// A proposal seal's answer, through the card's own decision path.
    pub(crate) fn decide_proposal(
        &mut self,
        index: usize,
        answer: ProposalAnswer,
        cx: &mut Context<Self>,
    ) {
        let decision = match answer {
            ProposalAnswer::Keep | ProposalAnswer::Edit => PermissionDecision::Approve,
            ProposalAnswer::LetGo => PermissionDecision::Deny { feedback: None },
        };
        // Edit keeps the facts to fix in the panel: recorded as its own
        // verdict, it says something about the proposer (#49).
        self.proposal_edit = answer == ProposalAnswer::Edit;
        self.decide_tool(index, decision, cx);
        self.proposal_edit = false;
        if answer == ProposalAnswer::Edit && self.panel != Panel::Memory {
            self.toggle_memory(cx);
        }
        cx.notify();
    }

    /// The span the panes describe: the live call's turn while one is
    /// running or waiting (a message queued mid-turn adds a user row
    /// after it, which must not orphan the work), else everything
    /// after the last user message.
    fn latest_span(&self) -> (usize, usize) {
        let live = self.turns.iter().rposition(|turn| {
            matches!(
                turn,
                Turn::Tool {
                    status: ToolStatus::Running | ToolStatus::Pending(_),
                    ..
                }
            )
        });
        match live {
            Some(index) if self.streaming => self.span_around(index),
            _ => self.span_around(self.turns.len()),
        }
    }

    /// What the work pane describes, if it shows at all: the running
    /// turn; else the latest turn when it did work; else the most
    /// recent turn that did. A chat-only turn used to fold the pane to
    /// its strip, which read as the column closing by itself; the log
    /// holds the whole session, so the pane stays. Only a session with
    /// no work at all has none.
    pub(crate) fn work_view(&self) -> Option<WorkView> {
        let (start, end) = self.latest_span();
        let shape = self.shape_of(start, end);
        if self.streaming || !shape.chat_only() {
            return Some(WorkView {
                start,
                end,
                running: self.streaming,
                shape,
            });
        }
        let mut cursor = start;
        while cursor > 0 {
            let (earlier_start, earlier_end) = self.span_around(cursor.saturating_sub(2));
            let earlier = self.shape_of(earlier_start, earlier_end);
            if !earlier.chat_only() {
                return Some(WorkView {
                    start: earlier_start,
                    end: earlier_end,
                    running: false,
                    shape: earlier,
                });
            }
            if earlier_start == 0 {
                break;
            }
            cursor = earlier_start;
        }
        None
    }

    /// A turn in one sentence, for the header and its separator in the
    /// log (#98), with the files it changed and the files it read.
    /// A turn's files changed and read. Folding reads every finished
    /// result and checks each path on disk, and the log asks for every
    /// turn on every frame, so the fold reruns only when the span's end
    /// or its count of finished calls moves.
    fn touch_counts(&self, start: usize, end: usize) -> (usize, usize) {
        let done = self.turns[start..end]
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
        if let Some(&(key, counts)) = self.touch_counts.borrow().get(&start)
            && key == (end, done)
        {
            return counts;
        }
        let mut facts = status::StatusFacts::default();
        for turn in &self.turns[start..end] {
            if let Turn::Tool {
                call,
                status: ToolStatus::Done(result),
                ..
            } = turn
            {
                facts.fold_tool(&call.name, &call.arguments, result, &self.workspace_root);
            }
        }
        let changed = facts
            .touched
            .iter()
            .filter(|(_, touch)| *touch == status::Touch::Edited)
            .count();
        let counts = (changed, facts.touched.len() - changed);
        self.touch_counts
            .borrow_mut()
            .insert(start, ((end, done), counts));
        counts
    }

    pub(crate) fn turn_summary(
        &self,
        start: usize,
        end: usize,
        shape: &Shape,
    ) -> (String, usize, usize) {
        let (changed, read) = self.touch_counts(start, end);
        let plural = |count: usize, one: &str, many: &str| {
            if count == 1 {
                format!("1 {one}")
            } else {
                format!("{count} {many}")
            }
        };
        let mut parts = Vec::new();
        if changed > 0 {
            parts.push(format!("{} changed", plural(changed, "file", "files")));
        }
        match self.check_verdict(shape) {
            Some(true) => parts.push("the check passed".to_string()),
            Some(false) => parts.push("the check failed".to_string()),
            None => {}
        }
        if parts.is_empty() {
            let steps = shape.work().count();
            if steps == 0 && read == 0 {
                parts.push("a reply, no work".to_string());
            } else if steps == 0 {
                parts.push(format!("{} read", plural(read, "file", "files")));
            } else {
                parts.push(format!("{} ran", plural(steps, "step", "steps")));
            }
        }
        let mut sentence = parts.join(", ");
        if let Some(first) = sentence.get(..1) {
            sentence = format!("{}{}.", first.to_uppercase(), &sentence[1..]);
        }
        (sentence, changed, read)
    }

    /// The work header's two lines (#redesign frames B, K): the counts
    /// of what the turn did, then the check's verdict with any failed
    /// command. Falls back to the prose sentence when nothing numbered.
    fn work_headline(&self, view: &WorkView, pal: Palette) -> (String, Option<AnyElement>) {
        let (sentence, changed, _) = self.turn_summary(view.start, view.end, &view.shape);
        let steps = view.shape.work().count();
        // A card that needs an answer is the headline while it waits.
        let waiting = self.turns[view.start..view.end]
            .iter()
            .filter(|turn| {
                matches!(turn, Turn::Tool { call, status: ToolStatus::Pending(_), .. }
                    if !matches!(self.kind_of_call(call), Kind::Ask | Kind::Memory))
            })
            .count();
        if waiting > 0 {
            let words = if waiting == 1 {
                "1 step needs an answer before the turn continues".to_string()
            } else {
                format!("{waiting} steps need an answer before the turn continues")
            };
            let status = div()
                .font_family(ink::SANS)
                .text_size(px(12.))
                .text_color(pal.wait)
                .child(words)
                .into_any_element();
            return ("Waiting on you".into(), Some(status));
        }
        let headline = match (steps, changed) {
            (0, 0) => sentence,
            _ => step_words(steps, changed).join(", ") + if changed > 0 { " changed" } else { "" },
        };
        let mut parts: Vec<AnyElement> = Vec::new();
        let quiet = |text: String| {
            div()
                .font_family(ink::SANS)
                .text_size(px(12.))
                .text_color(pal.ink_muted)
                .child(text)
                .into_any_element()
        };
        if let Some(passed) = self.check_verdict(&view.shape) {
            let (word, color) = if passed {
                ("passed", pal.pass)
            } else {
                ("failed", pal.danger)
            };
            parts.push(
                h_flex()
                    .gap_1()
                    .items_baseline()
                    .child(quiet("check".into()))
                    .child(
                        div()
                            .font_family(ink::SANS)
                            .text_size(px(12.))
                            .text_color(color)
                            .child(word),
                    )
                    .into_any_element(),
            );
        }
        let failed = self.failed_commands(view.start, view.end);
        if failed > 0 {
            let word = if failed == 1 {
                "1 command failed".to_string()
            } else {
                format!("{failed} commands failed")
            };
            parts.push(quiet(word));
        }
        let status = (!parts.is_empty()).then(|| {
            let mut row = h_flex().gap_2().items_baseline();
            for (at, part) in parts.into_iter().enumerate() {
                if at > 0 {
                    row = row.child(quiet("·".into()));
                }
                row = row.child(part);
            }
            row.into_any_element()
        });
        (headline, status)
    }

    /// How many commands in the span finished with a failed result.
    fn failed_commands(&self, start: usize, end: usize) -> usize {
        self.turns[start..end]
            .iter()
            .filter(|turn| match turn {
                Turn::Tool {
                    call,
                    status: ToolStatus::Done(result),
                    ..
                } => {
                    matches!(self.kind_of_call(call), Kind::Check | Kind::Run)
                        && result_failed(result)
                }
                _ => false,
            })
            .count()
    }

    /// The sidebar's width, the rail or the full list.
    fn sidebar_width(&self) -> f32 {
        if self.sidebar_collapsed {
            super::sidebar::RAIL_WIDTH
        } else {
            240.
        }
    }

    /// How wide the words pane is beside the open work side. `None`
    /// when the work side is folded (or over the words) and the words
    /// take the room.
    pub(crate) fn words_width(&self, window: &Window, work_shown: bool) -> Option<f32> {
        if !work_shown {
            return None;
        }
        let viewport: f32 = window.viewport_size().width.into();
        Some(words_share(viewport, self.sidebar_width()).unwrap_or(WORDS_MIN))
    }

    /// Whether the words are too narrow for the composer's slim row:
    /// its controls alone would fill it.
    pub(crate) fn words_are_tight(&self, window: &Window, words: Option<f32>) -> bool {
        let words = words.unwrap_or_else(|| {
            let viewport: f32 = window.viewport_size().width.into();
            let memory = if self.panel == Panel::Memory {
                super::memory_panel::PANEL_WIDTH
            } else {
                0.
            };
            viewport - self.sidebar_width() - STRIP_WIDTH - memory
        });
        words < COMPOSER_SLIM_MIN
    }

    /// The work overlay's width in a narrow window: most of the room
    /// beside the strip, never wider than a full words pane.
    pub(crate) fn overlay_width(&self, window: &Window) -> f32 {
        let viewport: f32 = window.viewport_size().width.into();
        (viewport - self.sidebar_width() - STRIP_WIDTH - 24.).clamp(320., OVERLAY_MAX)
    }

    /// Whether the window is too narrow for both panes: the work side's
    /// share would leave the words under a readable width.
    pub(crate) fn narrow(&self, window: &Window) -> bool {
        let viewport: f32 = window.viewport_size().width.into();
        words_share(viewport, self.sidebar_width()).is_none()
    }

    /// The seam's face, ring and caption, from the latest turn.
    pub(crate) fn seam_state(&self) -> SeamState {
        let (start, end) = self.latest_span();
        let shape = self.shape_of(start, end);
        // The same steps the work side numbers, so the two agree.
        let steps = shape.work().count();
        let clock_words = {
            let elapsed = self.run_elapsed_total();
            let clock = clock(elapsed);
            let clock = if elapsed.is_zero() {
                String::new()
            } else {
                clock
            };
            // Running: the clock. Settled: how many steps it took.
            let steps_words = match steps {
                0 => String::new(),
                1 => "1 step".to_string(),
                steps => format!("{steps} steps"),
            };
            match (self.streaming, clock.is_empty()) {
                (true, false) => clock,
                (true, true) => String::new(),
                (false, _) => steps_words,
            }
        };
        if self.turns.is_empty() {
            return SeamState {
                mood: Mood::Ready,
                fill: 0.,
                live: false,
                verb: "ready",
                detail: String::new(),
            };
        }
        if self.streaming {
            if self.waiting_on_human() {
                return SeamState {
                    mood: Mood::Concerned,
                    fill: shape.stage().fill().max(0.1),
                    live: true,
                    verb: "waiting on you",
                    detail: clock_words,
                };
            }
            let stage = shape.stage();
            let running_kind =
                shape
                    .items
                    .iter()
                    .rev()
                    .find_map(|item| match &self.turns[item.index] {
                        Turn::Tool {
                            status: ToolStatus::Running,
                            ..
                        } => Some(item.kind),
                        _ => None,
                    });
            // Nothing from the model for a minute and no tool running:
            // say so, with whose reply and how long (#91).
            let quiet = self.last_event_at.elapsed();
            if running_kind.is_none() && quiet >= crate::chat::NO_REPLY_AFTER {
                return SeamState {
                    mood: Mood::Concerned,
                    fill: stage.fill().max(0.04),
                    live: true,
                    verb: "no reply",
                    detail: format!("{}, {}", self.endpoint_label, clock(quiet)),
                };
            }
            let mood = match running_kind.map(Kind::stage).unwrap_or(stage) {
                Stage::None => Mood::Thinking,
                Stage::Understand => Mood::Curious,
                Stage::Change => Mood::Focused,
                Stage::Verify => Mood::Checking,
            };
            // A turn with no tools yet: the ring grows with the words.
            let (fill, verb) = if shape.items.is_empty() {
                let written = self
                    .streaming_assistant
                    .and_then(|index| match self.turns.get(index) {
                        Some(Turn::Message { text, .. }) => Some(text.len()),
                        _ => None,
                    })
                    .unwrap_or(0);
                if written > 0 {
                    ((0.08 + written as f32 / 3000.).min(0.85), "answering")
                } else {
                    (0.04, "thinking")
                }
            } else {
                (stage.fill(), stage.verb())
            };
            return SeamState {
                mood,
                fill,
                live: true,
                verb,
                detail: clock_words,
            };
        }
        // Done: happy, unless the turn's checks failed, it errored, or
        // its reply was cut off (#66). The same verdict the work header
        // states, so they agree.
        let failed_check = self.check_verdict(&shape) == Some(false);
        let ended_on = |mark: &str| {
            self.turns[start..end].iter().rev().any(|turn| {
                matches!(turn, Turn::Message { role: Role::Assistant, text, .. } if text.contains(mark))
            })
        };
        let errored = ended_on("[error]");
        let cut_off = ended_on("[cut off]");
        let stuck = ended_on(&format!(
            "[paused] {}",
            gertie_core::failures::STUCK_OPENING
        ));
        let sad = failed_check || errored || cut_off || stuck;
        SeamState {
            mood: if sad { Mood::Sad } else { Mood::Happy },
            fill: 1.,
            live: false,
            verb: if errored {
                "stopped"
            } else if cut_off {
                "cut off"
            } else if stuck {
                "stuck"
            } else if failed_check {
                "check failed"
            } else {
                "done"
            },
            detail: clock_words,
        }
    }

    /// Whether a turn's checks passed: Gertie's own check when it ran
    /// one; else the checks since the last edit, passing if any of them
    /// passed (a model often tries a variant that cannot work here,
    /// then the right one); `None` when nothing was checked.
    pub(crate) fn check_verdict(&self, shape: &shape::Shape) -> Option<bool> {
        if let Some(passed) = self.turn_checked {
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
        for item in shape
            .items
            .iter()
            .filter(|item| item.kind == Kind::Check && item.index > last_edit)
        {
            if let Some(Turn::Tool {
                status: ToolStatus::Done(result),
                ..
            }) = self.turns.get(item.index)
            {
                let failed = result_failed(result)
                    || test_counts(result).is_some_and(|(_, failed)| failed > 0);
                verdict = Some(verdict.unwrap_or(false) || !failed);
            }
        }
        verdict
    }

    /// The paragraph a card's mark lit, if one is lit (tests).
    pub fn flashing_paragraph_for_test(&self) -> Option<usize> {
        match self.flash {
            Some((Flash::Paragraph(index), _)) => Some(index),
            _ => None,
        }
    }

    /// The seam's verb, for tests: the face's caption.
    pub fn work_items_for_test(&self) -> usize {
        self.work_view()
            .map(|view| view.shape.work().count())
            .unwrap_or_default()
    }

    /// The work side's rows for calls still being written (#97): each
    /// label with the number its card will carry.
    pub fn writing_for_test(&self) -> Vec<(String, Option<usize>)> {
        self.work_view()
            .map(|view| {
                self.writing_numbers(&view)
                    .into_iter()
                    .map(|(call, number)| (call.label(), number))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The live turn's cards by number, pending ones included.
    pub fn work_numbers_for_test(&self) -> Vec<usize> {
        self.work_view()
            .map(|view| {
                view.shape
                    .items
                    .iter()
                    .filter_map(|item| item.number)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn seam_verb_for_test(&self) -> &'static str {
        self.seam_state().verb
    }

    /// The face on the seam: the disc, the ring, the face. No words
    /// inside, they never fit; the label under the disc has them.
    fn render_face(&self, size: f32, seam: &SeamState, pal: Palette) -> AnyElement {
        let tip = if seam.detail.is_empty() {
            seam.verb.to_string()
        } else {
            format!("{} · {}", seam.verb, seam.detail)
        };
        div()
            .id("gertie-face")
            .test_support()
            .relative()
            .size(px(size))
            .rounded_full()
            .bg(pal.disc)
            .map(|disc| {
                if size < 60. {
                    disc.border_2()
                } else {
                    disc.border_4()
                }
            })
            .border_color(pal.ink)
            .shadow_lg()
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(
                div()
                    .absolute()
                    .top(px(-4.))
                    .left(px(-4.))
                    .size(px(size))
                    .child(face(size, seam, pal))
                    .when(seam.live && seam.fill > 0.005, |layer| {
                        let (x, y) = ring_head(size, seam.fill);
                        let dot = div()
                            .absolute()
                            .left(px(x - 5.5))
                            .top(px(y - 5.5))
                            .size(px(11.))
                            .rounded_full()
                            .bg(if seam.mood == Mood::Concerned {
                                pal.wait
                            } else {
                                pal.live
                            });
                        // Waiting on you pulses faster: it is asking.
                        let period = if seam.mood == Mood::Concerned {
                            900
                        } else {
                            1800
                        };
                        layer.child(pulsing(dot, "ring-head", period))
                    }),
            )
            .into_any_element()
    }

    /// The label under the disc: the verb, and the clock while a turn
    /// runs or the step count once it settled. Sized to its words, so
    /// it may be wider than the disc; it hangs over the header's edge.
    fn render_seam_label(&self, seam: &SeamState, pal: Palette) -> AnyElement {
        let asking = seam.mood == Mood::Concerned;
        h_flex()
            .id("seam-label")
            .test_support()
            .flex_shrink_0()
            .gap_1p5()
            .items_baseline()
            .px_3()
            .py(px(3.))
            .rounded_full()
            .bg(pal.disc)
            .border_1()
            .border_color(if asking { pal.wait } else { pal.line })
            .child(
                div()
                    .font_family(ink::SERIF)
                    .text_size(px(13.5))
                    .text_color(if asking { pal.wait } else { pal.text })
                    .child(seam.verb),
            )
            .when(!seam.detail.is_empty(), |label| {
                label.child(
                    div()
                        .font_family(ink::SANS)
                        .text_size(px(11.))
                        .text_color(pal.text_muted)
                        .child(seam.detail.clone()),
                )
            })
            .into_any_element()
    }

    /// The seam overlay: the face centered on the panes' boundary in
    /// the header band, its label hanging under it. `at_left` is the
    /// boundary's offset from the panes' left edge; `None` means the
    /// work side is folded and the face rides the strip's edge.
    pub(crate) fn render_seam(&self, at_left: Option<f32>, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let seam = self.seam_state();
        let size = if self.header_slim {
            SLIM_FACE
        } else if at_left.is_some() {
            FACE_DISC
        } else {
            FACE_DISC_SMALL
        };
        // The label centered on the header's divider, whatever the
        // disc's size: the face above the line, the label across it.
        let top = if self.header_slim {
            (SLIM_HEADER - size) / 2.
        } else {
            HEADER_HEIGHT - (size + LABEL_GAP + LABEL / 2.)
        };
        // One column, centered on the seam: the disc, then the label.
        // The column is wide so the label can outgrow the disc.
        const COLUMN: f32 = 320.;
        let column = v_flex()
            .absolute()
            .top(px(top))
            .w(px(COLUMN))
            .items_center()
            .gap(px(LABEL_GAP))
            .child(self.render_face(size, &seam, pal))
            .when(!self.header_slim, |column| {
                column.child(self.render_seam_label(&seam, pal))
            });
        let column = match at_left {
            Some(left) => column.left(px(left - COLUMN / 2.)),
            // Folded, the seam is the strip's edge, and the strip sits
            // beside the memory panel while that shows.
            None => {
                let beside = if self.panel == Panel::Memory {
                    super::memory_panel::PANEL_WIDTH
                } else {
                    0.
                };
                column.right(px(beside + STRIP_WIDTH - COLUMN / 2.))
            }
        };
        div().absolute().inset_0().child(column).into_any_element()
    }

    /// The header band's height now: full, or slim while scrolled up
    /// into the conversation (#105).
    pub(crate) fn header_height(&self) -> f32 {
        if self.header_slim {
            SLIM_HEADER
        } else {
            HEADER_HEIGHT
        }
    }

    /// Slims the header once the transcript is scrolled well up from
    /// the bottom, and grows it again back at the bottom (#105).
    pub(crate) fn update_header_slim(&mut self) {
        let max: f32 = self.list_state.max_offset_for_scrollbar().y.into();
        let offset: f32 = self.list_state.scroll_px_offset_for_scrollbar().y.into();
        if self.turns.is_empty() || max <= 0. {
            self.header_slim = false;
            return;
        }
        let from_end = max + offset;
        if self.header_slim && from_end < FULL_WITHIN {
            self.header_slim = false;
        } else if !self.header_slim && from_end > SLIM_AFTER {
            self.header_slim = true;
        }
    }

    /// Scrolls the conversation to its first row, as reading back does.
    pub fn scroll_transcript_to_top_for_test(&mut self) {
        self.list_state.scroll_to(gpui_kit::ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
    }

    /// Scrolls the conversation back to its latest row.
    pub fn scroll_transcript_to_end_for_test(&mut self) {
        self.list_state.scroll_to_end();
    }

    /// The work log's scroll: how far down, and how far it could go.
    pub fn work_scroll_for_test(&self) -> (f32, f32) {
        (
            f32::from(-self.work_scroll.offset().y),
            f32::from(self.work_scroll.max_offset().y),
        )
    }

    /// The user scrolling the work log up by `by` pixels.
    pub fn scroll_work_up_for_test(&mut self, by: f32) {
        let mut offset = self.work_scroll.offset();
        offset.y += px(by);
        self.work_scroll.set_offset(offset);
    }

    /// Whether the header is its slim row (#105).
    pub fn header_slim_for_test(&self) -> bool {
        self.header_slim
    }

    /// "Back to now": scrolled up with the slim header, a way down to
    /// the latest, where the full header returns (#105).
    pub(crate) fn render_back_to_now(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Under the work side, laid over the words, it can't be reached.
        if !self.header_slim || self.work_over_words {
            return None;
        }
        let pal = ink::palette(cx);
        Some(
            h_flex()
                .absolute()
                .bottom(px(16.))
                .left_0()
                .right_0()
                .justify_center()
                .child(
                    div()
                        .id("back-to-now")
                        .test_support()
                        .px_3p5()
                        .py_1p5()
                        .rounded_full()
                        .bg(pal.paper_raised)
                        .border_1()
                        .border_color(pal.control)
                        .shadow_md()
                        .cursor_pointer()
                        .font_family(ink::SANS)
                        .text_size(px(12.5))
                        .text_color(pal.text)
                        .hover(|style| style.border_color(pal.text))
                        .child("Back to now ↓")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.list_state.scroll_to_end();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// The words pane's header: where this is, what it is called, and
    /// what is happening now and next, in a sentence.
    pub(crate) fn render_words_header(&self, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let title = match self.session_id {
            Some(_) => self.tab_title(),
            None => SharedString::from("New chat"),
        };
        let title = div()
            .id("conversation-title")
            .min_w_0()
            .truncate()
            .font_family(ink::SERIF)
            .text_size(px(if self.header_slim { 18. } else { 26. }))
            .line_height(relative(1.2))
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(pal.text)
            .child(title)
            .when_some(self.session_id, |title, session_id| {
                title
                    .cursor_pointer()
                    .tooltip(|window, cx| {
                        Tooltip::new("Rename this conversation").build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_rename(session_id, window, cx)
                    }))
            });
        let project = self
            .project_id()
            .and_then(|id| self.projects.iter().find(|project| project.id == id))
            .map(|project| project.name.clone())
            .unwrap_or_else(|| "Other".to_string());
        let worktree = self.branch_naming.is_some();
        let folder = h_flex()
            .id("workspace-word")
            .gap_1()
            .rounded_sm()
            .when(!worktree, |folder| {
                folder
                    .cursor_pointer()
                    .hover(|style| style.text_color(pal.text))
                    .tooltip(|window, cx| {
                        Tooltip::new("Workspace, click to move the agent to another folder")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.switch_workspace(cx)))
            })
            .child(
                Icon::new(if worktree {
                    IconName::GitBranch
                } else {
                    IconName::Folder
                })
                .with_size(px(12.)),
            )
            .child(tildify(&self.workspace_root))
            .test_support();
        let breadcrumb = h_flex()
            .gap_2()
            .font_family(ink::SANS)
            .text_size(px(12.))
            .text_color(pal.text_muted)
            .child(project)
            .child("·")
            .child(folder);
        // Now and next: the model's own words when it gave them (the
        // status tool), else what the turn is doing.
        let (now, then) = self.now_and_next();
        // Now on its line, then on the next: each one line, clipped.
        let line = |text: String, color| {
            div()
                .w_full()
                .min_w_0()
                .font_family(ink::SERIF)
                .text_size(px(15.))
                .line_height(relative(1.45))
                .text_color(color)
                .truncate()
                .child(text)
        };
        if self.header_slim {
            // Scrolled up (#105): the title and the Now line, one row.
            return h_flex()
                .w_full()
                .flex_shrink_0()
                .h(px(SLIM_HEADER))
                .items_center()
                .gap_2()
                .pl(px(48.))
                .pr(px(SLIM_FACE / 2. + 24.))
                .border_b_1()
                .border_color(pal.line)
                .child(title.flex_shrink_0().max_w(relative(0.6)))
                .children(now.filter(|now| !now.is_empty()).map(|now| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(ink::SANS)
                        .text_size(px(13.))
                        .text_color(pal.text_muted)
                        .child(format!("· {now}"))
                }))
                .into_any_element();
        }
        let sentence = v_flex()
            .w_full()
            .min_w_0()
            .children(now.filter(|now| !now.is_empty()).map(|now| {
                let waiting = self.streaming && self.waiting_on_human();
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .when(self.streaming, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .size(px(6.))
                                .rounded_full()
                                .bg(if waiting { pal.wait } else { pal.live }),
                        )
                    })
                    .child(line(now, pal.text))
            }))
            .children(then.map(|then| line(then, pal.text_muted)));
        v_flex()
            .w_full()
            .flex_shrink_0()
            .h(px(HEADER_HEIGHT))
            .justify_center()
            .gap_2()
            .pl(px(48.))
            .pr(px(FACE_DISC / 2. + 24.))
            .border_b_1()
            .border_color(pal.line)
            .child(breadcrumb)
            .child(title)
            .child(sentence)
            .into_any_element()
    }

    /// The header's sentence halves.
    fn now_and_next(&self) -> (Option<String>, Option<String>) {
        let clip = |text: &str| {
            let line = text.lines().next().unwrap_or_default().trim();
            if line.chars().count() > 90 {
                format!("{}…", line.chars().take(90).collect::<String>().trim_end())
            } else {
                line.to_string()
            }
        };
        if self.turns.is_empty() {
            return (None, None);
        }
        let then = self
            .status_facts
            .next
            .as_deref()
            .map(|next| format!("Then: {}", clip(next)));
        if self.streaming {
            let now = if self.waiting_on_human() {
                "Waiting on you".to_string()
            } else if let Some(goal) = self.status_facts.goal.as_deref() {
                clip(goal)
            } else {
                let verb = self.seam_state().verb;
                format!("{}{}", verb[..1].to_uppercase(), &verb[1..])
            };
            (Some(now), then)
        } else {
            let done = match self.seam_state().verb {
                "stopped" => "Stopped short.",
                "cut off" => "Cut off before the reply finished.",
                "stuck" => "Stuck: the same failure five times.",
                "check failed" => "Done, but the check failed.",
                _ => "Done.",
            };
            (
                Some(done.to_string()),
                self.status_facts
                    .next
                    .as_deref()
                    .map(|next| format!("Next, if you want it: {}", clip(next))),
            )
        }
    }

    /// The work pane: what this turn changed and ran, numbered to
    /// match the words, with the checkpoints underneath.
    pub(crate) fn render_work_pane(
        &mut self,
        view: WorkView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = ink::palette(cx).on_ink();
        let (sentence, changed, read) = self.turn_summary(view.start, view.end, &view.shape);
        let slim_sentence = sentence.clone();
        // The header states the work in counts, not prose (#redesign
        // frame B/K): "4 steps, 2 files changed" over the check line.
        let (headline, head_status) = self.work_headline(&view, pal);
        let header_line = v_flex()
            .gap_1()
            .child(
                div()
                    .font_family(ink::SERIF)
                    .text_size(px(15.))
                    .text_color(pal.ink_text)
                    .child(headline),
            )
            .when_some(head_status, |col, status| col.child(status))
            .into_any_element();
        let counts = format!("{} changed · {} read", changed, read);
        let learned = self.learned_line(view.start, view.end, pal, cx);
        let header = if self.header_slim {
            // Scrolled up (#105): the now line, or what the turn left
            // behind, and the counts, one row.
            h_flex()
                .flex_shrink_0()
                .h(px(SLIM_HEADER))
                .items_center()
                .gap_3()
                .pl(px(SLIM_FACE / 2. + 28.))
                .pr(px(36.))
                .border_b_1()
                .border_color(pal.ink_line)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(if view.running {
                            self.render_now_line(&view, pal)
                        } else {
                            div()
                                .truncate()
                                .font_family(ink::SERIF)
                                .text_size(px(15.))
                                .text_color(pal.ink_text)
                                .child(slim_sentence)
                                .into_any_element()
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .text_color(pal.ink_muted)
                        .child(counts.clone()),
                )
        } else {
            v_flex()
                .flex_shrink_0()
                .h(px(HEADER_HEIGHT))
                .justify_center()
                .gap_3()
                .pl(px(FACE_DISC / 2. + 28.))
                .pr(px(36.))
                .border_b_1()
                .border_color(pal.ink_line)
                .child(
                    h_flex()
                        .items_end()
                        .gap_3()
                        .child(div().flex_1().min_w_0().child(header_line))
                        .children(learned)
                        .child(
                            Button::new("work-fold")
                                .icon(IconName::ChevronRight)
                                .small()
                                .custom(pal.ink_button(false, cx))
                                .tooltip("Fold the work side")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.work_open = false;
                                    this.work_held = false;
                                    cx.notify();
                                })),
                        ),
                )
                // The list names every file, so the header carries no chips
                // (#101): the now line while running, nothing more when done.
                .when(view.running && !self.waiting_on_human(), |header| {
                    header.child(self.render_now_line(&view, pal))
                })
        };

        // Cards waiting on the human (#101): drawn whole, their diff and
        // buttons edged in amber, each in its own line's place.
        // Asks and memory proposals are answered in the words.
        let mut cards: Vec<AnyElement> = Vec::new();
        let mut card_indices: Vec<usize> = Vec::new();
        for item in &view.shape.items {
            let Some(number) = item.number else { continue };
            // The reply field needs the window to exist, so it is made
            // here rather than in the card's own render.
            if matches!(
                self.turns.get(item.index),
                Some(Turn::Tool {
                    status: ToolStatus::Pending(_),
                    ..
                })
            ) {
                self.approval_reply_for(item.index, window, cx);
            }
            let Some(Turn::Tool {
                call,
                status: status @ ToolStatus::Pending(_),
                worker,
                auto_approved,
                ..
            }) = self.turns.get(item.index)
            else {
                continue;
            };
            let call = call.clone();
            let (worker, auto_approved) = (*worker, *auto_approved);
            let face =
                self.render_tool(item.index, &call, status, auto_approved, worker, window, cx);
            card_indices.push(item.index);
            cards.push(
                v_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .p_4()
                    .rounded(px(14.))
                    .border_1()
                    .border_color(pal.wait)
                    // A sheet of paper on the ink: it is a question, and
                    // its text, diff and buttons are the theme's own,
                    // which read on paper in both modes.
                    .bg(pal.paper_raised)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(self.mark_link(
                                number,
                                MarkState::Waiting,
                                false,
                                item.index,
                                "pending",
                                cx,
                            ))
                            .child(
                                div()
                                    .font_family(ink::SANS)
                                    .text_size(px(12.5))
                                    .text_color(ink::palette(cx).wait)
                                    .child("waiting on you"),
                            ),
                    )
                    .child(face)
                    .into_any_element(),
            );
        }
        // One view, running or done (#101): the step list, oldest
        // first, a card waiting on the human in its own place, and the
        // actions after the last step.
        let waiting: std::collections::HashMap<usize, AnyElement> =
            card_indices.into_iter().zip(cards.drain(..)).collect();
        let lines = self.render_session_log(&view, waiting, pal, cx);
        cards.extend(lines);
        let actions = (!view.running).then(|| {
            let review_index = view.shape.work().last().map(|item| item.index);
            let has_commit = self
                .templates
                .iter()
                .any(|template| template.name == "commit");
            h_flex()
                .gap_2()
                .flex_wrap()
                .mt_2()
                .when(has_commit && changed > 0, |row| {
                    row.child(
                        Button::new("work-commit")
                            .label("Commit these changes")
                            .small()
                            .custom(pal.ink_button(true, cx))
                            // The kit paints a custom color at a fifth.
                            .bg(pal.ink_text)
                            .tooltip("Put the commit command in the composer, ready to send")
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
                .when(self.has_sent(view.start), |row| {
                    let start = view.start;
                    row.child(
                        Button::new("work-sent")
                            .label("What Gertie sent")
                            .small()
                            .custom(pal.ink_button(false, cx))
                            .tooltip("The exact request, section by section, with its tokens")
                            .on_click(cx.listener(move |this, _, _, cx| this.open_sent(start, cx))),
                    )
                })
                .when_some(
                    review_index.filter(|_| self.snapshots.is_some()),
                    |row, index| {
                        row.child(
                            Button::new("work-review")
                                .label("Review the whole diff")
                                .small()
                                .custom(pal.ink_button(false, cx))
                                .border_1()
                                .border_color(pal.control)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_turn_diff(index, window, cx)
                                })),
                        )
                    },
                )
        });
        let body = v_flex()
            .id("work-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.work_scroll)
            .pt_5()
            .pb_4()
            .pl(px(WORK_PAD))
            .pr(px(WORK_PAD))
            .gap_4()
            .children(cards)
            .children(actions);
        v_flex()
            .id("work-pane")
            .test_support()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(pal.ink)
            .text_color(pal.ink_text)
            .child(header)
            .child(body)
            .child(self.render_checkpoints(pal, cx))
            .into_any_element()
    }

    /// An edit card, one per file: the path, its density bar and
    /// counts over every edit the turn made to it, a sentence of why,
    /// an overview strip of where in the file the changes sit, and the
    /// diffs (open while it is the live item, or when the reader
    /// opened it).
    pub(crate) fn render_edit_card(
        &self,
        indices: &[usize],
        number: usize,
        open_by_default: bool,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(&first) = indices.first() else {
            return div().into_any_element();
        };
        let calls: Vec<(usize, ToolCall, Option<String>, bool)> = indices
            .iter()
            .filter_map(|index| match self.turns.get(*index) {
                Some(Turn::Tool { call, status, .. }) => Some((
                    *index,
                    call.clone(),
                    match status {
                        ToolStatus::Done(result) => Some(result.clone()),
                        _ => None,
                    },
                    matches!(status, ToolStatus::Running),
                )),
                _ => None,
            })
            .collect();
        let Some((_, first_call, _, _)) = calls.first() else {
            return div().into_any_element();
        };
        let path = shape::path_of(&first_call.arguments).unwrap_or_else(|| first_call.name.clone());
        let path = status::normalize_path(&self.workspace_root, &path).unwrap_or(path);
        let patches: Vec<crate::diff::Patch> = calls
            .iter()
            .filter(|(_, _, result, _)| !result.as_deref().is_some_and(result_failed))
            .filter_map(|(index, call, _, _)| self.patch_for(*index, call))
            .collect();
        let adds: usize = patches.iter().map(|patch| patch.adds).sum();
        let removes: usize = patches.iter().map(|patch| patch.removes).sum();
        let failed = calls
            .iter()
            .all(|(_, _, result, _)| result.as_deref().is_some_and(result_failed));
        let live = calls.iter().any(|(_, _, _, running)| *running);
        let open = open_by_default != self.expanded_tools.contains(&first);
        let why = self.why_for(first);
        let spans: Vec<(f32, f32)> = calls
            .iter()
            .flat_map(|(index, call, _, _)| self.change_spans(*index, call))
            .collect();
        let edits = calls.len();
        let head = h_flex()
            .gap_3()
            .items_center()
            .child(self.mark_link(
                number,
                if live {
                    MarkState::Running
                } else {
                    MarkState::Rest
                },
                true,
                first,
                "edit",
                cx,
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(ink::MONO)
                    .text_size(px(13.))
                    .child(path),
            )
            .when(!patches.is_empty(), |row| {
                row.child(density_bar(adds, removes, pal)).child(
                    div()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .text_color(pal.ink_muted)
                        .child(format!("+{adds} \u{2212}{removes}")),
                )
            })
            .when(edits > 1, |row| {
                row.child(
                    div()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .text_color(pal.ink_muted)
                        .child(format!("{edits} edits")),
                )
            })
            .child(div().flex_1())
            .when(failed, |row| {
                row.child(
                    div()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .text_color(pal.danger)
                        .child("did not apply"),
                )
            })
            .when(!patches.is_empty() && !failed, |row| {
                row.child(
                    div()
                        .id(SharedString::from(format!("edit-toggle-{first}")))
                        .cursor_pointer()
                        .font_family(ink::SANS)
                        .text_size(px(12.5))
                        .text_color(pal.live)
                        .hover(|style| style.text_color(pal.ink_text))
                        .child(if open { "hide" } else { "see the change" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded_tools.remove(&first) {
                                this.expanded_tools.insert(first);
                            }
                            cx.notify();
                        })),
                )
            });
        // Where in the file: a thin track the file's length, a block
        // per change at its place.
        let overview = (!spans.is_empty()).then(|| {
            div()
                .id(SharedString::from(format!("edit-overview-{first}")))
                .test_support()
                .relative()
                .w_full()
                .h(px(4.))
                .rounded_full()
                .bg(pal.ink_line)
                .children(spans.iter().map(|(from, to)| {
                    div()
                        .absolute()
                        .top_0()
                        .h_full()
                        .rounded_full()
                        .left(relative(from.clamp(0., 0.99)))
                        .w(relative((to - from).max(0.012)))
                        .bg(pal.live)
                }))
        });
        let diffs = patches;
        v_flex()
            .id(SharedString::from(format!("edit-card-{first}")))
            .flex_shrink_0()
            .test_support()
            .rounded(px(14.))
            .border_1()
            .border_color(if live {
                pal.live.opacity(0.7)
            } else {
                pal.ink_line
            })
            .bg(pal.ink_raised)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_2()
                    .px_4()
                    .py_3p5()
                    .child(head)
                    .children(why.map(|why| {
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(15.))
                            .line_height(relative(1.5))
                            .text_color(pal.ink_body)
                            .child(why)
                    }))
                    .children(overview),
            )
            .when(open && !failed, |card| {
                card.children(diffs.iter().map(|patch| {
                    div()
                        .border_t_1()
                        .border_color(pal.ink_line)
                        .px_3()
                        .py_2()
                        .child(diff_element(patch, pal.ink_muted, pal, cx))
                }))
            })
            .into_any_element()
    }

    /// Where a change sits in its file, as fractions of the file's
    /// length. A write's diff carries the whole file; an edit is found
    /// by its new text in the file as it is now. Memoized per row: the
    /// file read happens once.
    pub(crate) fn change_spans(&self, index: usize, call: &ToolCall) -> Vec<(f32, f32)> {
        if let Some(spans) = self.change_spans.borrow().get(&index) {
            return spans.clone();
        }
        let spans = self.compute_change_spans(index, call);
        self.change_spans.borrow_mut().insert(index, spans.clone());
        spans
    }

    fn compute_change_spans(&self, index: usize, call: &ToolCall) -> Vec<(f32, f32)> {
        if call.name == "write_file" {
            let Some(patch) = self.patch_for(index, call) else {
                return Vec::new();
            };
            let total = patch.lines.len().max(1) as f32;
            let mut spans: Vec<(f32, f32)> = Vec::new();
            for (at, line) in patch.lines.iter().enumerate() {
                if matches!(line, crate::diff::Line::Same(_)) {
                    continue;
                }
                let (from, to) = (at as f32 / total, (at + 1) as f32 / total);
                match spans.last_mut() {
                    Some(last) if from - last.1 < 0.01 => last.1 = to,
                    _ => spans.push((from, to)),
                }
            }
            return spans;
        }
        let value: serde_json::Value = match serde_json::from_str(&call.arguments) {
            Ok(value) => value,
            Err(_) => return Vec::new(),
        };
        let (Some(path), Some(new)) = (
            value.get("path").and_then(|path| path.as_str()),
            value.get("new_text").and_then(|text| text.as_str()),
        ) else {
            return Vec::new();
        };
        let full = if std::path::Path::new(path).is_absolute() {
            std::path::PathBuf::from(path)
        } else {
            self.workspace_root.join(path)
        };
        let Ok(content) = std::fs::read_to_string(full) else {
            return Vec::new();
        };
        let Some(at) = content.find(new).filter(|_| !new.is_empty()) else {
            return Vec::new();
        };
        let total = content.lines().count().max(1) as f32;
        let start = content[..at].lines().count() as f32;
        let span = new.lines().count().max(1) as f32;
        vec![(start / total, ((start + span) / total).min(1.))]
    }

    /// The work header's memory line: what the settle proposed for this
    /// turn, waiting in the words or kept (a link to the panel).
    fn learned_line(
        &self,
        start: usize,
        end: usize,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (count, status) = self.turns[start..end]
            .iter()
            .rev()
            .find_map(|turn| match turn {
                Turn::Tool { call, status, .. } if call.name == "memory_proposal" => {
                    Some((proposal_lines(&call.arguments).len(), status))
                }
                _ => None,
            })?;
        let word = |kept: &str| {
            if count == 1 {
                format!("1 {kept}")
            } else {
                format!("{count} {kept}")
            }
        };
        let base = |row: Div| {
            row.font_family(ink::SANS)
                .text_size(px(12.))
                .flex_shrink_0()
        };
        match status {
            ToolStatus::Pending(_) => Some(
                base(div())
                    .text_color(pal.wait)
                    .child(word("worth remembering, in the words"))
                    .into_any_element(),
            ),
            ToolStatus::Done(result) if result == PROPOSAL_KEPT => Some(
                base(div())
                    .id("work-learned")
                    .cursor_pointer()
                    .text_color(pal.pass)
                    .hover(|style| style.text_color(pal.ink_text))
                    .child(format!("{} · review", word("learned")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.panel != Panel::Memory {
                            this.toggle_memory(cx);
                        }
                    }))
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    /// A shell card: the command, its clock, the last lines of its
    /// output, and for a check, whether it passed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_run_card(
        &self,
        index: usize,
        number: usize,
        kind: Kind,
        call: &ToolCall,
        status: &ToolStatus,
        pal: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let command = shape::command_of(&call.arguments).unwrap_or_default();
        let first_line = strip_cd(
            command.lines().next().unwrap_or_default(),
            &self.workspace_root.to_string_lossy(),
        );
        let running = matches!(status, ToolStatus::Running);
        let (verdict, tail): (Option<(bool, String)>, Vec<String>) = match status {
            ToolStatus::Done(result) => {
                // A check whose output counts failures failed, even when
                // a pipe (`| tail`) swallowed its exit code.
                let failed = result_failed(result)
                    || (kind == Kind::Check
                        && test_counts(result).is_some_and(|(_, failed)| failed > 0));
                let lines: Vec<String> = result
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_string)
                    .collect();
                let tail = lines[lines.len().saturating_sub(3)..].to_vec();
                let summary = crate::tools_ui::result_summary(&call.name, result);
                (Some((failed, summary)), tail)
            }
            _ => (None, Vec::new()),
        };
        let clock = self
            .tool_starts
            .get(&call.id)
            .filter(|_| running)
            .map(|started| clock(started.elapsed()))
            .unwrap_or_default();
        let (edge, state) = match (&verdict, running) {
            (_, true) => (pal.live.opacity(0.7), MarkState::Running),
            (Some((true, _)), _) => (pal.danger.opacity(0.6), MarkState::Failed),
            _ => (pal.ink_line, MarkState::Rest),
        };
        v_flex()
            .id(SharedString::from(format!("run-card-{index}")))
            .flex_shrink_0()
            .test_support()
            .gap_2()
            .px_4()
            .py_3p5()
            .rounded(px(14.))
            .border_1()
            .border_color(edge)
            .bg(pal.ink_raised)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(self.mark_link(number, state, true, index, "run", cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(ink::MONO)
                            .text_size(px(13.))
                            .child(first_line),
                    )
                    .when(!clock.is_empty(), |row| {
                        row.child(
                            div()
                                .font_family(ink::SANS)
                                .text_size(px(12.))
                                .text_color(pal.ink_muted)
                                .child(clock),
                        )
                    })
                    .when_some(verdict.clone(), |row, (failed, _)| {
                        let counts = match status {
                            ToolStatus::Done(result) if kind == Kind::Check => test_counts(result),
                            _ => None,
                        };
                        let word = match (kind, failed, counts) {
                            (Kind::Check, false, Some((passed, _))) => format!("{passed} passed"),
                            (Kind::Check, true, Some((_, failed))) if failed > 0 => {
                                format!("{failed} failed")
                            }
                            (Kind::Check, false, _) => "passed".to_string(),
                            (_, false, _) => "done".to_string(),
                            (_, true, _) => "failed".to_string(),
                        };
                        let color = if failed { pal.danger } else { pal.pass };
                        row.child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .font_family(ink::SANS)
                                .text_size(px(12.5))
                                .text_color(color)
                                .when(kind == Kind::Check && !failed, |row| {
                                    row.child(
                                        div()
                                            .size(px(16.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(color)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(Icon::new(IconName::Check).with_size(px(10.))),
                                    )
                                })
                                .child(word),
                        )
                    }),
            )
            .when(!tail.is_empty(), |card| {
                card.child(
                    v_flex()
                        .font_family(ink::MONO)
                        .text_size(px(12.))
                        .line_height(relative(1.6))
                        .text_color(pal.ink_body)
                        .children(tail.into_iter().map(|line| div().truncate().child(line))),
                )
            })
            .into_any_element()
    }

    /// Any other numbered step (a worker run): its label and outcome.
    pub(crate) fn render_step_card(
        &self,
        index: usize,
        number: usize,
        call: &ToolCall,
        status: &ToolStatus,
        pal: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let running = matches!(status, ToolStatus::Running);
        let label =
            crate::tools_ui::action_label(&call.name, &call.arguments, running).replace('`', "");
        let outcome = match status {
            ToolStatus::Done(result) => Some(crate::tools_ui::result_summary(&call.name, result)),
            _ => None,
        };
        v_flex()
            .flex_shrink_0()
            .gap_1()
            .px_4()
            .py_3()
            .rounded(px(14.))
            .border_1()
            .border_color(pal.ink_line)
            .bg(pal.ink_raised)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(self.mark_link(
                        number,
                        if running {
                            MarkState::Running
                        } else {
                            MarkState::Rest
                        },
                        true,
                        index,
                        "step",
                        cx,
                    ))
                    .child(div().font_family(ink::SANS).text_size(px(13.)).child(label)),
            )
            .children(outcome.map(|outcome| {
                div()
                    .pl(px(32.))
                    .font_family(ink::SANS)
                    .text_size(px(12.))
                    .text_color(pal.ink_muted)
                    .child(outcome)
            }))
            .into_any_element()
    }

    /// The checkpoint timeline: one dot per question asked (each is a
    /// place the workspace can return to, through the rewind and its
    /// confirm), the present at the end.
    fn render_checkpoints(&self, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let points = self.checkpoint_points();
        let shown = &points[points.len().saturating_sub(10)..];
        let mut row = h_flex().items_center();
        for (at, (index, question)) in shown.iter().enumerate() {
            if at > 0 {
                row = row.child(div().flex_1().h(px(2.)).bg(pal.ink_line));
            }
            let index = *index;
            let tip = format!("Find in the log: {}", display_text(question));
            row = row.child(
                div()
                    .id(SharedString::from(format!("checkpoint-{index}")))
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.find_checkpoint(index, cx)))
                    .child(
                        div()
                            .size(px(11.))
                            .rounded_full()
                            .border_2()
                            .border_color(pal.ink_text)
                            .hover(|style| style.bg(pal.ink_text)),
                    ),
            );
        }
        let now = self.now_color(pal);
        if !shown.is_empty() {
            row = row.child(div().flex_1().h(px(2.)).bg(pal.ink_line));
        }
        row = row.child(
            div()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(px(13.)).rounded_full().bg(now)),
        );
        v_flex()
            .flex_shrink_0()
            .gap_1()
            .pt_2()
            .pb_4()
            .pl(px(WORK_PAD))
            .pr(px(WORK_PAD))
            .child(
                h_flex()
                    .gap_3()
                    .items_baseline()
                    .child(
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(14.))
                            .text_color(pal.ink_muted)
                            .child("checkpoints"),
                    )
                    .child(
                        div()
                            .font_family(ink::SANS)
                            .text_size(px(11.5))
                            .text_color(pal.ink_muted.opacity(0.8))
                            .child("click one to find it in the log"),
                    ),
            )
            .child(row)
            .into_any_element()
    }

    /// The present's dot: running, waiting on the human, or at rest.
    fn now_color(&self, pal: Palette) -> Hsla {
        match (self.streaming, self.waiting_on_human()) {
            (true, true) => pal.wait,
            (true, false) => pal.live,
            _ => pal.ink_text,
        }
    }

    /// The places the workspace can return to: each persisted question,
    /// with its first line for the tooltip.
    fn checkpoint_points(&self) -> Vec<(usize, String)> {
        self.turns
            .iter()
            .enumerate()
            .filter_map(|(index, turn)| match turn {
                Turn::Message {
                    role: Role::User,
                    db_id: Some(_),
                    text,
                } => Some((index, text.lines().next().unwrap_or_default().to_string())),
                _ => None,
            })
            .collect()
    }

    /// The folded work side: a strip of ink with the way back open.
    pub(crate) fn render_work_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let pal = ink::palette(cx).on_ink();
        let has_work = self.turns.iter().any(|turn| match turn {
            Turn::Tool { call, .. } => self.kind_of_call(call).numbered(),
            _ => false,
        });
        // The strip's words (#redesign frame A): "the work", with what
        // the last turn did under it, not the old "last / work".
        let strip_meta = self.work_view().map(|view| {
            let steps = view.shape.work().count();
            let (_, changed, _) = self.turn_summary(view.start, view.end, &view.shape);
            step_words(steps, changed)
        });
        v_flex()
            .id("work-strip")
            .test_support()
            .w(px(STRIP_WIDTH))
            .flex_shrink_0()
            .h_full()
            .bg(pal.ink)
            .items_center()
            // Clear of the face's label, which hangs half over the line.
            .pt(px(self.header_height() + LABEL / 2. + 10.))
            .gap_3()
            .child(
                v_flex()
                    .items_center()
                    .font_family(ink::SERIF)
                    .text_size(px(12.5))
                    .text_color(pal.ink_muted)
                    .text_center()
                    .child("the")
                    .child("work")
                    .when_some(strip_meta.filter(|_| has_work), |col, meta| {
                        col.child(
                            div()
                                .mt_1()
                                .font_family(ink::SANS)
                                .text_size(px(10.))
                                .text_color(pal.ink_muted.opacity(0.8))
                                .children(meta.into_iter().map(|line| div().child(line))),
                        )
                    }),
            )
            .when(has_work || self.work_open, |strip| {
                strip.child(
                    Button::new("work-open")
                        .icon(if self.work_open {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronLeft
                        })
                        .small()
                        .custom(pal.ink_button(false, cx))
                        .tooltip(if self.work_open {
                            "Fold the work side"
                        } else {
                            "Open the work side on the last turn that did work"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.work_open && this.panel != Panel::Memory {
                                this.work_open = false;
                            } else {
                                this.open_work();
                            }
                            cx.notify();
                        })),
                )
            })
            // The checkpoints, folded too: a short vertical run of the
            // latest, the present at the foot.
            .child({
                let points = self.checkpoint_points();
                let shown = points[points.len().saturating_sub(8)..].to_vec();
                let now = self.now_color(pal);
                v_flex()
                    .mt_4()
                    .items_center()
                    .children(shown.into_iter().map(|(index, question)| {
                        let tip = format!("Find in the log: {}", display_text(&question));
                        v_flex()
                            .items_center()
                            .child(div().w(px(2.)).h(px(10.)).bg(pal.ink_line))
                            .child(
                                div()
                                    .id(SharedString::from(format!("strip-checkpoint-{index}")))
                                    .size(px(22.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tip.clone()).build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.find_checkpoint(index, cx)
                                    }))
                                    .child(
                                        div()
                                            .size(px(9.))
                                            .rounded_full()
                                            .border_2()
                                            .border_color(pal.ink_muted)
                                            .hover(|style| style.bg(pal.ink_text)),
                                    ),
                            )
                    }))
                    .child(div().w(px(2.)).h(px(10.)).bg(pal.ink_line))
                    .child(div().mt_1().size(px(11.)).rounded_full().bg(now))
            })
            .into_any_element()
    }

    /// A diff patch for an edit or write call, from the card cache.
    pub(crate) fn patch_for(&self, index: usize, call: &ToolCall) -> Option<crate::diff::Patch> {
        self.tool_face_for(index, call).2
    }

    /// The sentence that announced a call: the first sentence of the
    /// nearest assistant paragraph before it in its turn.
    pub(crate) fn why_for(&self, index: usize) -> Option<String> {
        let (start, _) = self.span_around(index);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposal_reads_as_rules_without_their_evidence_tail() {
        let arguments = serde_json::json!({
            "memory proposal": "add gotchas.md :: build in the container (evidence: scripts/build.sh)\n\
                                add correction feedback.md :: no em dashes\n\
                                update p4 :: the check is build.sh test\n\
                                supersede p2 (replaced by p9)"
        })
        .to_string();
        let lines = proposal_lines(&arguments);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].kind, "new");
        assert_eq!(lines[0].text, "build in the container");
        assert_eq!(lines[1].kind, "a correction");
        assert_eq!(lines[2].kind, "an update");
        assert_eq!(lines[3].kind, "tidy");
        assert!(proposal_lines("not json").is_empty());
    }

    #[test]
    fn test_counts_sum_over_the_result() {
        let result = "running 3 tests\n\
                      test result: ok. 98 passed; 0 failed; 0 ignored\n\
                      test result: ok. 12 passed; 1 failed; 0 ignored";
        assert_eq!(test_counts(result), Some((110, 1)));
        assert_eq!(test_counts("Tests: 4 failed, 20 passed"), Some((20, 4)));
        assert_eq!(test_counts("all clean"), None);
    }

    #[test]
    fn a_command_loses_its_cd_to_the_workspace() {
        assert_eq!(strip_cd("cd /w && cargo test", "/w"), "cargo test");
        assert_eq!(strip_cd("cd /other && ls", "/w"), "cd /other && ls");
        assert_eq!(strip_cd("  ls  ", "/w"), "ls");
    }

    #[test]
    fn the_work_is_a_side_panel_never_an_equal_half() {
        // Wide: the work stops growing and the words take the rest.
        assert_eq!(words_share(1920., 72.), Some(1228.));
        assert_eq!(words_share(1920., 240.), Some(1060.));
        // The mockup's window: 420 of work beside the rest.
        assert_eq!(words_share(1100., 72.), Some(608.));
        assert_eq!(words_share(1100., 240.), Some(440.));
        // Too little left for the words: the work opens over them.
        assert_eq!(words_share(900., 240.), None);
    }

    #[test]
    fn the_counts_leave_out_what_did_not_happen() {
        assert_eq!(step_words(4, 2), vec!["4 steps", "2 files"]);
        assert_eq!(step_words(1, 0), vec!["1 step"]);
        assert!(step_words(0, 0).is_empty());
    }

    #[test]
    fn the_ring_head_starts_at_the_top() {
        let (x, y) = ring_head(100., 0.);
        assert!((x - 50.).abs() < 0.01 && (y - 9.).abs() < 0.01);
        let (x, _) = ring_head(100., 0.25);
        assert!((x - 91.).abs() < 0.01, "a quarter is three o'clock");
    }
}
