//! The Skills page (#181): what changed in each skill, why, where the
//! change came from and how it ended, with a way back. It only reads the
//! record (#123) and calls its rollback, or lets a waiting proposal go: its
//! chat may be deleted. A yes is given in the chat, where the diff is.

use super::*;
use crate::chat::memory_panel::short_date;
use gertie_core::{Change, ChangeId, Outcome, Scope, SkillChangeStore, SkillRoot, SourceKind};
use std::sync::Arc;

/// The record and the user's skill directory: the project's follows the
/// chat's folder.
#[derive(Clone)]
pub struct SkillRecord {
    pub changes: Arc<SkillChangeStore>,
    pub user_skills: std::path::PathBuf,
}

/// The page as last read, and the rollback waiting for its yes.
#[derive(Default)]
pub(super) struct SkillsPage {
    record: Option<SkillRecord>,
    skills: Vec<SkillHistory>,
    failed: Option<String>,
    confirming: Option<ChangeId>,
}

struct SkillHistory {
    name: String,
    scope: Scope,
    changes: Vec<ChangeRow>,
}

struct ChangeRow {
    id: ChangeId,
    reason: String,
    /// Origin, source and date, in words.
    from: String,
    outcome: String,
    undo: Undo,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Undo {
    /// Nothing on disk to take back.
    None,
    /// Still waiting, so it can be let go.
    LetGo,
    /// A later change was saved over it: that one goes first.
    LaterFirst,
    /// Rolling back removes files the change created.
    Removes,
    Restores,
}

/// Every skill of a root with a record, the latest changed first.
fn histories(record: &SkillRecord, root: &SkillRoot) -> Result<Vec<SkillHistory>, String> {
    let mut skills: Vec<SkillHistory> = Vec::new();
    let changes = record
        .changes
        .changes_in(root)
        .map_err(|error| error.to_string())?;
    for change in &changes {
        let row = ChangeRow {
            id: change.id,
            from: came_from(change, &record.changes),
            outcome: outcome_words(change, &record.changes),
            undo: undo_of(change, &changes),
            reason: change.reason.clone(),
        };
        match skills.iter_mut().find(|skill| skill.name == change.skill) {
            Some(skill) => skill.changes.push(row),
            None => skills.push(SkillHistory {
                name: change.skill.clone(),
                scope: root.scope,
                changes: vec![row],
            }),
        }
    }
    Ok(skills)
}

fn undo_of(change: &Change, all: &[Change]) -> Undo {
    if change.is_rolled_back() || change.outcome == Outcome::Rejected {
        return Undo::None;
    }
    if !change.is_applied() {
        return Undo::LetGo;
    }
    if all.iter().any(|other| change.is_under(other)) {
        return Undo::LaterFirst;
    }
    if change.files.iter().all(|file| file.before_hash.is_none()) {
        Undo::Removes
    } else {
        Undo::Restores
    }
}

/// "Learned in “the 2.7 release”, Dec 29": the origin, what it came from
/// under its title as it is now, and when.
fn came_from(change: &Change, store: &SkillChangeStore) -> String {
    let verb = match change.origin.as_str() {
        "learn" => "Learned",
        "extract" => "Suggested when a chat ended",
        _ => "Changed by hand",
    };
    let title = match change.source_session() {
        // A chat renamed since is cited as it reads now; a deleted one
        // keeps the title the record took.
        Some(session) => store
            .session_title(session)
            .or_else(|| change.source_title.clone()),
        None => change.source_title.clone(),
    }
    .filter(|title| !title.is_empty());
    let source = match (change.source_kind, title) {
        (SourceKind::Session, Some(title)) => format!(" in \u{201c}{title}\u{201d}"),
        (SourceKind::Session, None) => " in an earlier chat".into(),
        (SourceKind::Document | SourceKind::Url, Some(title)) => format!(" from {title}"),
        _ => String::new(),
    };
    format!("{verb}{source}, {}", day(&change.proposed_at, store))
}

/// A record's timestamp as "Dec 29", the day it was where the user is.
fn day(stamp: &str, store: &SkillChangeStore) -> String {
    let local = store.local_day(stamp);
    short_date(local.as_deref().unwrap_or(stamp))
}

fn outcome_words(change: &Change, store: &SkillChangeStore) -> String {
    if let Some(at) = &change.rolled_back_at {
        return format!("Rolled back {}", day(at, store));
    }
    match change.outcome {
        Outcome::Proposed => "Waiting for your answer in its chat".into(),
        Outcome::Rejected => "Let go".into(),
        Outcome::Approved | Outcome::Edited if !change.is_applied() => {
            "Approved, but not saved".into()
        }
        Outcome::Approved => "Saved".into(),
        Outcome::Edited => "Saved with your edits".into(),
    }
}

impl SettingsPanelView {
    /// Where the page reads from. None shows it with nothing to say.
    pub fn set_skill_record(&mut self, record: Option<SkillRecord>) {
        self.skills.record = record;
    }

    /// Reads the record again: on opening the page, after a rollback, and
    /// when the chat's folder changes.
    pub(super) fn load_skills(&mut self) {
        self.skills.confirming = None;
        self.skills.failed = None;
        self.skills.skills.clear();
        let Some(record) = self.skills.record.clone() else {
            return;
        };
        let mut roots = Vec::new();
        if let Some((root, _)) = &self.project {
            roots.push(SkillRoot::project(root));
        }
        roots.push(SkillRoot {
            scope: Scope::User,
            path: record.user_skills.clone(),
        });
        for root in roots {
            match histories(&record, &root) {
                Ok(skills) => self.skills.skills.extend(skills),
                Err(error) => self.skills.failed = Some(error),
            }
        }
    }

    fn roll_back(&mut self, id: ChangeId, cx: &mut Context<Self>) {
        let Some(record) = &self.skills.record else {
            return;
        };
        self.status = Some(match record.changes.rollback(id) {
            Ok(()) => {
                // Every open chat's skills are rebuilt, as for a save.
                cx.emit(SettingsEvent::Saved);
                ("Rolled back.".to_string(), false)
            }
            Err(gertie_core::SkillChangeError::Edited { path }) => (
                format!(
                    "Not rolled back: {path} was edited after this change, and your edit stays."
                ),
                true,
            ),
            Err(error) => (format!("Not rolled back: {error}."), true),
        });
        self.load_skills();
        cx.notify();
    }

    fn let_go(&mut self, id: ChangeId, cx: &mut Context<Self>) {
        let Some(record) = &self.skills.record else {
            return;
        };
        let rejected = gertie_core::memory::Verdict::Rejected;
        self.status = Some(match record.changes.settle(id, rejected) {
            Ok(()) => {
                // Its card, in a chat still open, reads the record again.
                cx.emit(SettingsEvent::Saved);
                ("Let go. Nothing was saved.".to_string(), false)
            }
            Err(error) => (format!("Not let go: {error}."), true),
        });
        self.load_skills();
        cx.notify();
    }

    pub(super) fn render_skills_section(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut cards = Vec::new();
        if let Some(error) = &self.skills.failed {
            cards.push(
                section_note(format!("The record can't be read: {error}"), cx).into_any_element(),
            );
        }
        if self.skills.skills.is_empty() {
            cards.push(
                settings_card("Skills", cx)
                    .child(section_note(
                        "No changes yet. Type /learn in a chat to keep what it worked out as a \
                         skill, or ask for a change to one you have. Each change shows here, with \
                         a way back.",
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        for skill in &self.skills.skills {
            let rows = skill
                .changes
                .iter()
                .map(|change| self.change_row(change, cx))
                .collect();
            cards.push(
                settings_card(skill.name.clone(), cx)
                    .id(SharedString::from(format!("skill-history-{}", skill.name)))
                    .test_support()
                    .child(section_note(
                        match skill.scope {
                            Scope::Project => "In this project",
                            Scope::User => "In every project",
                        },
                        cx,
                    ))
                    .child(lined(rows, cx))
                    .into_any_element(),
            );
        }
        cards
    }

    fn change_row(&self, change: &ChangeRow, cx: &Context<Self>) -> AnyElement {
        let id = change.id;
        let asking = self.skills.confirming == Some(id);
        let button = |name: &str, solid: bool| {
            crate::ink::quiet_button(
                Button::new(SharedString::from(format!("{name}-{id}"))),
                solid,
                cx,
            )
        };
        let control = match change.undo {
            Undo::None => div().into_any_element(),
            Undo::LetGo => button("let-go", false)
                .label("Let it go")
                .on_click(cx.listener(move |this, _, _, cx| this.let_go(id, cx)))
                .into_any_element(),
            Undo::LaterFirst => div()
                .max_w(px(130.))
                .child(section_note("Roll back the later change first", cx))
                .into_any_element(),
            Undo::Removes | Undo::Restores if asking => h_flex()
                .flex_shrink_0()
                .gap_2()
                .child(
                    button("rollback-yes", true)
                        .label("Roll back")
                        .on_click(cx.listener(move |this, _, _, cx| this.roll_back(id, cx))),
                )
                .child(
                    button("rollback-no", false)
                        .label("Keep it")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.skills.confirming = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
            Undo::Removes | Undo::Restores => button("rollback", false)
                .label("Roll back")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.skills.confirming = Some(id);
                    this.status = None;
                    cx.notify();
                }))
                .into_any_element(),
        };
        let question = asking.then_some(match change.undo {
            Undo::Removes => "Remove the files this change added?",
            _ => "Put the files back as they were before this change?",
        });
        let words = format!("{}. {}", change.from, change.outcome);
        setting_row(
            change.reason.clone(),
            Some(match question {
                Some(question) => format!("{words}. {question}"),
                None => format!("{words}."),
            }),
            control,
            cx,
        )
        .id(SharedString::from(format!("skill-change-{id}")))
        .test_support()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gertie_core::{ChangeRequest, ProposedFile, SessionStore, memory::Verdict};

    #[test]
    fn a_history_is_newest_first_and_cites_the_chat_by_its_title_now() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(SessionStore::open(std::path::Path::new(":memory:")).unwrap());
        let chat = sessions.create_session("the 2.7 release").unwrap();
        let record = SkillRecord {
            changes: Arc::new(
                SkillChangeStore::open(&dir.path().join("changes"), sessions.clone()).unwrap(),
            ),
            user_skills: dir.path().join("skills"),
        };
        let root = SkillRoot::project(dir.path());
        let save = |skill: &str, text: &str, reason: &str| {
            let request = ChangeRequest {
                root: root.clone(),
                skill: skill.into(),
                origin: "learn".into(),
                source_kind: SourceKind::Hand,
                source_ref: None,
                source_title: None,
                reason: reason.into(),
                proposer: "test".into(),
                files: vec![ProposedFile {
                    path: "SKILL.md".into(),
                    content: text.into(),
                }],
            }
            .with_session(chat, "an old title");
            let id = record.changes.begin(&request).unwrap();
            record.changes.settle(id, Verdict::Approved).unwrap();
            record.changes.apply(id).unwrap();
            id
        };
        save("release", "v1", "first");
        save("other", "v1", "unrelated");
        let second = save("release", "v2", "second");

        let read = || histories(&record, &root).unwrap();
        let skills = read();
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "release");
        let rows = &skills[0].changes;
        assert_eq!(
            (rows[0].reason.as_str(), rows[1].reason.as_str()),
            ("second", "first")
        );
        assert!(
            rows[0]
                .from
                .starts_with("Learned in \u{201c}the 2.7 release\u{201d}, "),
            "{}",
            rows[0].from
        );
        assert!(rows[0].undo == Undo::Restores && rows[1].undo == Undo::LaterFirst);

        record.changes.rollback(second).unwrap();
        let rows = &read()[0].changes;
        assert!(rows[0].outcome.starts_with("Rolled back "));
        assert!(rows[0].undo == Undo::None && rows[1].undo == Undo::Removes);
        // Another project's record is its own.
        let elsewhere = SkillRoot::project(&dir.path().join("elsewhere"));
        assert!(histories(&record, &elsewhere).unwrap().is_empty());
    }
}
