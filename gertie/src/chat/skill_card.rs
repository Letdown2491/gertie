//! A proposed skill's review card (#119): the call that proposed it is the
//! card, in the words where it happened. What it shows comes from the skill
//! change store, so a proposal still waiting is still answerable after a
//! restart, and the diff is of the bytes a yes writes.

use super::approval::asking_card;
use super::*;
use crate::ink::{self, Palette, quiet_button};
use gertie_core::memory::Verdict;
use gertie_core::{Change, ChangeId, Outcome, Scope, SkillChangeStore, SourceKind};

/// One proposal as its card shows it, read from the store once and again
/// after each answer.
pub(super) struct SkillCard {
    change: Change,
    files: Vec<(String, crate::diff::Patch)>,
    /// The stored text is gone or damaged: there is nothing to read, so
    /// nothing to save, but it can still be let go.
    unreadable: bool,
}

impl SkillCard {
    fn read(store: &SkillChangeStore, id: ChangeId) -> Option<Self> {
        let change = store.change(id).ok()??;
        let read = if waits(&change) {
            Self::diffs(store, &change)
        } else {
            Ok(Vec::new())
        };
        Some(Self {
            unreadable: read.is_err(),
            files: read.unwrap_or_default(),
            change,
        })
    }

    fn diffs(
        store: &SkillChangeStore,
        change: &Change,
    ) -> Result<Vec<(String, crate::diff::Patch)>, gertie_core::SkillChangeError> {
        let mut files = Vec::new();
        for file in &change.files {
            let path = &file.path;
            let proposed = store
                .proposed_bytes(change.id, path)?
                .ok_or_else(|| gertie_core::SkillChangeError::MissingBlob { path: path.clone() })?;
            let before = store.prior_bytes(change.id, path)?.unwrap_or_default();
            // What is shown is what apply is held to.
            store.mark_reviewed(change.id, path, &proposed)?;
            files.push((
                path.clone(),
                crate::diff::whole(
                    &String::from_utf8_lossy(&before),
                    &String::from_utf8_lossy(&proposed),
                ),
            ));
        }
        Ok(files)
    }
}

/// Whether the change still wants something from the person: an answer, or a
/// second try at a save that failed.
pub(super) fn waits(change: &Change) -> bool {
    match change.outcome {
        Outcome::Proposed => true,
        Outcome::Approved | Outcome::Edited => !change.is_applied() && !change.is_rolled_back(),
        Outcome::Rejected => false,
    }
}

/// Whether the skill was there before: a patch, not a new skill.
pub(super) fn refines(change: &Change) -> bool {
    change.files.iter().any(|file| file.before_hash.is_some())
}

/// Where a yes saves it, in words.
pub(super) fn destination(change: &Change) -> String {
    match change.root.scope {
        Scope::Project => format!("For this project, in .gertie/skills/{}", change.skill),
        Scope::User => format!("For every project, in your own skills ({})", change.skill),
    }
}

pub(super) fn source(change: &Change) -> Option<String> {
    let title = change.source_title.as_deref().unwrap_or_default();
    match change.source_kind {
        SourceKind::Session if title.is_empty() => Some("Learned from this chat".into()),
        SourceKind::Session => Some(format!("Learned from the chat \u{201c}{title}\u{201d}")),
        SourceKind::Document | SourceKind::Url => Some(format!("Learned from {title}")),
        SourceKind::Hand => None,
    }
}

impl ChatView {
    /// Where proposed skills are kept. Without it `/learn` says it can't.
    pub fn set_skill_changes(&mut self, store: Option<Arc<SkillChangeStore>>) {
        self.skill_changes = store;
        // A card drawn before had nothing to read from.
        self.skill_cards.clear();
    }

    pub fn settings_panel_for_test(&self) -> Entity<SettingsPanelView> {
        self.settings_panel.clone()
    }

    /// The message `/learn` sends, or why it can't.
    pub(super) fn learn_text(&self, argument: &str) -> Result<String, String> {
        if self.skill_changes.is_none() {
            return Err("Skills can't be saved here, so /learn has nowhere to put one.".into());
        }
        let source = gertie_tools::skills::learn_source(argument, &self.workspace_root)?;
        if source == gertie_tools::skills::LearnSource::Session && self.session_id.is_none() {
            return Err(
                "This chat has nothing to learn from yet. /learn also takes a file \
                        or a URL."
                    .into(),
            );
        }
        Ok(gertie_tools::skills::learn_message(&source))
    }

    /// The palette's way in: the command in the composer, with room for a
    /// source. A draft there is left alone.
    pub(super) fn start_learn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.read(cx).value().trim().is_empty() {
            self.push_notice("Send or clear your draft first, then /learn.", cx);
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value("/learn ", window, cx));
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The change a row's call proposed, when it did.
    pub(super) fn skill_change_at(&self, index: usize) -> Option<ChangeId> {
        match self.turns.get(index)? {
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

    /// The answer. A yes is recorded, written, and in this chat's skills
    /// from its next message; a no writes nothing, and can still be said to a
    /// yes that couldn't be saved.
    pub(super) fn decide_skill(&mut self, index: usize, save: bool, cx: &mut Context<Self>) {
        let (Some(id), Some(store)) = (self.skill_change_at(index), self.skill_changes.clone())
        else {
            return;
        };
        let answered = (|| {
            let change = store
                .change(id)?
                .ok_or(gertie_core::SkillChangeError::UnknownChange(id))?;
            if !save {
                return store.settle(id, Verdict::Rejected);
            }
            // Checked before the verdict, so a yes that can't be kept is
            // never on the record.
            store.check(id)?;
            if change.outcome == Outcome::Proposed {
                store.settle(id, Verdict::Approved)?;
            }
            store.apply(id)
        })();
        match answered {
            Ok(()) if save => self.refresh_skills(cx),
            Ok(()) => {}
            Err(error @ gertie_core::SkillChangeError::MovedSinceProposed { .. }) => self
                .push_notice(
                    format!("Skill not saved: {error}. Ask for the change again to see it against the file as it is now."),
                    cx,
                ),
            Err(error) if save => self.push_notice(format!("Skill not saved: {error}."), cx),
            Err(error) => self.push_notice(format!("The skill can't be let go: {error}."), cx),
        }
        // Read again from the record, and measured again: the card folds.
        self.skill_cards.remove(&id);
        if index < self.list_state.item_count() {
            self.list_state.splice(index..index + 1, 1);
        }
        cx.notify();
    }

    /// This folder's skills as they are on disk now, for the chat's next
    /// message and a turn already running.
    fn refresh_skills(&mut self, cx: &mut Context<Self>) {
        match (self.switch)(&self.workspace_root, &self.scopes()) {
            Ok(switched) => {
                self.tools = switched.tools;
                self.system_prompt = switched.system_prompt;
                self.publish_live();
                // The other open chats rebuild theirs, as for a settings save.
                cx.emit(ChatViewEvent::ConfigSaved);
            }
            Err(error) => self.push_notice(
                format!("The skill is saved, but this chat can't load it yet: {error}"),
                cx,
            ),
        }
    }

    pub(super) fn render_skill_card(
        &mut self,
        index: usize,
        id: ChangeId,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.skill_cards.contains_key(&id) {
            let card = self
                .skill_changes
                .as_ref()
                .and_then(|store| SkillCard::read(store, id));
            self.skill_cards.insert(id, card);
        }
        let pal = ink::palette(cx);
        let row = |words: String| {
            div()
                .id(SharedString::from(format!("skill-{index}")))
                .test_support()
                .w_full()
                .font_family(ink::SANS)
                .text_size(px(12.))
                .text_color(pal.text_muted)
                .child(words)
                .into_any_element()
        };
        let Some(Some(card)) = self.skill_cards.get(&id) else {
            return row("A proposed skill, no longer on record".into());
        };
        let change = &card.change;
        if !waits(change) {
            let name = &change.skill;
            return row(if change.outcome == Outcome::Rejected {
                format!("Skill let go: {name}")
            } else if change.is_rolled_back() {
                format!("Skill saved, then undone: {name}")
            } else {
                format!("Skill saved: {name}. {}", destination(change))
            });
        }

        let muted = |words: String| {
            div()
                .pt(px(4.))
                .text_size(px(12.))
                .text_color(pal.text_muted)
                .child(words)
        };
        let button = |name: &str, solid: bool, cx: &App| {
            quiet_button(
                Button::new(SharedString::from(format!("{name}-{index}"))),
                solid,
                cx,
            )
        };
        let retry = change.outcome != Outcome::Proposed;
        let unreadable = card.unreadable;
        let body = v_flex()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(pal.text)
                    .child(if refines(change) {
                        format!("Gertie wants to change the skill {}", change.skill)
                    } else {
                        format!("Gertie wants to keep a new skill, {}", change.skill)
                    }),
            )
            .child(
                div()
                    .pt(px(6.))
                    .font_family(ink::SERIF)
                    .text_size(px(14.))
                    .line_height(gpui_kit::relative(1.6))
                    .text_color(pal.prose)
                    .child(change.reason.clone()),
            )
            .child(muted(destination(change)))
            .children(source(change).map(muted))
            .when(change.source_kind == SourceKind::Url, |body| {
                body.child(
                    div()
                        .pt(px(6.))
                        .text_size(px(12.))
                        .text_color(pal.wait)
                        .child("This came from the web, so read it closely."),
                )
            })
            .when(unreadable, |body| {
                body.child(muted(
                    "Its text can't be read any more, so it can't be saved.".into(),
                ))
            })
            .child(
                v_flex()
                    .id(SharedString::from(format!("skill-diff-{index}")))
                    .mt(px(10.))
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .gap(px(12.))
                    .children(
                        card.files
                            .iter()
                            .map(|(path, patch)| file_diff(path, patch, pal, cx)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pt(px(11.))
                    .items_center()
                    .flex_wrap()
                    .when(!unreadable, |row| {
                        row.child(
                            button("save-skill", true, cx)
                                .label(if retry {
                                    "Try saving again"
                                } else {
                                    "Save skill"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.decide_skill(index, true, cx)
                                })),
                        )
                    })
                    .child(
                        button("drop-skill", false, cx)
                            .label("Let it go")
                            .border_color(gpui_kit::transparent_black())
                            .bg(gpui_kit::transparent_black())
                            .tooltip("Save none of it")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.decide_skill(index, false, cx)
                            })),
                    ),
            );
        asking_card(format!("skill-dot-{index}"), None, pal.card, pal)
            .id(SharedString::from(format!("skill-{index}")))
            .test_support()
            .max_w(px(640.))
            .child(body)
            .into_any_element()
    }
}

fn file_diff(path: &str, patch: &crate::diff::Patch, pal: Palette, cx: &App) -> AnyElement {
    v_flex()
        .flex_shrink_0()
        .gap(px(4.))
        .child(
            div()
                .font_family(ink::MONO)
                .text_size(px(11.5))
                .text_color(pal.text)
                .child(path.to_string()),
        )
        .child(super::transcript::diff_element(
            patch,
            pal.text_muted,
            pal,
            cx,
        ))
        .into_any_element()
}
