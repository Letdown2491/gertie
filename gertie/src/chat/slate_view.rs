//! The Slate (#71): the repo's tasks as cards on the work side, a list
//! or, opened wide, four columns. A card stands where its chat is; the
//! window's shell watches the chats and starts them.

use super::issues_view::{foot, issue_number, link};
use super::panes::{SeamState, WORK_PAD};
use super::plan_view::WorkTab;
use super::*;
use crate::ink::{self, Palette, ink_quiet_button};
use gertie_core::slate::{Card, CardEdit, Column, Live, NewCard};
use gpui_kit::component::switch::Switch;
use gpui_kit::{FontWeight, Hsla};
use std::collections::{HashMap, HashSet};

/// The levels a card may start by itself at. Full access is only ever
/// chosen in the chat it is for.
const LEVELS: [PermissionMode; 3] = [
    PermissionMode::Supervised,
    PermissionMode::AcceptEdits,
    PermissionMode::Auto,
];

/// What the shell sees of a card's chat, for the card's face.
#[derive(Clone, Debug, PartialEq)]
pub struct CardChat {
    pub title: String,
    pub live: Option<Live>,
    pub seam: SeamState,
    /// What it is doing, or what it waits for.
    pub words: String,
    /// Steps done, and all of them, once its plan runs.
    pub plan: Option<(usize, usize)>,
}

/// The card being written: a new one, or one that says something else.
struct Editing {
    id: Option<i64>,
    title: Entity<InputState>,
    brief: Entity<TextareaState>,
    after: Vec<i64>,
}

#[derive(Default)]
pub(crate) struct Board {
    /// The folder last asked about, and the repo it belongs to.
    of: Option<std::path::PathBuf>,
    of_repo: String,
    repo: String,
    version: Option<u64>,
    cards: Vec<Card>,
    /// The worktree branch each started card works on.
    branches: HashMap<SessionId, String>,
    pub chats: HashMap<SessionId, CardChat>,
    starting: HashSet<i64>,
    pub wide: bool,
    pinned: bool,
    editing: Option<Editing>,
    problem: Option<String>,
}

/// A card on its way to another place.
#[derive(Clone)]
struct DraggedCard {
    id: i64,
    title: SharedString,
}

impl Render for DraggedCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::plan_view::ghost(self.title.clone(), cx)
    }
}

pub(crate) fn column_face(column: Column, pal: Palette) -> (Hsla, &'static str) {
    match column {
        Column::ToDo => (pal.ink_muted, "To do"),
        Column::Running => (pal.live, "Running"),
        Column::NeedsYou => (pal.wait, "Needs you"),
        Column::Done => (pal.pass, "Done"),
    }
}

fn names(cards: &[&Card]) -> String {
    let names: Vec<String> = cards.iter().map(|card| card.name()).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => names.join(""),
    }
}

impl ChatView {
    pub(crate) fn slate_repo(&self) -> String {
        crate::worktree::slate_repo(&self.workspace_root)
    }

    /// Reads the cards again when any slate changed, or the chat moved.
    pub(crate) fn prepare_slate(&mut self) {
        // Asked for every frame, so the folder's repo is kept.
        if self.board.of.as_ref() != Some(&self.workspace_root) {
            self.board.of = Some(self.workspace_root.clone());
            self.board.of_repo = self.slate_repo();
        }
        let repo = self.board.of_repo.clone();
        let version = self.store.slate_version();
        if self.board.version == Some(version) && self.board.repo == repo {
            return;
        }
        if self.board.repo != repo {
            self.board.editing = None;
            self.board.problem = None;
        }
        self.board.cards = self.store.slate(&repo);
        self.board.repo = repo;
        self.board.version = Some(version);
        self.read_card_branches();
    }

    fn read_card_branches(&mut self) {
        self.board.branches = self
            .board
            .cards
            .iter()
            .filter(|card| !card.done())
            .filter_map(|card| {
                let session = card.session?;
                let root = self.store.session_workspace(session)?;
                let branch = crate::worktree::branch(std::path::Path::new(&root))?;
                Some((session, branch))
            })
            .collect();
    }

    /// The chats behind the cards, pushed by the shell, and the cards
    /// whose chats are being made.
    pub fn set_card_chats(&mut self, chats: HashMap<SessionId, CardChat>, starting: HashSet<i64>) {
        if self.board.pinned {
            return;
        }
        if self.board.chats != chats {
            // A chat names its branch with its first message.
            self.board.chats = chats;
            self.read_card_branches();
        }
        self.board.starting = starting;
    }

    /// Chats that stay as given, for pictures.
    pub fn pin_card_chats_for_test(&mut self, chats: HashMap<SessionId, CardChat>) {
        self.set_card_chats(chats, HashSet::new());
        self.board.pinned = true;
        self.reload_lists();
    }

    /// Whether this view shows what other chats are doing.
    pub fn watches_chats(&self) -> bool {
        self.shows_home() || (self.work_open && self.work_tab == WorkTab::Slate)
    }

    /// What this chat looks like on a card.
    pub fn as_card(&self) -> CardChat {
        let live = if self.waiting_on_human() || self.open_session_limited() {
            Some(Live::Waiting)
        } else if self.is_streaming() {
            Some(Live::Running)
        } else {
            None
        };
        let words = if self.after_setup.is_some() {
            "Setting up its worktree".to_string()
        } else if self.plan_card().is_some() {
            "Its plan is waiting for your go".to_string()
        } else if let Some(ask) = self.pending_asks().into_iter().next() {
            ask.question.trim_end_matches('\u{2026}').replace('`', "")
        } else if self.open_session_limited() {
            "Paused. Open it to resume".to_string()
        } else {
            self.now_and_next().0.unwrap_or_default()
        };
        CardChat {
            title: self.tab_title().to_string(),
            live,
            seam: {
                // The window redraws when this changes: no clock, and a
                // ring that fills in steps.
                let seam = self.seam_state();
                SeamState {
                    fill: (seam.fill * 20.).round() / 20.,
                    detail: String::new(),
                    ..seam
                }
            },
            words,
            plan: self
                .plan
                .get()
                .filter(|plan| plan.started && self.streaming)
                .map(|plan| plan.count()),
        }
    }

    /// How the turn that just ended went, in the word the home view's
    /// list has room for.
    pub fn ended_words(&self) -> &'static str {
        let verb = self.seam_state().verb;
        if self.stopped_by_hand {
            return "stopped";
        }
        let (start, end) = self.latest_span();
        if verb == "done" && self.check_verdict(&self.shape_of(start, end)) == Some(true) {
            return "check passed";
        }
        verb
    }

    /// How the turn that just ended went, for its card.
    pub fn turn_outcome(&self) -> (gertie_core::slate::Outcome, String) {
        use gertie_core::slate::Outcome;
        if self.open_session_limited() {
            return (Outcome::Stopped, "It paused. Open it to resume".into());
        }
        if self.stopped_by_hand {
            return (Outcome::Stopped, "You stopped it".into());
        }
        match self.seam_state().verb {
            "stopped" => return (Outcome::Stopped, "It ended with an error".into()),
            "cut off" => return (Outcome::Stopped, "Its reply was cut off".into()),
            "stuck" => return (Outcome::Stopped, "It got stuck".into()),
            "check failed" => return (Outcome::Failed, "Its check failed".into()),
            _ => {}
        }
        if let Some(plan) = self
            .plan
            .get()
            .filter(|plan| plan.started && !plan.finished())
        {
            let (done, all) = plan.count();
            return (
                Outcome::Unfinished,
                format!("It ended with {done} of {all} steps done"),
            );
        }
        let (start, end) = self.latest_span();
        let shape = self.shape_of(start, end);
        let (_, changed, _) = self.turn_summary(start, end, &shape);
        let mut words = Vec::new();
        if self.check_verdict(&shape) == Some(true) {
            words.push("Check passed".to_string());
        }
        match changed {
            0 => {}
            1 => words.push("1 file changed".into()),
            count => words.push(format!("{count} files changed")),
        }
        (Outcome::Done, words.join(", "))
    }

    fn chat_of(&self, card: &Card) -> Option<&CardChat> {
        self.board.chats.get(&card.session?)
    }

    pub(crate) fn column_of(&self, card: &Card) -> Column {
        if self.board.starting.contains(&card.id) {
            return Column::Running;
        }
        card.column(self.chat_of(card).and_then(|chat| chat.live))
    }

    pub(crate) fn card_for_issue(&self, number: u64) -> Option<&Card> {
        self.board
            .cards
            .iter()
            .find(|card| card.issue == Some(number))
    }

    pub(crate) fn slate_count(&self) -> usize {
        self.board.cards.len()
    }

    pub(crate) fn slate_to_do(&self) -> usize {
        let to_do = |card: &&Card| self.column_of(card) == Column::ToDo;
        self.board.cards.iter().filter(to_do).count()
    }

    /// After a change made here: what went wrong, or the cards as they
    /// are now.
    pub(crate) fn slate_changed(&mut self, done: Result<(), String>, cx: &mut Context<Self>) {
        self.board.problem = done.err().map(|why| {
            let mut letters = why.chars();
            let first = letters.next().map(|c| c.to_uppercase().to_string());
            format!("{}{}.", first.unwrap_or_default(), letters.as_str())
        });
        self.prepare_slate();
        cx.notify();
    }

    pub(crate) fn show_slate(&mut self, cx: &mut Context<Self>) {
        self.open_work();
        self.work_tab = WorkTab::Slate;
        cx.notify();
    }

    fn start_card(&mut self, id: i64, worktree: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.starting.contains(&id) {
            return;
        }
        if let Some(ask) = self.shell_ask.clone() {
            // Shown at once: the shell's own word comes with its next frame.
            self.board.starting.insert(id);
            let repo = self.board.repo.clone();
            ask(ShellRequest::StartCard { repo, id, worktree }, window, cx);
        }
        cx.notify();
    }

    fn open_card_chat(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let session = self
            .board
            .cards
            .iter()
            .find(|card| card.id == id)
            .and_then(|card| card.session);
        if let Some(session) = session {
            let root = self.store.session_workspace(session);
            self.open_chat(session, root, window, cx);
        }
    }

    /// Opens the editor on a card, or on an empty one.
    fn edit_card(&mut self, id: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        let card = id.and_then(|id| self.board.cards.iter().find(|card| card.id == id));
        let (name, brief, after) = card
            .map(|card| (card.title.clone(), card.brief.clone(), card.after.clone()))
            .unwrap_or_default();
        let title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("What needs doing")
                .default_value(name)
        });
        title.update(cx, |title, cx| title.focus(window, cx));
        cx.subscribe(&title, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.keep_card(cx);
            }
        })
        .detach();
        let details = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("What its chat should know");
            state.set_value(brief, window, cx);
            state
        });
        self.board.editing = Some(Editing {
            id,
            title,
            brief: details,
            after,
        });
        self.board.problem = None;
        cx.notify();
    }

    fn keep_card(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = &self.board.editing else {
            return;
        };
        let title = editing.title.read(cx).value().to_string();
        let brief = editing.brief.read(cx).value().to_string();
        let after = editing.after.clone();
        let repo = self.board.repo.clone();
        let done = match editing.id {
            Some(id) => self.store.edit_card(
                &repo,
                id,
                CardEdit {
                    title: Some(title),
                    brief: Some(brief),
                    issue: None,
                    after: Some(after),
                },
                false,
            ),
            None => self
                .store
                .add_card(
                    &repo,
                    NewCard {
                        title,
                        brief,
                        after,
                        ..Default::default()
                    },
                )
                .map(drop),
        };
        if done.is_ok() {
            self.board.editing = None;
        }
        self.slate_changed(done, cx);
    }

    /// Escape leaves the card as it was. True when one was open.
    pub(crate) fn drop_card_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let dropped = self.board.editing.take().is_some();
        if dropped {
            self.board.problem = None;
            cx.notify();
        }
        dropped
    }

    /// A card was dropped on another, or on a column's empty part.
    fn drop_card(
        &mut self,
        id: i64,
        onto: Option<i64>,
        column: Column,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = self.board.cards.iter().find(|card| card.id == id).cloned() else {
            return;
        };
        let from = self.column_of(&card);
        let repo = self.board.repo.clone();
        let done = match column {
            Column::ToDo => {
                let reopened = if from == Column::ToDo {
                    Ok(())
                } else if from == Column::Done
                    || self.chat_of(&card).is_none_or(|c| c.live.is_none())
                {
                    self.store.card_reopened(id)
                } else {
                    Err("its chat is still going, so stop that first".into())
                };
                reopened.and_then(|()| {
                    // At the place of the card it was dropped on.
                    let mut order: Vec<i64> = self
                        .board
                        .cards
                        .iter()
                        .map(|card| card.id)
                        .filter(|other| *other != id)
                        .collect();
                    let was = self.board.cards.iter().position(|card| card.id == id);
                    let to = onto.and_then(|onto| {
                        let at = order.iter().position(|other| *other == onto)?;
                        // Going down, it lands after it.
                        Some(
                            at + usize::from(
                                from == Column::ToDo && was.is_some_and(|was| was <= at),
                            ),
                        )
                    });
                    let to = to.unwrap_or(order.len());
                    order.insert(to, id);
                    self.store.order_cards(&repo, &order)
                })
            }
            Column::Running if from == Column::ToDo => {
                self.start_card(id, false, window, cx);
                Ok(())
            }
            Column::Done if from != Column::Done => {
                // What waited for it is ready, and starts when pressed:
                // no check stands behind a card moved by hand.
                self.store
                    .card_ended(
                        &repo,
                        id,
                        gertie_core::slate::Outcome::Done,
                        Some("You marked it done"),
                    )
                    .map(drop)
            }
            _ => Ok(()),
        };
        self.slate_changed(done, cx);
    }

    pub(crate) fn slate_header(&self) -> (String, String) {
        let count = |column: Column| {
            self.board
                .cards
                .iter()
                .filter(|card| self.column_of(card) == column)
                .count()
        };
        let all = self.board.cards.len();
        let headline = match (all, count(Column::NeedsYou)) {
            (0, _) => "Nothing on the Slate".to_string(),
            (1, 0) => "1 card".into(),
            (all, 0) => format!("{all} cards"),
            (1, _) => "1 card, and it needs you".into(),
            (all, 1) => format!("{all} cards, 1 needs you"),
            (all, waiting) => format!("{all} cards, {waiting} need you"),
        };
        let status = if all == 0 {
            "Tasks for this project, each with a chat of its own".into()
        } else {
            format!(
                "{} running \u{b7} {} done",
                count(Column::Running),
                count(Column::Done)
            )
        };
        (headline, status)
    }

    /// The most pressing thing on the Slate, as Gertie's face.
    pub(crate) fn slate_seam(&self) -> Option<SeamState> {
        [Column::NeedsYou, Column::Running]
            .into_iter()
            .find_map(|column| {
                self.board
                    .cards
                    .iter()
                    .filter(|card| self.column_of(card) == column)
                    .find_map(|card| self.chat_of(card))
                    .map(|chat| chat.seam.clone())
            })
    }

    pub(crate) fn render_slate(
        &self,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let wide = self.board.wide;
        let new = self
            .board
            .editing
            .as_ref()
            .filter(|editing| editing.id.is_none())
            .map(|editing| self.render_card_editor(editing, pal, cx));
        let problem = self.board.problem.clone().map(|why| {
            div()
                .id("slate-problem")
                .test_support()
                .text_size(px(12.))
                .text_color(pal.danger)
                .child(why)
        });
        let empty = (self.board.cards.is_empty() && new.is_none()).then(|| {
            div()
                .text_size(px(12.5))
                .line_height(gpui_kit::relative(1.6))
                .text_color(pal.ink_muted)
                .child(
                    "The Slate holds what's coming up in this project. Add a card for each \
                     thing to do, or ask Gertie to. Start one and it runs in a chat of its own. \
                     The steps of a single chat are its plan.",
                )
        });
        let columns = if wide {
            [
                Column::ToDo,
                Column::Running,
                Column::NeedsYou,
                Column::Done,
            ]
        } else {
            [
                Column::NeedsYou,
                Column::Running,
                Column::ToDo,
                Column::Done,
            ]
        };
        let groups: Vec<AnyElement> = columns
            .into_iter()
            .filter_map(|column| self.render_column(column, wide, pal, cx))
            .collect();
        let body = v_flex()
            .id("slate-body")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .font_family(ink::SANS)
            .px(px(WORK_PAD))
            .py(px(if wide { 18. } else { 14. }))
            .gap(px(12.))
            .children(problem)
            .children(new)
            .children(empty)
            .child(if wide {
                h_flex()
                    .items_start()
                    .gap(px(14.))
                    .children(groups)
                    .into_any_element()
            } else {
                v_flex().gap(px(12.)).children(groups).into_any_element()
            });
        let foot = foot("slate-foot", pal);
        let foot = if wide {
            foot.child(
                "Cards move by themselves as their chats start, wait on you and finish. You can \
                 drag them too.",
            )
        } else {
            foot.child(
                link("slate-add", "Add a card".into(), pal)
                    .text_color(pal.ink_muted)
                    .on_click(cx.listener(|this, _, window, cx| this.edit_card(None, window, cx))),
            )
            .when(self.issues.repo.is_some(), |foot| {
                foot.child(
                    link("slate-from-issues", "Add from issues".into(), pal)
                        .text_color(pal.ink_muted)
                        .on_click(cx.listener(|this, _, _, cx| this.show_issues(None, cx))),
                )
            })
        };
        (body.into_any_element(), foot.into_any_element())
    }

    /// The header's buttons: adding, when wide, and the way between the
    /// list and the columns.
    pub(crate) fn render_slate_actions(
        &self,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let wide = self.board.wide;
        let mut actions = Vec::new();
        if wide {
            if self.issues.repo.is_some() {
                actions.push(
                    ink_quiet_button(Button::new("slate-from-issues"), false, cx)
                        .label("Add from issues")
                        .on_click(cx.listener(|this, _, _, cx| this.show_issues(None, cx)))
                        .into_any_element(),
                );
            }
            actions.push(
                ink_quiet_button(Button::new("slate-add"), false, cx)
                    .label("Add a card")
                    .on_click(cx.listener(|this, _, window, cx| this.edit_card(None, window, cx)))
                    .into_any_element(),
            );
        }
        if self.work_split || wide {
            actions.push(
                super::panes::fold_button("slate-wide", pal, cx)
                    .icon(if wide {
                        IconName::Minimize
                    } else {
                        IconName::Maximize
                    })
                    .tooltip(if wide {
                        "Back to the side panel"
                    } else {
                        "Open the Slate wide"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.board.wide = !this.board.wide;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        actions
    }

    fn render_column(
        &self,
        column: Column,
        wide: bool,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cards: Vec<&Card> = self
            .board
            .cards
            .iter()
            .filter(|card| self.column_of(card) == column)
            .collect();
        if cards.is_empty() && !wide {
            return None;
        }
        let (color, name) = column_face(column, pal);
        let head = h_flex()
            .gap(px(7.))
            .items_center()
            .text_size(px(12.))
            .child(div().size(px(6.)).rounded_full().bg(color))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.ink_label)
                    .child(name),
            )
            .child(
                div()
                    .text_color(pal.ink_faint)
                    .child(cards.len().to_string()),
            );
        // On the side, what is only waiting its turn is a list of lines;
        // what runs or asks gets a card.
        let lines = !wide && matches!(column, Column::ToDo | Column::Done);
        let editing = self.board.editing.as_ref().and_then(|editing| editing.id);
        let rows: Vec<AnyElement> = cards
            .iter()
            .enumerate()
            .map(|(at, card)| {
                match self
                    .board
                    .editing
                    .as_ref()
                    .filter(|_| editing == Some(card.id))
                {
                    Some(editing) => self.render_card_editor(editing, pal, cx),
                    None if lines => self.render_card_line(card, column, at == 0, pal, cx),
                    None => self.render_card(card, column, pal, cx),
                }
            })
            .collect();
        let list = if lines && column == Column::ToDo {
            v_flex()
                .border_1()
                .border_color(pal.ink_line)
                .rounded(px(10.))
                .bg(pal.ink_card)
                .children(rows)
        } else {
            v_flex().gap(px(if lines { 2. } else { 9. })).children(rows)
        };
        let lit = pal.live.opacity(0.06);
        Some(
            v_flex()
                .id(SharedString::from(format!(
                    "slate-{}",
                    name.to_lowercase().replace(' ', "-")
                )))
                .test_support()
                .min_w_0()
                .when(wide, |group| group.flex_1().min_h(px(240.)))
                .gap(px(9.))
                .rounded(px(10.))
                .drag_over::<DraggedCard>(move |group, _, _, _| group.bg(lit))
                .on_drop(cx.listener(move |this, dragged: &DraggedCard, window, cx| {
                    this.drop_card(dragged.id, None, column, window, cx)
                }))
                .child(head)
                .child(list)
                .into_any_element(),
        )
    }

    /// What stands between a card and its start.
    fn card_way(&self, card: &Card) -> Option<String> {
        let ahead = card.waits_for(&self.board.cards);
        if ahead.is_empty() {
            return None;
        }
        // One that ended badly won't free it: say why.
        let stuck = ahead.iter().find_map(|other| {
            let said = other
                .said
                .as_deref()
                .filter(|_| other.outcome.is_some() && self.column_of(other) == Column::NeedsYou)?;
            Some(format!("{}: {}", other.name(), lower_first(said)))
        });
        let after = format!("after {}", names(&ahead));
        Some(match stuck {
            Some(stuck) => format!("{after}. {stuck}"),
            None => after,
        })
    }

    fn card_buttons(
        &self,
        card: &Card,
        column: Column,
        both: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let id = card.id;
        let start = |name: &str, label: &'static str, worktree: bool, cx: &mut Context<Self>| {
            ink_quiet_button(
                Button::new(SharedString::from(format!("{name}-{id}"))),
                false,
                cx,
            )
            .label(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.start_card(id, worktree, window, cx)
            }))
            .into_any_element()
        };
        let open = |label: &'static str, solid: bool, cx: &mut Context<Self>| {
            ink_quiet_button(
                Button::new(SharedString::from(format!("card-open-{id}"))),
                solid,
                cx,
            )
            .label(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.open_card_chat(id, window, cx)
            }))
            .into_any_element()
        };
        let asks = self.chat_of(card).is_some_and(|chat| chat.live.is_some());
        match column {
            Column::ToDo => {
                let mut buttons = vec![start("card-start", "Start", false, cx)];
                if both {
                    buttons.push(start("card-worktree", "In a worktree", true, cx));
                }
                buttons
            }
            Column::NeedsYou if asks => vec![open("Answer", true, cx)],
            // Done is quiet: a click on it opens its chat.
            Column::Done => Vec::new(),
            _ if card.session.is_some() => vec![open("Open", false, cx)],
            _ => Vec::new(),
        }
    }

    /// "Start when ready", and the level it would start at.
    fn card_switch(&self, card: &Card, pal: Palette, cx: &mut Context<Self>) -> gpui_kit::Div {
        let (id, auto, mode) = (card.id, card.auto, card.auto_mode);
        h_flex()
            .flex_shrink_0()
            .gap(px(8.))
            .items_center()
            .text_size(px(11.5))
            .text_color(pal.ink_label)
            .when(auto, |row| {
                let next = LEVELS
                    .iter()
                    .position(|level| *level == mode)
                    .map_or(LEVELS[0], |at| LEVELS[(at + 1) % LEVELS.len()]);
                row.child(
                    link(
                        &format!("card-level-{id}"),
                        format!("in a worktree, {}", mode_label(mode)),
                        pal,
                    )
                    .text_color(pal.ink_muted)
                    .tooltip(|window, cx| {
                        Tooltip::new("How much it may do without asking. Click to change")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let done = this.store.set_card_auto(id, true, next);
                        this.slate_changed(done, cx);
                    })),
                )
            })
            .when(!auto, |row| row.child("Start when ready"))
            .child(
                Switch::new(SharedString::from(format!("card-auto-{id}")))
                    .small()
                    .checked(auto)
                    .color(pal.switch_on)
                    .tooltip("Starts by itself in a worktree, once what it waits for is done")
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        cx.stop_propagation();
                        let mode = match this.default_mode {
                            PermissionMode::FullAccess => PermissionMode::Auto,
                            mode => mode,
                        };
                        let done = this.store.set_card_auto(id, *on, mode);
                        this.slate_changed(done, cx);
                    })),
            )
    }

    /// Makes an element a card's: it drags, takes drops, and opens.
    fn card_base(
        &self,
        card: &Card,
        column: Column,
        base: gpui_kit::Div,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let id = card.id;
        let lit = pal.live.opacity(0.12);
        base.id(SharedString::from(format!("card-{id}")))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| match column {
                Column::ToDo => this.edit_card(Some(id), window, cx),
                _ => this.open_card_chat(id, window, cx),
            }))
            .on_drag(
                DraggedCard {
                    id,
                    title: card.title.clone().into(),
                },
                |card, _, _, cx| cx.new(|_| card.clone()),
            )
            .drag_over::<DraggedCard>(move |card, _, _, _| card.bg(lit))
            .on_drop(cx.listener(move |this, dragged: &DraggedCard, window, cx| {
                cx.stop_propagation();
                this.drop_card(dragged.id, Some(id), column, window, cx)
            }))
    }

    fn card_number(&self, card: &Card, pal: Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let number = card.issue?;
        let known = self.issues.repo.is_some();
        Some(
            issue_number(number, pal)
                .id(SharedString::from(format!("card-issue-{}", card.id)))
                .when(known, |chip| {
                    chip.hover(|chip| chip.text_color(pal.ink_text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.show_issues(Some(number), cx);
                        }))
                })
                .into_any_element(),
        )
    }

    /// A card on one line: the side panel's To do and Done.
    fn render_card_line(
        &self,
        card: &Card,
        column: Column,
        first: bool,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let done = column == Column::Done;
        let way = (!done).then(|| self.card_way(card)).flatten();
        let waits = way.is_some();
        let base = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.))
            .items_center()
            .px(px(12.))
            .py(px(if done { 2. } else { 9. }))
            .when(!done && !first, |row| {
                row.border_t_1().border_color(pal.ink_line)
            });
        self.card_base(card, column, base, pal, cx)
            .test_support()
            .children(self.card_number(card, pal, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(8.))
                    .items_baseline()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(if done { pal.ink_muted } else { pal.ink_label })
                            .child(card.title.clone()),
                    )
                    .children(way.map(|way| {
                        div()
                            .min_w_0()
                            .flex_shrink_0()
                            .max_w(gpui_kit::relative(0.6))
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(pal.ink_muted)
                            .child(way)
                    })),
            )
            .children(match (done, waits) {
                (true, _) => Vec::new(),
                (_, true) => vec![self.card_switch(card, pal, cx).into_any_element()],
                _ => self.card_buttons(card, column, false, cx),
            })
            .into_any_element()
    }

    fn render_card(
        &self,
        card: &Card,
        column: Column,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat = self.chat_of(card);
        let way = (column == Column::ToDo)
            .then(|| self.card_way(card))
            .flatten();
        let waits = way.is_some();
        let words = match column {
            Column::ToDo => match &way {
                Some(way) => upper_first(way),
                None => "Nothing in its way".into(),
            },
            Column::Running if self.board.starting.contains(&card.id) => "Starting\u{2026}".into(),
            Column::Done => card.said.clone().unwrap_or_default(),
            Column::NeedsYou if chat.is_none_or(|chat| chat.live.is_none()) => card
                .said
                .clone()
                .unwrap_or_else(|| "Gertie closed before it finished".into()),
            _ => chat.map(|chat| chat.words.clone()).unwrap_or_default(),
        };
        let branch = card
            .session
            .and_then(|session| self.board.branches.get(&session))
            .filter(|_| column != Column::Done);
        let plan = chat
            .and_then(|chat| chat.plan)
            .filter(|_| column == Column::Running);
        let face = match column {
            Column::Done => Some(
                Icon::new(IconName::Check)
                    .size(px(14.))
                    .text_color(pal.pass)
                    .into_any_element(),
            ),
            Column::Running | Column::NeedsYou => {
                chat.map(|chat| super::panes::small_face(22., &chat.seam, pal))
            }
            Column::ToDo => None,
        };
        let edge = match column {
            Column::NeedsYou => pal.wait.opacity(0.35),
            Column::Running => pal.live.opacity(0.35),
            _ => pal.ink_line,
        };
        let base = v_flex()
            .w_full()
            .min_w_0()
            .gap(px(7.))
            .px(px(12.))
            .py(px(11.))
            .rounded(px(10.))
            .border_1()
            .border_color(edge)
            .when(column != Column::Done, |card| card.bg(pal.ink_card));
        let buttons = if waits {
            Vec::new()
        } else {
            self.card_buttons(card, column, true, cx)
        };
        let head = (card.issue.is_some() || face.is_some()).then(|| {
            h_flex()
                .min_h(px(20.))
                .gap(px(8.))
                .items_center()
                .children(self.card_number(card, pal, cx))
                .child(div().flex_1())
                .children(face)
        });
        self.card_base(card, column, base, pal, cx)
            .test_support()
            .children(head)
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(gpui_kit::relative(1.45))
                    .text_color(pal.ink_label)
                    .child(card.title.clone()),
            )
            .when(!words.is_empty(), |card| {
                card.child(
                    div()
                        .text_size(px(11.5))
                        .line_height(gpui_kit::relative(1.5))
                        .text_color(pal.ink_muted)
                        .child(words),
                )
            })
            .children(plan.map(|(done, all)| {
                h_flex()
                    .gap(px(9.))
                    .items_center()
                    .child(super::plan_view::plan_bar(done, all, done < all, pal).flex_1())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(pal.ink_muted)
                            .child(format!("{done} of {all}")),
                    )
            }))
            .children(branch.map(|branch| {
                h_flex()
                    .gap(px(5.))
                    .min_w_0()
                    .items_center()
                    .font_family(ink::MONO)
                    .text_size(px(10.5))
                    .text_color(pal.ink_faint)
                    .child(Icon::new(IconName::GitBranch).size(px(11.)))
                    .child(div().min_w_0().truncate().child(branch.clone()))
            }))
            .when(waits, |face| {
                face.child(self.card_switch(card, pal, cx).justify_between())
            })
            .when(!buttons.is_empty(), |card| {
                card.child(h_flex().flex_wrap().gap(px(6.)).children(buttons))
            })
            .into_any_element()
    }

    fn render_card_editor(
        &self,
        editing: &Editing,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let others: Vec<&Card> = self
            .board
            .cards
            .iter()
            .filter(|card| Some(card.id) != editing.id)
            .filter(|card| !card.done() || editing.after.contains(&card.id))
            .collect();
        let chips = others.into_iter().map(|card| {
            let id = card.id;
            let on = editing.after.contains(&id);
            div()
                .id(SharedString::from(format!("card-after-{id}")))
                .test_support()
                .max_w(px(220.))
                .truncate()
                .px(px(9.))
                .py(px(2.))
                .rounded_full()
                .border_1()
                .border_color(if on { pal.live } else { pal.edge })
                .text_size(px(11.5))
                .text_color(if on { pal.ink_text } else { pal.ink_muted })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editing) = &mut this.board.editing {
                        if editing.after.contains(&id) {
                            editing.after.retain(|other| *other != id);
                        } else {
                            editing.after.push(id);
                        }
                        cx.notify();
                    }
                }))
                .child(card.title.clone())
        });
        let chips: Vec<_> = chips.collect();
        let id = editing.id;
        v_flex()
            .id("card-editor")
            .test_support()
            .w_full()
            .gap(px(9.))
            .px(px(12.))
            .py(px(11.))
            .rounded(px(10.))
            .border_1()
            .border_color(pal.edge)
            .bg(pal.ink_card)
            .on_action(
                cx.listener(|this, _: &gpui_kit::component::input::Escape, _, cx| {
                    this.drop_card_edit(cx);
                }),
            )
            .child(
                div().id("card-title").test_support().child(
                    crate::settings_edit::well(&editing.title, cx)
                        .bg(pal.well)
                        .border_color(pal.edge)
                        .font_family(ink::SANS),
                ),
            )
            .child(
                div()
                    .id("card-brief")
                    .test_support()
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(pal.edge)
                    .bg(pal.well)
                    .text_size(px(12.))
                    .child(Textarea::new(&editing.brief).xsmall().appearance(false)),
            )
            .when(!chips.is_empty(), |editor| {
                editor.child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .items_center()
                        .text_size(px(11.5))
                        .text_color(pal.ink_muted)
                        .child("Waits for")
                        .children(chips),
                )
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        ink_quiet_button(Button::new("card-keep"), true, cx)
                            .label(if id.is_some() { "Save" } else { "Add" })
                            .on_click(cx.listener(|this, _, _, cx| this.keep_card(cx))),
                    )
                    .child(
                        ink_quiet_button(Button::new("card-cancel"), false, cx)
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.drop_card_edit(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .children(id.map(|id| {
                        link("card-remove", "Remove".into(), pal).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.board.editing = None;
                                let repo = this.board.repo.clone();
                                let done = this.store.remove_card(&repo, id);
                                this.slate_changed(done, cx);
                            },
                        ))
                    })),
            )
            .into_any_element()
    }
}

fn upper_first(text: &str) -> String {
    let mut letters = text.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => String::new(),
    }
}

fn lower_first(text: &str) -> String {
    let mut letters = text.chars();
    match letters.next() {
        Some(first) => first.to_lowercase().chain(letters).collect(),
        None => String::new(),
    }
}
