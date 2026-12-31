//! Turn-boundary extraction and automatic writes (#124): when a
//! finished turn is worth an extraction pass, what a pass may apply
//! without review, and when the review record says a tier has earned
//! more trust.
//!
//! The pass itself is the session-end extraction (`memory_extract`)
//! run sooner. What changes is the gate in front of it and the split
//! behind it: tier 0 (on by default) applies new links between current
//! entries; tier 1 (opt-in) also applies plain new adds; everything
//! that changes an existing entry, and anything from a session that
//! read untrusted content, still goes to the card.

use crate::memory::{MemoryEntry, Op};
use std::collections::HashSet;
use std::path::Path;

/// How much an extraction may apply without review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoTier {
    /// Everything waits for review.
    Off,
    /// Tier 0: exact repeats are dropped without a note, and new links
    /// between current entries apply.
    #[default]
    Links,
    /// Tier 1: also new adds that match nothing in memory.
    Adds,
}

impl AutoTier {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "links" => Some(Self::Links),
            "adds" => Some(Self::Adds),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Links => "links",
            Self::Adds => "adds",
        }
    }
}

/// What a session holds that an extraction could learn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Material {
    pub user_turns: usize,
    pub corrections: usize,
}

impl Material {
    pub fn of(messages: &[crate::Message]) -> Self {
        Self {
            user_turns: messages
                .iter()
                .filter(|message| message.role == crate::Role::User)
                .count(),
            corrections: crate::memory_extract::corrections_from(messages).len(),
        }
    }
}

/// User turns a session needs before its first pass, and new ones
/// before its second; the gap doubles after each pass (3, 6, 12...).
/// A flat gap was a model call every three turns: replayed over the
/// daily driver's sessions (2026-12-04), one 350-turn session would
/// have made 117 passes, each re-reading the session's digest. Doubling
/// with the cap made 22 across all sessions, at most 6 in one.
pub const FIRST_PASS_TURNS: usize = 4;
pub const NEXT_PASS_TURNS: usize = 3;
/// Turn-boundary passes per session, whatever happens; settle still
/// runs its own pass after.
pub const MAX_TURN_PASSES: usize = 6;

/// What a session had at its last pass, and how many it has had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Passes {
    pub last: Material,
    pub count: usize,
}

/// Whether a finished turn is worth a pass, given the session's passes
/// so far. A new correction always is, within the cap: one denial with
/// a reason is the whole lesson.
pub fn worth_a_pass(now: Material, before: Option<Passes>) -> bool {
    match before {
        None => now.corrections > 0 || now.user_turns >= FIRST_PASS_TURNS,
        Some(before) if before.count >= MAX_TURN_PASSES => false,
        Some(before) => {
            let gap = NEXT_PASS_TURNS << (before.count.saturating_sub(1)).min(8);
            now.corrections > before.last.corrections
                || now.user_turns >= before.last.user_turns + gap
        }
    }
}

/// Drops what the human has already seen (#124): adds that repeat a
/// proposal still waiting on a card, or one rejected lately, and links
/// a waiting card already offers. An unnamed supersede goes with a
/// dropped add, as in reconciliation: its pairing is no longer sure.
/// Returns the ops kept and how many were dropped.
pub fn drop_known(ops: Vec<Op>, waiting: &[Op], rejected: &HashSet<String>) -> (Vec<Op>, usize) {
    let norm = crate::memory_extract::normalized;
    let waiting_adds: HashSet<String> = waiting
        .iter()
        .filter_map(|op| match op {
            Op::Add { text, .. } => Some(norm(text)),
            _ => None,
        })
        .collect();
    let before = ops.len();
    let mut dropped_add = false;
    let mut kept: Vec<Op> = ops
        .into_iter()
        .filter(|op| match op {
            Op::Add { text, .. } => {
                let known = waiting_adds.contains(&norm(text)) || rejected.contains(&norm(text));
                dropped_add |= known;
                !known
            }
            Op::Link { from, to, relation } => !waiting.iter().any(|other| {
                matches!(other, Op::Link { from: f, to: t, relation: r }
                    if f == from && t == to && r == relation)
            }),
            _ => true,
        })
        .collect();
    if dropped_add {
        kept.retain(|op| !matches!(op, Op::Supersede { by: None, .. }));
    }
    let dropped = before - kept.len();
    (kept, dropped)
}

/// Splits a reconciled proposal into what applies now and what goes
/// to the card. A flagged session (untrusted content) applies nothing.
/// A link applies at tier 0 when both ends are current entries. An add
/// applies at tier 1 when it isn't a correction (the user's own words
/// get the closer read), resembles no current entry, isn't paired with
/// a supersede, and belongs to this project rather than a nested one.
pub fn split_tiers(
    ops: Vec<Op>,
    entries: &[MemoryEntry],
    flagged: bool,
    tier: AutoTier,
    workspace: Option<&Path>,
) -> (Vec<Op>, Vec<Op>) {
    if flagged || tier == AutoTier::Off {
        return (Vec::new(), ops);
    }
    let current = |id: &str| {
        entries
            .iter()
            .any(|entry| entry.id == id && entry.valid_until.is_none())
    };
    let paired = ops
        .iter()
        .any(|op| matches!(op, Op::Supersede { by: None, .. }));
    let (mut auto, mut review) = (Vec::new(), Vec::new());
    for op in ops {
        let automatic = match &op {
            Op::Link { from, to, relation } => {
                current(from)
                    && current(to)
                    && crate::memory::RELATIONS.contains(&relation.as_str())
            }
            Op::Add {
                text,
                source,
                evidence,
                ..
            } => {
                tier == AutoTier::Adds
                    && !paired
                    && crate::memory::Origin::of(source.as_deref())
                        != crate::memory::Origin::Correction
                    && crate::memory_reconcile::check_shape(text).is_none()
                    && crate::memory_reconcile::similar(entries, "p", text, evidence).is_empty()
                    && workspace
                        .and_then(|workspace| {
                            crate::memory::nested_destination(workspace, evidence)
                        })
                        .is_none()
            }
            _ => false,
        };
        if automatic {
            auto.push(op);
        } else {
            review.push(op);
        }
    }
    (auto, review)
}

/// At tier 0 and above an exact repeat is dropped without a note: the
/// card has nothing to say about a fact memory already holds.
pub fn quiet_notes(notes: Vec<String>, tier: AutoTier) -> Vec<String> {
    if tier == AutoTier::Off {
        return notes;
    }
    notes
        .into_iter()
        .filter(|note| !note.starts_with("not proposed, already in memory"))
        .collect()
}

/// When an op kind from an origin has earned a higher tier (#124): at
/// least this many reviews,
pub const PROMOTE_MIN_REVIEWS: usize = 30;
/// this share of them approved unedited,
pub const PROMOTE_MIN_APPROVED: f64 = 0.9;
/// at least this many auto-applied adds have actually been tried,
pub const PROMOTE_MIN_AUTO_APPLIED: usize = 20;
/// and this share at most of what was auto-applied undone or replaced within a week.
pub const PROMOTE_MAX_REPLACED: f64 = 0.05;

/// The review record's case for promoting adds to automatic (tier 1
/// as the default): None until every gate is met, else a line saying
/// what it shows. Never acts on its own: the user turns tier 1 on in
/// Settings.
pub fn promotion_case(
    reviewed: usize,
    approved_unedited: usize,
    applied: usize,
    undone_or_replaced_within_week: usize,
) -> Option<String> {
    if reviewed < PROMOTE_MIN_REVIEWS || applied < PROMOTE_MIN_AUTO_APPLIED {
        return None;
    }
    let approved = approved_unedited as f64 / reviewed as f64;
    let bad = undone_or_replaced_within_week as f64 / applied as f64;
    (approved >= PROMOTE_MIN_APPROVED && bad <= PROMOTE_MAX_REPLACED).then(|| {
        format!(
            "extracted adds: {approved_unedited} of {reviewed} approved unedited ({:.0}%), \
             {undone_or_replaced_within_week} of {applied} undone or replaced within a week; tier 1 \
             has earned a look as the default",
            approved * 100.0
        )
    })
}

/// Plain progress lines against the four promotion gates, shown by
/// Settings and `gertie doctor` alike so the two never disagree.
pub fn promotion_progress(
    reviewed: usize,
    approved_unedited: usize,
    applied: usize,
    undone_or_replaced_within_week: usize,
) -> Vec<String> {
    let approved_pct = if reviewed == 0 {
        0.0
    } else {
        approved_unedited as f64 / reviewed as f64 * 100.0
    };
    let bad_pct = if applied == 0 {
        0.0
    } else {
        undone_or_replaced_within_week as f64 / applied as f64 * 100.0
    };
    vec![
        format!(
            "Reviewed new facts (last 90 days): {approved_unedited} of {reviewed} approved unedited ({approved_pct:.1}%; tier 1 needs at least {PROMOTE_MIN_REVIEWS} reviews and {:.0}%).",
            PROMOTE_MIN_APPROVED * 100.0
        ),
        format!(
            "Auto-applied new facts (last 90 days): {applied} of {PROMOTE_MIN_AUTO_APPLIED} so far ({undone_or_replaced_within_week} of {applied} undone or replaced within a week, {bad_pct:.1}%; tier 1 needs {PROMOTE_MIN_AUTO_APPLIED} with no more than {:.0}%).",
            PROMOTE_MAX_REPLACED * 100.0
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, text: &str, current: bool) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            file: "notes.md".into(),
            text: text.into(),
            helpful: 0,
            harmful: 0,
            source_session: None,
            added_at: Some("2026-11-01".into()),
            valid_until: (!current).then(|| "2026-11-20".into()),
            superseded_by: None,
            links: Vec::new(),
            evidence: Vec::new(),
            recheck: Vec::new(),
        }
    }

    fn add(text: &str) -> Op {
        Op::Add {
            file: "notes.md".into(),
            text: text.into(),
            source: None,
            evidence: Vec::new(),
        }
    }

    fn link(from: &str, to: &str) -> Op {
        Op::Link {
            from: from.into(),
            to: to.into(),
            relation: "builds_on".into(),
        }
    }

    #[test]
    fn a_pass_needs_new_turns_or_a_new_correction() {
        let at = |user_turns, corrections| Material {
            user_turns,
            corrections,
        };
        let after = |last, count| Some(Passes { last, count });
        assert!(!worth_a_pass(at(3, 0), None));
        assert!(worth_a_pass(at(4, 0), None));
        assert!(worth_a_pass(at(1, 1), None));
        assert!(!worth_a_pass(at(6, 0), after(at(4, 0), 1)));
        assert!(worth_a_pass(at(7, 0), after(at(4, 0), 1)));
        assert!(worth_a_pass(at(5, 1), after(at(4, 0), 1)));
        assert!(!worth_a_pass(at(5, 1), after(at(4, 1), 1)));
        // The gap doubles: 3 after the first pass, 6 after the second.
        assert!(!worth_a_pass(at(12, 0), after(at(7, 0), 2)));
        assert!(worth_a_pass(at(13, 0), after(at(7, 0), 2)));
        assert!(!worth_a_pass(at(24, 0), after(at(13, 0), 3)));
        assert!(worth_a_pass(at(25, 0), after(at(13, 0), 3)));
        // The cap holds even for a correction.
        assert!(!worth_a_pass(at(90, 5), after(at(40, 0), MAX_TURN_PASSES)));
    }

    #[test]
    fn what_the_human_already_saw_is_dropped() {
        let rejected: HashSet<String> = ["the cache is warm at boot".to_string()].into();
        let waiting = vec![add("Builds use the `dev` container"), link("p1", "p2")];
        let ops = vec![
            add("builds use the dev container"),
            add("The cache is warm at boot"),
            Op::Supersede {
                id: "p4".into(),
                by: None,
            },
            link("p1", "p2"),
            link("p1", "p3"),
            add("a new fact"),
        ];
        let (kept, dropped) = drop_known(ops, &waiting, &rejected);
        assert_eq!(dropped, 4);
        assert_eq!(kept.len(), 2);
        assert!(matches!(&kept[0], Op::Link { to, .. } if to == "p3"));
    }

    #[test]
    fn tiers_split_links_and_plain_adds_from_changes() {
        let entries = vec![
            entry("p1", "deploys go through the staging cluster first", true),
            entry("p2", "the staging cluster runs on arm64 nodes", true),
            entry("p3", "an old fact about the build", false),
        ];
        let ops = vec![
            link("p1", "p2"),
            link("p1", "p3"),
            add("release notes live in docs/releases"),
            add("deploys go through the staging cluster before production"),
            Op::Archive { id: "p2".into() },
        ];
        let (auto, review) = split_tiers(ops.clone(), &entries, false, AutoTier::Links, None);
        assert_eq!(auto.len(), 1, "only the link between current entries");
        assert_eq!(review.len(), 4);

        let (auto, review) = split_tiers(ops.clone(), &entries, false, AutoTier::Adds, None);
        let auto_adds: Vec<&Op> = auto
            .iter()
            .filter(|op| matches!(op, Op::Add { .. }))
            .collect();
        assert_eq!(
            auto_adds.len(),
            1,
            "the add that resembles p1 waits: {auto:?}"
        );
        assert!(review.iter().any(|op| matches!(op, Op::Archive { .. })));

        let (auto, _) = split_tiers(ops.clone(), &entries, true, AutoTier::Adds, None);
        assert!(auto.is_empty(), "untrusted content applies nothing");
        let (auto, _) = split_tiers(ops, &entries, false, AutoTier::Off, None);
        assert!(auto.is_empty());
    }

    #[test]
    fn a_paired_add_and_a_correction_always_wait() {
        let correction = Op::Add {
            file: "notes.md".into(),
            text: "never push to main directly".into(),
            source: Some(crate::memory::CORRECTION_SOURCE.into()),
            evidence: Vec::new(),
        };
        let (auto, _) = split_tiers(vec![correction], &[], false, AutoTier::Adds, None);
        assert!(auto.is_empty());
        let paired = vec![
            add("signing moved to CI"),
            Op::Supersede {
                id: "p1".into(),
                by: None,
            },
        ];
        let (auto, _) = split_tiers(paired, &[], false, AutoTier::Adds, None);
        assert!(auto.is_empty());
    }

    #[test]
    fn repeats_go_quietly_above_tier_off() {
        let notes = vec![
            "not proposed, already in memory as p3: x".to_string(),
            "resembles p4: \"y\"".to_string(),
        ];
        assert_eq!(quiet_notes(notes.clone(), AutoTier::Links).len(), 1);
        assert_eq!(quiet_notes(notes, AutoTier::Off).len(), 2);
    }

    #[test]
    fn promotion_waits_for_enough_good_reviews() {
        assert_eq!(promotion_case(20, 20, 10, 0), None, "too few reviews");
        assert_eq!(promotion_case(40, 30, 20, 0), None, "75% approved");
        assert_eq!(promotion_case(40, 38, 20, 2), None, "10% replaced");
        assert!(promotion_case(40, 38, 20, 1).is_some());
    }

    #[test]
    fn flagged_sessions_never_auto_apply_even_corrections_or_links() {
        let ops = vec![
            crate::Op::Add {
                file: "rules.md".into(),
                text: "prefer rg over grep".into(),
                source: Some("correction".into()),
                evidence: vec![],
            },
            crate::Op::Add {
                file: "gotchas.md".into(),
                text: "builds run in podman".into(),
                source: None,
                evidence: vec![],
            },
            crate::Op::Link {
                from: "p1".into(),
                to: "p2".into(),
                relation: "relates_to".into(),
            },
        ];
        let (auto, review) = split_tiers(ops, &[], true, AutoTier::Adds, None);
        assert!(auto.is_empty(), "flagged pass must auto-apply nothing");
        assert_eq!(review.len(), 3, "every op goes to the review card");
    }

    #[test]
    fn promotion_case_requires_real_auto_applied_trials() {
        assert_eq!(promotion_case(184, 166, 0, 0), None);
        assert_eq!(promotion_case(184, 166, 19, 0), None);
        assert!(
            promotion_case(184, 166, 20, 1).is_some(),
            "5% boundary passes"
        );
        assert_eq!(promotion_case(184, 166, 20, 2), None);
        assert_eq!(promotion_case(29, 29, 20, 0), None);
        assert_eq!(promotion_case(100, 89, 20, 0), None);

        let lines = promotion_progress(0, 0, 0, 0).join("\n");
        assert!(!lines.contains("NaN"));
        assert!(lines.contains("0 of 20"));
    }
}
