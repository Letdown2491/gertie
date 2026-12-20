//! Write-time reconciliation (#125): every add is checked against the
//! current entries before it lands or reaches a card, and against the
//! shapes memory is not for.
//!
//! Most of what a store accumulates that later needs consolidating is
//! created at write time: a changed fact arrives as a second current
//! entry beside the first, or a status snapshot is saved as if it
//! stayed true. Both are cheaper to catch here than to clean up later.
//! Everything in this module is deterministic text comparison; no
//! model is asked.

use crate::memory::{MemoryEntry, Op};
use std::collections::BTreeSet;

/// Words that carry no subject. Short words (two letters or fewer) are
/// dropped by length.
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "are", "was", "were", "its", "this", "that", "with", "from", "not", "but",
    "then", "than", "does", "into", "only", "when", "what", "which", "who", "how", "all", "any",
    "can", "has", "have", "had", "will", "would", "should", "must", "also", "more", "most", "just",
    "via", "per", "one", "two", "they", "them", "their", "there", "here", "else", "each", "every",
    "never", "always", "use", "uses", "used",
];

/// Shared terms below this never count as a match: two short entries
/// agree on a word or two by chance.
const MATCH_MIN_SHARED: usize = 4;
/// The share of the shorter entry's terms the other must hold.
const MATCH_OVERLAP: f32 = 0.4;
/// Stricter bounds for turning an extracted add into a supersede of
/// the entry it matches. Measured on the daily driver's two stores
/// (112 current entries, 2026-12-04): at 0.5 overlap, two pairs of
/// related-but-different facts about one mechanism qualified (9 and
/// 11 shared terms, one pair already linked); at 0.6 neither does,
/// and reworded duplicates still do. Shared evidence does not lower
/// the bar: related facts cite the same file as often as duplicates.
const REPLACE_MIN_SHARED: usize = 6;
const REPLACE_OVERLAP: f32 = 0.6;

/// A current entry a new text resembles.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub id: String,
    pub text: String,
    /// The same fact in the same words (case, spacing and punctuation
    /// aside): nothing to add.
    pub duplicate: bool,
    /// Terms in common.
    pub shared: usize,
    /// Shared terms over the shorter entry's term count.
    pub overlap: f32,
    /// Both cite at least one of the same files.
    pub same_evidence: bool,
    /// The entry links to another entry or is linked from one: its
    /// relations are on record, so it is never offered as replaced.
    pub linked: bool,
}

impl Match {
    /// Close enough to propose replacing the entry rather than adding
    /// beside it.
    pub fn replaceable(&self) -> bool {
        self.duplicate
            || (!self.linked
                && self.shared >= REPLACE_MIN_SHARED
                && self.overlap >= REPLACE_OVERLAP)
    }
}

/// The subject terms of an entry's text: lowercased words of three or
/// more characters, identifiers kept whole (`pool.rs`, `max_tokens`,
/// `#46`), stopwords dropped.
pub fn terms(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '#')))
        .map(|word| word.trim_matches(|c: char| matches!(c, '.' | '-')))
        .filter(|word| word.chars().count() > 2 && !STOPWORDS.contains(word))
        .map(str::to_string)
        .collect()
}

/// Text with case, whitespace and punctuation folded away: two entries
/// that read the same compare equal.
fn folded(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// The current entries `text` resembles, closest first. Only entries
/// of the same tier (the prefix of `tier_prefix`) count: a global
/// preference and a project fact are different records even when they
/// share words. `evidence` is the new entry's cited paths.
pub fn similar(
    entries: &[MemoryEntry],
    tier_prefix: &str,
    text: &str,
    evidence: &[String],
) -> Vec<Match> {
    let new_terms = terms(text);
    let new_folded = folded(text);
    let mut matches: Vec<Match> = entries
        .iter()
        .filter(|entry| entry.valid_until.is_none() && entry.id.starts_with(tier_prefix))
        .filter_map(|entry| {
            let duplicate = !new_folded.is_empty() && folded(&entry.text) == new_folded;
            let old_terms = terms(&entry.text);
            let shared = new_terms.intersection(&old_terms).count();
            let smaller = new_terms.len().min(old_terms.len()).max(1);
            let overlap = shared as f32 / smaller as f32;
            let same_evidence = entry.evidence.iter().any(|cited| {
                evidence
                    .iter()
                    .any(|path| path.trim_start_matches("./") == cited.path)
            });
            let close = shared >= MATCH_MIN_SHARED && overlap >= MATCH_OVERLAP;
            (duplicate || close).then(|| Match {
                id: entry.id.clone(),
                text: entry.text.clone(),
                duplicate,
                shared,
                overlap,
                same_evidence,
                linked: !entry.links.is_empty()
                    || entries.iter().any(|other| {
                        other.valid_until.is_none()
                            && other.links.iter().any(|link| link.to == entry.id)
                    }),
            })
        })
        .collect();
    matches.sort_by(|a, b| {
        b.duplicate
            .cmp(&a.duplicate)
            .then(b.same_evidence.cmp(&a.same_evidence))
            .then(b.overlap.total_cmp(&a.overlap))
            .then(b.shared.cmp(&a.shared))
    });
    matches
}

/// Why a text is not a durable fact.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// Status of the moment: release readiness, what is still open, a
    /// state "as of" a date. True when written, wrong soon after, and
    /// cheaper to check live than to remember.
    Snapshot(&'static str),
    /// An account of what happened in a session rather than what it
    /// established.
    Narration(&'static str),
}

impl Shape {
    /// What it reads as, for a card or a lint line.
    pub fn label(&self) -> String {
        match self {
            Shape::Snapshot(why) => format!("reads as status ({why})"),
            Shape::Narration(why) => format!("reads as a session account ({why})"),
        }
    }

    /// What the writer should do instead, in one sentence.
    pub fn advice(&self) -> String {
        match self {
            Shape::Snapshot(why) => format!(
                "this reads as status that will go stale ({why}). Save the durable part instead \
                 (a rule, a cause, where to check), or nothing: status is cheaper to check live"
            ),
            Shape::Narration(why) => format!(
                "this reads as an account of a session ({why}). Save only the fact it \
                 established, worded so it holds without the story"
            ),
        }
    }
}

const SNAPSHOT_PHRASES: &[(&str, &str)] = &[
    ("not ready", "\"not ready\""),
    ("not yet ", "\"not yet\""),
    ("not released", "\"not released\""),
    ("not merged", "\"not merged\""),
    ("not tagged", "\"not tagged\""),
    ("not pushed", "\"not pushed\""),
    ("release state", "a release state"),
    ("release status", "a release status"),
    ("roadmap as of", "a roadmap as of a date"),
    ("currently ", "\"currently\""),
    ("right now", "\"right now\""),
    ("uncommitted", "uncommitted work"),
    ("work in progress", "work in progress"),
    ("still open", "\"still open\""),
    ("still pending", "\"still pending\""),
    ("still waiting", "\"still waiting\""),
    ("still needs", "\"still needs\""),
    ("still missing", "\"still missing\""),
    ("still unreleased", "\"still unreleased\""),
];

const NARRATION_PHRASES: &[(&str, &str)] = &[
    ("i tried", "first person, \"I tried\""),
    ("i wrote", "first person, \"I wrote\""),
    ("i ran ", "first person, \"I ran\""),
    ("i did ", "first person, \"I did\""),
    ("we tried", "first person, \"we tried\""),
    ("my draft", "first person, \"my draft\""),
    ("my answer", "first person, \"my answer\""),
    ("my reply", "first person, \"my reply\""),
    ("in this session", "\"in this session\""),
    ("in that session", "\"in that session\""),
];

/// Whether `text` is a snapshot or a narration, and why. Phrases are
/// matched on word boundaries so "currently" inside an identifier or
/// "i ran" inside "ui ran" do not count.
pub fn check_shape(text: &str) -> Option<Shape> {
    let lower = format!(" {} ", text.to_lowercase());
    let at_word = |phrase: &str| {
        lower.match_indices(phrase).any(|(at, _)| {
            lower[..at]
                .chars()
                .next_back()
                .is_none_or(|before| !before.is_alphanumeric())
        })
    };
    // "as of" counts only before a date or a version: "as of 2026-12-02".
    let dated = lower.match_indices("as of ").any(|(at, phrase)| {
        lower[at + phrase.len()..]
            .chars()
            .next()
            .is_some_and(|next| next.is_ascii_digit() || next == 'v')
    });
    if dated {
        return Some(Shape::Snapshot("a state \"as of\" a date"));
    }
    if let Some((_, why)) = SNAPSHOT_PHRASES.iter().find(|(phrase, _)| at_word(phrase)) {
        return Some(Shape::Snapshot(why));
    }
    if let Some((_, why)) = NARRATION_PHRASES.iter().find(|(phrase, _)| at_word(phrase)) {
        return Some(Shape::Narration(why));
    }
    None
}

/// Reconciles an extraction's ops against the store before the card:
///
/// - An add that repeats a current entry is dropped.
/// - An add shaped as a snapshot or a narration is dropped.
/// - The batch's one add, when it closely matches a current entry the
///   batch does not already touch, gains a supersede of that entry, so
///   the card offers a replacement rather than a second entry.
/// - Any other add that resembles an entry keeps going, with a note
///   naming the entry it resembles.
///
/// Returns the ops and one line per change for the card.
pub fn reconcile_ops(ops: Vec<Op>, entries: &[MemoryEntry]) -> (Vec<Op>, Vec<String>) {
    let mut notes = Vec::new();
    let touched: BTreeSet<String> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Update { id, .. } | Op::Supersede { id, .. } | Op::Archive { id } => {
                Some(id.clone())
            }
            _ => None,
        })
        .collect();
    let mut kept = Vec::new();
    let mut dropped_add = false;
    for op in ops {
        if let Op::Add { text, evidence, .. } = &op {
            if let Some(shape) = check_shape(text) {
                notes.push(format!("not proposed, {}: {text}", shape.label()));
                dropped_add = true;
                continue;
            }
            let found = similar(entries, "p", text, evidence);
            if let Some(duplicate) = found.iter().find(|found| found.duplicate) {
                notes.push(format!(
                    "not proposed, already in memory as {}: {text}",
                    duplicate.id
                ));
                dropped_add = true;
                continue;
            }
        }
        kept.push(op);
    }
    // An unnamed supersede pairs with the batch's lone add; if an add
    // was dropped, that pairing is no longer sure.
    if dropped_add {
        kept.retain(|op| match op {
            Op::Supersede { id, by: None } => {
                notes.push(format!(
                    "supersede {id} not proposed (its replacement was dropped)"
                ));
                false
            }
            _ => true,
        });
    }
    let adds: Vec<usize> = kept
        .iter()
        .enumerate()
        .filter(|(_, op)| matches!(op, Op::Add { .. }))
        .map(|(at, _)| at)
        .collect();
    let paired = kept
        .iter()
        .any(|op| matches!(op, Op::Supersede { by: None, .. }));
    let mut extra = Vec::new();
    for &at in &adds {
        let Op::Add { text, evidence, .. } = &kept[at] else {
            continue;
        };
        let Some(best) = similar(entries, "p", text, evidence)
            .into_iter()
            .find(|found| !touched.contains(&found.id))
        else {
            continue;
        };
        if adds.len() == 1 && !paired && best.replaceable() {
            notes.push(format!(
                "replaces {} (close match): was \"{}\"",
                best.id, best.text
            ));
            extra.push(Op::Supersede {
                id: best.id,
                by: None,
            });
        } else {
            notes.push(format!(
                "resembles {}: \"{}\"; if the add replaces it, edit the card to supersede it",
                best.id, best.text
            ));
        }
    }
    kept.extend(extra);
    (kept, notes)
}

/// The cleanup half of #125: current entries already in the store
/// that read as a snapshot or a narration, as archive ops with one
/// note each naming the entry and why. The key is stable for one set
/// of ids, so a denied card is not offered again until the set
/// changes. None when nothing qualifies. Never applied here: the
/// caller puts it on the review card.
pub fn status_cleanup(entries: &[MemoryEntry]) -> Option<(Vec<Op>, Vec<String>, String)> {
    let mut found: Vec<(&MemoryEntry, Shape)> = entries
        .iter()
        .filter(|entry| entry.valid_until.is_none() && entry.superseded_by.is_none())
        .filter_map(|entry| check_shape(&entry.text).map(|shape| (entry, shape)))
        .collect();
    if found.is_empty() {
        return None;
    }
    found.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    let ops = found
        .iter()
        .map(|(entry, _)| Op::Archive {
            id: entry.id.clone(),
        })
        .collect();
    let notes = found
        .iter()
        .map(|(entry, shape)| {
            format!(
                "{} reads as {}: \"{}\"; archive it, or edit the card to supersede it with the durable part",
                entry.id,
                shape.label(),
                entry.text
            )
        })
        .collect();
    let key = format!(
        "status-cleanup-{}",
        found
            .iter()
            .map(|(entry, _)| entry.id.as_str())
            .collect::<Vec<_>>()
            .join(",")
    );
    Some((ops, notes, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Evidence;

    fn entry(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            file: "gotchas.md".into(),
            text: text.into(),
            helpful: 0,
            harmful: 0,
            source_session: None,
            added_at: Some("2026-12-01".into()),
            valid_until: None,
            superseded_by: None,
            links: Vec::new(),
            evidence: Vec::new(),
            recheck: Vec::new(),
        }
    }

    fn add(text: &str) -> Op {
        Op::Add {
            file: "gotchas.md".into(),
            text: text.into(),
            source: None,
            evidence: Vec::new(),
        }
    }

    // From the daily driver's stores: the same fact written twice.
    const LINKER_OLD: &str = "the host is atomic (Silverblue) with no linker or toolchain: build, \
                              test, clippy and fmt run through ./scripts/build.sh in the podman \
                              container";
    const LINKER_NEW: &str = "the host has no C linker: every gertie build, test and clippy check \
                              runs through ./scripts/build.sh in the podman container";

    #[test]
    fn a_reworded_fact_matches_and_an_unrelated_one_does_not() {
        let entries = vec![
            entry("p3", LINKER_OLD),
            entry(
                "p4",
                "release notes live in the AppStream metainfo and the Orchard listing",
            ),
        ];
        let found = similar(&entries, "p", LINKER_NEW, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].id, "p3");
        assert!(found[0].replaceable(), "{found:?}");
        assert!(
            similar(
                &entries,
                "p",
                "the eval writes JSONL under the data dir",
                &[]
            )
            .is_empty()
        );
    }

    #[test]
    fn related_but_different_facts_match_without_being_replaceable() {
        // A feature and the mockup of it: they share a subject, and
        // replacing one with the other would lose a fact.
        let entries = vec![entry(
            "p41",
            "1.3.0 extended the UI with the status column and riding card (#33, #34)",
        )];
        let found = similar(
            &entries,
            "p",
            "the visual spec for the status column and riding card is the HTML mockup in a gist",
            &[],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(!found[0].replaceable(), "{found:?}");
    }

    #[test]
    fn a_linked_entry_is_never_offered_as_replaced() {
        let mut old = entry("p3", LINKER_OLD);
        old.links = vec![crate::memory::Link {
            relation: "relates_to".into(),
            to: "p4".into(),
        }];
        let found = similar(&[old, entry("p4", "unrelated")], "p", LINKER_NEW, &[]);
        assert!(found[0].linked && !found[0].replaceable(), "{found:?}");
    }

    #[test]
    fn superseded_and_other_tier_entries_never_match() {
        let mut old = entry("p3", LINKER_OLD);
        old.valid_until = Some("2026-12-02".into());
        let global = entry("g1", LINKER_OLD);
        assert!(similar(&[old, global], "p", LINKER_NEW, &[]).is_empty());
    }

    #[test]
    fn the_same_text_is_a_duplicate_whatever_its_punctuation() {
        let entries = vec![entry("p9", "Use cargo clean, never rm -rf target.")];
        let found = similar(&entries, "p", "use cargo clean; never rm -rf target", &[]);
        assert!(found[0].duplicate);
    }

    #[test]
    fn shared_evidence_lowers_the_bar_for_replacing() {
        let mut old = entry(
            "p5",
            "pool warms five connections at boot before the first request",
        );
        old.evidence = vec![Evidence {
            path: "src/pool.rs".into(),
            hash: "abc".into(),
        }];
        let text = "pool warms ten connections at boot, after the config loads";
        let cited = vec!["src/pool.rs".to_string()];
        let with = similar(&[old.clone()], "p", text, &cited);
        let without = similar(&[old], "p", text, &[]);
        assert!(with[0].same_evidence && !without[0].same_evidence);
        assert!(
            !with[0].replaceable(),
            "shared files alone never make a replacement"
        );
    }

    #[test]
    fn snapshots_and_narration_are_recognized() {
        // The daily driver's own stale entries.
        for text in [
            "kumaOS 45.10.0 is not ready to release: the version in Cargo.toml is still 45.9.0",
            "noscat roadmap as of 2026-12-02: 0.9.0 released",
            "gertie release state 2026-12-02: v2.1.0 tagged and pushed",
            "the branch currently carries 33 uncommitted files",
        ] {
            assert!(
                matches!(check_shape(text), Some(Shape::Snapshot(_))),
                "{text}"
            );
        }
        assert!(matches!(
            check_shape("The user rejected my drafts as flat and said the work was on VOICE.md"),
            Some(Shape::Narration(_))
        ));
    }

    #[test]
    fn durable_facts_pass_the_shape_check() {
        for text in [
            "on a rejected (non-fast-forward) push to gertie origin, rebase onto origin and re-push",
            "satori pins gpui-pre =0.3.9; official crates.io gpui is frozen at 0.2.2",
            "the host has no C linker: builds run through ./scripts/build.sh",
            "concurrently running sessions share one sidecar database",
            "the UI ran the check on save",
        ] {
            assert_eq!(check_shape(text), None, "{text}");
        }
    }

    #[test]
    fn extraction_drops_repeats_and_snapshots_and_pairs_a_close_add() {
        let entries = vec![
            entry("p3", LINKER_OLD),
            entry("p9", "use cargo clean, never rm -rf target"),
        ];
        let (ops, notes) = reconcile_ops(
            vec![
                add("Use cargo clean, never rm -rf target."),
                add("kumaUI v0.13.0 is not ready: the tag was never pushed"),
                add(LINKER_NEW),
            ],
            &entries,
        );
        assert_eq!(ops.len(), 2, "{ops:?}");
        assert!(matches!(&ops[0], Op::Add { text, .. } if text == LINKER_NEW));
        assert!(matches!(&ops[1], Op::Supersede { id, by: None } if id == "p3"));
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].contains("already in memory as p9"));
        assert!(notes[1].contains("reads as status"));
        assert!(notes[2].contains("replaces p3") && notes[2].contains("Silverblue"));
    }

    #[test]
    fn several_adds_only_note_what_they_resemble() {
        // With two adds an unnamed supersede cannot say which replaces
        // the entry, so the card names the match and pairs nothing.
        let entries = vec![entry("p3", LINKER_OLD)];
        let (ops, notes) = reconcile_ops(
            vec![
                add(LINKER_NEW),
                add("the eval writes JSONL under the data dir"),
            ],
            &entries,
        );
        assert_eq!(ops.len(), 2);
        assert!(!ops.iter().any(|op| matches!(op, Op::Supersede { .. })));
        assert!(notes[0].contains("resembles p3"), "{notes:?}");
    }

    #[test]
    fn an_entry_the_batch_already_retires_is_not_matched_again() {
        let entries = vec![entry("p3", LINKER_OLD)];
        let (ops, notes) = reconcile_ops(
            vec![
                add(LINKER_NEW),
                Op::Supersede {
                    id: "p3".into(),
                    by: None,
                },
            ],
            &entries,
        );
        assert_eq!(ops.len(), 2);
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn a_dropped_add_takes_its_unnamed_supersede_with_it() {
        let entries = vec![entry("p9", "use cargo clean, never rm -rf target")];
        let (ops, notes) = reconcile_ops(
            vec![
                add("use cargo clean, never rm -rf target"),
                Op::Supersede {
                    id: "p9".into(),
                    by: None,
                },
            ],
            &entries,
        );
        assert!(ops.is_empty(), "{ops:?}");
        assert!(
            notes
                .iter()
                .any(|note| note.contains("supersede p9 not proposed"))
        );
    }

    #[test]
    fn cleanup_offers_current_status_entries_as_archives() {
        let mut retired = entry("p3", "kumaOS is not ready to release yet");
        retired.valid_until = Some("2026-12-01".into());
        let entries = vec![
            entry(
                "p1",
                "kumaOS 45.10.0 is not ready to release: Cargo.toml still says 45.9.0",
            ),
            entry(
                "p2",
                "builds run through ./scripts/build.sh because the host has no linker",
            ),
            retired,
            entry(
                "p4",
                "I tried three drafts in this session before the voice landed",
            ),
        ];
        let (ops, notes, key) = status_cleanup(&entries).expect("two qualify");
        let archived: Vec<&str> = ops
            .iter()
            .map(|op| match op {
                Op::Archive { id } => id.as_str(),
                other => panic!("not an archive: {other:?}"),
            })
            .collect();
        assert_eq!(archived, ["p1", "p4"]);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].starts_with("p1 reads as"), "{notes:?}");
        assert_eq!(key, "status-cleanup-p1,p4");
    }

    #[test]
    fn cleanup_is_none_on_a_clean_store() {
        let entries = vec![entry(
            "p2",
            "builds run through ./scripts/build.sh because the host has no linker",
        )];
        assert!(status_cleanup(&entries).is_none());
    }
}
