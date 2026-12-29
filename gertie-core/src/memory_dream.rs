//! Dreaming v2 (#126): consolidation that judges small groups and never
//! rewrites the store.
//!
//! Three steps. Rust picks candidate groups with no model: entries
//! about the same subject (#169), entries that read alike or cite the
//! same file, entries flagged by a changed file
//! or a correction, corrections worth promoting to AGENTS.md, and
//! entries no session has used. The model judges one group per call, in
//! the op vocabulary plus `keep` and `promote`. Rust validates every op
//! against the group (ids current and in the group, merges inside one
//! tier and file, text within budget) and drops the rest with a reason.
//! What survives goes to one review card; only new links apply on their
//! own, through the automatic-write changelog (#124).

use crate::memory::{MemoryEntry, MemoryStore, Op};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Groups judged per dream: a bound on the calls a dream makes.
pub const MAX_GROUPS: usize = 8;
/// Entries in one group, so the model judges a handful at a time.
pub const MAX_GROUP: usize = 6;
/// Characters of a cited file shown with a flagged entry, per version.
const EXCERPT_CHARS: usize = 2000;
/// Characters of a changed file's diff shown with a flagged entry.
const DIFF_CHARS: usize = 4000;
/// Tokens of new text a dream may propose across its ops.
pub const DREAM_BUDGET: usize = 1200;
/// Sessions an unused entry must have sat through (#127).
const UNUSED_SESSIONS: usize = 5;
/// Sessions that must have used a correction before it is rule
/// material without votes (#158).
const CONFIRMING_SESSIONS: usize = 2;

/// Why a group was picked; the prompt says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// An entry's cited file changed, or something it rested on was
    /// corrected.
    Flagged,
    /// Corrections that repeat, or one confirmed often: rule material.
    Corrections,
    /// Entries about the same subject (#169): a file or a code term
    /// they share.
    SameSubject,
    /// Entries that share most of their terms.
    Alike,
    /// Entries that cite the same file.
    SharedFile,
    /// Entries no session used despite chances to (#127).
    Unused,
}

impl Reason {
    fn describe(self) -> &'static str {
        match self {
            Reason::Flagged => {
                "These entries are flagged: a file one cites has changed since it was written, \
                 or an entry it rested on was corrected. Decide whether each still holds."
            }
            Reason::Corrections => {
                "These are the user's corrections, repeated or confirmed. Decide whether one \
                 is a standing rule that belongs in AGENTS.md, and whether any repeat another."
            }
            Reason::SameSubject => {
                "These entries are about the same subject: they cite the same file or name the \
                 same code term. Some may state the same fact, or contradict each other."
            }
            Reason::Alike => {
                "These entries share most of their words. Some may state the same fact, or \
                 contradict each other."
            }
            Reason::SharedFile => {
                "These entries cite the same file. Some may overlap, contradict, or depend on \
                 each other."
            }
            Reason::Unused => {
                "No session has used these entries, though several touched what they are \
                 about. Decide whether each still earns its place."
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Flagged => "flagged",
            Reason::Corrections => "corrections",
            Reason::SameSubject => "same subject",
            Reason::Alike => "alike",
            Reason::SharedFile => "shared file",
            Reason::Unused => "unused",
        }
    }
}

/// A candidate group: the entries, and for flagged ones, what their
/// cited files were and are.
#[derive(Debug, Clone)]
pub struct Group {
    pub reason: Reason,
    pub entries: Vec<MemoryEntry>,
    /// (title, text) blocks shown after the entries.
    pub files: Vec<(String, String)>,
}

impl Group {
    /// Stable for one set of entries in one state: a group judged once
    /// is not judged again until one of them changes.
    pub fn key(&self) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(self.reason.as_str());
        for entry in &self.entries {
            hasher.update(&entry.id);
            hasher.update(&entry.text);
            hasher.update(entry.recheck.join(","));
            for cited in &entry.evidence {
                hasher.update(&cited.hash);
            }
        }
        for (title, text) in &self.files {
            hasher.update(title);
            hasher.update(text);
        }
        format!("dream-{:x}", hasher.finalize())
    }
}

fn tier(id: &str) -> char {
    id.chars().next().unwrap_or('p')
}

/// Every candidate group in the store's current state, judged or not,
/// before the per-dream cap.
fn all_groups(store: &MemoryStore) -> Vec<Group> {
    let entries = store.scan();
    let current: Vec<&MemoryEntry> = entries
        .iter()
        .filter(|entry| entry.valid_until.is_none())
        .collect();
    let mut groups = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    // Flagged entries, one per group, with their files.
    for entry in &current {
        let changed = store.changed_evidence(entry);
        if changed.is_empty() && entry.recheck.is_empty() {
            continue;
        }
        let mut files = Vec::new();
        for path in &changed {
            if let Some(cited) = entry.evidence.iter().find(|cited| &cited.path == path) {
                let now = store
                    .workspace_root()
                    .and_then(|root| crate::memory::read_cited(&root, path))
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                files.push(match (store.recorded_version(&cited.hash), now) {
                    // The change itself, not a cut of the whole file: a
                    // cut once let the model read "past the excerpt" as
                    // "removed" and propose a wrong update.
                    (Some(before), Some(now)) => (
                        format!("{path}: what changed since the entry was written"),
                        diff(&before, &now),
                    ),
                    (_, None) => (format!("{path} now"), "(the file is gone)".into()),
                    (None, Some(now)) => (
                        format!("{path} now (its earlier version is not in git)"),
                        excerpt(&now),
                    ),
                });
            }
        }
        let mut members = vec![(*entry).clone()];
        for corrected in &entry.recheck {
            if let Some(other) = entries.iter().find(|other| &other.id == corrected) {
                members.push(other.clone());
            }
        }
        seen.insert(entry.id.clone());
        groups.push(Group {
            reason: Reason::Flagged,
            entries: members,
            files,
        });
    }

    // Entries about one subject (#169): a cited file or a code term
    // they share. Claimed before alike and shared-file, which stand in
    // for the same thing more weakly, so an entry that names a symbol
    // is judged with what else is about it.
    let mut by_subject: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    for entry in &current {
        if seen.contains(&entry.id) {
            continue;
        }
        for subject in crate::memory::subjects_of(entry) {
            by_subject
                .entry(subject)
                .or_default()
                .push((*entry).clone());
        }
    }
    for (_, members) in by_subject {
        let fresh: Vec<MemoryEntry> = members
            .into_iter()
            .filter(|entry| !seen.contains(&entry.id))
            .collect();
        if fresh.len() < 2 {
            continue;
        }
        for chunk in fresh.chunks(MAX_GROUP).filter(|chunk| chunk.len() >= 2) {
            seen.extend(chunk.iter().map(|entry| entry.id.clone()));
            groups.push(Group {
                reason: Reason::SameSubject,
                entries: chunk.to_vec(),
                files: Vec::new(),
            });
        }
    }

    // Entries alike, joined transitively, inside one tier.
    let mut parent: BTreeMap<String, String> = BTreeMap::new();
    fn find(parent: &mut BTreeMap<String, String>, id: &str) -> String {
        let next = parent.get(id).cloned().unwrap_or_else(|| id.to_string());
        if next == id {
            return next;
        }
        let root = find(parent, &next);
        parent.insert(id.to_string(), root.clone());
        root
    }
    let owned: Vec<MemoryEntry> = current.iter().map(|entry| (*entry).clone()).collect();
    for entry in &current {
        let paths: Vec<String> = entry
            .evidence
            .iter()
            .map(|cited| cited.path.clone())
            .collect();
        let prefix = tier(&entry.id).to_string();
        let others: Vec<MemoryEntry> = owned
            .iter()
            .filter(|other| other.id != entry.id)
            .cloned()
            .collect();
        for found in crate::memory_reconcile::similar(&others, &prefix, &entry.text, &paths) {
            let (a, b) = (find(&mut parent, &entry.id), find(&mut parent, &found.id));
            if a != b {
                parent.insert(b, a);
            }
        }
    }
    let mut alike: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    for entry in &current {
        let root = find(&mut parent, &entry.id);
        alike.entry(root).or_default().push((*entry).clone());
    }
    for (_, members) in alike {
        if members.len() < 2 {
            continue;
        }
        let corrections = members
            .iter()
            .all(|entry| entry.origin() == crate::memory::Origin::Correction);
        for chunk in members.chunks(MAX_GROUP).filter(|chunk| chunk.len() >= 2) {
            seen.extend(chunk.iter().map(|entry| entry.id.clone()));
            groups.push(Group {
                reason: if corrections {
                    Reason::Corrections
                } else {
                    Reason::Alike
                },
                entries: chunk.to_vec(),
                files: Vec::new(),
            });
        }
    }

    // A correction confirmed again and again is a rule. Confirmed means
    // voted helpful twice, or used in two sessions (#158): the votes
    // need a panel nobody opens, the recall log fills itself.
    let used = store.use_counts().unwrap_or_default();
    for entry in &current {
        if entry.origin() == crate::memory::Origin::Correction
            && (entry.helpful >= 2
                || used.get(&entry.id).copied().unwrap_or(0) >= CONFIRMING_SESSIONS)
            && !seen.contains(&entry.id)
        {
            seen.insert(entry.id.clone());
            groups.push(Group {
                reason: Reason::Corrections,
                entries: vec![(*entry).clone()],
                files: Vec::new(),
            });
        }
    }

    // Entries citing one file, not already grouped.
    let mut by_file: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    for entry in &current {
        if seen.contains(&entry.id) {
            continue;
        }
        for cited in &entry.evidence {
            by_file
                .entry(cited.path.clone())
                .or_default()
                .push((*entry).clone());
        }
    }
    for (_, members) in by_file {
        let fresh: Vec<MemoryEntry> = members
            .into_iter()
            .filter(|entry| !seen.contains(&entry.id))
            .collect();
        if fresh.len() < 2 {
            continue;
        }
        for chunk in fresh.chunks(MAX_GROUP).filter(|chunk| chunk.len() >= 2) {
            seen.extend(chunk.iter().map(|entry| entry.id.clone()));
            groups.push(Group {
                reason: Reason::SharedFile,
                entries: chunk.to_vec(),
                files: Vec::new(),
            });
        }
    }

    // Entries nobody used, the most passed-over first.
    let unused: Vec<MemoryEntry> = store
        .retirement_candidates(UNUSED_SESSIONS)
        .unwrap_or_default()
        .into_iter()
        .filter(|candidate| !seen.contains(&candidate.entry.id))
        .map(|candidate| candidate.entry)
        .take(MAX_GROUP)
        .collect();
    if !unused.is_empty() {
        groups.push(Group {
            reason: Reason::Unused,
            entries: unused,
            files: Vec::new(),
        });
    }

    groups
}

/// The candidate step: no model, ordered by what most needs a look,
/// at most [`MAX_GROUPS`], each group not yet judged in this state.
pub fn candidates(store: &MemoryStore) -> Vec<Group> {
    let fresh: Vec<Group> = all_groups(store)
        .into_iter()
        .filter(|group| matches!(store.extracted(&group.key()), Ok(false)))
        .collect();
    share_slots(fresh)
}

/// What the next dream would see (#158), for `gertie doctor`: so "the
/// dream found nothing" is checkable without waiting for the cadence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outlook {
    /// Groups the next dream would judge, by reason, in slot order.
    pub judging: Vec<(Reason, usize)>,
    /// Groups that exist but were judged already in their current state.
    pub judged: usize,
    /// Groups past the per-dream cap, left for a later dream.
    pub waiting: usize,
}

impl Outlook {
    pub fn of(store: &MemoryStore) -> Self {
        let (fresh, judged): (Vec<Group>, Vec<Group>) = all_groups(store)
            .into_iter()
            .partition(|group| matches!(store.extracted(&group.key()), Ok(false)));
        let fresh_count = fresh.len();
        let slots = share_slots(fresh);
        let mut judging: Vec<(Reason, usize)> = Vec::new();
        for group in &slots {
            match judging
                .iter_mut()
                .find(|(reason, _)| *reason == group.reason)
            {
                Some((_, count)) => *count += 1,
                None => judging.push((group.reason, 1)),
            }
        }
        Outlook {
            judging,
            judged: judged.len(),
            // share_slots also drops a group whose entries an earlier
            // slot took; those wait for a later dream all the same.
            waiting: fresh_count - slots.len(),
        }
    }

    /// One line for the doctor: what the next dream would judge, or
    /// why it would find nothing.
    pub fn line(&self) -> String {
        if self.judging.is_empty() {
            return if self.judged > 0 {
                format!(
                    "nothing new to judge: {} group{} already judged in their current state",
                    self.judged,
                    if self.judged == 1 { "" } else { "s" }
                )
            } else {
                "nothing to judge: no entry is flagged, alike another, sharing a file, \
                 about the same subject, a confirmed correction, or passed over"
                    .to_string()
            };
        }
        let total: usize = self.judging.iter().map(|(_, count)| count).sum();
        let parts: Vec<String> = self
            .judging
            .iter()
            .map(|(reason, count)| format!("{count} {}", reason.as_str()))
            .collect();
        let mut line = format!(
            "the next dream judges {total} group{} ({})",
            if total == 1 { "" } else { "s" },
            parts.join(", ")
        );
        if self.waiting > 0 {
            line.push_str(&format!(", {} more wait", self.waiting));
        }
        if self.judged > 0 {
            line.push_str(&format!(", {} judged already", self.judged));
        }
        line
    }
}

/// The dream's slots, taken in turns by kind (flagged first in each
/// round), so a store with many changed files still gets its same
/// subject, alike and unused entries judged. On the daily driver's store (2026-12-04)
/// flagged entries alone took all eight slots.
fn share_slots(groups: Vec<Group>) -> Vec<Group> {
    const ORDER: [Reason; 6] = [
        Reason::Flagged,
        Reason::Corrections,
        Reason::SameSubject,
        Reason::Alike,
        Reason::SharedFile,
        Reason::Unused,
    ];
    let mut queues: Vec<std::collections::VecDeque<Group>> = ORDER
        .iter()
        .map(|reason| {
            groups
                .iter()
                .filter(|group| group.reason == *reason)
                .cloned()
                .collect()
        })
        .collect();
    let mut out = Vec::new();
    // Each entry is judged once per dream: an earlier group keeps it
    // (on the daily driver's store p5 was judged flagged and alike,
    // and kept twice).
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    while out.len() < MAX_GROUPS && queues.iter().any(|queue| !queue.is_empty()) {
        for queue in &mut queues {
            while out.len() < MAX_GROUPS
                && let Some(group) = queue.pop_front()
            {
                if let Some(group) = without_taken(group, &taken) {
                    taken.extend(group.entries.iter().map(|entry| entry.id.clone()));
                    out.push(group);
                    break;
                }
            }
        }
    }
    out
}

/// A group less the entries an earlier group took, or `None` when
/// what is left can't be judged: its subject is taken (a flagged,
/// corrected or unused entry comes first), or fewer than two remain to
/// compare (alike, shared file).
fn without_taken(mut group: Group, taken: &std::collections::HashSet<String>) -> Option<Group> {
    let compared = matches!(
        group.reason,
        Reason::Alike | Reason::SharedFile | Reason::SameSubject
    );
    if !compared
        && group
            .entries
            .first()
            .is_some_and(|subject| taken.contains(&subject.id))
    {
        return None;
    }
    group.entries.retain(|entry| !taken.contains(&entry.id));
    (!compared || group.entries.len() >= 2).then_some(group)
}

/// A unified diff with three lines of context, cut at [`DIFF_CHARS`]
/// with a note saying the rest is unseen, not absent.
fn diff(before: &str, now: &str) -> String {
    let text = similar::TextDiff::from_lines(before, now)
        .unified_diff()
        .context_radius(3)
        .to_string();
    if text.is_empty() {
        return "(no line changes)".into();
    }
    if text.len() <= DIFF_CHARS {
        return text;
    }
    let mut end = DIFF_CHARS;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... (the diff goes on for {} more characters, not shown; what isn't shown \
         is unseen, not removed)",
        &text[..end],
        text.len() - end
    )
}

fn excerpt(text: &str) -> String {
    if text.len() <= EXCERPT_CHARS {
        return text.to_string();
    }
    let mut end = EXCERPT_CHARS;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... ({} more characters)",
        &text[..end],
        text.len() - end
    )
}

/// The one prompt a group gets.
pub fn prompt(group: &Group) -> String {
    let entries: String = group
        .entries
        .iter()
        .map(|entry| {
            let mut line = format!("- [{}] {} (file {}", entry.id, entry.text, entry.file);
            if let Some(added) = &entry.added_at {
                line.push_str(&format!("; added {added}"));
            }
            line.push_str(match entry.origin() {
                crate::memory::Origin::Correction => "; the user's correction",
                crate::memory::Origin::Verified => "; a check seen passing",
                crate::memory::Origin::Web => "; from a session that read web content",
                crate::memory::Origin::Extracted => "; extracted from a session",
                crate::memory::Origin::Direct => "; saved directly",
            });
            if !entry.evidence.is_empty() {
                let paths: Vec<&str> = entry
                    .evidence
                    .iter()
                    .map(|cited| cited.path.as_str())
                    .collect();
                line.push_str(&format!("; cites {}", paths.join(", ")));
            }
            if !entry.recheck.is_empty() {
                line.push_str(&format!(
                    "; rested on {}, which was corrected",
                    entry.recheck.join(", ")
                ));
            }
            if entry.valid_until.is_some() {
                line.push_str("; already retired, context only");
            }
            line.push_str(")\n");
            line
        })
        .collect();
    let files: String = group
        .files
        .iter()
        .map(|(title, text)| format!("\n### {title}\n{text}\n"))
        .collect();
    format!(
        "You are consolidating a coding agent's long-term memory of a project. {}\n\n\
         Judge only the entries below. Answer with a JSON array of ops, each with a short \
         \"reason\":\n\
         - {{\"op\":\"merge\",\"keep\":\"pA\",\"drop\":\"pB\",\"text\":\"...\"}}: two entries \
         state the same fact; keep the older id, text is the one-line fact\n\
         - {{\"op\":\"supersede\",\"id\":\"pOld\",\"by\":\"pNew\"}}: two entries contradict and \
         one is newer or matches the file\n\
         - {{\"op\":\"update\",\"id\":\"pN\",\"text\":\"...\"}}: still true, but the wording no \
         longer matches the file\n\
         - {{\"op\":\"archive\",\"id\":\"pN\"}}: no longer holds, nothing replaces it\n\
         - {{\"op\":\"link\",\"from\":\"pA\",\"to\":\"pB\",\"relation\":\"builds_on\"}}: \
         relation is one of relates_to, solves, causes, builds_on, replaces, contradicts\n\
         - {{\"op\":\"keep\",\"id\":\"pN\"}}: a flagged entry still holds as written\n\
         - {{\"op\":\"promote\",\"id\":\"pN\",\"rule\":\"...\"}}: a correction that should be \
         a standing AGENTS.md rule, written as one imperative line\n\
         Return [] when nothing should change. Change nothing you are unsure of. Return ONLY \
         the JSON array.\n\nEntries:\n{entries}{files}",
        group.reason.describe()
    )
}

/// One group's judgement, validated.
#[derive(Debug, Clone, Default)]
pub struct Judgement {
    pub ops: Vec<Op>,
    /// Flagged entries the model says still hold.
    pub keeps: Vec<String>,
    /// (id, AGENTS.md line).
    pub promotes: Vec<(String, String)>,
    /// One line per op kept, its reason, for the card.
    pub reasons: Vec<String>,
    /// What validation dropped, and why.
    pub dropped: Vec<String>,
}

/// Parses the model's answer and keeps only ops the group allows. An
/// unparseable answer is an error; a bad op is a dropped line.
pub fn judge(raw: &str, group: &Group) -> Result<Judgement, String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let inner = inner
        .strip_suffix("```")
        .map(str::trim_end)
        .unwrap_or(inner);
    let value: serde_json::Value =
        serde_json::from_str(inner).map_err(|error| format!("unparseable judgement: {error}"))?;
    let items = value
        .as_array()
        .ok_or_else(|| "a judgement must be a JSON array".to_string())?;
    let member = |id: &str| {
        group
            .entries
            .iter()
            .find(|entry| entry.id == id && entry.valid_until.is_none())
    };
    let mut out = Judgement::default();
    let mut retired: BTreeSet<String> = BTreeSet::new();
    let mut spent = 0usize;
    for item in items.iter().take(16) {
        let field = |name: &str| {
            item[name]
                .as_str()
                // Wide enough that an over-long text is seen as one and
                // dropped, not cut to fit.
                .map(|value| crate::sanitize_untrusted(value, 4096).trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let reason = field("reason").unwrap_or_default();
        let kind = field("op").unwrap_or_default();
        let mut drop = |why: String| out.dropped.push(format!("{kind}: {why}"));
        let text_ok = |text: &str, spent: &mut usize| {
            let cost = text.len() / 4 + 1;
            if text.len() > 512 || *spent + cost > DREAM_BUDGET {
                return false;
            }
            *spent += cost;
            true
        };
        let op = match kind.as_str() {
            "merge" => {
                let (Some(keep), Some(gone), Some(text)) =
                    (field("keep"), field("drop"), field("text"))
                else {
                    drop("needs keep, drop and text".into());
                    continue;
                };
                match (member(&keep), member(&gone)) {
                    (Some(a), Some(b)) if a.id != b.id => {
                        if tier(&a.id) != tier(&b.id) || a.file != b.file {
                            drop(format!("{keep} and {gone} are in different files or tiers"));
                            continue;
                        }
                        if !text_ok(&text, &mut spent) {
                            drop("text over budget".into());
                            continue;
                        }
                        if !retired.insert(gone.clone()) {
                            drop(format!("{gone} is retired twice"));
                            continue;
                        }
                        Op::Merge {
                            keep,
                            drop: gone,
                            text,
                        }
                    }
                    _ => {
                        drop(format!(
                            "{keep} or {gone} is not a current entry of the group"
                        ));
                        continue;
                    }
                }
            }
            "supersede" => {
                let (Some(id), Some(by)) = (field("id"), field("by")) else {
                    drop("needs id and by".into());
                    continue;
                };
                if id == by || member(&id).is_none() || member(&by).is_none() {
                    drop(format!(
                        "{id} by {by} is not two current entries of the group"
                    ));
                    continue;
                }
                if !retired.insert(id.clone()) {
                    drop(format!("{id} is retired twice"));
                    continue;
                }
                Op::Supersede { id, by: Some(by) }
            }
            "update" => {
                let (Some(id), Some(text)) = (field("id"), field("text")) else {
                    drop("needs id and text".into());
                    continue;
                };
                if member(&id).is_none() {
                    drop(format!("{id} is not a current entry of the group"));
                    continue;
                }
                if !text_ok(&text, &mut spent) {
                    drop("text over budget".into());
                    continue;
                }
                Op::Update { id, text }
            }
            "archive" => {
                let Some(id) = field("id") else {
                    drop("needs id".into());
                    continue;
                };
                if member(&id).is_none() || !retired.insert(id.clone()) {
                    drop(format!(
                        "{id} is not a current entry of the group, or retired twice"
                    ));
                    continue;
                }
                Op::Archive { id }
            }
            "link" => {
                let (Some(from), Some(to)) = (field("from"), field("to")) else {
                    drop("needs from and to".into());
                    continue;
                };
                let relation = field("relation").unwrap_or_else(|| "relates_to".into());
                if from == to
                    || member(&from).is_none()
                    || member(&to).is_none()
                    || !crate::memory::RELATIONS.contains(&relation.as_str())
                {
                    drop(format!(
                        "{from} {relation} {to} is not a link the group allows"
                    ));
                    continue;
                }
                Op::Link { from, to, relation }
            }
            "keep" => {
                match field("id").filter(|id| member(id).is_some()) {
                    Some(id) => {
                        out.reasons.push(format!("keep {id}: {reason}"));
                        out.keeps.push(id);
                    }
                    None => drop("not a current entry of the group".into()),
                }
                continue;
            }
            "promote" => {
                match (field("id").filter(|id| member(id).is_some()), field("rule")) {
                    (Some(id), Some(rule)) if rule.len() <= 300 => {
                        out.reasons.push(format!("promote {id}: {reason}"));
                        out.promotes.push((id, rule));
                    }
                    _ => drop("needs a group entry and a one-line rule".into()),
                }
                continue;
            }
            other => {
                drop(format!("unknown op {other:?}"));
                continue;
            }
        };
        out.reasons.push(format!("{}: {reason}", describe_op(&op)));
        out.ops.push(op);
    }
    Ok(out)
}

fn describe_op(op: &Op) -> String {
    match op {
        Op::Merge { keep, drop, .. } => format!("merge {drop} into {keep}"),
        Op::Supersede { id, by } => format!("supersede {id} by {}", by.as_deref().unwrap_or("?")),
        Op::Update { id, .. } => format!("update {id}"),
        Op::Archive { id } => format!("archive {id}"),
        Op::Link { from, to, relation } => format!("link {from} {relation} {to}"),
        Op::Add { file, .. } => format!("add to {file}"),
    }
}

/// Entries voted wrong (harmful two or more past helpful): archives
/// proposed without a model, for the same card. Votes are the human's
/// own judgement, but the archive still waits for review.
pub fn voted_down(entries: &[MemoryEntry]) -> Vec<Op> {
    entries
        .iter()
        .filter(|entry| {
            entry.valid_until.is_none() && entry.harmful >= 2 && entry.harmful >= entry.helpful + 2
        })
        .map(|entry| Op::Archive {
            id: entry.id.clone(),
        })
        .collect()
}

/// One dream's outcome across its groups.
#[derive(Debug, Clone, Default)]
pub struct Dream {
    pub judgement: Judgement,
    /// Group keys judged (spent once the card is decided).
    pub keys: Vec<String>,
    /// Groups whose call or answer failed.
    pub failed: Vec<String>,
}

/// Judges each group with one call. Ops that touch an id an earlier
/// group already retired are dropped; the vote pass leads.
pub async fn dream(
    provider: Arc<dyn crate::Provider>,
    groups: Vec<Group>,
    entries: &[MemoryEntry],
) -> Dream {
    let mut out = Dream::default();
    for op in voted_down(entries) {
        if let Op::Archive { id } = &op {
            out.judgement
                .reasons
                .push(format!("archive {id}: voted wrong in the memory panel"));
        }
        out.judgement.ops.push(op);
    }
    for group in groups {
        let raw = crate::memory_extract::complete(provider.clone(), &prompt(&group)).await;
        match raw.and_then(|raw| judge(&raw, &group)) {
            Ok(judgement) => {
                out.keys.push(group.key());
                let taken: BTreeSet<String> = out.judgement.ops.iter().flat_map(op_ids).collect();
                for (op, reason) in judgement.ops.into_iter().zip(
                    judgement
                        .reasons
                        .iter()
                        .filter(|line| !line.starts_with("keep ") && !line.starts_with("promote ")),
                ) {
                    if op_ids(&op).iter().any(|id| taken.contains(id)) {
                        out.judgement
                            .dropped
                            .push(format!("{}: another group changed it", describe_op(&op)));
                        continue;
                    }
                    out.judgement.reasons.push(reason.clone());
                    out.judgement.ops.push(op);
                }
                out.judgement.reasons.extend(
                    judgement
                        .reasons
                        .into_iter()
                        .filter(|line| line.starts_with("keep ") || line.starts_with("promote ")),
                );
                out.judgement.keeps.extend(judgement.keeps);
                out.judgement.promotes.extend(judgement.promotes);
                out.judgement.dropped.extend(judgement.dropped);
            }
            Err(error) => out
                .failed
                .push(format!("{}: {error}", group.reason.as_str())),
        }
    }
    out
}

/// The ids an op changes (a link changes its `from` line).
fn op_ids(op: &Op) -> Vec<String> {
    match op {
        Op::Merge { keep, drop, .. } => vec![keep.clone(), drop.clone()],
        Op::Supersede { id, .. } | Op::Update { id, .. } | Op::Archive { id } => vec![id.clone()],
        Op::Link { .. } | Op::Add { .. } => Vec::new(),
    }
}

/// The changelog line block for `dreams/dream-DATE.md`.
pub fn changelog(date: &str, dream: &Dream, applied: &[String], outcome: &str) -> String {
    let mut text = format!("## dream {date}\n\n");
    for line in &dream.judgement.reasons {
        text.push_str(&format!("- proposed: {line}\n"));
    }
    for (id, rule) in &dream.judgement.promotes {
        text.push_str(&format!("- promote {id} to AGENTS.md: {rule}\n"));
    }
    for line in applied {
        text.push_str(&format!("- applied automatically: {line}\n"));
    }
    for line in &dream.judgement.dropped {
        text.push_str(&format!("- dropped: {line}\n"));
    }
    for line in &dream.failed {
        text.push_str(&format!("- failed: {line}\n"));
    }
    text.push_str(&format!("- {outcome}\n\n"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Event, Request};

    /// Answers each call with the next reply, and keeps the prompts.
    struct Scripted {
        replies: std::sync::Mutex<Vec<String>>,
        prompts: std::sync::Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(replies: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                replies: std::sync::Mutex::new(
                    replies.iter().rev().map(|r| r.to_string()).collect(),
                ),
                prompts: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl crate::Provider for Scripted {
        fn stream(&self, request: Request) -> futures_core::stream::BoxStream<'static, Event> {
            self.prompts
                .lock()
                .unwrap()
                .push(format!("{:?}", request.messages));
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| "[]".into());
            Box::pin(futures_util::stream::iter(vec![
                Event::Token { delta: reply },
                Event::Done,
            ]))
        }
    }

    /// A store over a tempdir workspace, `lines` in gotchas.md and
    /// `others` in decisions.md, with src/pool.rs on disk.
    fn store(lines: &str, others: &str) -> (tempfile::TempDir, MemoryStore) {
        let tmp = tempfile::tempdir().unwrap();
        let tier = tmp.path().join(".gertie/memory");
        std::fs::create_dir_all(&tier).unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(
            tmp.path().join("src/pool.rs"),
            "pub const POOL_SIZE: usize = 8;\n",
        )
        .unwrap();
        let hash = crate::blob_hash(b"pub const POOL_SIZE: usize = 8;\n");
        std::fs::write(tier.join("gotchas.md"), lines.replace("HASH", &hash)).unwrap();
        std::fs::write(tier.join("decisions.md"), others.replace("HASH", &hash)).unwrap();
        let store = MemoryStore::open(
            tier,
            tmp.path().join("global"),
            Arc::new(crate::SessionStore::open(std::path::Path::new(":memory:")).unwrap()),
        );
        (tmp, store)
    }

    const ALIKE: &str = "\
        - [p1] helpful=0 harmful=0 integration tests need the postgres container running locally first [source: added: 2026-10-01]\n\
        - [p2] helpful=0 harmful=0 start the postgres container locally before running integration tests [source: added: 2026-11-01]\n\
        - [p3] helpful=0 harmful=0 POOL_SIZE in src/pool.rs must stay 8 for the CI runners [source: added: 2026-10-01] [evidence: src/pool.rs@HASH]\n";
    const DECISIONS: &str = "\
        - [p4] helpful=0 harmful=0 raise POOL_SIZE in src/pool.rs to 16 for throughput [source: added: 2026-11-15] [evidence: src/pool.rs@HASH]\n";

    #[test]
    fn candidates_group_alike_entries_and_shared_files_once() {
        let (_tmp, store) = store(ALIKE, DECISIONS);
        let groups = candidates(&store);
        let shape: Vec<(Reason, Vec<String>)> = groups
            .iter()
            .map(|group| {
                (
                    group.reason,
                    group.entries.iter().map(|entry| entry.id.clone()).collect(),
                )
            })
            .collect();
        assert!(
            shape.contains(&(Reason::Alike, vec!["p1".into(), "p2".into()])),
            "{shape:?}"
        );
        assert!(
            shape.iter().any(|(reason, ids)| *reason != Reason::Flagged
                && ids.contains(&"p3".to_string())
                && ids.contains(&"p4".to_string())),
            "the pool entries meet: {shape:?}"
        );
        // A judged group is not judged again in the same state.
        for group in &groups {
            store.mark_extracted(&group.key(), None).unwrap();
        }
        assert!(candidates(&store).is_empty());
    }

    /// #169: a shared subject, a file or a code term, is its own reason.
    #[test]
    fn a_shared_subject_groups_entries_that_name_it() {
        let (_tmp, store) = store(ALIKE, DECISIONS);
        let groups = candidates(&store);
        let subject: Vec<&Group> = groups
            .iter()
            .filter(|group| group.reason == Reason::SameSubject)
            .collect();
        assert_eq!(subject.len(), 1, "{groups:?}");
        let mut ids: Vec<&str> = subject[0]
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["p3", "p4"], "the pool entries share POOL_SIZE");
    }

    /// #158: a correction used in two sessions is rule material with
    /// no votes; one session is not enough.
    #[test]
    fn a_correction_used_in_two_sessions_is_confirmed_without_votes() {
        let (_tmp, store) = store(
            "- [p1] helpful=1 harmful=0 never force-push to main [source: 12, correction; added: 2026-11-01]\n",
            "",
        );
        let confirmed = |store: &MemoryStore| {
            candidates(store)
                .iter()
                .any(|group| group.reason == Reason::Corrections)
        };
        assert!(!confirmed(&store), "one helpful vote is not two");
        store
            .record_recalls(20, crate::RecallSource::Recall, &["p1".into()])
            .unwrap();
        // The index alone is not use.
        store
            .record_recalls(21, crate::RecallSource::Index, &["p1".into()])
            .unwrap();
        assert!(!confirmed(&store), "one session is not two");
        store
            .record_recalls(22, crate::RecallSource::Search, &["p1".into()])
            .unwrap();
        assert!(confirmed(&store));
    }

    /// #158: the doctor's outlook names what the next dream judges, and
    /// says why when it is nothing.
    #[test]
    fn the_outlook_says_what_the_next_dream_judges_or_why_not() {
        let (_tmp, empty) = store("", "");
        assert_eq!(Outlook::of(&empty), Outlook::default());
        assert!(Outlook::of(&empty).line().starts_with("nothing to judge"));

        let (_tmp, store) = store(ALIKE, DECISIONS);
        let outlook = Outlook::of(&store);
        assert_eq!(outlook.judged, 0);
        assert!(
            outlook
                .line()
                .starts_with("the next dream judges 2 groups (1 same subject, 1 alike)"),
            "{}",
            outlook.line()
        );
        for group in candidates(&store) {
            store.mark_extracted(&group.key(), None).unwrap();
        }
        let line = Outlook::of(&store).line();
        assert_eq!(
            line,
            "nothing new to judge: 2 groups already judged in their current state"
        );
    }

    #[test]
    fn a_flagged_entry_comes_with_its_file_now() {
        let (tmp, store) = store(ALIKE, DECISIONS);
        std::fs::write(
            tmp.path().join("src/pool.rs"),
            "pub const POOL_SIZE: usize = 12;\n",
        )
        .unwrap();
        let groups = candidates(&store);
        let flagged: Vec<&Group> = groups
            .iter()
            .filter(|group| group.reason == Reason::Flagged)
            .collect();
        assert_eq!(flagged.len(), 2, "p3 and p4 cite the changed file");
        assert!(
            flagged[0]
                .files
                .iter()
                .any(|(title, text)| title.starts_with("src/pool.rs") && text.contains("= 12")),
            "{:?}",
            flagged[0].files
        );
        assert!(prompt(flagged[0]).contains("### src/pool.rs"));
    }

    #[test]
    fn a_diff_shows_the_change_and_says_when_it_is_cut() {
        let before: String = (0..400).map(|n| format!("line {n}\n")).collect();
        let now = before.replace("line 200\n", "line 200 changed\n");
        let shown = diff(&before, &now);
        assert!(shown.contains("-line 200\n+line 200 changed"), "{shown}");
        assert!(!shown.contains("line 5\n"), "context only near the change");
        assert_eq!(diff("a\n", "a\n"), "(no line changes)");
        let rewritten: String = (0..2000).map(|n| format!("other {n}\n")).collect();
        assert!(diff(&before, &rewritten).contains("unseen, not removed"));
    }

    #[test]
    fn every_kind_gets_a_slot_before_any_gets_two() {
        let group = |reason| Group {
            reason,
            entries: Vec::new(),
            files: Vec::new(),
        };
        let mut groups: Vec<Group> = (0..10).map(|_| group(Reason::Flagged)).collect();
        // An alike group needs two entries to compare.
        let (_tmp, store) = store(ALIKE, DECISIONS);
        groups.push(Group {
            entries: store.scan().into_iter().take(2).collect(),
            ..group(Reason::Alike)
        });
        groups.push(group(Reason::Unused));
        let picked: Vec<Reason> = share_slots(groups).iter().map(|g| g.reason).collect();
        assert_eq!(picked.len(), MAX_GROUPS);
        assert_eq!(
            &picked[..3],
            &[Reason::Flagged, Reason::Alike, Reason::Unused]
        );
        assert_eq!(picked.iter().filter(|r| **r == Reason::Flagged).count(), 6);
    }

    #[test]
    fn an_entry_is_judged_once_per_dream() {
        let (_tmp, store) = store(ALIKE, DECISIONS);
        let entries = store.scan();
        let pick = |ids: &[&str]| -> Vec<MemoryEntry> {
            ids.iter()
                .map(|id| {
                    entries
                        .iter()
                        .find(|entry| entry.id == *id)
                        .expect("entry")
                        .clone()
                })
                .collect()
        };
        let ids: Vec<&str> = entries
            .iter()
            .take(4)
            .map(|entry| entry.id.as_str())
            .collect();
        let group = |reason, ids: &[&str]| Group {
            reason,
            entries: pick(ids),
            files: Vec::new(),
        };
        let picked = share_slots(vec![
            group(Reason::Flagged, &[ids[0]]),
            // Keeps the other three once the flagged one is taken.
            group(Reason::Alike, &[ids[0], ids[1], ids[2]]),
            // Only one left to compare: skipped.
            group(Reason::SharedFile, &[ids[1], ids[3]]),
            // Its subject was judged already: skipped.
            group(Reason::Unused, &[ids[2]]),
        ]);
        let judged: Vec<(Reason, Vec<String>)> = picked
            .iter()
            .map(|group| {
                (
                    group.reason,
                    group.entries.iter().map(|entry| entry.id.clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            judged,
            vec![
                (Reason::Flagged, vec![ids[0].to_string()]),
                (Reason::Alike, vec![ids[1].to_string(), ids[2].to_string()]),
            ]
        );
    }

    #[test]
    fn a_dream_proposes_merges_and_supersedes_and_drops_what_the_group_forbids() {
        let (_tmp, store) = store(ALIKE, DECISIONS);
        let groups: Vec<Group> = candidates(&store)
            .into_iter()
            .filter(|group| group.reason != Reason::Unused)
            .collect();
        assert_eq!(groups.len(), 2, "{groups:?}");
        // Slot order puts the same-subject group first (#169), so the
        // pool pair is judged first and the alike pair second.
        assert_eq!(groups[0].reason, Reason::SameSubject);
        let provider = Scripted::new(&[
            r#"[{"op":"supersede","id":"p3","by":"p4","reason":"p4 is newer"},
                {"op":"merge","keep":"p3","drop":"p4","text":"x","reason":"different files"},
                {"op":"update","id":"p4","text":"TEXT","reason":"too long"}]"#
                .replace("TEXT", &"y".repeat(600))
                .as_str(),
            r#"```json
            [{"op":"merge","keep":"p1","drop":"p2","text":"start the postgres container before integration tests","reason":"same fact"},
             {"op":"archive","id":"p9","reason":"not in the group"}]
            ```"#,
        ]);
        let entries = store.scan();
        let dream = crate::testing::block_on(dream(provider.clone(), groups, &entries));
        let kinds: Vec<String> = dream.judgement.ops.iter().map(describe_op).collect();
        assert_eq!(kinds, vec!["supersede p3 by p4", "merge p2 into p1"]);
        assert_eq!(
            dream.judgement.dropped.len(),
            3,
            "{:?}",
            dream.judgement.dropped
        );
        assert!(
            dream
                .judgement
                .dropped
                .iter()
                .any(|line| line.contains("p9"))
        );
        assert!(
            dream
                .judgement
                .dropped
                .iter()
                .any(|line| line.contains("different files"))
        );
        assert!(
            dream
                .judgement
                .dropped
                .iter()
                .any(|line| line.contains("budget"))
        );
        assert_eq!(dream.keys.len(), 2);
        let prompts = provider.prompts.lock().unwrap();
        assert!(
            prompts[0].contains("[p3]") && !prompts[0].contains("[p1]"),
            "one group per call"
        );
    }

    #[test]
    fn a_flagged_entry_is_kept_and_a_repeated_correction_promoted() {
        let (tmp, store) = store(
            "- [p1] helpful=3 harmful=0 never run cargo on the host, use the build script [source: correction; added: 2026-10-01]\n",
            DECISIONS,
        );
        std::fs::write(
            tmp.path().join("src/pool.rs"),
            "pub const POOL_SIZE: usize = 16;\n",
        )
        .unwrap();
        let groups = candidates(&store);
        let reasons: Vec<Reason> = groups.iter().map(|group| group.reason).collect();
        assert_eq!(reasons, vec![Reason::Flagged, Reason::Corrections]);
        let provider = Scripted::new(&[
            r#"[{"op":"keep","id":"p4","reason":"the file now says 16"}]"#,
            r#"[{"op":"promote","id":"p1","rule":"Never run cargo on the host; use ./scripts/build.sh.","reason":"confirmed three times"}]"#,
        ]);
        let dream = crate::testing::block_on(dream(provider, groups, &store.scan()));
        assert_eq!(dream.judgement.keeps, vec!["p4".to_string()]);
        assert_eq!(
            dream.judgement.promotes,
            vec![(
                "p1".to_string(),
                "Never run cargo on the host; use ./scripts/build.sh.".to_string()
            )]
        );
        assert!(dream.judgement.ops.is_empty());
        let log = changelog("2026-12-04", &dream, &[], "waiting for review");
        assert!(
            log.contains("promote p1 to AGENTS.md: Never run cargo"),
            "{log}"
        );
    }

    #[test]
    fn votes_propose_archives_and_a_bad_answer_fails_its_group_only() {
        let (_tmp, store) = store(
            "- [p1] helpful=0 harmful=3 the deploy needs a VPN [source: added: 2026-10-01]\n",
            "",
        );
        let entries = store.scan();
        assert_eq!(voted_down(&entries).len(), 1);
        let group = Group {
            reason: Reason::Alike,
            entries: entries.clone(),
            files: Vec::new(),
        };
        let provider = Scripted::new(&["not json"]);
        let dream = crate::testing::block_on(dream(provider, vec![group], &entries));
        assert_eq!(dream.judgement.ops.len(), 1, "the vote archive stands");
        assert_eq!(dream.failed.len(), 1);
        assert!(
            dream.keys.is_empty(),
            "a failed group is judged again next time"
        );
    }
}
