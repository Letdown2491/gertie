//! Long-term memory: markdown tiers on disk, a derived SQLite sidecar.
//!
//! The files are the record; the database is an index. Every read of a
//! memory fact starts at a hash check: a file the harness has not seen
//! change is never re-parsed, a hand-edited file is picked up whole on
//! the next sync. Nothing here deletes: superseding and archiving set
//! `valid_until` and mark the file line, so "what did we believe when
//! we wrote this code" stays a query and a git diff stays honest.
//!
//! Entry grammar (one line per entry, in a topic file):
//!
//! `- [p12] helpful=2 harmful=0 the text of the entry [source: 388; added: 2026-07-11]`
//!
//! The id prefix carries the tier (`p` project, `g` global), so ids stay
//! unique across the two roots without coordination. Superseded and
//! archived lines end in `[valid until: DATE]` or `[archived: DATE]`;
//! both parse back into `valid_until` and both keep history queryable.
//! A supersede that names its replacement writes
//! `[superseded by: p31; valid until: DATE]`, so the chain is in the
//! file. Typed links live on the `from` entry's line,
//! `[links: builds_on p7, solves p9]`: the files carry the whole
//! structure, and the sidecar's `memory_links` is rebuilt from them on
//! every sync, like everything else it holds.
//!
//! An entry can cite the files that support it,
//! `[evidence: src/auth.rs@3f2a1c9e0b12]`: a workspace-relative path and
//! the file's git blob id (12 hex digits) when the entry was written.
//! Whether a cited file has changed since is computed on read, never
//! stored: an entry whose evidence moved is flagged for the human and
//! the model, and its ranking is left alone.
//!
//! Superseding an entry flags what rested on it, one hop back: live
//! entries that `builds_on` or `solves` it, and live entries from the
//! same session, gain `[recheck: p12]`. A flag never changes a belief;
//! the human keeps (clears the flag), archives, or edits the entry.

use crate::agent::sanitize_untrusted;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The two memory tiers. Project memory lives in the repo (committable,
/// travels with clones); global memory lives in the user's data dir and
/// follows them across projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Project,
    Global,
}

impl Tier {
    pub fn prefix(self) -> &'static str {
        match self {
            Tier::Project => "p",
            Tier::Global => "g",
        }
    }

    /// Display name, shared with the tools' path grammar.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Project => "project",
            Tier::Global => "global",
        }
    }

    fn from_name(name: &str) -> Tier {
        if name == "global" {
            Tier::Global
        } else {
            Tier::Project
        }
    }
}

/// One parsed entry line, minus its file.
#[derive(Debug, Clone)]
pub struct MemoryEntry {
    pub id: String,
    pub file: String,
    pub text: String,
    pub helpful: u32,
    pub harmful: u32,
    /// `<session_id>` optionally followed by `, <origin>` tokens (e.g.
    /// `34, web`), or legacy origin text (`session, web`, `correction`)
    /// with no session id. Read `Origin` via `Origin::of` and the session
    /// via `numeric_session_id`, never by splitting on `,` blindly.
    pub source_session: Option<String>,
    pub added_at: Option<String>,
    /// Set by supersede/archive: the entry stopped being current on
    /// this date. History keeps the row and the line.
    pub valid_until: Option<String>,
    /// Set by a supersede that names its replacement: the id that
    /// took this entry's place.
    pub superseded_by: Option<String>,
    /// Typed links from this entry to others, in line order.
    pub links: Vec<Link>,
    /// The files that supported this entry when it was written.
    pub evidence: Vec<Evidence>,
    /// Superseded entries this one rested on: each correction flags
    /// its dependents for a human look, until they are kept or retired.
    pub recheck: Vec<String>,
}

/// One cited file: a workspace-relative path (`/`-separated) and its
/// git blob id, shortened to [`EVIDENCE_HASH_LEN`] hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub path: String,
    pub hash: String,
}

/// Hex digits kept of an evidence hash: enough that a collision
/// between two states of one file is not a practical concern, short
/// enough to keep the line readable, and still a valid abbreviation
/// for `git log --find-object`.
pub const EVIDENCE_HASH_LEN: usize = 12;

/// How many files one entry may cite.
pub const EVIDENCE_LIMIT: usize = 8;

/// The git blob id of `bytes` (what `git hash-object` prints),
/// shortened. Computed here, so it works in a workspace that is not a
/// git repository too.
pub fn blob_hash(bytes: &[u8]) -> String {
    let mut hasher = sha1_smol::Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    let mut hex = hasher.digest().to_string();
    hex.truncate(EVIDENCE_HASH_LEN);
    hex
}

/// A typed link from one entry to another, stored on the `from`
/// entry's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub relation: String,
    pub to: String,
}

/// The relations a link may carry. Anything else is refused at the
/// op, and a hand-written unknown relation leaves the bracket as
/// entry text (the parser's rule for brackets it does not own).
pub const RELATIONS: [&str; 6] = [
    "relates_to",
    "solves",
    "causes",
    "builds_on",
    "replaces",
    "contradicts",
];

/// A search hit: enough to find the entry (the model reads the file),
/// never the whole store.
#[derive(Debug, Clone)]
pub struct MemoryHit {
    pub id: String,
    /// Set when the hit was superseded: the entry is history, and the
    /// model should prefer this successor instead (CUPMem's pattern:
    /// stale knowledge retrieved with a pointer beats stale knowledge
    /// retrieved bare, and beats it not being retrieved at all).
    pub superseded_by: Option<String>,
    pub tier: Tier,
    pub file: String,
    pub text: String,
    pub added_at: Option<String>,
    /// The hit's typed links, so the model can follow them by id.
    pub links: Vec<Link>,
    /// Cited files that changed (or vanished) since the entry was
    /// written. Non-empty means: re-check before relying on it.
    pub evidence_changed: Vec<String>,
    /// Corrected entries this hit rested on (see [`MemoryEntry::recheck`]).
    pub recheck: Vec<String>,
    /// Where the entry came from (#45).
    pub origin: Origin,
}

/// The source mark an entry approved from a session that read web
/// content carries (#45): `[source: 41, web; added: ...]`.
pub const WEB_SOURCE: &str = "web";

/// The source mark of a verified procedure (#47): built from what the
/// harness observed, the files a turn edited and the check that passed.
pub const VERIFIED_SOURCE: &str = "verified";

/// The source mark of an inferred session fact (#184): never `Direct`,
/// never `Correction`.
pub const EXTRACTED_SOURCE: &str = "extracted";

/// Where an entry came from (#45), read from its `[source: ...]` mark.
/// A label informs; it never changes ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// No session behind it: the remember tool, or written by hand.
    Direct,
    /// A user correction, turned into a rule (#44).
    Correction,
    /// Session-end extraction, from a session that stayed local.
    Extracted,
    /// Extraction from a session that read web content: a lead to
    /// verify, not a fact to act on.
    Web,
    /// A procedure the harness observed passing (#47).
    Verified,
}

impl Origin {
    /// From a source mark: a user's `correction` and a harness `verified`
    /// check outrank `web` (their provenance is stronger than web text
    /// read in the same session); `web` then wins over a plain session
    /// ref. Legacy `"correction, web"` marks read as `Correction`.
    ///
    /// Display and review accounting only: whether a proposal may
    /// auto-apply is gated separately on `proposal.flagged`.
    pub fn of(source: Option<&str>) -> Self {
        let parts: Vec<&str> = source
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if parts.contains(&CORRECTION_SOURCE) {
            Origin::Correction
        } else if parts.contains(&VERIFIED_SOURCE) {
            Origin::Verified
        } else if parts.contains(&WEB_SOURCE) {
            Origin::Web
        } else if parts.iter().any(|part| *part != "hand") {
            Origin::Extracted
        } else {
            Origin::Direct
        }
    }

    /// Short words for the model and the panel.
    pub fn label(self) -> &'static str {
        match self {
            Origin::Direct => "saved directly",
            Origin::Correction => "your correction",
            Origin::Extracted => "extracted from a session",
            Origin::Web => "extracted from a session that read web content: verify before acting",
            Origin::Verified => "a check gertie saw pass",
        }
    }

    /// The index's mark, empty for a direct entry (the index header
    /// says unmarked means saved directly, to keep every line short).
    pub fn index_mark(self) -> &'static str {
        match self {
            Origin::Direct => "",
            Origin::Correction => " [from: correction]",
            Origin::Extracted => " [from: extracted]",
            Origin::Web => " [from: web, verify]",
            Origin::Verified => " [from: verified]",
        }
    }
}

impl MemoryEntry {
    pub fn origin(&self) -> Origin {
        Origin::of(self.source_session.as_deref())
    }
}

/// Acceptance per proposer over each one's last `window` reviewed ops
/// (#49), read straight from the session store: `gertie doctor` has no
/// memory store open. Empty before any review.
pub fn review_stats(store: &crate::SessionStore, window: usize) -> Vec<ReviewStats> {
    store
        .with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT proposer, \
                            SUM(verdict IN ('approved', 'edited')), COUNT(*), \
                            SUM(verdict = 'edited') FROM ( \
                         SELECT proposer, verdict, ROW_NUMBER() OVER ( \
                             PARTITION BY proposer ORDER BY id DESC) AS n \
                         FROM memory_reviews) \
                     WHERE n <= ?1 GROUP BY proposer ORDER BY COUNT(*) DESC, proposer",
            )?;
            let rows = statement
                .query_map([window as i64], |row| {
                    Ok(ReviewStats {
                        proposer: row.get(0)?,
                        approved: row.get::<_, i64>(1)? as usize,
                        reviewed: row.get::<_, i64>(2)? as usize,
                        edited: row.get::<_, i64>(3)? as usize,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, rusqlite::Error>(rows)
        })
        .unwrap_or_default()
}

/// The nearest directory at or above `start` that keeps its own memory
/// (`.gertie/memory`) (#90), searching no higher than `ceiling` when
/// one is given.
pub fn nearest_project(start: &Path, ceiling: Option<&Path>) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(current) = dir {
        if current.join(".gertie/memory").is_dir() {
            return Some(current.to_path_buf());
        }
        if ceiling.is_some_and(|ceiling| current == ceiling) {
            return None;
        }
        dir = current.parent();
    }
    None
}

/// Where an add belongs (#90): a project nested in `workspace` that
/// keeps its own memory, when every file the entry cites lies inside
/// it, with the evidence rewritten relative to that project. None
/// keeps the entry in the workspace's own tier: no evidence, evidence
/// spanning projects, or evidence in no nested project.
pub fn nested_destination(workspace: &Path, evidence: &[String]) -> Option<(PathBuf, Vec<String>)> {
    let mut destination: Option<PathBuf> = None;
    let mut rewritten = Vec::new();
    for cited in evidence {
        let file = workspace.join(cited);
        let project = nearest_project(file.parent()?, Some(workspace))?;
        if project == workspace {
            return None;
        }
        match &destination {
            Some(seen) if *seen != project => return None,
            _ => destination = Some(project.clone()),
        }
        let relative = file.strip_prefix(&project).ok()?;
        rewritten.push(
            relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
        );
    }
    destination.map(|project| (project, rewritten))
}

/// A proposal's ops split by destination (#90): the workspace's own,
/// then each nested project's adds with their evidence rewritten. A
/// batch whose supersede pairs with its one add (no `by`) stays whole
/// in the workspace: splitting the pair would retire a fact for one
/// that landed elsewhere.
pub fn route_ops(workspace: &Path, ops: &[Op]) -> (Vec<Op>, Vec<(PathBuf, Vec<Op>)>) {
    let paired = ops
        .iter()
        .any(|op| matches!(op, Op::Supersede { by: None, .. }));
    let mut own = Vec::new();
    let mut nested: Vec<(PathBuf, Vec<Op>)> = Vec::new();
    for op in ops {
        let routed = match op {
            Op::Add {
                file,
                text,
                source,
                evidence,
            } if !paired => nested_destination(workspace, evidence).map(|(project, evidence)| {
                (
                    project,
                    Op::Add {
                        file: file.clone(),
                        text: text.clone(),
                        source: source.clone(),
                        evidence,
                    },
                )
            }),
            _ => None,
        };
        match routed {
            Some((project, op)) => match nested.iter_mut().find(|(seen, _)| *seen == project) {
                Some((_, ops)) => ops.push(op),
                None => nested.push((project, vec![op])),
            },
            None => own.push(op.clone()),
        }
    }
    (own, nested)
}

/// A project directory as the card and recall name it: relative to the
/// workspace when inside it, `~/...` under the home directory.
pub fn project_label(workspace: &Path, project: &Path) -> String {
    if let Ok(relative) = project.strip_prefix(workspace) {
        return relative.display().to_string();
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(relative) = project.strip_prefix(&home)
    {
        return format!("~/{}", relative.display());
    }
    project.display().to_string()
}

/// One proposer's review record (#49).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewStats {
    pub proposer: String,
    /// Kept, edited ones included: an edited fact was still accepted.
    pub approved: usize,
    pub reviewed: usize,
    /// Of the approved, how many the human kept only after fixing.
    pub edited: usize,
}

/// The human's answer on a memory card (#49): keep, keep and fix the
/// wording in the panel, or let go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Edited,
    Rejected,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Approved => "approved",
            Verdict::Edited => "edited",
            Verdict::Rejected => "rejected",
        }
    }
}

impl ReviewStats {
    /// The share approved, 0 to 100.
    pub fn percent(&self) -> usize {
        (self.approved * 100)
            .checked_div(self.reviewed)
            .unwrap_or(0)
    }

    /// Whether this proposer is rejected more often than not, once
    /// there are enough reviews to say.
    pub fn mostly_rejected(&self) -> bool {
        self.reviewed >= REVIEWS_TO_JUDGE && self.approved * 2 < self.reviewed
    }
}

/// Reviews before a proposer's acceptance means anything.
pub const REVIEWS_TO_JUDGE: usize = 10;

/// An op's kind and origin, as the review record names them.
fn review_kind(op: &Op, flagged: bool) -> (&'static str, &'static str) {
    let kind = match op {
        Op::Add { .. } => "add",
        Op::Update { .. } => "update",
        Op::Supersede { .. } => "supersede",
        Op::Archive { .. } => "archive",
        Op::Merge { .. } => "merge",
        Op::Link { .. } => "link",
    };
    let origin = match op {
        Op::Add { source, .. } => match Origin::of(source.as_deref()) {
            Origin::Correction => "correction",
            Origin::Verified => "verified",
            Origin::Web => "web",
            _ if flagged => "web",
            _ => "extracted",
        },
        _ if flagged => "web",
        _ => "extracted",
    };
    (kind, origin)
}

/// A verified procedure's entry text (#47), from what the harness saw:
/// the area the edits share, the model's verifying commands, the check.
pub fn procedure_text(check: &str, commands: &[String], files: &[String]) -> String {
    let area = common_area(files);
    let mut passed: Vec<String> = commands
        .iter()
        .filter(|command| command.as_str() != check)
        .take(3)
        .map(|command| format!("`{command}`"))
        .collect();
    passed.push(format!("the project check `{check}`"));
    let text = format!("after edits to {area}, {} passed", passed.join(" and "));
    crate::text::prefix_chars(&text, 400).to_string()
}

/// What a set of edited files has in common: the file itself, the
/// directory they share (`gertie/src/chat/`), or the files named.
fn common_area(files: &[String]) -> String {
    match files {
        [] => "the workspace".into(),
        [only] => only.clone(),
        _ => {
            let parts: Vec<Vec<&str>> =
                files.iter().map(|file| file.split('/').collect()).collect();
            let mut shared = Vec::new();
            for (index, part) in parts[0].iter().enumerate() {
                // The last segment is a file name, never a shared dir.
                if parts
                    .iter()
                    .all(|other| index + 1 < other.len() && other[index] == *part)
                {
                    shared.push(*part);
                } else {
                    break;
                }
            }
            if shared.is_empty() {
                files.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            } else {
                format!("{}/", shared.join("/"))
            }
        }
    }
}

/// Marks the adds of a proposal from a session that read web content
/// (#45), so the flag outlives the review card.
/// The session an entry came from, when `source_session` records one.
/// Only the first comma-separated token can be a session id; origin
/// markers (`web`, `correction`, `extracted`, `session`) are not ids.
pub fn numeric_session_id(source: Option<&str>) -> Option<u64> {
    let first = source?.split(',').next()?.trim();
    first.parse::<u64>().ok().filter(|id| *id > 0)
}

/// Records which session proposed an add without losing its origin tokens,
/// so dependent checks and `[from: ...]` labels read the same string.
/// Format: `<session_id>` optionally followed by `, <origin>` tokens.
pub fn stamp_session(ops: &mut [Op], session_id: u64) {
    const ORIGINS: [&str; 5] = ["correction", "web", "verified", "extracted", "hand"];
    for op in ops {
        if let Op::Add { source, .. } = op {
            let mut tokens: Vec<&str> = Vec::new();
            for piece in source.as_deref().unwrap_or("").split([',', ';']) {
                let token = piece.trim();
                if ORIGINS.contains(&token) && !tokens.contains(&token) {
                    tokens.push(token);
                }
            }
            *source = Some(if tokens.is_empty() {
                session_id.to_string()
            } else {
                format!("{session_id}, {}", tokens.join(", "))
            });
        }
    }
}

pub fn mark_web(ops: &mut [Op]) {
    for op in ops {
        if let Op::Add { source, .. } = op
            && !matches!(
                Origin::of(source.as_deref()),
                Origin::Web | Origin::Correction | Origin::Verified
            )
        {
            *source = Some(match source.take() {
                Some(existing) => format!("{existing}, {WEB_SOURCE}"),
                None => WEB_SOURCE.to_string(),
            });
        }
    }
}

/// A delta operation, the only way memory changes under harness hands.
/// The set is deliberately small: every op is a line-level edit, so a
/// merge can never regenerate a file wholesale (the context-collapse
/// guardrail, enforced by construction).
#[derive(Debug, Clone)]
pub enum Op {
    /// Append one entry to the project tier. Creates the topic file if
    /// absent; global adds go through [`add_global`].
    Add {
        file: String,
        text: String,
        source: Option<String>,
        /// Workspace-relative paths that support the entry; each is
        /// hashed as it is written. Paths that do not resolve to a
        /// file inside the workspace are dropped.
        evidence: Vec<String>,
    },
    /// Replace an entry's text, counters and provenance preserved.
    Update { id: String, text: String },
    /// Mark an entry replaced by newer knowledge. `by` names the
    /// replacing entry; None inside a batch with exactly one Add
    /// resolves to that add's new id (extraction's add-then-supersede
    /// pair), otherwise the line records only the date.
    Supersede { id: String, by: Option<String> },
    /// Mark an entry retired (no replacement).
    Archive { id: String },
    /// Consolidation: two entries say the same thing. The first id
    /// survives with `text`; the second is archived and its provenance
    /// rides the survivor's `[source: ...]` list. Delta-only like
    /// everything else: no file is ever regenerated.
    Merge {
        keep: String,
        drop: String,
        text: String,
    },
    /// A typed link between entries, written to the `from` entry's
    /// line (the sidecar rebuilds from it).
    Link {
        from: String,
        to: String,
        relation: String,
    },
}

/// What one `apply` did. Skipped ops are reported, never silent: the
/// caller shows the model what landed and what didn't.
#[derive(Debug, Default)]
pub struct ApplyReport {
    pub applied: Vec<String>,
    /// The ids the batch's adds minted, in order.
    pub added: Vec<String>,
    pub skipped: Vec<String>,
    /// Per supersede that flagged something: the superseded id and
    /// the entries now marked to recheck.
    pub flagged: Vec<(String, Vec<String>)>,
}

pub struct MemoryStore {
    project_root: PathBuf,
    global_root: PathBuf,
    store: Arc<crate::SessionStore>,
}

impl MemoryStore {
    /// Roots are the two tier directories (files live directly inside:
    /// `MEMORY.md` plus topic files). The sidecar rides the session
    /// store's database, so one open covers everything.
    pub fn open(
        project_root: PathBuf,
        global_root: PathBuf,
        store: Arc<crate::SessionStore>,
    ) -> Self {
        Self {
            project_root,
            global_root,
            store,
        }
    }

    /// Another project's memory (#90): its project tier, this store's
    /// global tier and session store. Opening reads nothing; recall
    /// scans its files, and an approved entry routed there applies
    /// through it like any other.
    pub fn for_project(&self, project_dir: &Path) -> MemoryStore {
        MemoryStore::open(
            project_dir.join(".gertie/memory"),
            self.global_root.clone(),
            self.store.clone(),
        )
    }

    /// A tier's key in the shared sidecar (#89): its root on disk.
    fn root_key(&self, tier: Tier) -> String {
        self.root(tier).display().to_string()
    }

    /// This store's two keys, project then global.
    fn root_keys(&self) -> [String; 2] {
        [self.root_key(Tier::Project), self.root_key(Tier::Global)]
    }

    /// The tier root on disk (the tools resolve paths against it) and
    /// today's date (entries stamp themselves). Small surface, the
    /// alternative was duplicating date logic outside the store.
    pub fn root(&self, tier: Tier) -> PathBuf {
        match tier {
            Tier::Project => self.project_root.clone(),
            Tier::Global => self.global_root.clone(),
        }
    }

    /// The workspace the project tier belongs to, which evidence paths
    /// are relative to: the tier lives at `<workspace>/.gertie/memory`;
    /// any other layout (tests) counts the tier root's parent.
    pub fn workspace_root(&self) -> Option<PathBuf> {
        if self.project_root.ends_with(".gertie/memory") {
            self.project_root.parent()?.parent().map(Path::to_path_buf)
        } else {
            self.project_root.parent().map(Path::to_path_buf)
        }
    }

    /// Hashes the named files as they are now. A path is kept only if
    /// it resolves (symlinks included) to a regular file inside the
    /// workspace; it is stored workspace-relative, `/`-separated.
    /// Duplicates collapse; at most [`EVIDENCE_LIMIT`] survive.
    pub fn evidence_for(&self, paths: &[String]) -> Vec<Evidence> {
        let Some(root) = self
            .workspace_root()
            .and_then(|root| root.canonicalize().ok())
        else {
            return Vec::new();
        };
        let mut evidence: Vec<Evidence> = Vec::new();
        for path in paths {
            let Some(relative) = resolve_evidence(&root, path) else {
                continue;
            };
            if evidence.iter().any(|known| known.path == relative) {
                continue;
            }
            let Some(bytes) = read_cited(&root, &relative) else {
                continue;
            };
            evidence.push(Evidence {
                path: relative,
                hash: blob_hash(&bytes),
            });
            if evidence.len() == EVIDENCE_LIMIT {
                break;
            }
        }
        evidence
    }

    /// The cited files of `entry` whose content no longer matches the
    /// recorded hash, or that are gone. Empty for an entry with no
    /// evidence, and for a retired entry (history is not re-checked).
    pub fn changed_evidence(&self, entry: &MemoryEntry) -> Vec<String> {
        if entry.evidence.is_empty() || entry.valid_until.is_some() {
            return Vec::new();
        }
        let Some(root) = self.workspace_root() else {
            return Vec::new();
        };
        entry
            .evidence
            .iter()
            .filter(|cited| {
                read_cited(&root, &cited.path)
                    .map(|bytes| blob_hash(&bytes) != cited.hash)
                    .unwrap_or(true)
            })
            .map(|cited| cited.path.clone())
            .collect()
    }

    /// Re-records an entry's evidence hashes to the cited files'
    /// current state, clearing the `[evidence changed]` flag. The
    /// re-check is the caller's claim: the fold fires this when the
    /// session's work re-read a cited file while consulting the entry,
    /// so the reread IS the verification and no click or tool call is
    /// owed. Entries whose facts no longer hold should supersede
    /// instead; rehashing is for facts that survived the refactor.
    /// Returns the paths that were refreshed (still-stale cites stay
    /// flagged; an empty result on a fully-current entry is a no-op).
    pub fn reverify_evidence(&self, id: &str) -> rusqlite::Result<Vec<String>> {
        let entry = self
            .scan()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if entry.evidence.is_empty() || entry.valid_until.is_some() {
            return Ok(Vec::new());
        }
        let Some(root) = self.workspace_root() else {
            return Ok(Vec::new());
        };
        let mut refreshed = Vec::new();
        let mut evidence = entry.evidence.clone();
        for cited in &mut evidence {
            let Some(bytes) = read_cited(&root, &cited.path) else {
                continue; // gone is still stale; keep the flag
            };
            let hash = blob_hash(&bytes);
            if hash != cited.hash {
                cited.hash = hash;
                refreshed.push(cited.path.clone());
            }
        }
        if refreshed.is_empty() {
            return Ok(Vec::new());
        }
        let line = render_line(&MemoryEntry {
            evidence,
            ..entry.clone()
        });
        rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line)
        })?;
        Ok(refreshed)
    }

    /// A cited file as it was when an entry recorded it, by the blob
    /// hash in its evidence marker, from git. None when git doesn't
    /// have it (the file was never committed in that state).
    pub fn recorded_version(&self, hash: &str) -> Option<String> {
        // The hash comes from a memory file, which a cloned repo can ship:
        // only a hex object id reaches git, never an option.
        if hash.len() < 4 || hash.len() > 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let root = self.workspace_root()?;
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["cat-file", "-p", hash])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Whether a change to a cited file stayed away from what the entry
    /// says (#157). The entry's anchors are the code it names that the
    /// recorded version of the file uses on only a few lines
    /// ([`anchor_terms`]); the change misses the entry when no added or
    /// removed line mentions one. A prose entry has no anchor and keeps
    /// its flag: the dream reviews it, and a kept entry re-anchors. False whenever that can't be told: the recorded
    /// version isn't in git, the file is gone, or no anchor exists.
    pub fn change_misses(&self, entry: &MemoryEntry, path: &str) -> bool {
        let Some(cited) = entry.evidence.iter().find(|cited| cited.path == path) else {
            return false;
        };
        let Some(root) = self.workspace_root() else {
            return false;
        };
        let Some(before) = self.recorded_version(&cited.hash) else {
            return false;
        };
        let Some(now) = read_cited(&root, path) else {
            return false;
        };
        let now = String::from_utf8_lossy(&now);
        let anchors = anchor_terms(&entry.text, &before);
        if anchors.is_empty() {
            return false;
        }
        !similar::TextDiff::from_lines(before.as_str(), now.as_ref())
            .iter_all_changes()
            .filter(|change| change.tag() != similar::ChangeTag::Equal)
            .any(|change| {
                anchors
                    .iter()
                    .any(|anchor| change.value().contains(anchor.as_str()))
            })
    }

    /// Settles evidence flags a change didn't earn (#157): each current
    /// entry's changed cited files whose change missed it
    /// ([`Self::change_misses`]) re-record their hash, so the flag is
    /// left on entries whose subject changed. On an active repo a whole-
    /// file hash flagged a third of the store within days, and a flag on
    /// everything is a flag on nothing. Returns the settled entry ids.
    pub fn settle_evidence(&self) -> Vec<String> {
        let mut settled = Vec::new();
        for entry in self.scan() {
            let changed = self.changed_evidence(&entry);
            if changed.is_empty() {
                continue;
            }
            let missed: Vec<String> = changed
                .into_iter()
                .filter(|path| self.change_misses(&entry, path))
                .collect();
            if !missed.is_empty() && !self.reverify_evidence_paths(&entry.id, &missed).is_empty() {
                settled.push(entry.id.clone());
            }
        }
        if !settled.is_empty() {
            let _ = self.sync();
        }
        settled
    }

    /// [`Self::settle_evidence`] at most once an hour per project, for
    /// a chat's quiet time: it runs git once per flagged citation.
    pub fn settle_evidence_if_due(&self) -> Vec<String> {
        let key = self.dream_key();
        {
            let Ok(mut settled) = SETTLED.lock() else {
                return Vec::new();
            };
            if settled
                .get(&key)
                .is_some_and(|at| at.elapsed().as_secs() < 3600)
            {
                return Vec::new();
            }
            settled.insert(key, std::time::Instant::now());
        }
        self.settle_evidence()
    }

    /// Re-verifies only the cited paths the session actually re-read:
    /// the given paths' hashes re-record, the rest of the entry's
    /// evidence keeps its stale flag. The per-path form of
    /// [`Self::reverify_evidence`], which the automation calls so a
    /// reread of one file doesn't clear the flag on the others.
    pub fn reverify_evidence_paths(&self, id: &str, paths: &[String]) -> Vec<String> {
        let entry = match self.scan().into_iter().find(|entry| entry.id == id) {
            Some(entry) => entry,
            None => return Vec::new(),
        };
        if entry.evidence.is_empty() || entry.valid_until.is_some() {
            return Vec::new();
        }
        let Some(root) = self.workspace_root() else {
            return Vec::new();
        };
        let mut refreshed = Vec::new();
        let mut evidence = entry.evidence.clone();
        for cited in &mut evidence {
            // Not re-read here: the flag stands either way.
            if !paths.contains(&cited.path) {
                continue;
            }
            let Some(bytes) = read_cited(&root, &cited.path) else {
                continue; // gone is still stale; keep the flag
            };
            let hash = blob_hash(&bytes);
            if hash != cited.hash {
                cited.hash = hash;
                refreshed.push(cited.path.clone());
            }
        }
        if refreshed.is_empty() {
            return Vec::new();
        }
        let line = render_line(&MemoryEntry {
            evidence,
            ..entry.clone()
        });
        if rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line)
        })
        .is_err()
        {
            return Vec::new();
        }
        refreshed
    }

    /// Wraps raw model text in the entry grammar, one entry per line:
    /// fresh ids, zeroed counters, provenance, date. One scan for the
    /// whole batch, ids minted sequentially against it (a per-line scan
    /// minted the SAME id for every line of a create, none on disk yet).
    pub fn entry_lines(&self, tier: Tier, text: &str) -> rusqlite::Result<Vec<String>> {
        let prefix = tier.prefix();
        let mut next = self
            .scan()
            .iter()
            .filter_map(|entry| entry.id.strip_prefix(prefix)?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let date = self.today()?;
        let mut out = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                out.push(String::new());
                continue;
            }
            let text = sanitize_untrusted(trimmed, 512);
            let id = format!("{prefix}{next}");
            next += 1;
            out.push(render_line(&MemoryEntry {
                id,
                file: String::new(),
                text,
                helpful: 0,
                harmful: 0,
                source_session: None,
                added_at: Some(date.clone()),
                valid_until: None,
                superseded_by: None,
                links: Vec::new(),
                evidence: Vec::new(),
                recheck: Vec::new(),
            }));
        }
        Ok(out)
    }

    /// The memory tool's write normalizer: `before` is the file as it
    /// is on disk (empty for a create), `after` the model's edit of it.
    /// Whatever the model typed, the result is clean entry grammar:
    ///
    /// - unchanged lines, headings, and legacy prose stay verbatim;
    /// - an existing entry the edit changed keeps its id, votes,
    ///   provenance, evidence and flags (update semantics: the model
    ///   may change its text, links and supersede marker, nothing the
    ///   human or the harness owns, so a rewritten hash can never
    ///   launder a stale-evidence flag);
    /// - new text becomes a new entry: its markdown bullet stripped,
    ///   a fresh id, zeroed votes, today's date, and evidence hashed
    ///   by the harness (a cited path that is not a workspace file is
    ///   dropped; the model's own hash is ignored);
    /// - an entry line with a colliding, duplicated or invented id is
    ///   new text too, with a fresh id;
    /// - plain text that replaces an entry line is that entry's new
    ///   text (paired in order); an edit that removes an entry outright
    ///   is refused, because memory never deletes.
    pub fn normalize_edit(
        &self,
        tier: Tier,
        file: &str,
        before: &str,
        after: &str,
    ) -> Result<String, String> {
        let prefix = tier.prefix();
        let before_entries: Vec<MemoryEntry> = before
            .lines()
            .filter_map(|line| parse_entry(line, tier, file))
            .collect();
        let before_lines: std::collections::HashSet<&str> = before.lines().map(str::trim).collect();
        let known: Vec<MemoryEntry> = self.scan();
        let mut next = known
            .iter()
            .map(|entry| entry.id.as_str())
            .chain(before_entries.iter().map(|entry| entry.id.as_str()))
            .filter_map(|id| id.strip_prefix(prefix)?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let today = self.today().map_err(|error| format!("memory: {error}"))?;

        // One slot per output line; new facts are resolved after the
        // walk, once we know which entries the edit removed.
        enum Slot {
            Done(String),
            New(Box<MemoryEntry>, Vec<String>),
        }
        let mut slots: Vec<Slot> = Vec::new();
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        for line in after.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                slots.push(Slot::Done(String::new()));
                continue;
            }
            if let Some(entry) = parse_entry(trimmed, tier, file) {
                let original = before_entries.iter().find(|mine| mine.id == entry.id);
                match original {
                    Some(original) if !used.contains(&entry.id) => {
                        used.insert(entry.id.clone());
                        if before_lines.contains(trimmed) {
                            slots.push(Slot::Done(line.to_string()));
                        } else {
                            slots.push(Slot::Done(render_line(&MemoryEntry {
                                text: sanitize_untrusted(&entry.text, 512),
                                links: entry.links,
                                valid_until: entry.valid_until.or(original.valid_until.clone()),
                                superseded_by: entry
                                    .superseded_by
                                    .or(original.superseded_by.clone()),
                                ..original.clone()
                            })));
                        }
                    }
                    _ => {
                        // An id that lives in another file: retiring it
                        // here would mint a phantom (a new entry born
                        // retired) and leave the real one live.
                        if let Some(elsewhere) = known
                            .iter()
                            .find(|known| known.id == entry.id && known.file != file)
                            && (entry.valid_until.is_some() || entry.superseded_by.is_some())
                        {
                            return Err(format!(
                                "memory: [{}] lives in {}, not {file}. Retire it there, or call \
                                 remember with action supersede and id {}",
                                entry.id, elsewhere.file, entry.id
                            ));
                        }
                        let paths = entry
                            .evidence
                            .iter()
                            .map(|cited| cited.path.clone())
                            .collect();
                        slots.push(Slot::New(Box::new(entry), paths));
                    }
                }
                continue;
            }
            // A heading stays a heading, bulleted or not (#157): it
            // is never minted as an entry. "#124 ..." is an issue
            // reference, not a heading, and becomes one.
            let bare = trimmed
                .strip_prefix(['-', '*', '+'])
                .map(str::trim_start)
                .unwrap_or(trimmed);
            if is_heading(trimmed) || is_heading(bare) || before_lines.contains(trimmed) {
                slots.push(Slot::Done(line.to_string()));
                continue;
            }
            let (entry, paths) = loose_entry(trimmed, tier, file)?;
            slots.push(Slot::New(Box::new(entry), paths));
        }

        // Entries the edit dropped: plain text in their place is their
        // new text (in order); anything else would delete history.
        let removed: Vec<&MemoryEntry> = before_entries
            .iter()
            .filter(|entry| !used.contains(&entry.id))
            .collect();
        let fresh = slots
            .iter()
            .filter(|slot| matches!(slot, Slot::New(..)))
            .count();
        if !removed.is_empty() && removed.len() != fresh {
            let ids = removed
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "memory: this edit removes [{ids}], and memory never deletes. To retire an \
                 entry, append [valid until: {today}] to its line; if a newer entry replaces \
                 it, append [superseded by: pN; valid until: {today}] instead"
            ));
        }
        let mut replaced = removed.into_iter();
        let mut out = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                Slot::Done(line) => out.push(line),
                Slot::New(entry, paths) => {
                    let text = sanitize_untrusted(&entry.text, 512);
                    let line = match replaced.next() {
                        Some(original) => render_line(&MemoryEntry {
                            text,
                            ..original.clone()
                        }),
                        None => {
                            // A brand-new fact cannot be born retired.
                            if entry.valid_until.is_some() || entry.superseded_by.is_some() {
                                return Err(format!(
                                    "memory: a new entry cannot carry [valid until] or \
                                     [superseded by]: write the new fact plainly, and retire \
                                     the old one on its own line ({text})"
                                ));
                            }
                            let id = format!("{prefix}{next}");
                            next += 1;
                            render_line(&MemoryEntry {
                                id,
                                file: file.to_string(),
                                text,
                                helpful: 0,
                                harmful: 0,
                                source_session: None,
                                added_at: Some(today.clone()),
                                valid_until: None,
                                superseded_by: None,
                                links: entry.links,
                                evidence: self.evidence_for(&paths),
                                recheck: Vec::new(),
                            })
                        }
                    };
                    out.push(line);
                }
            }
        }
        let mut joined = out.join("\n");
        if after.ends_with('\n') && !joined.is_empty() {
            joined.push('\n');
        }
        Ok(joined)
    }

    pub fn today(&self) -> rusqlite::Result<String> {
        self.store.with_connection(|connection| {
            connection.query_row("SELECT strftime('%Y-%m-%d','now')", [], |row| {
                row.get::<_, String>(0)
            })
        })
    }

    /// Records one vote on an entry: helpful or harmful, +1 on the
    /// named counter. The file line is rewritten (the counters live in
    /// the entry grammar), the sidecar syncs after. This is the
    /// feedback loop's only writer: dreaming archives on these counts,
    /// so an entry the human keeps confirming survives consolidation.
    /// Returns the new (helpful, harmful) pair.
    pub fn vote(&self, id: &str, helpful: bool) -> rusqlite::Result<(u32, u32)> {
        let entry = self
            .scan()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let (helpful_count, harmful_count) = if helpful {
            (entry.helpful + 1, entry.harmful)
        } else {
            (entry.helpful, entry.harmful + 1)
        };
        let line = render_line(&MemoryEntry {
            helpful: helpful_count,
            harmful: harmful_count,
            ..entry.clone()
        });
        rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line.clone())
        })?;
        self.sync()?;
        Ok((helpful_count, harmful_count))
    }

    /// Every parseable entry across both tiers, file order per tier,
    /// project tier first (it outranks the user's global habits).
    /// How many topic files exist across both tiers, entries or not.
    /// The chip's fallback signal: files without entry-grammar lines
    /// still mean "memory exists here".
    pub fn topic_file_count(&self) -> usize {
        topic_files(&self.project_root).len() + topic_files(&self.global_root).len()
    }

    /// A cheap change signal for the topic files: names, sizes and
    /// modification times across both tiers, hashed. A listing and a
    /// stat per file, no reads, so a caller can ask every frame and
    /// rescan only when the answer moves (the files are rewritten in
    /// place, so a directory mtime alone would miss edits).
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for root in [&self.project_root, &self.global_root] {
            for path in topic_files(root) {
                path.hash(&mut hasher);
                if let Ok(meta) = std::fs::metadata(&path) {
                    meta.len().hash(&mut hasher);
                    meta.modified().ok().hash(&mut hasher);
                }
            }
        }
        hasher.finish()
    }

    pub fn scan(&self) -> Vec<MemoryEntry> {
        let mut entries = Vec::new();
        for tier in [Tier::Project, Tier::Global] {
            let root = self.root(tier);
            for path in topic_files(&root) {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let file = file_name(&path);
                for line in text.lines() {
                    if let Some(entry) = parse_entry(line, tier, &file) {
                        entries.push(entry);
                    }
                }
            }
        }
        entries
    }

    /// How many current entries cite files that have changed since.
    pub fn need_a_look(&self) -> usize {
        self.scan()
            .iter()
            .filter(|entry| entry.valid_until.is_none())
            .filter(|entry| !entry.recheck.is_empty() || !self.changed_evidence(entry).is_empty())
            .count()
    }

    /// The next unused numeric id for a tier. Ids live in the files, so
    /// a fresh scan is the whole ledger; nothing is allocated in the db.
    fn next_id(&self, tier: Tier) -> String {
        let prefix = tier.prefix();
        let max = self
            .scan()
            .iter()
            .filter_map(|entry| entry.id.strip_prefix(prefix)?.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        format!("{prefix}{}", max + 1)
    }

    /// Brings the sidecar in line with the files: parse only what the
    /// hash says changed, drop rows for files that left. Link rows are
    /// rebuilt whole from the files every time: they are a handful of
    /// rows, and a rebuild can never disagree with the record.
    pub fn sync(&self) -> rusqlite::Result<()> {
        self.clean_false_rechecks()?;
        self.migrate_sidecar_links()?;
        let roots = self.root_keys();
        self.store.with_connection(|connection| {
            let on_disk: Vec<(Tier, PathBuf, String, Vec<MemoryEntry>)> =
                [Tier::Project, Tier::Global]
                    .iter()
                    .flat_map(|tier| {
                        let root = self.root(*tier);
                        topic_files(&root)
                            .into_iter()
                            .map(|path| {
                                let bytes = std::fs::read(&path).unwrap_or_default();
                                let hash = format!("{:x}", Sha256::digest(&bytes));
                                let file = file_name(&path);
                                let entries = std::fs::read_to_string(&path)
                                    .map(|text| {
                                        text.lines()
                                            .filter_map(|line| parse_entry(line, *tier, &file))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                (*tier, path, hash, entries)
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();

            // Only this store's two roots: another workspace's files are
            // its own business, never "gone" from here (#89).
            let mut known: BTreeMap<String, (String, String)> = BTreeMap::new();
            {
                let mut statement = connection
                    .prepare("SELECT path, hash, root FROM memory_files WHERE root IN (?1, ?2)")?;
                let rows = statement.query_map(rusqlite::params![roots[0], roots[1]], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (path, hash, root) = row?;
                    known.insert(path, (hash, root));
                }
            }

            for (known_path, (_, known_root)) in &known {
                let still_there = on_disk
                    .iter()
                    .any(|(_, path, _, _)| path.display().to_string() == *known_path);
                if still_there {
                    continue;
                }
                // The root comes from the stored row, so the delete is
                // exact: file_name is unique per tier root.
                let file = file_name(Path::new(known_path));
                connection.execute(
                    "DELETE FROM memories_fts WHERE root = ?1 AND id IN
                         (SELECT id FROM memories WHERE root = ?1 AND file = ?2)",
                    rusqlite::params![known_root, file],
                )?;
                connection.execute(
                    "DELETE FROM memories WHERE root = ?1 AND file = ?2",
                    rusqlite::params![known_root, file],
                )?;
                connection.execute("DELETE FROM memory_files WHERE path = ?1", [known_path])?;
            }
            // An id in two files (a hand edit): only one can be indexed.
            // Such files are read again every time, so the entry that
            // stays is found once the other goes.
            let mut holders: BTreeMap<(Tier, &str), std::collections::BTreeSet<&PathBuf>> =
                BTreeMap::new();
            for (tier, path, _, entries) in &on_disk {
                for entry in entries {
                    holders.entry((*tier, &entry.id)).or_default().insert(path);
                }
            }
            let shared = |tier: Tier, entries: &[MemoryEntry]| {
                entries.iter().any(|entry| {
                    holders
                        .get(&(tier, entry.id.as_str()))
                        .is_some_and(|files| files.len() > 1)
                })
            };
            // Every changed file's old rows go before any new one comes:
            // an entry may have moved from one to the other.
            let mut fresh: Vec<(Tier, &MemoryEntry)> = Vec::new();
            for (tier, path, hash, entries) in &on_disk {
                let path_string = path.display().to_string();
                let root = self.root_key(*tier);
                let doubled = shared(*tier, entries);
                if !doubled
                    && known
                        .get(&path_string)
                        .is_some_and(|(seen, _)| seen == hash)
                {
                    continue;
                }
                // The FTS index has no triggers; the sync owns both
                // tables' rows for a changed file, stale index rows for
                // superseded ids must not outlive the rewrite.
                connection.execute(
                    "DELETE FROM memories_fts WHERE root = ?1 AND id IN
                         (SELECT id FROM memories WHERE root = ?1 AND file = ?2)",
                    rusqlite::params![root, file_name(path)],
                )?;
                connection.execute(
                    "DELETE FROM memories WHERE root = ?1 AND file = ?2",
                    rusqlite::params![root, file_name(path)],
                )?;
                fresh.extend(entries.iter().map(|entry| (*tier, entry)));
                let kept_hash = if doubled { "" } else { hash.as_str() };
                connection.execute(
                    "INSERT INTO memory_files (path, hash, root) VALUES (?1, ?2, ?3)
                     ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, root = excluded.root",
                    rusqlite::params![path_string, kept_hash, root],
                )?;
            }
            // Of two with one id, a current entry wins over a retired
            // one, then the last line read.
            fresh.sort_by_key(|(_, entry)| entry.valid_until.is_none());
            let mut seen = std::collections::BTreeSet::new();
            for (tier, entry) in fresh.into_iter().rev() {
                if !seen.insert((tier, &entry.id)) {
                    continue;
                }
                let root = self.root_key(tier);
                connection.execute(
                    "INSERT INTO memories (id, tier, file, content, helpful, harmful,
                        source_session, added_at, valid_until, superseded_by, root)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    rusqlite::params![
                        entry.id,
                        tier.name(),
                        entry.file,
                        entry.text,
                        entry.helpful,
                        entry.harmful,
                        entry.source_session,
                        entry.added_at,
                        entry.valid_until,
                        entry.superseded_by,
                        root,
                    ],
                )?;
                connection.execute(
                    "INSERT INTO memories_fts(id, content, tier, root) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![entry.id, entry.text, tier.name(), root],
                )?;
            }

            // Rows whose file left the disk: gone from every table, the
            // index must not recall what no longer exists.

            connection.execute(
                "DELETE FROM memory_links WHERE root IN (?1, ?2)",
                rusqlite::params![roots[0], roots[1]],
            )?;
            // Subjects (#169) are rebuilt whole the same way: they are
            // derived from the lines, so a rebuild can never disagree
            // with the record, and a stale row would surface an entry
            // under something it no longer mentions.
            connection.execute(
                "DELETE FROM memory_subjects WHERE root IN (?1, ?2)",
                rusqlite::params![roots[0], roots[1]],
            )?;
            for (tier, _, _, entries) in &on_disk {
                let root = self.root_key(*tier);
                for entry in entries {
                    for link in &entry.links {
                        connection.execute(
                            "INSERT OR IGNORE INTO memory_links (from_id, to_id, relation, root)
                             VALUES (?1, ?2, ?3, ?4)",
                            rusqlite::params![entry.id, link.to, link.relation, root],
                        )?;
                    }
                    for subject in subjects_of(entry) {
                        connection.execute(
                            "INSERT OR IGNORE INTO memory_subjects (root, subject, entry_id)
                             VALUES (?1, ?2, ?3)",
                            rusqlite::params![root, subject, entry.id],
                        )?;
                    }
                }
            }
            Ok(())
        })
    }

    /// Full-text search over current entries: ranked pointers out, the
    /// model reads the file for the body. Superseded and archived
    /// entries never surface; they are history, not recall.
    /// Records that this digest has had its extraction proposal
    /// taken (the once-per-digest gate). One row per digest.
    pub fn mark_extracted(
        &self,
        digest_hash: &str,
        session_id: Option<i64>,
    ) -> rusqlite::Result<()> {
        self.store.with_connection(|connection| {
            connection.execute(
                "INSERT OR IGNORE INTO memory_extracted (digest_hash, session_id) VALUES (?1, ?2)",
                rusqlite::params![digest_hash, session_id],
            )?;
            Ok(())
        })
    }

    /// Records the human's verdict on every op of a reviewed card (#49):
    /// who proposed it, the op's kind and origin, approved or not.
    pub fn record_review(
        &self,
        proposer: &str,
        ops: &[Op],
        flagged: bool,
        verdict: Verdict,
    ) -> rusqlite::Result<()> {
        self.record_review_from(proposer, ops, flagged, verdict, "settle")
    }

    /// [`record_review`](Self::record_review), naming the path that
    /// proposed the ops (#124): settle, turn, verified, stale, or auto
    /// (an automatic write the human kept or undid).
    pub fn record_review_from(
        &self,
        proposer: &str,
        ops: &[Op],
        flagged: bool,
        verdict: Verdict,
        trigger: &str,
    ) -> rusqlite::Result<()> {
        self.store.with_connection(|connection| {
            for op in ops {
                let (kind, origin) = review_kind(op, flagged);
                // Dream ops (#126) are judged as their own kind, so
                // acceptance of consolidation reads apart from extraction.
                let origin = if trigger == "dream" { "dream" } else { origin };
                let text = match op {
                    Op::Add { text, .. } => Some(text.as_str()),
                    _ => None,
                };
                connection.execute(
                    "INSERT INTO memory_reviews (proposer, op, origin, verdict, trigger, text) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![proposer, kind, origin, verdict.as_str(), trigger, text],
                )?;
            }
            Ok(())
        })
    }

    /// Adds the human rejected in the last `days` days (#124), as
    /// normalized text: an extraction that suggests one again is
    /// dropped before the card.
    pub fn rejected_adds(&self, days: i64) -> rusqlite::Result<std::collections::HashSet<String>> {
        self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT text FROM memory_reviews WHERE verdict = 'rejected' AND op = 'add' \
                 AND text IS NOT NULL \
                 AND reviewed_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
            )?;
            let rows =
                statement.query_map([format!("-{days} days")], |row| row.get::<_, String>(0))?;
            rows.map(|text| text.map(|text| crate::memory_extract::normalized(&text)))
                .collect()
        })
    }

    /// Applies ops no human reviewed (#124), one at a time, and writes
    /// each that landed to the changelog, where it can be undone.
    pub fn apply_automatically(
        &self,
        session_id: Option<i64>,
        ops: &[Op],
    ) -> rusqlite::Result<Vec<AutoChange>> {
        let mut changes = Vec::new();
        for op in ops {
            let mut stamped = op.clone();
            if let Some(sid) = session_id.filter(|sid| *sid > 0) {
                stamp_session(std::slice::from_mut(&mut stamped), sid as u64);
            }
            let op = &stamped;
            let (kind, from) = match op {
                Op::Add { .. } => ("add", None),
                Op::Link { from, .. } => ("link", Some(from.clone())),
                _ => continue,
            };
            let report = self.apply(std::slice::from_ref(op), AUTO_BUDGET)?;
            if report.applied.is_empty() {
                continue;
            }
            let entry_id = from
                .or_else(|| report.added.first().cloned())
                .unwrap_or_default();
            let detail = describe(op);
            let id = self.store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO memory_autoapplied \
                     (session_id, root, kind, entry_id, detail, op) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        session_id,
                        self.root_key(tier_of(&entry_id)),
                        kind,
                        entry_id,
                        detail,
                        op_json(op).to_string()
                    ],
                )?;
                Ok::<_, rusqlite::Error>(connection.last_insert_rowid())
            })?;
            changes.push(AutoChange {
                id,
                kind: kind.into(),
                entry_id,
                detail,
                applied_at: String::new(),
                undone: false,
            });
        }
        Ok(changes)
    }

    /// The changelog of automatic writes in this store's tiers (#124),
    /// newest first.
    pub fn auto_changes(&self, limit: usize) -> rusqlite::Result<Vec<AutoChange>> {
        let [project, global] = self.root_keys();
        self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, kind, entry_id, detail, applied_at, undone_at IS NOT NULL \
                 FROM memory_autoapplied WHERE root IN (?1, ?2) ORDER BY id DESC LIMIT ?3",
            )?;
            let rows =
                statement.query_map(rusqlite::params![project, global, limit as i64], |row| {
                    Ok(AutoChange {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        entry_id: row.get(2)?,
                        detail: row.get(3)?,
                        applied_at: row.get(4)?,
                        undone: row.get(5)?,
                    })
                })?;
            rows.collect()
        })
    }

    /// Undoes one automatic write (#124): an added entry's line goes,
    /// an added link comes off its line. Refused once the entry has
    /// moved on (replaced or retired, or another entry links to it),
    /// since taking it out then would break more than it mends; the
    /// reason comes back as the error.
    pub fn undo_auto(&self, change_id: i64) -> Result<String, String> {
        type Row = (String, String, String, bool);
        let row: Option<Row> = self
            .store
            .with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT kind, entry_id, op, undone_at IS NOT NULL \
                     FROM memory_autoapplied WHERE id = ?1",
                )?;
                let mut rows = statement.query_map([change_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?;
                rows.next().transpose()
            })
            .map_err(|error| error.to_string())?;
        let Some((kind, entry_id, op, undone)) = row else {
            return Err("no such automatic change".into());
        };
        if undone {
            return Ok(format!("{entry_id}: already undone"));
        }
        let entries = self.scan();
        let entry = entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .ok_or_else(|| format!("{entry_id} is no longer in memory"))?;
        let path = self.root(tier_of(&entry_id)).join(&entry.file);
        let result = match kind.as_str() {
            "add" => {
                if entry.valid_until.is_some() {
                    return Err(format!(
                        "{entry_id} was replaced or retired since; it stays as history"
                    ));
                }
                if let Some(other) = entries
                    .iter()
                    .find(|other| other.links.iter().any(|link| link.to == entry_id))
                {
                    return Err(format!(
                        "{} links to {entry_id} now; archive it in the memory panel instead",
                        other.id
                    ));
                }
                self.locked(|| remove_line(path, &entry_id).and_then(|()| self.sync()))
                    .map(|()| format!("removed {entry_id}"))
            }
            "link" => {
                let op: serde_json::Value =
                    serde_json::from_str(&op).map_err(|error| error.to_string())?;
                let link = Link {
                    relation: op["relation"].as_str().unwrap_or_default().to_string(),
                    to: op["to"].as_str().unwrap_or_default().to_string(),
                };
                let line = render_line(&MemoryEntry {
                    links: entry
                        .links
                        .iter()
                        .filter(|existing| **existing != link)
                        .cloned()
                        .collect(),
                    ..entry.clone()
                });
                self.locked(|| {
                    rewrite_line(path, &entry_id, |_| Ok(line)).and_then(|()| self.sync())
                })
                .map(|()| format!("unlinked {entry_id} from {}", link.to))
            }
            other => return Err(format!("{other} changes are not undone here")),
        }
        .map_err(|error| error.to_string())?;
        self.store
            .with_connection(|connection| {
                connection.execute(
                    "UPDATE memory_autoapplied SET undone_at = \
                     strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?1",
                    [change_id],
                )
            })
            .map_err(|error| error.to_string())?;
        Ok(result)
    }

    /// The review record's evidence on extracted adds (#124), for
    /// `memory_turn::promotion_case`: adds reviewed, approved unedited,
    /// applied automatically (not undone), and of those, replaced
    /// within a week.
    /// Inputs for [`crate::memory_turn::promotion_case`]:
    /// `(reviewed, approved_unedited, applied, undone_or_replaced_within_week)`.
    /// Reviews cover the last 90 days of reviewed extracted adds (`trigger != 'auto'`).
    /// Trials count distinct `entry_id`s of `kind = 'add'` auto-applied in the last
    /// 90 days (undone rows stay in the denominator), and the fourth value counts
    /// how many of those distinct entries were either undone (`undone_at` set) or
    /// superseded (`superseded_by` set) within 7 days of `added_at`.
    pub fn promotion_inputs(&self) -> rusqlite::Result<(usize, usize, usize, usize)> {
        self.promotion_inputs_at(&self.today()?)
    }

    pub(crate) fn promotion_inputs_at(
        &self,
        now: &str,
    ) -> rusqlite::Result<(usize, usize, usize, usize)> {
        let [project, global] = self.root_keys();
        let (reviewed, approved, adds, undone_ids) = self.store.with_connection(|connection| {
            let (reviewed, approved): (i64, i64) = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(verdict = 'approved'), 0) FROM memory_reviews \
                 WHERE op = 'add' AND origin = 'extracted' AND trigger != 'auto' \
                 AND reviewed_at >= strftime('%Y-%m-%dT%H:%M:%fZ', ?1, '-90 days')",
                rusqlite::params![now],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut stmt = connection.prepare(
                "SELECT entry_id, substr(applied_at, 1, 10) FROM memory_autoapplied \
                 WHERE kind = 'add' AND root IN (?1, ?2) \
                 AND applied_at >= strftime('%Y-%m-%dT%H:%M:%fZ', ?3, '-90 days')",
            )?;
            let adds = stmt
                .query_map(rusqlite::params![project, global, now], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            let mut ustmt = connection.prepare(
                "SELECT entry_id, substr(applied_at, 1, 10), substr(undone_at, 1, 10) \
                 FROM memory_autoapplied \
                 WHERE kind = 'add' AND root IN (?1, ?2) AND undone_at IS NOT NULL \
                 AND applied_at >= strftime('%Y-%m-%dT%H:%M:%fZ', ?3, '-90 days')",
            )?;
            let undone: Vec<(String, String, String)> = ustmt
                .query_map(rusqlite::params![project, global, now], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, rusqlite::Error>((reviewed as usize, approved as usize, adds, undone))
        })?;
        let entries = self.scan();
        let mut ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut bad_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (id, applied_on) in &adds {
            ids.insert(id.as_str());
            let undone_within_week = undone_ids.iter().any(|(uid, uapplied, uundone)| {
                uid == id
                    && uapplied == applied_on
                    && days_between(uapplied, uundone).is_some_and(|days| (0..=7).contains(&days))
            });
            if undone_within_week {
                // Match the live entry's added_at to this application so an
                // older undo on a recycled id never taints a newer add.
                let id_present = entries.iter().any(|entry| entry.id == *id);
                let matches_this_add = entries.iter().any(|entry| {
                    entry.id == *id
                        && entry
                            .added_at
                            .as_deref()
                            .is_some_and(|added| added >= applied_on.as_str())
                });
                if !id_present || matches_this_add {
                    bad_ids.insert(id.as_str());
                    continue;
                }
            }
            if let Some(entry) = entries.iter().find(|entry| {
                entry.id == *id
                    && entry
                        .added_at
                        .as_deref()
                        .is_some_and(|added| added >= applied_on.as_str())
            }) && entry.superseded_by.is_some()
                && entry
                    .valid_until
                    .as_deref()
                    .and_then(|to| days_between(applied_on, to))
                    .is_some_and(|days| (0..=7).contains(&days))
            {
                bad_ids.insert(id.as_str());
            }
        }
        Ok((reviewed, approved, ids.len(), bad_ids.len()))
    }

    /// The trial's numbers (#164): of the adds this store applied
    /// without review, how many a session later used (recall, search or
    /// read, never the frozen index alone), how many were undone, and
    /// how many were replaced within a week of landing. `applied` is the
    /// base, and the other three count within it.
    ///
    /// Use is the same signal `health` reads for `never_used`: a recall
    /// row, from a later session (the one that wrote it echoing the fact
    /// back is not the trial's question), dated after the add so a
    /// recycled entry id never counts.
    pub fn auto_add_outcomes(&self) -> rusqlite::Result<AutoAddOutcomes> {
        let [project, global] = self.root_keys();
        let (applied, undone, used) = self.store.with_connection(|connection| {
            let (applied, undone): (i64, i64) = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(undone_at IS NOT NULL), 0) \
                 FROM memory_autoapplied WHERE kind = 'add' AND root IN (?1, ?2)",
                rusqlite::params![project, global],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut statement = connection.prepare(
                "SELECT COUNT(DISTINCT a.id) FROM memory_autoapplied a \
                 JOIN memory_recalls r ON r.entry_id = a.entry_id AND r.root = a.root \
                 WHERE a.kind = 'add' AND a.root IN (?1, ?2) AND r.source != 'index' \
                 AND r.recalled_at >= a.applied_at \
                 AND (a.session_id IS NULL OR r.session_id != a.session_id)",
            )?;
            let used: i64 =
                statement.query_row(rusqlite::params![project, global], |row| row.get(0))?;
            Ok::<_, rusqlite::Error>((applied as usize, undone as usize, used as usize))
        })?;
        // Replacement reads the entries on disk, where a supersede left
        // its dates. An undone add is gone from disk, so it is never
        // counted here; the date check keeps a recycled id from counting
        // an older row against a newer entry.
        let entries = self.scan();
        let replaced_within_week = self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT entry_id, substr(applied_at, 1, 10) FROM memory_autoapplied \
                 WHERE kind = 'add' AND root IN (?1, ?2)",
            )?;
            let adds = statement
                .query_map(rusqlite::params![project, global], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            Ok::<_, rusqlite::Error>(
                adds.iter()
                    .filter_map(|(id, applied_on)| {
                        let entry = entries.iter().find(|entry| &entry.id == id)?;
                        let added = entry.added_at.as_deref()?;
                        (added >= applied_on.as_str()).then_some(entry)
                    })
                    .filter(|entry| {
                        entry.superseded_by.is_some()
                            && entry
                                .added_at
                                .as_deref()
                                .zip(entry.valid_until.as_deref())
                                .and_then(|(from, to)| days_between(from, to))
                                .is_some_and(|days| days <= 7)
                    })
                    .count(),
            )
        })?;
        Ok(AutoAddOutcomes {
            applied,
            used,
            undone,
            replaced_within_week,
        })
    }

    /// When a dream is due (#126): its stamp, `dreams/.last-dream` in
    /// the project tier, is `days` old or missing. Zero days is never.
    pub fn dream_due(&self, days: u64) -> bool {
        if days == 0 {
            return false;
        }
        // A stamp the disk refused still counts in this process: a
        // read-only memory folder must not mean a dream every idle
        // minute (2.2.0 audit).
        if let Some(at) = DREAMED
            .lock()
            .ok()
            .and_then(|dreamed| dreamed.get(&self.dream_key()).copied())
            && at.elapsed().as_secs() < days * 86_400
        {
            return false;
        }
        std::fs::metadata(self.dream_stamp())
            .and_then(|meta| meta.modified())
            .map(|modified| {
                modified
                    .elapsed()
                    .is_ok_and(|age| age.as_secs() >= days * 86_400)
            })
            .unwrap_or(true)
    }

    /// Days since this project's last dream (#158), or None when it
    /// has never dreamed.
    pub fn days_since_dream(&self) -> Option<u64> {
        std::fs::metadata(self.dream_stamp())
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age.as_secs() / 86_400)
    }

    /// A dream ran: the cadence restarts from now.
    pub fn stamp_dream(&self) {
        if let Ok(mut dreamed) = DREAMED.lock() {
            dreamed.insert(self.dream_key(), std::time::Instant::now());
        }
        let stamp = self.dream_stamp();
        if let Some(dir) = stamp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(stamp, b"");
    }

    /// Appends a dream's changelog block to `dreams/dream-DATE.md` in the
    /// project tier.
    pub fn log_dream(&self, text: &str) {
        let Ok(date) = self.today() else {
            return;
        };
        let dir = self.root(Tier::Project).join("dreams");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut handle) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join(format!("dream-{date}.md")))
        {
            use std::io::Write;
            let _ = handle.write_all(text.as_bytes());
        }
    }

    /// Claims this project's dream for the life of the guard: two
    /// chats idle in one project start one dream, not two cards of the
    /// same suggestions (2.2.0 audit). `None` while another runs.
    pub fn claim_dream(&self) -> Option<DreamClaim> {
        let key = self.dream_key();
        let inserted = DREAMING.lock().ok()?.insert(key.clone());
        // The lock is released before a claim exists: a claim dropped
        // while it was held would deadlock in its own Drop.
        inserted.then_some(DreamClaim { key })
    }

    fn dream_key(&self) -> String {
        self.root(Tier::Project).to_string_lossy().into_owned()
    }

    fn dream_stamp(&self) -> PathBuf {
        self.root(Tier::Project).join("dreams/.last-dream")
    }

    /// Keeps a proposal waiting for review across restarts (#124).
    pub fn save_pending(&self, pending: &PendingProposal) -> rusqlite::Result<()> {
        let ops = serde_json::Value::Array(pending.ops.iter().map(op_json).collect()).to_string();
        self.store.with_connection(|connection| {
            connection.execute(
                "INSERT OR REPLACE INTO memory_pending \
                 (key, session_id, root, proposer, flagged, trigger, ops) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    pending.key,
                    pending.session_id,
                    self.root_key(Tier::Project),
                    pending.proposer,
                    pending.flagged,
                    pending.trigger,
                    ops
                ],
            )?;
            Ok(())
        })
    }

    /// A proposal was decided: it no longer waits.
    pub fn drop_pending(&self, key: &str) -> rusqlite::Result<()> {
        self.store.with_connection(|connection| {
            connection.execute("DELETE FROM memory_pending WHERE key = ?1", [key])?;
            Ok(())
        })
    }

    /// Proposals for this project that waited at least `hours` and
    /// were never surfaced again (#124), from sessions other than
    /// `current`, oldest first.
    pub fn stale_pending(
        &self,
        hours: i64,
        current: Option<i64>,
    ) -> rusqlite::Result<Vec<PendingProposal>> {
        // Shown once and left unanswered for a month: let go (2.2.0
        // audit), so the inbox doesn't grow for good.
        self.store.with_connection(|connection| {
            connection.execute(
                "DELETE FROM memory_pending WHERE surfaced = 1 \
                 AND created_at <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-30 days')",
                [],
            )
        })?;
        type Row = (String, i64, String, bool, String, String);
        let rows = self
            .store
            .with_connection(|connection| -> rusqlite::Result<Vec<Row>> {
                let mut statement = connection.prepare(
                    "SELECT key, session_id, proposer, flagged, trigger, ops FROM memory_pending \
                 WHERE root = ?1 AND surfaced = 0 AND session_id IS NOT ?2 \
                 AND created_at <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?3) \
                 ORDER BY created_at",
                )?;
                let rows = statement.query_map(
                    rusqlite::params![
                        self.root_key(Tier::Project),
                        current,
                        format!("-{hours} hours")
                    ],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )?;
                rows.collect()
            })?;
        Ok(rows
            .into_iter()
            .map(
                |(key, session_id, proposer, flagged, trigger, ops)| PendingProposal {
                    key,
                    session_id,
                    proposer,
                    flagged,
                    trigger,
                    ops: serde_json::from_str::<serde_json::Value>(&ops)
                        .ok()
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .filter_map(op_from_json)
                        .collect(),
                },
            )
            .collect())
    }

    /// Stale proposals are surfaced once (#124); after that they wait
    /// without asking again.
    pub fn mark_surfaced(&self, keys: &[String]) -> rusqlite::Result<()> {
        self.store.with_connection(|connection| {
            for key in keys {
                connection.execute(
                    "UPDATE memory_pending SET surfaced = 1 WHERE key = ?1",
                    [key],
                )?;
            }
            Ok(())
        })
    }

    /// Acceptance per proposer over each one's last `window` reviewed
    /// ops (#49), most reviewed first.
    pub fn review_stats(&self, window: usize) -> Vec<ReviewStats> {
        review_stats(&self.store, window)
    }

    /// Records that `ids` reached the model in `session_id`, and how
    /// (#127). Repeats within a session and source collapse to one row.
    /// An id's tier is its prefix; ids of no tier are skipped.
    pub fn record_recalls(
        &self,
        session_id: i64,
        source: RecallSource,
        ids: &[String],
    ) -> rusqlite::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.store.with_connection(|connection| {
            for id in ids {
                let tier = match id.chars().next() {
                    Some('p') => Tier::Project,
                    Some('g') => Tier::Global,
                    _ => continue,
                };
                connection.execute(
                    "INSERT OR IGNORE INTO memory_recalls (session_id, root, entry_id, source) \
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![session_id, self.root_key(tier), id, source.as_str()],
                )?;
            }
            Ok(())
        })
    }

    /// The sessions that used `id` (#127): it reached their model by
    /// recall, search or a read, not only by sitting in the index.
    /// Oldest first, as (session id, title).
    pub fn recalled_in(&self, id: &str) -> rusqlite::Result<Vec<(i64, String)>> {
        let root = self.root_key(tier_of(id));
        self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT DISTINCT r.session_id, coalesce(s.title, '') \
                 FROM memory_recalls r LEFT JOIN sessions s ON s.id = r.session_id \
                 WHERE r.root = ?1 AND r.entry_id = ?2 AND r.source != 'index' \
                 ORDER BY r.session_id",
            )?;
            statement
                .query_map(rusqlite::params![root, id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })
    }

    /// Correction reach in words (#127): "p3 was used in 4 earlier
    /// sessions ("Fix the build", "Release 2.1" and 2 more)". None
    /// when no session used it.
    pub fn reach_line(&self, id: &str) -> Option<String> {
        let sessions = self.recalled_in(id).ok()?;
        if sessions.is_empty() {
            return None;
        }
        let shown: Vec<String> = sessions
            .iter()
            .rev()
            .take(3)
            .map(|(session, title)| {
                if title.is_empty() {
                    format!("session {session}")
                } else {
                    format!("\"{title}\"")
                }
            })
            .collect();
        let more = sessions.len() - shown.len();
        Some(format!(
            "{id} was used in {} earlier session{} ({}{})",
            sessions.len(),
            if sessions.len() == 1 { "" } else { "s" },
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ))
    }

    /// Per entry, the number of sessions that used it (#127): recall,
    /// search or a read. The index alone doesn't count: it lists
    /// nearly every entry in every session, so it says nothing about
    /// which ones earn their place.
    pub fn use_counts(&self) -> rusqlite::Result<std::collections::HashMap<String, usize>> {
        let [project, global] = self.root_keys();
        self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT entry_id, count(DISTINCT session_id) FROM memory_recalls \
                 WHERE root IN (?1, ?2) AND source != 'index' GROUP BY root, entry_id",
            )?;
            statement
                .query_map(rusqlite::params![project, global], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
                })?
                .collect()
        })
    }

    /// Current entries with at least one subject, and how many current
    /// entries there are (#169): `gertie doctor`'s coverage line. Read
    /// from `memory_subjects`, so it reports what the last sync
    /// derived, not what a fresh derivation would say.
    pub fn subject_coverage(&self) -> rusqlite::Result<(usize, usize)> {
        let covered = self.subject_ids()?;
        let current: Vec<MemoryEntry> = self
            .scan()
            .into_iter()
            .filter(|entry| entry.valid_until.is_none())
            .collect();
        let with = current
            .iter()
            .filter(|entry| covered.contains(&entry.id))
            .count();
        Ok((with, current.len()))
    }

    /// The ids of entries with at least one subject row, across this
    /// store's two roots (#169).
    fn subject_ids(&self) -> rusqlite::Result<BTreeSet<String>> {
        let [project, global] = self.root_keys();
        self.store.with_connection(|connection| {
            let mut statement = connection
                .prepare("SELECT DISTINCT entry_id FROM memory_subjects WHERE root IN (?1, ?2)")?;
            statement
                .query_map(rusqlite::params![project, global], |row| {
                    row.get::<_, String>(0)
                })?
                .collect()
        })
    }

    /// Current entries no session has used though many had the chance
    /// (#127): at least `min_sessions` sessions since the entry was
    /// added touched one of its cited files, or, for an entry citing
    /// none, ran in its workspace with memory in front of the model.
    /// Candidates for dreaming to judge, never to archive on this
    /// count alone.
    pub fn retirement_candidates(
        &self,
        min_sessions: usize,
    ) -> rusqlite::Result<Vec<RetirementCandidate>> {
        let used = self.use_counts()?;
        let workspace = self
            .workspace_root()
            .map(|root| root.display().to_string())
            .unwrap_or_default();
        let entries: Vec<MemoryEntry> = self
            .scan()
            .into_iter()
            .filter(|entry| entry.valid_until.is_none() && !used.contains_key(&entry.id))
            .collect();
        self.store.with_connection(|connection| {
            let mut candidates = Vec::new();
            for entry in entries {
                let since = entry.added_at.clone().unwrap_or_default();
                let chances: i64 = if entry.evidence.is_empty() {
                    let root = self.root_key(tier_of(&entry.id));
                    connection.query_row(
                        "SELECT count(DISTINCT s.id) FROM sessions s \
                         WHERE s.created_at >= ?1 \
                         AND (?2 = '' OR s.workspace_root = ?2 OR ?4 = 'g') \
                         AND EXISTS (SELECT 1 FROM memory_recalls r \
                                     WHERE r.session_id = s.id AND r.root = ?3)",
                        rusqlite::params![since, workspace, root, tier_of(&entry.id).prefix()],
                        |row| row.get(0),
                    )?
                } else {
                    let mut seen = std::collections::HashSet::new();
                    for evidence in &entry.evidence {
                        let mut statement = connection.prepare(
                            "SELECT DISTINCT m.session_id FROM messages m \
                             JOIN sessions s ON s.id = m.session_id \
                             WHERE s.created_at >= ?1 AND m.role = 'tool' \
                             AND instr(coalesce(m.tool_arguments, ''), ?2) > 0",
                        )?;
                        let rows = statement
                            .query_map(rusqlite::params![since, evidence.path], |row| {
                                row.get::<_, i64>(0)
                            })?;
                        for row in rows {
                            seen.insert(row?);
                        }
                    }
                    seen.len() as i64
                };
                if chances as usize >= min_sessions {
                    candidates.push(RetirementCandidate {
                        entry,
                        sessions: chances as usize,
                    });
                }
            }
            Ok(candidates)
        })
    }

    /// The store's state from local data alone (#127), for `gertie
    /// doctor`: entries by state, flags waiting, proposal acceptance
    /// by op and origin, corrections that came fast, and entries no
    /// session has used.
    pub fn health(&self) -> rusqlite::Result<Health> {
        let entries = self.scan();
        let used = self.use_counts()?;
        let mut health = Health::default();
        for entry in &entries {
            match (&entry.valid_until, &entry.superseded_by) {
                (None, _) => {
                    health.current += 1;
                    if !used.contains_key(&entry.id) {
                        health.never_used += 1;
                    }
                    let changed = self.changed_evidence(entry);
                    if !changed.is_empty() {
                        health.evidence_changed += 1;
                        if changed.iter().all(|path| self.change_misses(entry, path)) {
                            health.evidence_settles += 1;
                        }
                    }
                    if !entry.recheck.is_empty() {
                        health.recheck += 1;
                    }
                }
                (Some(_), Some(_)) => {
                    health.replaced += 1;
                    if let (Some(added), Some(until)) = (&entry.added_at, &entry.valid_until)
                        && days_between(added, until).is_some_and(|days| days <= 7)
                    {
                        health.replaced_within_week += 1;
                    }
                }
                (Some(_), None) => health.retired += 1,
            }
        }
        let (with_subjects, _) = self.subject_coverage()?;
        health.with_subjects = with_subjects;
        health.acceptance = self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT op, origin, sum(verdict != 'rejected'), count(*) \
                 FROM memory_reviews GROUP BY op, origin ORDER BY count(*) DESC",
            )?;
            statement
                .query_map([], |row| {
                    Ok(Acceptance {
                        op: row.get(0)?,
                        origin: row.get(1)?,
                        accepted: row.get::<_, i64>(2)? as usize,
                        reviewed: row.get::<_, i64>(3)? as usize,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        Ok(health)
    }

    /// Whether this digest already went through extraction.
    pub fn extracted(&self, digest_hash: &str) -> rusqlite::Result<bool> {
        self.store.with_connection(|connection| {
            let seen: i64 = connection.query_row(
                "SELECT count(*) FROM memory_extracted WHERE digest_hash = ?1",
                [digest_hash],
                |row| row.get(0),
            )?;
            Ok(seen > 0)
        })
    }

    pub fn search(&self, query: &str, limit: usize) -> rusqlite::Result<Vec<MemoryHit>> {
        let Some(query) = fts_query(&sanitize_untrusted(query, 256)) else {
            return Ok(Vec::new());
        };
        let roots = self.root_keys();
        self.store
            .with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT memories.id, memories.tier, memories.file, memories.content,
                        memories.added_at, memories.superseded_by, memories.source_session,
                        memories.root
                 FROM memories_fts
                 JOIN memories ON memories.root = memories_fts.root
                     AND memories.id = memories_fts.id
                 WHERE memories_fts MATCH ?1
                   -- This store's two tiers only (#89).
                   AND memories.root IN (?3, ?4)
                   -- Superseded entries still match, with a pointer to
                   -- their successor: stale knowledge retrieved with an
                   -- address beats stale knowledge retrieved bare, and
                   -- beats it not being retrieved at all (CUPMem).
                   AND (memories.valid_until IS NULL OR memories.superseded_by IS NOT NULL)
                 ORDER BY rank
                 LIMIT ?2",
                )?;
                let rows = statement.query_map(
                    rusqlite::params![query, limit as i64, roots[0], roots[1]],
                    |row| {
                        Ok((
                            row.get::<_, String>(7)?,
                            MemoryHit {
                                id: row.get(0)?,
                                tier: Tier::from_name(&row.get::<_, String>(1)?),
                                file: row.get(2)?,
                                text: row.get(3)?,
                                added_at: row.get(4)?,
                                superseded_by: row.get(5)?,
                                links: Vec::new(),
                                evidence_changed: Vec::new(),
                                recheck: Vec::new(),
                                origin: Origin::of(row.get::<_, Option<String>>(6)?.as_deref()),
                            },
                        ))
                    },
                )?;
                let rooted = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                let mut links = connection.prepare(
                    "SELECT relation, to_id FROM memory_links WHERE root = ?1 AND from_id = ?2
                 ORDER BY rowid",
                )?;
                let mut hits = Vec::new();
                for (root, mut hit) in rooted {
                    hit.links = links
                        .query_map(rusqlite::params![root, hit.id], |row| {
                            Ok(Link {
                                relation: row.get(0)?,
                                to: row.get(1)?,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    hits.push(hit);
                }
                Ok(hits)
            })
            .map(|mut hits: Vec<MemoryHit>| {
                if hits.is_empty() {
                    return hits;
                }
                let entries = self.scan();
                for hit in &mut hits {
                    if let Some(entry) = entries.iter().find(|entry| entry.id == hit.id) {
                        hit.evidence_changed = self.changed_evidence(entry);
                        hit.recheck = entry.recheck.clone();
                    }
                }
                hits
            })
    }

    /// Entries current as of a date (the bi-temporal read): the ids and
    /// lines stay in the files, only the validity moves.
    pub fn valid_entries(&self, as_of: &str) -> rusqlite::Result<Vec<MemoryEntry>> {
        let roots = self.root_keys();
        self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, tier, file, content, helpful, harmful, source_session, added_at,
                        valid_until, superseded_by
                 FROM memories
                 WHERE (valid_until IS NULL OR valid_until > ?1) AND root IN (?2, ?3)
                 ORDER BY id",
            )?;
            let rows =
                statement.query_map(rusqlite::params![as_of, roots[0], roots[1]], |row| {
                    Ok(MemoryEntry {
                        id: row.get(0)?,
                        file: row.get(2)?,
                        text: row.get(3)?,
                        helpful: row.get(4)?,
                        harmful: row.get(5)?,
                        source_session: row.get(6)?,
                        added_at: row.get(7)?,
                        valid_until: row.get(8)?,
                        superseded_by: row.get(9)?,
                        links: Vec::new(),
                        evidence: Vec::new(),
                        recheck: Vec::new(),
                    })
                })?;
            rows.collect()
        })
    }

    /// Applies delta ops, budgeted. Each op is one line-level edit; the
    /// budget caps the total text this call may add or rewrite, so a
    /// runaway extraction cannot balloon the store in one pass.
    pub fn apply(&self, ops: &[Op], budget_tokens: usize) -> rusqlite::Result<ApplyReport> {
        self.locked(|| self.apply_unlocked(ops, budget_tokens))
    }

    /// Runs `write` holding the store's write lock: an exclusive flock
    /// on each tier directory, project then global. Ids mint by
    /// scanning the files then writing them, so two writers in the
    /// window (two tabs on one workspace, or the app and a headless
    /// run) could mint the same id. flock locks belong to the open file
    /// description, so this excludes other threads of this process too.
    /// Not reentrant: nothing inside `write` may take it again. Best
    /// effort where the filesystem refuses directory locks.
    pub fn locked<T>(&self, write: impl FnOnce() -> T) -> T {
        let _held: Vec<std::fs::File> = [&self.project_root, &self.global_root]
            .into_iter()
            .filter_map(|root| {
                std::fs::create_dir_all(root).ok()?;
                let handle = std::fs::File::open(root).ok()?;
                handle.lock().ok()?;
                Some(handle)
            })
            .collect();
        write()
    }

    fn apply_unlocked(&self, ops: &[Op], budget_tokens: usize) -> rusqlite::Result<ApplyReport> {
        let mut report = ApplyReport::default();
        let mut spent = 0usize;
        // A supersede that names nothing, in a batch with exactly one
        // add, was replaced by that add (extraction cannot know the
        // new id, so the pair is the reference).
        let lone_add = ops.iter().filter(|op| matches!(op, Op::Add { .. })).count() == 1;
        let mut added: Option<String> = None;
        for op in ops {
            let cost = match op {
                Op::Add { text, .. } | Op::Update { text, .. } => text.len() / 4 + 1,
                Op::Supersede { .. } | Op::Archive { .. } | Op::Link { .. } => 1,
                Op::Merge { text, .. } => text.len() / 4 + 1,
            };
            // Pre-charge: the budget caps the text this call may add or
            // rewrite, so the cap holds even mid-batch.
            if spent + cost > budget_tokens {
                report.skipped.push(describe(op));
                continue;
            }
            let result = match op {
                Op::Add {
                    file,
                    text,
                    source,
                    evidence,
                } => self
                    .add_entry(file, text, source.clone(), evidence)
                    .map(|id| {
                        report.added.push(id.clone());
                        added = Some(id);
                    }),
                Op::Update { id, text } => self.update_entry(id, text),
                Op::Supersede { id, by } => {
                    let by = by.clone().or_else(|| added.clone().filter(|_| lone_add));
                    self.supersede_entry(id, by.as_deref()).and_then(|()| {
                        let flagged = self.flag_dependents(id, by.as_deref())?;
                        if !flagged.is_empty() {
                            report.flagged.push((id.clone(), flagged));
                        }
                        Ok(())
                    })
                }
                Op::Archive { id } => self.retire_entry(id, "[archived: "),
                Op::Merge { keep, drop, text } => self.merge_entries(keep, drop, text),
                Op::Link { from, to, relation } => self.link_entries(from, to, relation),
            };
            match result {
                Ok(()) => {
                    spent += cost;
                    report.applied.push(describe(op));
                }
                Err(_) => report.skipped.push(describe(op)),
            }
        }
        self.sync()?;
        Ok(report)
    }

    /// Appends one entry to the project tier. The file name is
    /// constrained to a plain topic file inside the tier root: no
    /// traversal, no `MEMORY.md` (the index is derived, not authored).
    fn add_entry(
        &self,
        file: &str,
        text: &str,
        source: Option<String>,
        evidence: &[String],
    ) -> rusqlite::Result<String> {
        let file = sanitize_untrusted(file, 64);
        if !valid_topic_name(&file) {
            return Err(rusqlite::Error::InvalidParameterName("file".into()));
        }
        let text = sanitize_untrusted(text, 512);
        let id = self.next_id(Tier::Project);
        let date = self.today()?;
        // A correction (#44) is the user stating the rule directly:
        // it starts one vote up, ahead of facts the model inferred.
        let helpful = u32::from(Origin::of(source.as_deref()) == Origin::Correction);
        let line = render_line(&MemoryEntry {
            id: id.clone(),
            file: file.clone(),
            text: text.clone(),
            helpful,
            harmful: 0,
            source_session: source,
            added_at: Some(date),
            valid_until: None,
            superseded_by: None,
            links: Vec::new(),
            evidence: self.evidence_for(evidence),
            recheck: Vec::new(),
        });
        append_line(self.root(Tier::Project).join(&file), &line)?;
        Ok(id)
    }

    fn update_entry(&self, id: &str, text: &str) -> rusqlite::Result<()> {
        let text = sanitize_untrusted(text, 512);
        let entry = self
            .scan()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let line = render_line(&MemoryEntry {
            text,
            ..entry.clone()
        });
        rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line)
        })
    }

    /// Consolidation (the Merge op): `keep` survives with the new
    /// text and both provenance chains; `drop` is archived. Both ids
    /// must exist in the same tier (a cross-tier merge is a decision
    /// for a human editor, not an op).
    fn merge_entries(&self, keep: &str, drop: &str, text: &str) -> rusqlite::Result<()> {
        let text = sanitize_untrusted(text, 512);
        let entries = self.scan();
        let survivor = entries
            .iter()
            .find(|entry| entry.id == keep)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let gone = entries
            .iter()
            .find(|entry| entry.id == drop)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if tier_of(&survivor.id) != tier_of(&gone.id) {
            return Err(rusqlite::Error::InvalidParameterName("tier".into()));
        }
        // Combined provenance: the survivor's sources, then the
        // dropped entry's.
        let mut sources: Vec<String> = Vec::new();
        if let Some(source) = &survivor.source_session {
            sources.push(source.clone());
        }
        if let Some(source) = &gone.source_session {
            sources.push(source.clone());
        }
        let mut evidence = survivor.evidence.clone();
        for cited in &gone.evidence {
            if evidence.len() < EVIDENCE_LIMIT
                && !evidence.iter().any(|known| known.path == cited.path)
            {
                evidence.push(cited.clone());
            }
        }
        let merged = render_line(&MemoryEntry {
            text,
            evidence,
            helpful: survivor.helpful.max(gone.helpful),
            harmful: survivor.harmful + gone.harmful,
            source_session: if sources.is_empty() {
                None
            } else {
                Some(sources.join(", "))
            },
            ..survivor.clone()
        });
        rewrite_line(
            self.root(tier_of(&survivor.id)).join(&survivor.file),
            keep,
            |_| Ok(merged),
        )?;
        self.retire_entry(drop, "[archived: ")
    }

    /// Supersede, naming the replacement when there is one. The
    /// replacement must exist and must not be the entry itself; an
    /// already-retired entry keeps its first retirement.
    fn supersede_entry(&self, id: &str, by: Option<&str>) -> rusqlite::Result<()> {
        let Some(by) = by else {
            return self.retire_entry(id, "[valid until: ");
        };
        let entries = self.scan();
        if by == id || !entries.iter().any(|entry| entry.id == by) {
            return Err(rusqlite::Error::InvalidParameterName("by".into()));
        }
        let entry = entries
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if entry.valid_until.is_some() {
            return Ok(());
        }
        let line = render_line(&MemoryEntry {
            valid_until: Some(self.today()?),
            superseded_by: Some(by.to_string()),
            ..entry.clone()
        });
        rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line)
        })
    }

    /// The correction walk, one hop: after `id` is superseded, every
    /// live entry that `builds_on` or `solves` it, or that shares one
    /// of its source sessions, gains `id` in its `[recheck: ...]`
    /// marker. The replacement itself is never flagged. Returns the
    /// flagged ids, in file order.
    /// One-time cleanup (#183): drops `recheck` flags that were minted from
    /// shared origin labels like `"session"` or `"web"`, keeping only flags
    /// justified by a `builds_on`/`solves` link to a non-archived target or a
    /// shared numeric session id with a non-archived target. Scoped per project root so one root's cleanup never skips
    /// another's, writes markdown without holding a DB lock, then lets `sync`
    /// re-index.
    fn clean_false_rechecks(&self) -> rusqlite::Result<usize> {
        let mut total = 0;
        for tier in [Tier::Project, Tier::Global] {
            let root_path = self.root(tier);
            if !root_path.exists() {
                // Nothing on disk for this tier yet; do not burn the marker
                // before its files are ever written.
                continue;
            }
            let name = format!("recheck_false_sources:{}", self.root_key(tier));
            let done: i64 = self
                .store
                .with_connection(|connection| -> rusqlite::Result<i64> {
                    connection.query_row(
                        "SELECT count(*) FROM memory_migrations WHERE name = ?1",
                        rusqlite::params![name],
                        |row| row.get(0),
                    )
                })?;
            if done > 0 {
                continue;
            }

            static CLEAN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _clean_guard = CLEAN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let cleaned = (|| -> rusqlite::Result<usize> {
                let entries: Vec<MemoryEntry> = self
                    .scan()
                    .into_iter()
                    .filter(|e| tier_of(&e.id) == tier)
                    .collect();
                let all_entries = self.scan();
                let by_id: std::collections::HashMap<&str, &MemoryEntry> =
                    all_entries.iter().map(|e| (e.id.as_str(), e)).collect();
                let mut cleaned = 0;
                for entry in &entries {
                    if entry.superseded_by.is_some()
                        || entry.valid_until.is_some()
                        || entry.recheck.is_empty()
                    {
                        continue;
                    }
                    let session = numeric_session_id(entry.source_session.as_deref());
                    let justified: Vec<String> = entry
                        .recheck
                        .iter()
                        .filter(|target_id| {
                            let Some(target) = by_id.get(target_id.as_str()) else {
                                return false;
                            };
                            // A corrected (superseded) target is what a recheck
                            // flag is FOR; only an archived target is dead.
                            let archived =
                                target.valid_until.is_some() && target.superseded_by.is_none();
                            if archived {
                                return false;
                            }
                            let linked = entry.links.iter().any(|link| {
                                &link.to == *target_id
                                    && (link.relation == "builds_on" || link.relation == "solves")
                            });
                            let same_session = session.is_some()
                                && numeric_session_id(target.source_session.as_deref()) == session;
                            linked || same_session
                        })
                        .cloned()
                        .collect();
                    if justified == entry.recheck {
                        continue;
                    }
                    let line = render_line(&MemoryEntry {
                        recheck: justified,
                        ..entry.clone()
                    });
                    match rewrite_line(root_path.join(&entry.file), &entry.id, |_| Ok(line)) {
                        Ok(()) => cleaned += 1,
                        // The line moved or vanished between scan and write
                        // (another window rewrote it): leave it for the next
                        // pass rather than failing `sync` on every turn.
                        Err(rusqlite::Error::QueryReturnedNoRows) => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(cleaned)
            })()?;

            self.store.with_connection(|connection| {
                connection.execute(
                    "INSERT OR IGNORE INTO memory_migrations (name) VALUES (?1)",
                    rusqlite::params![name],
                )?;
                Ok::<(), rusqlite::Error>(())
            })?;
            total += cleaned;
        }
        Ok(total)
    }

    fn flag_dependents(&self, id: &str, by: Option<&str>) -> rusqlite::Result<Vec<String>> {
        let entries = self.scan();
        // Called right after `supersede_entry`, so `corrected` itself is
        // already superseded; its recorded source still names the session.
        let Some(corrected) = entries.iter().find(|entry| entry.id == id) else {
            return Ok(Vec::new());
        };
        let corrected_session = numeric_session_id(corrected.source_session.as_deref());
        let mut flagged = Vec::new();
        for entry in &entries {
            if entry.id == id
                || Some(entry.id.as_str()) == by
                || entry.superseded_by.is_some()
                || entry.valid_until.is_some()
                || entry.recheck.iter().any(|seen| seen == id)
            {
                continue;
            }
            let rests_on = entry.links.iter().any(|link| {
                link.to == id && (link.relation == "builds_on" || link.relation == "solves")
            });
            let sibling = corrected_session.is_some()
                && numeric_session_id(entry.source_session.as_deref()) == corrected_session;
            if !rests_on && !sibling {
                continue;
            }
            let mut recheck = entry.recheck.clone();
            recheck.push(id.to_string());
            let line = render_line(&MemoryEntry {
                recheck,
                ..entry.clone()
            });
            rewrite_line(
                self.root(tier_of(&entry.id)).join(&entry.file),
                &entry.id,
                |_| Ok(line),
            )?;
            flagged.push(entry.id.clone());
        }
        Ok(flagged)
    }

    /// Keep: the human looked at a flagged entry and it still holds.
    /// Clears its `[recheck: ...]` marker; the belief is unchanged.
    pub fn clear_recheck(&self, id: &str) -> rusqlite::Result<()> {
        let entry = self
            .scan()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if entry.recheck.is_empty() {
            return Ok(());
        }
        let line = render_line(&MemoryEntry {
            recheck: Vec::new(),
            ..entry.clone()
        });
        rewrite_line(self.root(tier_of(&entry.id)).join(&entry.file), id, |_| {
            Ok(line)
        })?;
        self.sync()
    }

    /// Writes a typed link onto the `from` entry's line. Both ends
    /// must exist, the relation must be one of [`RELATIONS`]
    /// (case-folded), and a link already on the line is a no-op.
    fn link_entries(&self, from: &str, to: &str, relation: &str) -> rusqlite::Result<()> {
        let relation = relation.trim().to_ascii_lowercase();
        if !RELATIONS.contains(&relation.as_str()) {
            return Err(rusqlite::Error::InvalidParameterName("relation".into()));
        }
        let entries = self.scan();
        if from == to || !entries.iter().any(|entry| entry.id == to) {
            return Err(rusqlite::Error::InvalidParameterName("to".into()));
        }
        let entry = entries
            .into_iter()
            .find(|entry| entry.id == from)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let link = Link {
            relation,
            to: to.to_string(),
        };
        if entry.links.contains(&link) {
            return Ok(());
        }
        let mut links = entry.links.clone();
        links.push(link);
        let line = render_line(&MemoryEntry {
            links,
            ..entry.clone()
        });
        rewrite_line(
            self.root(tier_of(&entry.id)).join(&entry.file),
            from,
            |_| Ok(line),
        )
    }

    /// The one-time move of links that lived only in the sidecar
    /// (before they were written to the files) onto their `from`
    /// lines. Rows whose ends no longer exist, or with an unknown
    /// relation, are dropped: the files are the record from here on.
    fn migrate_sidecar_links(&self) -> rusqlite::Result<()> {
        type Row = (String, String, String);
        let rows: Option<Vec<Row>> =
            self.store
                .with_connection(|connection| -> rusqlite::Result<Option<Vec<Row>>> {
                    let done: i64 = connection.query_row(
                        "SELECT count(*) FROM memory_migrations WHERE name = 'links_to_files'",
                        [],
                        |row| row.get(0),
                    )?;
                    if done > 0 {
                        return Ok(None);
                    }
                    let mut statement = connection.prepare(
                        "SELECT from_id, to_id, relation FROM memory_links WHERE root IS NULL",
                    )?;
                    let rows = statement
                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(Some(rows))
                })?;
        let Some(rows) = rows else {
            return Ok(());
        };
        for (from, to, relation) in rows {
            // A refused row is exactly the case the doc above drops.
            let _ = self.link_entries(&from, &to, &relation);
        }
        self.store.with_connection(|connection| {
            // Moved or refused, the unrooted rows are done (#89): the
            // files carry the links now, and each sync rebuilds its
            // own roots' rows from them.
            connection.execute("DELETE FROM memory_links WHERE root IS NULL", [])?;
            connection.execute(
                "INSERT OR IGNORE INTO memory_migrations (name) VALUES ('links_to_files')",
                [],
            )?;
            Ok(())
        })
    }

    fn retire_entry(&self, id: &str, marker: &str) -> rusqlite::Result<()> {
        let entry = self
            .scan()
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let date = self.today()?;
        let suffix = format!("{marker}{date}]");
        rewrite_line(
            self.root(tier_of(&entry.id)).join(&entry.file),
            id,
            |line| {
                if line.contains("[valid until:") || line.contains("[archived:") {
                    Ok(line.to_string())
                } else {
                    Ok(format!("{line} {suffix}"))
                }
            },
        )
    }

    /// The index the model sees at session start: valid entries grouped
    /// by file, capped whole-file at a time, never truncated mid-entry.
    /// The five canonical sections come first in priority order; any
    /// other topic file follows alphabetically, so a custom file is
    /// indexed too, just last in line for the budget.
    pub fn render_index(&self, budget_tokens: usize) -> String {
        let cost = |line: &str| line.len() / 4 + 1;
        let mut sections: BTreeMap<String, Vec<(i64, u32, String)>> = BTreeMap::new();
        let mut tiers: BTreeMap<String, Tier> = BTreeMap::new();
        let mut any_changed = false;
        for entry in self.scan() {
            if entry.valid_until.is_some() {
                continue;
            }
            let mut mark = entry.origin().index_mark().to_string();
            if !self.changed_evidence(&entry).is_empty() {
                any_changed = true;
                mark.push_str(" [evidence changed]");
            }
            if !entry.recheck.is_empty() {
                any_changed = true;
                mark.push_str(&format!(" [recheck: {}]", entry.recheck.join(", ")));
            }
            tiers.insert(entry.file.clone(), tier_of(&entry.id));
            sections.entry(entry.file.clone()).or_default().push((
                entry.helpful as i64 - entry.harmful as i64,
                entry.id[1..].parse().unwrap_or(0),
                format!("- [{}] {}{mark}", entry.id, entry.text),
            ));
        }
        // Within a file, the strongest first: votes, then the newest.
        for lines in sections.values_mut() {
            lines.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        }
        let priority = [
            "workflows.md",
            "preferences.md",
            "decisions.md",
            "conventions.md",
            "gotchas.md",
        ];
        let mut order: Vec<&String> = priority
            .iter()
            .filter_map(|file| sections.get_key_value(*file))
            .map(|(key, _)| key)
            .collect();
        for file in sections.keys() {
            if !priority.contains(&file.as_str()) {
                order.push(file);
            }
        }
        // Every file has a one-line form: its name, its size, and its
        // heading, the topic in the author's own words. Room for that
        // line is reserved for every file still to come, so the index
        // is a map of the whole store, never a silent truncation.
        let summary = |file: &str| -> String {
            let count = sections[file].len();
            let heading = tiers
                .get(file)
                .and_then(|tier| std::fs::read_to_string(self.root(*tier).join(file)).ok())
                .and_then(|text| {
                    text.lines().find_map(|line| {
                        line.strip_prefix("# ")
                            .map(|title| title.trim().to_string())
                    })
                })
                .map(|title| format!(": {}", sanitize_untrusted(&title, 120)))
                .unwrap_or_default();
            format!(
                "- {file} ({count} entr{}){heading}",
                if count == 1 { "y" } else { "ies" }
            )
        };
        let summaries: Vec<String> = order.iter().map(|file| summary(file)).collect();
        let mut reserve: usize = summaries.iter().map(|line| cost(line)).sum::<usize>() + 12;

        let mut index = String::from("# Memory\n");
        let mut spent = 3usize; // the header
        if any_changed {
            // One line, only when it applies: the mark's meaning.
            index.push_str(
                "\nEntries marked [evidence changed] cite files that changed since, and \
                 [recheck: id] ones rested on an entry since corrected; re-check \
                 before relying on them.\n",
            );
            spent += 20;
        }
        let mut elsewhere: Vec<&str> = Vec::new();
        for (file, line_of_file) in order.iter().zip(&summaries) {
            reserve -= cost(line_of_file);
            let lines = &sections[file.as_str()];
            let room = budget_tokens.saturating_sub(spent + reserve);
            let head = format!("\n## {file}\n");
            let mut used = cost(&head);
            let mut shown = 0usize;
            for (_, _, line) in lines {
                // A partial file keeps room for its "more" line.
                let tail = if shown + 1 < lines.len() { 12 } else { 0 };
                if used + cost(line) + tail > room {
                    break;
                }
                used += cost(line);
                shown += 1;
            }
            if shown == 0 {
                elsewhere.push(line_of_file);
                spent += cost(line_of_file);
                continue;
            }
            index.push_str(&head);
            for (_, _, line) in lines.iter().take(shown) {
                index.push_str(line);
                index.push('\n');
            }
            if shown < lines.len() {
                let more = format!(
                    "- ({} more in {file}: search_memory, or memory view)\n",
                    lines.len() - shown
                );
                used += cost(&more);
                index.push_str(&more);
            }
            spent += used;
        }
        if !elsewhere.is_empty() {
            index.push_str("\n## Also in memory (search_memory or memory view to read)\n");
            for line in elsewhere {
                index.push_str(line);
                index.push('\n');
            }
        }
        index
    }
}

/// Words that carry no meaning in a memory query; matching them would
/// rank every entry.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "do", "does", "for", "from", "how", "in",
    "is", "it", "of", "on", "or", "should", "that", "the", "this", "to", "was", "we", "what",
    "when", "where", "which", "why", "with", "you",
];

/// A model's natural-language query as an FTS5 expression: each word
/// a quoted prefix term (so no word is ever parsed as syntax), common
/// endings cut so `signing` finds `signed`, joined with OR and left to
/// bm25 to rank: the entry matching most words, rarest first, wins.
/// None when nothing searchable is left.
fn fts_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| word.len() > 1 && !STOPWORDS.contains(&word.as_str()))
    {
        let mut stem = word.as_str();
        for suffix in ["ing", "ed", "es", "s"] {
            if let Some(cut) = stem.strip_suffix(suffix)
                && cut.chars().count() >= 3
            {
                stem = cut;
                break;
            }
        }
        let term = format!("\"{stem}\"*");
        if !terms.contains(&term) {
            terms.push(term);
        }
        if terms.len() == 16 {
            break;
        }
    }
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

/// The source marker of an entry that records a user correction
/// (#44), set by session-end extraction.
pub const CORRECTION_SOURCE: &str = "correction";

/// One lint finding (#38): where, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    pub file: String,
    /// 1-based.
    pub line: usize,
    pub message: String,
}

/// Lints one tier's topic files: every shape that hides a fact from
/// the store (prose, malformed lines, the old double-wrap) or breaks
/// its structure (duplicate ids, links to nothing, cited files that
/// are gone). Raw files only, no sidecar, so `doctor` can run it on a
/// store nothing has opened. `workspace` resolves evidence paths;
/// None skips that check.
pub fn lint_tier(root: &Path, tier: Tier, workspace: Option<&Path>) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let mut seen: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let mut parsed: Vec<(String, usize, MemoryEntry)> = Vec::new();
    for path in topic_files(root) {
        let file = file_name(&path);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut finding = |line: usize, message: String| {
            findings.push(LintFinding {
                file: file.clone(),
                line,
                message,
            })
        };
        for (index, raw) in text.lines().enumerate() {
            let number = index + 1;
            let line = raw.trim();
            if line.is_empty() || is_heading(line) {
                continue;
            }
            let Some(entry) = parse_entry(line, tier, &file) else {
                if line.starts_with("- [") {
                    finding(
                        number,
                        "looks like an entry but does not parse (an entry is `- [pN] helpful=N \
                         harmful=M text [markers]`); fix the line or rewrite it with the \
                         remember tool"
                            .into(),
                    );
                } else {
                    finding(
                        number,
                        "prose: the index, search and voting cannot see it; make it an entry \
                         (remember add, or a `- ` line through the memory tool)"
                            .into(),
                    );
                }
                continue;
            };
            if entry.text.starts_with("- [") || has_counters(&entry.text) {
                finding(
                    number,
                    format!(
                        "[{}] is wrapped twice (an entry inside an entry, the pre-fix tool \
                         path); keep one id and one set of markers",
                        entry.id
                    ),
                );
            }
            if is_heading(&entry.text) {
                finding(
                    number,
                    format!(
                        "[{}] is a heading stored as an entry; make it a plain `# ` line",
                        entry.id
                    ),
                );
            }
            match seen.get(&entry.id) {
                Some((other, at)) => finding(
                    number,
                    format!(
                        "duplicate id {} (also {other}:{at}); give one of them a fresh id",
                        entry.id
                    ),
                ),
                None => {
                    seen.insert(entry.id.clone(), (file.clone(), number));
                }
            }
            // Status and session accounts (#125): written as facts,
            // wrong soon after. Current entries only.
            if entry.valid_until.is_none()
                && let Some(shape) = crate::memory_reconcile::check_shape(&entry.text)
            {
                finding(
                    number,
                    format!(
                        "[{}] {}; supersede it with the durable fact or archive it",
                        entry.id,
                        shape.label()
                    ),
                );
            }
            if let Some(workspace) = workspace {
                for cited in &entry.evidence {
                    if !workspace.join(&cited.path).is_file() {
                        finding(
                            number,
                            format!(
                                "[{}] cites {}, which is gone; re-check the fact and supersede \
                                 or archive it",
                                entry.id, cited.path
                            ),
                        );
                    }
                }
            }
            parsed.push((file.clone(), number, entry));
        }
    }
    // References need the whole tier first. Ids of the other tier are
    // out of reach here, so only this tier's prefix is checked.
    for (file, number, entry) in &parsed {
        let mut targets: Vec<(&str, &str)> = entry
            .links
            .iter()
            .map(|link| ("links to", link.to.as_str()))
            .chain(
                entry
                    .recheck
                    .iter()
                    .map(|id| ("is flagged by", id.as_str())),
            )
            .collect();
        if let Some(by) = entry.superseded_by.as_deref().filter(|by| !by.is_empty()) {
            targets.push(("is superseded by", by));
        }
        for (relation, target) in targets {
            if target.starts_with(tier.prefix()) && !seen.contains_key(target) {
                findings.push(LintFinding {
                    file: file.clone(),
                    line: *number,
                    message: format!(
                        "[{}] {relation} {target}, which no entry has; fix the id or drop the \
                         marker",
                        entry.id
                    ),
                });
            }
        }
    }
    findings.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    findings
}

/// Whether text carries real counters (`helpful=3 harmful=0`), the
/// mark of an entry wrapped inside another; a fact that merely
/// describes the grammar (`helpful=N`) does not.
fn has_counters(text: &str) -> bool {
    text.match_indices("helpful=").any(|(at, _)| {
        let rest = &text[at + "helpful=".len()..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && rest[digits..].trim_start().starts_with("harmful=")
    })
}

/// The entries a topic file's text holds, as (id, line): what a write
/// can report back so the model knows exactly what landed.
pub fn entries_in(text: &str, tier: Tier) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            parse_entry(line, tier, "").map(|entry| (entry.id, line.trim().to_string()))
        })
        .collect()
}

/// Adds to the global tier (the user's cross-project posture). Same
/// grammar, other root, own id sequence.
pub fn add_global(
    store: &MemoryStore,
    file: &str,
    text: &str,
    source: Option<String>,
) -> rusqlite::Result<()> {
    let file = sanitize_untrusted(file, 64);
    if !valid_topic_name(&file) {
        return Err(rusqlite::Error::InvalidParameterName("file".into()));
    }
    let text = sanitize_untrusted(text, 512);
    let id = store.next_id(Tier::Global);
    let date = store.today()?;
    let line = render_line(&MemoryEntry {
        id,
        file: file.clone(),
        text,
        helpful: 0,
        harmful: 0,
        source_session: source,
        added_at: Some(date),
        valid_until: None,
        superseded_by: None,
        links: Vec::new(),
        // Global entries span projects: no one workspace to cite.
        evidence: Vec::new(),
        recheck: Vec::new(),
    });
    append_line(store.global_root.join(&file), &line)
}

fn tier_of(id: &str) -> Tier {
    if id.starts_with('g') {
        Tier::Global
    } else {
        Tier::Project
    }
}

fn valid_topic_name(file: &str) -> bool {
    !file.is_empty()
        && file.ends_with(".md")
        && !file.contains('/')
        && !file.contains('\\')
        && file != "MEMORY.md"
}

fn topic_files(root: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("md")
                && path.file_name().and_then(|n| n.to_str()) != Some("MEMORY.md")
        })
        .collect();
    files.sort();
    files
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

/// Parses one entry line. Unparsable lines return None and are left
/// exactly where they are: prose, headings, and future formats survive
/// a round trip untouched.
fn parse_entry(line: &str, tier: Tier, file: &str) -> Option<MemoryEntry> {
    let rest = line.trim_start().strip_prefix("- [")?;
    let close = rest.find(']')?;
    let id = rest[..close].trim().to_string();
    if id.len() < 2
        || !id.starts_with(tier.prefix())
        || !id[1..].chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let after = rest[close + 1..].trim_start();
    // Counters: `helpful=N harmful=M` (order fixed, either may be 0).
    let counters = after.strip_prefix("helpful=")?;
    let helpful_end = counters.find(' ')?;
    let helpful: u32 = counters[..helpful_end].parse().ok()?;
    let rest_counters = counters[helpful_end..]
        .trim_start()
        .strip_prefix("harmful=")?;
    let harmful_end = rest_counters.find(' ')?;
    let harmful: u32 = rest_counters[..harmful_end].parse().ok()?;
    let body = rest_counters[harmful_end..].trim_start();

    // Trailing markers are peeled from the end: each trailing
    // `[...]` bracket is either a known marker (source/added,
    // valid until, archived) or part of the entry text, in which
    // case the peel stops and the bracket stays in the text. This
    // makes marker order free and keeps prose with brackets intact.
    let mut text = body.to_string();
    let mut source_session = None;
    let mut added_at = None;
    let mut valid_until = None;
    let mut superseded_by = None;
    let mut links = Vec::new();
    let mut evidence = Vec::new();
    let mut recheck = Vec::new();
    loop {
        let trimmed = text.trim_end();
        if !trimmed.ends_with(']') {
            break;
        }
        let Some(open) = trimmed.rfind('[') else {
            break;
        };
        let inner = &trimmed[open + 1..trimmed.len() - 1];
        if let Some(date) = inner.strip_prefix("valid until:") {
            valid_until = Some(date.trim().to_string());
        } else if inner.starts_with("superseded by:") {
            for part in inner.split(';') {
                let part = part.trim();
                if let Some(by) = part.strip_prefix("superseded by:") {
                    superseded_by = Some(by.trim().to_string());
                } else if let Some(date) = part.strip_prefix("valid until:") {
                    valid_until = Some(date.trim().to_string());
                }
            }
        } else if let Some(list) = inner.strip_prefix("links:")
            && let Some(parsed) = parse_links(list)
        {
            links = parsed;
        } else if let Some(list) = inner.strip_prefix("evidence:")
            && let Some(parsed) = parse_evidence(list)
        {
            evidence = parsed;
        } else if let Some(list) = inner.strip_prefix("recheck:")
            && let Some(parsed) = parse_ids(list)
        {
            recheck = parsed;
        } else if let Some(date) = inner.strip_prefix("archived:") {
            valid_until = Some(date.trim().to_string());
        } else if inner.starts_with("source:") || inner.starts_with("added:") {
            for part in inner.split(';') {
                let part = part.trim();
                // `[source: added: D]` is what the writer emits for an
                // entry with no session: the date, not a source.
                let part = match part.strip_prefix("source:").map(str::trim) {
                    Some(rest) if rest.starts_with("added:") => rest,
                    Some(source) => {
                        source_session = Some(source.to_string());
                        continue;
                    }
                    None => part,
                };
                if let Some(added) = part.strip_prefix("added:") {
                    added_at = Some(added.trim().to_string());
                }
            }
        } else {
            break;
        }
        text = trimmed[..open].trim_end().to_string();
    }
    if text.is_empty() {
        return None;
    }
    Some(MemoryEntry {
        id,
        file: file.to_string(),
        text,
        helpful,
        harmful,
        source_session,
        added_at,
        valid_until,
        superseded_by,
        links,
        evidence,
        recheck,
    })
}

/// A line of new model text as an entry: the markdown bullet and any
/// half-written grammar (a stray `[p3]`, `helpful=N harmful=M`) are
/// stripped, the trailing markers peel as they do for a real line, and
/// a bare `[evidence: a.rs, b.rs]` (paths without hashes) is accepted,
/// since the harness hashes anyway. Returns the entry and the cited
/// paths.
/// Lines of a file an anchor may appear on: a term used more often is
/// the file's vocabulary, not the entry's subject.
const ANCHOR_MAX_LINES: usize = 5;

/// The code terms a text names, in order, deduped: backticked spans
/// (a path or a call, which the shape test below would refuse), and
/// identifier-shaped words (`POOL_SIZE`, `reasoning_content`,
/// `memoryIndex`, `panel2`). Plain words don't count: measured on the
/// gertie tier, "before", "under" and "must" passed the shape test and
/// any rewrite touched them.
pub(crate) fn code_terms(text: &str) -> Vec<String> {
    let code_like = |word: &str| {
        let letters = word.chars().any(char::is_alphabetic);
        word.contains('_')
            || (letters && word.chars().any(|c| c.is_ascii_digit()))
            || word
                .chars()
                .zip(word.chars().skip(1))
                .any(|(a, b)| a.is_lowercase() && b.is_uppercase())
            || (word.chars().count() >= 3 && letters && !word.chars().any(char::is_lowercase))
    };
    let backticked = text.split('`').skip(1).step_by(2);
    let words = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| word.chars().count() >= 3 && code_like(word));
    let mut terms: Vec<String> = Vec::new();
    for term in backticked.chain(words).map(str::trim) {
        if term.is_empty() || terms.iter().any(|seen| seen == term) {
            continue;
        }
        terms.push(term.to_string());
    }
    terms
}

/// An entry's specific terms in a file (#157): the code it names
/// ([`code_terms`]) that `file` uses on 1 to [`ANCHOR_MAX_LINES`]
/// lines.
fn anchor_terms(text: &str, file: &str) -> Vec<String> {
    let lines: Vec<&str> = file.lines().collect();
    code_terms(text)
        .into_iter()
        .filter(|term| {
            (1..=ANCHOR_MAX_LINES).contains(
                &lines
                    .iter()
                    .filter(|line| line.contains(term.as_str()))
                    .count(),
            )
        })
        .collect()
}

/// The terms of `candidates` that `file` uses on 1 to
/// [`ANCHOR_MAX_LINES`] lines: [`anchor_terms`]' filter, applied to a
/// whole file at once. Recall matches every current entry against the
/// file one touch touched (#169), and testing each term against the
/// file's lines one entry at a time would be millions of searches on a
/// large store. The whole-file test first keeps a term the file never
/// mentions down to one memchr.
pub(crate) fn file_terms(file: &str, candidates: &BTreeSet<String>) -> BTreeSet<String> {
    let lines: Vec<&str> = file.lines().collect();
    candidates
        .iter()
        .filter(|term| {
            file.contains(term.as_str())
                && (1..=ANCHOR_MAX_LINES).contains(
                    &lines
                        .iter()
                        .filter(|line| line.contains(term.as_str()))
                        .take(ANCHOR_MAX_LINES + 1)
                        .count(),
                )
        })
        .cloned()
        .collect()
}

/// The subjects an entry is about (#169): the files it cites, and the
/// code terms its text names. Derived, never written: the entry's line
/// is the record and the sidecar's `memory_subjects` is the index of
/// it, rebuilt on every sync. An entry is about what it says, so the
/// terms come from the entry's own text rather than from a file it
/// cites: `read_cited` is a subject of an entry that names it even
/// when the entry cites a design note, and that is what lets recall on
/// touch reach the entry from the file that defines it.
pub(crate) fn subjects_of(entry: &MemoryEntry) -> Vec<String> {
    let mut subjects: Vec<String> = entry
        .evidence
        .iter()
        .map(|cited| cited.path.clone())
        .collect();
    for term in code_terms(&entry.text) {
        if !subjects.iter().any(|seen| seen == &term) {
            subjects.push(term);
        }
    }
    subjects
}

/// A markdown heading: one or more `#` and then a space or nothing.
/// `#124 the pace guard` is an issue reference, not a heading (#157):
/// the lint once called eight such entries headings.
pub(crate) fn is_heading(text: &str) -> bool {
    let rest = text.trim_start_matches('#');
    rest.len() < text.len() && (rest.is_empty() || rest.starts_with(' '))
}

fn loose_entry(line: &str, tier: Tier, file: &str) -> Result<(MemoryEntry, Vec<String>), String> {
    let mut text = line.trim();
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(bullet) {
            text = rest.trim_start();
            break;
        }
    }
    if let Some(rest) = text.strip_prefix('[')
        && let Some((id, after)) = rest.split_once(']')
        && id.len() >= 2
        && (id.starts_with('p') || id.starts_with('g'))
        && id[1..].chars().all(|c| c.is_ascii_digit())
    {
        text = after.trim_start();
    }
    if let Some(rest) = text.strip_prefix("helpful=")
        && let Some((_, after)) = rest.split_once(' ')
        && let Some(rest) = after.strip_prefix("harmful=")
        && let Some((_, after)) = rest.split_once(' ')
    {
        text = after.trim_start();
    }
    // Bare evidence (no hashes) would stay in the text; lift it out.
    let mut paths = Vec::new();
    let mut body = text.to_string();
    if let Some(open) = body.find("[evidence:")
        && let Some(close) = body[open..].find(']')
    {
        let inner = &body[open + "[evidence:".len()..open + close];
        if !inner.contains('@') {
            paths = inner
                .split(',')
                .map(|path| path.trim().to_string())
                .filter(|path| !path.is_empty())
                .collect();
            body = format!("{}{}", &body[..open], &body[open + close + 1..])
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    let candidate = format!("- [{}0] helpful=0 harmful=0 {body}", tier.prefix());
    let entry = parse_entry(&candidate, tier, file)
        .ok_or_else(|| format!("memory: nothing to remember in {line:?}"))?;
    paths.extend(entry.evidence.iter().map(|cited| cited.path.clone()));
    Ok((entry, paths))
}

/// `p12, g3` into ids; None (the bracket stays text) when any item is
/// not an entry id.
fn parse_ids(list: &str) -> Option<Vec<String>> {
    list.split(',')
        .map(|item| {
            let id = item.trim();
            let valid = id.len() >= 2
                && (id.starts_with('p') || id.starts_with('g'))
                && id[1..].chars().all(|c| c.is_ascii_digit());
            valid.then(|| id.to_string())
        })
        .collect()
}

/// An entry's source sessions: a merge joins them with ", ".
/// The text budget of one automatic write (#124), in tokens.
const AUTO_BUDGET: usize = 200;

/// One automatic write (#124), as the changelog keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoChange {
    pub id: i64,
    /// `add` or `link`.
    pub kind: String,
    pub entry_id: String,
    pub detail: String,
    pub applied_at: String,
    pub undone: bool,
}

/// A proposal waiting on the human (#124).
#[derive(Debug, Clone)]
pub struct PendingProposal {
    pub key: String,
    pub session_id: i64,
    pub proposer: String,
    pub flagged: bool,
    pub trigger: String,
    pub ops: Vec<Op>,
}

/// An op as JSON, for the changelog and the pending inbox: the shape
/// extraction returns, plus merge.
pub fn op_json(op: &Op) -> serde_json::Value {
    match op {
        Op::Add {
            file,
            text,
            source,
            evidence,
        } => serde_json::json!({
            "op": "add", "file": file, "text": text, "source": source, "evidence": evidence
        }),
        Op::Update { id, text } => serde_json::json!({"op": "update", "id": id, "text": text}),
        Op::Supersede { id, by } => serde_json::json!({"op": "supersede", "id": id, "by": by}),
        Op::Archive { id } => serde_json::json!({"op": "archive", "id": id}),
        Op::Merge { keep, drop, text } => {
            serde_json::json!({"op": "merge", "keep": keep, "drop": drop, "text": text})
        }
        Op::Link { from, to, relation } => {
            serde_json::json!({"op": "link", "from": from, "to": to, "relation": relation})
        }
    }
}

/// [`op_json`]'s inverse. None for anything it didn't write.
pub fn op_from_json(value: &serde_json::Value) -> Option<Op> {
    let field = |name: &str| value[name].as_str().map(str::to_string);
    Some(match value["op"].as_str()? {
        "add" => Op::Add {
            file: field("file")?,
            text: field("text")?,
            source: field("source"),
            evidence: value["evidence"]
                .as_array()
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        },
        "update" => Op::Update {
            id: field("id")?,
            text: field("text")?,
        },
        "supersede" => Op::Supersede {
            id: field("id")?,
            by: field("by"),
        },
        "archive" => Op::Archive { id: field("id")? },
        "merge" => Op::Merge {
            keep: field("keep")?,
            drop: field("drop")?,
            text: field("text")?,
        },
        "link" => Op::Link {
            from: field("from")?,
            to: field("to")?,
            relation: field("relation")?,
        },
        _ => return None,
    })
}

/// How an entry reached the model in a session (#127).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallSource {
    /// Listed in the frozen index the session started with.
    Index,
    /// Attached to a tool result when the work touched a cited file.
    Recall,
    /// A `search_memory` hit.
    Search,
    /// Read from its topic file (the memory tool's view, or read_file).
    Read,
}

impl RecallSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RecallSource::Index => "index",
            RecallSource::Recall => "recall",
            RecallSource::Search => "search",
            RecallSource::Read => "read",
        }
    }
}

/// A current entry nothing has used, with how many sessions had the
/// chance (#127).
#[derive(Debug, Clone)]
pub struct RetirementCandidate {
    pub entry: MemoryEntry,
    pub sessions: usize,
}

/// Acceptance of one kind of proposed op from one origin (#49, #127).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acceptance {
    pub op: String,
    pub origin: String,
    /// Approved or approved after an edit.
    pub accepted: usize,
    pub reviewed: usize,
}

/// A memory store's state from local data (#127).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    pub current: usize,
    /// Superseded by a named entry.
    pub replaced: usize,
    /// Archived, or superseded with no replacement named.
    pub retired: usize,
    pub evidence_changed: usize,
    /// Of those, the ones whose change missed them on every changed
    /// file (#157): the next quiet moment settles them.
    pub evidence_settles: usize,
    pub recheck: usize,
    /// Replaced within a week of being written: a fact that was wrong
    /// or fleeting when it was saved.
    pub replaced_within_week: usize,
    /// Current entries no session has used (recall, search, read).
    pub never_used: usize,
    /// Of the current entries, the ones with at least one subject in
    /// the sidecar (#169): the files and code terms they are about.
    pub with_subjects: usize,
    pub acceptance: Vec<Acceptance>,
}

/// The outcomes of auto-applied adds (#164), for the tier-1 trial:
/// how many landed unreviewed, how many a later session used, how
/// many were undone, and how many were replaced within a week.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoAddOutcomes {
    pub applied: usize,
    pub used: usize,
    pub undone: usize,
    pub replaced_within_week: usize,
}

/// Whole days from one `YYYY-MM-DD` date to another, None when either
/// doesn't parse.
fn days_between(from: &str, to: &str) -> Option<i64> {
    let day = |date: &str| -> Option<i64> {
        let mut parts = date.get(..10)?.split('-');
        let (year, month, day): (i64, i64, i64) = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        // Days from civil (Howard Hinnant), enough for a difference.
        let year = if month <= 2 { year - 1 } else { year };
        let era = year.div_euclid(400);
        let yoe = year - era * 400;
        let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        Some(era * 146_097 + doe)
    };
    Some(day(to)? - day(from)?)
}

/// The entry ids a memory listing carries, in order, each once: index
/// and topic-file lines (`- [p3] ...`) and search hits (`[p3] ...`).
pub fn listed_ids(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches("- ").trim_start();
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some((id, after)) = rest.split_once(']') else {
            continue;
        };
        let valid =
            !id.is_empty() && id.len() <= 16 && id.chars().all(|c| c.is_ascii_alphanumeric());
        if valid && after.starts_with(' ') && !ids.iter().any(|seen| seen == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// One hop of a correction walk, the reason a `[recheck: ...]` flag
/// exists: `corrected` was superseded (by `replaced_by`, when the
/// supersede named one), and `flagged` rested on it through
/// `relation` (`builds_on`, `solves`, or a shared source session).
/// The walk is only as good as its model-proposed edges; showing it
/// makes a wrong edge auditable instead of a mystery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorrectionStep {
    pub corrected: String,
    pub replaced_by: Option<String>,
    pub relation: String,
    pub flagged: String,
}

impl CorrectionStep {
    /// The walk in one sentence: `flagged because p12 was corrected
    /// (replaced by p31); p20 builds_on p12`.
    pub fn sentence(&self) -> String {
        let replaced = self
            .replaced_by
            .as_deref()
            .map(|by| format!(" (replaced by {by})"))
            .unwrap_or_default();
        format!(
            "flagged because {} was corrected{replaced}; {} {} {}",
            self.corrected, self.flagged, self.relation, self.corrected
        )
    }
}

/// Why `id` carries its recheck flags: one step per corrected entry
/// it names, reconstructed from the files the way `flag_dependents`
/// decided it (a `builds_on`/`solves` link first, a shared source
/// session otherwise). A corrected id no longer on disk still gets a
/// step, with the relation unknown, so the flag never goes
/// unexplained.
pub fn correction_walk(entries: &[MemoryEntry], id: &str) -> Vec<CorrectionStep> {
    let Some(entry) = entries.iter().find(|entry| entry.id == id) else {
        return Vec::new();
    };
    entry
        .recheck
        .iter()
        .map(|corrected_id| {
            let corrected = entries.iter().find(|other| &other.id == corrected_id);
            let relation = entry
                .links
                .iter()
                .find(|link| {
                    &link.to == corrected_id
                        && (link.relation == "builds_on" || link.relation == "solves")
                })
                .map(|link| link.relation.clone())
                .or_else(|| {
                    let theirs =
                        corrected.and_then(|c| numeric_session_id(c.source_session.as_deref()));
                    (theirs.is_some()
                        && numeric_session_id(entry.source_session.as_deref()) == theirs)
                        .then(|| "shares a source session with".to_string())
                })
                .unwrap_or_else(|| "rests on".to_string());
            CorrectionStep {
                corrected: corrected_id.clone(),
                replaced_by: corrected.and_then(|c| c.superseded_by.clone()),
                relation,
                flagged: entry.id.clone(),
            }
        })
        .collect()
}

/// `src/a.rs@3f2a1c9e0b12, b.rs@...` into evidence; None (the bracket
/// stays text) when any item is not `path@hex`.
fn parse_evidence(list: &str) -> Option<Vec<Evidence>> {
    list.split(", ")
        .map(|item| {
            let (path, hash) = item.trim().rsplit_once('@')?;
            if path.is_empty() || hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            Some(Evidence {
                path: path.to_string(),
                hash: hash.to_string(),
            })
        })
        .collect()
}

/// A cited path made workspace-relative and checked: relative or
/// absolute-inside, no escape (symlinks resolved), a regular file.
/// A path holding the list separator, or a bracket, could not round
/// trip through the line, so it is refused.
/// Largest cited file Gertie reads, to hash it or show it.
const CITED_CAP: u64 = 10 * 1024 * 1024;

/// A cited file's bytes, read only when its path resolves inside the
/// workspace to a regular file under [`CITED_CAP`]. A memory file is
/// plain text a cloned repo can ship, so its paths are untrusted: a
/// citation of `../../.ssh/id_rsa`, `/etc/passwd` or `/dev/zero` is
/// read as missing, never followed (2.2.0 audit).
pub fn read_cited(root: &Path, path: &str) -> Option<Vec<u8>> {
    let root = root.canonicalize().ok()?;
    let relative = resolve_evidence(&root, path)?;
    let file = root.join(relative);
    if std::fs::metadata(&file).ok()?.len() > CITED_CAP {
        return None;
    }
    std::fs::read(file).ok()
}

fn resolve_evidence(root: &Path, path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() || path.contains(", ") || path.contains(']') || path.contains('[') {
        return None;
    }
    let candidate = Path::new(path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let resolved = joined.canonicalize().ok()?;
    if !resolved.starts_with(root) || !resolved.is_file() {
        return None;
    }
    let relative = resolved.strip_prefix(root).ok()?;
    Some(
        relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// `builds_on p7, solves p9` into links; None (the bracket stays
/// text) when any item is not `relation id` with a known relation.
fn parse_links(list: &str) -> Option<Vec<Link>> {
    list.split(',')
        .map(|item| {
            let mut words = item.split_whitespace();
            let relation = words.next()?;
            let to = words.next()?;
            if words.next().is_some() || !RELATIONS.contains(&relation) {
                return None;
            }
            Some(Link {
                relation: relation.to_string(),
                to: to.to_string(),
            })
        })
        .collect()
}

/// Renders an entry back to its canonical line. Parse then render is
/// the identity function (the property the round-trip test holds us to).
fn render_line(entry: &MemoryEntry) -> String {
    let mut line = format!(
        "- [{}] helpful={} harmful={} {}",
        entry.id, entry.helpful, entry.harmful, entry.text
    );
    if !entry.links.is_empty() {
        let list = entry
            .links
            .iter()
            .map(|link| format!("{} {}", link.relation, link.to))
            .collect::<Vec<_>>()
            .join(", ");
        line.push_str(&format!(" [links: {list}]"));
    }
    if !entry.evidence.is_empty() {
        let list = entry
            .evidence
            .iter()
            .map(|cited| format!("{}@{}", cited.path, cited.hash))
            .collect::<Vec<_>>()
            .join(", ");
        line.push_str(&format!(" [evidence: {list}]"));
    }
    if !entry.recheck.is_empty() {
        line.push_str(&format!(" [recheck: {}]", entry.recheck.join(", ")));
    }
    if entry.source_session.is_some() || entry.added_at.is_some() {
        line.push_str(" [source: ");
        let mut first = true;
        if let Some(source) = &entry.source_session {
            line.push_str(source);
            first = false;
        }
        if let Some(added) = &entry.added_at {
            if !first {
                line.push_str("; ");
            }
            line.push_str(&format!("added: {added}"));
        }
        line.push(']');
    }
    match (&entry.superseded_by, &entry.valid_until) {
        (Some(by), Some(until)) => {
            line.push_str(&format!(" [superseded by: {by}; valid until: {until}]"))
        }
        (Some(by), None) => line.push_str(&format!(" [superseded by: {by}]")),
        (None, Some(until)) => line.push_str(&format!(" [valid until: {until}]")),
        (None, None) => {}
    }
    line
}

/// Appends one line to a file, creating the tier root and the file on
/// first use. A file that exists but ends without a newline gets one:
/// entries are line-delimited.
fn append_line(path: PathBuf, line: &str) -> rusqlite::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    use std::io::Write;
    let needs_newline = std::fs::read(&path)
        .map(|bytes| !bytes.is_empty() && bytes.last() != Some(&b'\n'))
        .unwrap_or(false);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(io_error)?;
    if needs_newline {
        file.write_all(b"\n").map_err(io_error)?;
    }
    file.write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(io_error)
}

/// Rewrites the one line an id owns. The closure decides the new text;
/// every other line is untouchable. The file is rewritten whole (it is
/// small, hundreds of lines at most) but only the matched line may
/// change bytes.
fn rewrite_line<F>(path: PathBuf, id: &str, edit: F) -> rusqlite::Result<()>
where
    F: FnOnce(&str) -> std::io::Result<String>,
{
    let text = std::fs::read_to_string(&path).map_err(io_error)?;
    let needle = format!("- [{id}]");
    let mut edit = Some(edit);
    let mut changed = false;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        // Match leading-indented bullets too: `sync` indexes `line.trim()`,
        // so an indented `- [pN]` entry must be editable by its id as well.
        let indent_len = trimmed.len() - trimmed.trim_start().len();
        let (indent, body) = trimmed.split_at(indent_len);
        if body.starts_with(&needle) && !changed {
            let new_line = (edit.take().unwrap())(body).map_err(io_error)?;
            out.push_str(indent);
            out.push_str(&new_line);
            out.push('\n');
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    if !changed {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    std::fs::write(&path, out).map_err(io_error)
}

/// Projects whose dream is running in this process.
static DREAMING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// When each project last settled its evidence flags in this process.
static SETTLED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(Default::default);

/// When each project last dreamed in this process.
static DREAMED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(Default::default);

/// A running dream's hold on its project; dropping it (the dream
/// finished, or a new turn cancelled it) frees the project.
pub struct DreamClaim {
    key: String,
}

impl Drop for DreamClaim {
    fn drop(&mut self) {
        if let Ok(mut running) = DREAMING.lock() {
            running.remove(&self.key);
        }
    }
}

/// Takes the entry `id`'s line out of `path` (#124: undoing an
/// automatic add).
fn remove_line(path: PathBuf, id: &str) -> rusqlite::Result<()> {
    let text = std::fs::read_to_string(&path).map_err(io_error)?;
    let needle = format!("- [{id}]");
    let mut removed = false;
    let out: String = text
        .split_inclusive('\n')
        .filter(|line| {
            let hit = !removed && line.trim_end_matches('\n').starts_with(&needle);
            removed |= hit;
            !hit
        })
        .collect();
    if !removed {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    std::fs::write(&path, out).map_err(io_error)
}

fn io_error(error: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(1), Some(error.to_string()))
}

fn describe(op: &Op) -> String {
    match op {
        Op::Add { file, text, .. } => format!("add {file}: {}", first_words(text)),
        Op::Update { id, text } => format!("update {id}: {}", first_words(text)),
        Op::Supersede { id, by: Some(by) } => format!("supersede {id} by {by}"),
        Op::Supersede { id, by: None } => format!("supersede {id}"),
        Op::Archive { id } => format!("archive {id}"),
        Op::Merge { keep, drop, .. } => format!("merge {keep} into {drop}"),
        Op::Link { from, to, relation } => format!("link {from} {relation} {to}"),
    }
}

fn first_words(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().take(5).collect();
    if words.len() == 5 {
        words.push("…");
    }
    words.join(" ")
}

/// The sidecar schema, created by `SessionStore::open`. No triggers:
/// the sync pass maintains `memories_fts` directly, memory writes are
/// batch rewrites, not per-message appends.
pub(crate) fn migrate(connection: &Connection) -> rusqlite::Result<()> {
    // Rows keyed by tier root (#89): before, every workspace's rows
    // shared one table keyed by id alone, so a sync in one project
    // deleted another's and a search could return them. The sidecar is
    // a cache of the files: an old table is dropped and the next sync
    // rebuilds it.
    let old_layout = connection
        .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'id'")?
        .exists([])?
        && !connection
            .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'root'")?
            .exists([])?;
    if old_layout {
        connection.execute_batch(
            "DROP TABLE memories;
             DROP TABLE IF EXISTS memories_fts;
             DELETE FROM memory_files;",
        )?;
    }
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS memories (
             root TEXT NOT NULL,
             id TEXT NOT NULL,
             tier TEXT NOT NULL,
             file TEXT NOT NULL,
             content TEXT NOT NULL,
             helpful INTEGER NOT NULL DEFAULT 0,
             harmful INTEGER NOT NULL DEFAULT 0,
             source_session TEXT,
             added_at TEXT,
             valid_until TEXT,
             retrieved_at TEXT,
             superseded_by TEXT,
             PRIMARY KEY (root, id)
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts
             USING fts5(content, id UNINDEXED, tier UNINDEXED, root UNINDEXED);
         CREATE TABLE IF NOT EXISTS memory_files (
             path TEXT PRIMARY KEY,
             hash TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS memory_links (
             from_id TEXT NOT NULL,
             to_id TEXT NOT NULL,
             relation TEXT NOT NULL,
             PRIMARY KEY (from_id, to_id, relation)
         );
         -- What each entry is about (#169): its cited files and the
         -- code terms its text names. Derived and rebuilt whole on
         -- sync, the way memory_links is.
         CREATE TABLE IF NOT EXISTS memory_subjects (
             root TEXT NOT NULL,
             subject TEXT NOT NULL,
             entry_id TEXT NOT NULL,
             PRIMARY KEY (root, subject, entry_id)
         );
         -- One-time data moves, by name.
         CREATE TABLE IF NOT EXISTS memory_migrations (
             name TEXT PRIMARY KEY
         );
         -- Extraction's once-per-digest gate: a session whose digest
         -- hash is here has already had its proposal taken.
         CREATE TABLE IF NOT EXISTS memory_extracted (
             digest_hash TEXT PRIMARY KEY,
             session_id INTEGER,
             extracted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );
         -- Review verdicts (#49): every op a card offered, who proposed
         -- it and what the human said, so a model's proposals can be
         -- judged over time.
         CREATE TABLE IF NOT EXISTS memory_reviews (
             id INTEGER PRIMARY KEY,
             proposer TEXT NOT NULL,
             op TEXT NOT NULL,
             origin TEXT NOT NULL,
             verdict TEXT NOT NULL,
             reviewed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );",
    )?;
    // Columns added after a table first shipped: CREATE TABLE IF NOT
    // EXISTS leaves an existing table as it was.
    for table in ["memory_files", "memory_links", "memory_subjects"] {
        let has_root = connection
            .prepare(&format!(
                "SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'root'"
            ))?
            .exists([])?;
        if !has_root {
            connection.execute(&format!("ALTER TABLE {table} ADD COLUMN root TEXT"), [])?;
        }
    }
    // The review record's trigger and an add's text (#124): which path
    // proposed it, and what a rejection said no to.
    for (column, kind) in [
        ("trigger", "TEXT NOT NULL DEFAULT 'settle'"),
        ("text", "TEXT"),
    ] {
        let has = connection
            .prepare(&format!(
                "SELECT 1 FROM pragma_table_info('memory_reviews') WHERE name = '{column}'"
            ))?
            .exists([])?;
        if !has {
            connection.execute(
                &format!("ALTER TABLE memory_reviews ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    // Automatic writes (#124), each undoable, and proposals waiting on
    // a human, kept across restarts so a closed window doesn't drop
    // them.
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_autoapplied (
             id INTEGER PRIMARY KEY,
             session_id INTEGER,
             root TEXT NOT NULL,
             kind TEXT NOT NULL,
             entry_id TEXT NOT NULL,
             detail TEXT NOT NULL,
             op TEXT NOT NULL,
             applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
             undone_at TEXT
         );
         CREATE TABLE IF NOT EXISTS memory_pending (
             key TEXT PRIMARY KEY,
             session_id INTEGER NOT NULL,
             root TEXT NOT NULL,
             proposer TEXT NOT NULL,
             flagged INTEGER NOT NULL,
             trigger TEXT NOT NULL,
             ops TEXT NOT NULL,
             created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
             surfaced INTEGER NOT NULL DEFAULT 0
         );",
    )?;
    let has_superseded_by = connection
        .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'superseded_by'")?
        .exists([])?;
    if !has_superseded_by {
        connection.execute("ALTER TABLE memories ADD COLUMN superseded_by TEXT", [])?;
        // Rows synced before the column existed must be re-parsed for
        // it: forgetting the file hashes makes the next sync do that.
        connection.execute("DELETE FROM memory_files", [])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2.2.0 audit: one dream per project at a time, and a stamp the
    /// disk refused still holds for this process.
    #[test]
    fn a_project_dreams_once_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, _store) = store_with_roots(&tmp);
        let first = memory.claim_dream().expect("free");
        assert!(memory.claim_dream().is_none(), "already dreaming");
        drop(first);
        assert!(memory.claim_dream().is_some(), "freed when dropped");
        assert!(memory.dream_due(7));
        memory.stamp_dream();
        std::fs::remove_file(memory.dream_stamp()).unwrap();
        assert!(!memory.dream_due(7), "the process remembers");
    }

    /// 2.2.0 audit: a memory file is untrusted, so its citations are
    /// read only inside the workspace and only as regular files.
    #[test]
    fn a_citation_outside_the_workspace_reads_as_missing() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "key").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("link")).unwrap();
        assert_eq!(
            read_cited(root, "src/a.rs").as_deref(),
            Some(&b"fn a() {}"[..])
        );
        let secret = outside.path().join("secret");
        for hostile in [
            secret.to_str().unwrap(),
            "../../../../../../etc/passwd",
            "link",
            "/dev/zero",
            "src",
        ] {
            assert_eq!(read_cited(root, hostile), None, "{hostile}");
        }
    }

    fn store_with_roots(tmp: &tempfile::TempDir) -> (MemoryStore, Arc<crate::SessionStore>) {
        let store = Arc::new(crate::SessionStore::open(std::path::Path::new(":memory:")).unwrap());
        (
            MemoryStore::open(
                tmp.path().join("project-memory"),
                tmp.path().join("global-memory"),
                store.clone(),
            ),
            store,
        )
    }

    /// A store whose project tier holds `lines` in gotchas.md.
    fn store_holding(
        tmp: &tempfile::TempDir,
        lines: &str,
    ) -> (MemoryStore, Arc<crate::SessionStore>) {
        let (memory, sessions) = store_with_roots(tmp);
        std::fs::create_dir_all(tmp.path().join("project-memory")).unwrap();
        std::fs::write(tmp.path().join("project-memory/gotchas.md"), lines).unwrap();
        (memory, sessions)
    }

    const HEALTH_LINES: &str = "\
        - [p1] helpful=0 harmful=0 builds run through build.sh [source: added: 2026-11-01] [evidence: scripts/build.sh@0123456789ab]\n\
        - [p2] helpful=0 harmful=0 tests need the dev container [source: added: 2026-11-01]\n\
        - [p3] helpful=0 harmful=0 the old port is 8080 [source: added: 2026-11-01] [superseded by: p4; valid until: 2026-11-03]\n\
        - [p4] helpful=0 harmful=0 the port is 9090 [source: added: 2026-11-03]\n\
        - [p5] helpful=0 harmful=0 a retired fact [source: added: 2026-11-01] [archived: 2026-11-20]\n";

    /// #127: each source is recorded once per session, the index alone
    /// doesn't count as use, and reach names the sessions by title.
    #[test]
    fn the_recall_log_counts_use_not_mere_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, sessions) = store_holding(&tmp, HEALTH_LINES);
        let one = sessions.create_session("Fix the build").unwrap();
        let two = sessions.create_session("Release 2.1").unwrap();
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        memory
            .record_recalls(one.0 as i64, RecallSource::Index, &ids(&["p1", "p2", "p4"]))
            .unwrap();
        memory
            .record_recalls(one.0 as i64, RecallSource::Recall, &ids(&["p1"]))
            .unwrap();
        memory
            .record_recalls(one.0 as i64, RecallSource::Recall, &ids(&["p1"]))
            .unwrap();
        memory
            .record_recalls(two.0 as i64, RecallSource::Search, &ids(&["p1", "x9"]))
            .unwrap();

        let used = memory.use_counts().unwrap();
        assert_eq!(used.get("p1"), Some(&2));
        assert_eq!(used.get("p2"), None, "listed in the index is not used");
        assert_eq!(
            memory.recalled_in("p1").unwrap(),
            vec![
                (one.0 as i64, "Fix the build".to_string()),
                (two.0 as i64, "Release 2.1".to_string())
            ]
        );
        let reach = memory.reach_line("p1").unwrap();
        assert!(
            reach.starts_with("p1 was used in 2 earlier sessions"),
            "{reach}"
        );
        assert!(reach.contains("\"Release 2.1\""), "{reach}");
        assert_eq!(memory.reach_line("p2"), None);

        // Deleting a session takes its rows with it.
        sessions.delete_session(two).unwrap();
        assert_eq!(memory.use_counts().unwrap().get("p1"), Some(&1));
    }

    /// #157: a change to a cited file settles the flag on an entry it
    /// missed and leaves it on the entry whose subject it changed. No
    /// recorded version in git, or no specific term, keeps the flag.
    #[test]
    fn evidence_settles_only_where_the_change_missed_the_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(args)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        let before = "pub const POOL_SIZE: usize = 8;\n\
                      pub const RETRY_BUDGET: u32 = 3;\n\
                      fn main() {}\n";
        std::fs::write(tmp.path().join("pool.rs"), before).unwrap();
        git(&["hash-object", "-w", "pool.rs"]);
        let hash = blob_hash(before.as_bytes());
        let (memory, _sessions) = store_holding(
            &tmp,
            &format!(
                "- [p1] helpful=0 harmful=0 POOL_SIZE must stay 8 for the CI runners [evidence: pool.rs@{hash}] [source: added: 2026-11-01]\n\
                 - [p2] helpful=0 harmful=0 RETRY_BUDGET is 3 so a flaky test fails fast [evidence: pool.rs@{hash}] [source: added: 2026-11-01]\n\
                 - [p3] helpful=0 harmful=0 keep it simple [evidence: pool.rs@{hash}] [source: added: 2026-11-01]\n"
            ),
        );
        memory.sync().unwrap();
        std::fs::write(
            tmp.path().join("pool.rs"),
            before.replace("RETRY_BUDGET: u32 = 3", "RETRY_BUDGET: u32 = 5"),
        )
        .unwrap();
        let entry = |id: &str| {
            memory
                .scan()
                .into_iter()
                .find(|entry| entry.id == id)
                .unwrap()
        };
        assert!(memory.change_misses(&entry("p1"), "pool.rs"));
        assert!(
            !memory.change_misses(&entry("p2"), "pool.rs"),
            "its subject changed"
        );
        assert!(
            !memory.change_misses(&entry("p3"), "pool.rs"),
            "no specific term"
        );
        assert_eq!(memory.health().unwrap().evidence_settles, 1);

        assert_eq!(memory.settle_evidence(), vec!["p1".to_string()]);
        assert!(memory.changed_evidence(&entry("p1")).is_empty());
        assert_eq!(
            memory.changed_evidence(&entry("p2")),
            vec!["pool.rs".to_string()]
        );
        assert_eq!(
            memory.changed_evidence(&entry("p3")),
            vec!["pool.rs".to_string()]
        );

        // A recorded version git never saw can't be told apart: it stays.
        std::fs::write(
            tmp.path().join("pool.rs"),
            "pub const POOL_SIZE: usize = 8;\n",
        )
        .unwrap();
        let unseen = entry("p1");
        std::fs::write(tmp.path().join("pool.rs"), "fn other() {}\n").unwrap();
        assert!(!memory.change_misses(&unseen, "pool.rs"));
    }

    /// #157: anchors are the code an entry names, never its plain words.
    #[test]
    fn anchors_are_code_the_entry_names() {
        let file = "const POOL_SIZE: usize = 8;\n// before the build, under load\n\
                    fn reasoning_content() {}\nlet memoryIndex = panel2;\n";
        let anchors = anchor_terms(
            "before a build under load, POOL_SIZE and `reasoning_content` and memoryIndex \
             and panel2 must hold",
            file,
        );
        assert_eq!(
            anchors,
            vec!["reasoning_content", "POOL_SIZE", "memoryIndex", "panel2"]
        );
    }

    /// #157: a heading is `#`s and a space; an issue reference is not.
    #[test]
    fn a_heading_needs_a_space_after_its_hashes() {
        for heading in ["# Decisions", "## Pace", "#", "###"] {
            assert!(is_heading(heading), "{heading:?}");
        }
        for text in [
            "#124 the pace guard",
            "#[test] attributes",
            "plain text",
            "",
        ] {
            assert!(!is_heading(text), "{text:?}");
        }
    }

    /// #157: a written heading, bulleted or not, is never minted as an
    /// entry; a line that opens with an issue reference is.
    #[test]
    fn an_edit_keeps_headings_and_mints_issue_references() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, _sessions) = store_holding(&tmp, "");
        let out = memory
            .normalize_edit(
                Tier::Project,
                "decisions.md",
                "",
                "# Decisions\n- ## Pace\n#124 the pace guard doubles the gap\n",
            )
            .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "# Decisions");
        assert_eq!(lines[1], "- ## Pace");
        assert!(
            lines[2].starts_with("- [p") && lines[2].contains("#124 the pace guard"),
            "{out}"
        );
    }

    /// #127: an unused entry becomes a candidate once enough later
    /// sessions touched its cited file, or, citing none, ran with this
    /// memory in front of the model. A used entry never does.
    #[test]
    fn retirement_candidates_need_chances_not_just_silence() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, sessions) = store_holding(&tmp, HEALTH_LINES);
        for n in 0..3 {
            let session = sessions.create_session(&format!("s{n}")).unwrap();
            sessions.set_session_workspace(session, &memory.workspace_root().unwrap());
            sessions
                .append_tool_result(
                    session,
                    None,
                    &format!("c{n}"),
                    "read_file",
                    "{\"path\":\"scripts/build.sh\"}",
                    "#!/bin/sh",
                )
                .unwrap();
            memory
                .record_recalls(session.0 as i64, RecallSource::Index, &["p4".to_string()])
                .unwrap();
        }
        let ids = |candidates: Vec<RetirementCandidate>| {
            candidates
                .into_iter()
                .map(|candidate| (candidate.entry.id, candidate.sessions))
                .collect::<Vec<_>>()
        };
        // p1 (cites build.sh) and p2 (cites nothing) had three chances
        // each; p4 too, being in the index. Retired entries never count.
        assert_eq!(
            ids(memory.retirement_candidates(3).unwrap()),
            vec![
                ("p1".to_string(), 3),
                ("p2".to_string(), 3),
                ("p4".to_string(), 3)
            ]
        );
        assert!(memory.retirement_candidates(4).unwrap().is_empty());

        let used = sessions.create_session("used it").unwrap();
        memory
            .record_recalls(used.0 as i64, RecallSource::Read, &["p1".to_string()])
            .unwrap();
        assert!(
            !ids(memory.retirement_candidates(3).unwrap())
                .iter()
                .any(|(id, _)| id == "p1")
        );
    }

    /// #127: the health summary counts states, fast corrections, unused
    /// entries and acceptance per op and origin.
    #[test]
    fn health_reads_the_store_and_the_review_record() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, sessions) = store_holding(&tmp, HEALTH_LINES);
        let session = sessions.create_session("s").unwrap();
        memory
            .record_recalls(session.0 as i64, RecallSource::Recall, &["p1".to_string()])
            .unwrap();
        let add = Op::Add {
            file: "gotchas.md".into(),
            text: "x".into(),
            source: None,
            evidence: Vec::new(),
        };
        memory
            .record_review(
                "gertie",
                std::slice::from_ref(&add),
                false,
                Verdict::Approved,
            )
            .unwrap();
        memory
            .record_review("gertie", &[add], false, Verdict::Rejected)
            .unwrap();

        let health = memory.health().unwrap();
        assert_eq!((health.current, health.replaced, health.retired), (3, 1, 1));
        assert_eq!(health.replaced_within_week, 1, "p3 lasted two days");
        assert_eq!(health.never_used, 2, "p2 and p4");
        assert_eq!(health.acceptance.len(), 1);
        assert_eq!(
            (health.acceptance[0].accepted, health.acceptance[0].reviewed),
            (1, 2)
        );
    }

    /// #124: an automatic add and link land in the changelog, and undo
    /// takes each back out; an entry something now links to stays.
    #[test]
    fn automatic_writes_are_logged_and_undone() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, _sessions) = store_holding(&tmp, HEALTH_LINES);
        let changes = memory
            .apply_automatically(
                Some(3),
                &[
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "release notes live in docs/releases".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Link {
                        from: "p2".into(),
                        to: "p1".into(),
                        relation: "builds_on".into(),
                    },
                    Op::Archive { id: "p4".into() },
                ],
            )
            .unwrap();
        assert_eq!(changes.len(), 2, "archive is never automatic: {changes:?}");
        assert_eq!(changes[0].entry_id, "p6");
        assert_eq!(memory.auto_changes(10).unwrap().len(), 2);

        assert_eq!(
            memory.undo_auto(changes[1].id).unwrap(),
            "unlinked p2 from p1"
        );
        let p2 = memory
            .scan()
            .into_iter()
            .find(|entry| entry.id == "p2")
            .unwrap();
        assert!(p2.links.is_empty());

        // Something links to the new entry: undo refuses.
        memory
            .apply(
                &[Op::Link {
                    from: "p1".into(),
                    to: "p6".into(),
                    relation: "relates_to".into(),
                }],
                100,
            )
            .unwrap();
        assert!(
            memory
                .undo_auto(changes[0].id)
                .unwrap_err()
                .contains("p1 links to p6")
        );
        // Without the link it goes.
        let p1 = memory
            .scan()
            .into_iter()
            .find(|entry| entry.id == "p1")
            .unwrap();
        rewrite_line(tmp.path().join("project-memory/gotchas.md"), "p1", |_| {
            Ok(render_line(&MemoryEntry {
                links: Vec::new(),
                ..p1
            }))
        })
        .unwrap();
        memory.sync().unwrap();
        assert_eq!(memory.undo_auto(changes[0].id).unwrap(), "removed p6");
        assert!(!memory.scan().iter().any(|entry| entry.id == "p6"));
        assert!(
            memory
                .auto_changes(10)
                .unwrap()
                .iter()
                .all(|change| change.undone)
        );
        assert!(
            memory
                .undo_auto(changes[0].id)
                .unwrap()
                .contains("already undone")
        );
    }

    /// #164: the trial's numbers count a later session's use, an undo,
    /// and a replacement inside the week, and a listing in the frozen
    /// index never counts as use.
    #[test]
    fn auto_add_outcomes_read_use_undo_and_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, sessions) = store_holding(&tmp, HEALTH_LINES);
        let writer = sessions.create_session("Write the release notes").unwrap();
        let reader = sessions.create_session("Cut the release").unwrap();

        // Three adds land unreviewed: one gets used, one is superseded
        // the same day, one is undone.
        let changes = memory
            .apply_automatically(
                Some(writer.0 as i64),
                &[
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "the release notes live in docs/releases".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "the port is 8080".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "the flake is the teardown".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                ],
            )
            .unwrap();
        assert_eq!(changes.len(), 3);
        let used_add = changes[0].entry_id.clone();
        let replaced_add = changes[1].entry_id.clone();

        let outcomes = memory.auto_add_outcomes().unwrap();
        assert_eq!(
            outcomes,
            AutoAddOutcomes {
                applied: 3,
                used: 0,
                undone: 0,
                replaced_within_week: 0,
            },
            "nothing has happened to them yet"
        );

        // The frozen index alone is not use; a later session searching
        // for the entry is. The session that wrote it echoing the fact
        // back is not: the trial asks whether a later session needed it.
        memory
            .record_recalls(
                reader.0 as i64,
                RecallSource::Index,
                std::slice::from_ref(&used_add),
            )
            .unwrap();
        assert_eq!(memory.auto_add_outcomes().unwrap().used, 0, "index only");
        memory
            .record_recalls(
                writer.0 as i64,
                RecallSource::Read,
                std::slice::from_ref(&used_add),
            )
            .unwrap();
        assert_eq!(
            memory.auto_add_outcomes().unwrap().used,
            0,
            "the writing session is not a later session"
        );
        memory
            .record_recalls(
                reader.0 as i64,
                RecallSource::Search,
                std::slice::from_ref(&used_add),
            )
            .unwrap();
        assert_eq!(
            memory.auto_add_outcomes().unwrap().used,
            1,
            "one entry used, however many sessions and sources say so"
        );

        // Superseded the same day: a replacement within the week.
        memory
            .apply(
                &[Op::Supersede {
                    id: replaced_add.clone(),
                    by: Some(used_add.clone()),
                }],
                100,
            )
            .unwrap();
        assert_eq!(memory.auto_add_outcomes().unwrap().replaced_within_week, 1);

        assert_eq!(
            memory.undo_auto(changes[2].id).unwrap(),
            format!("removed {}", changes[2].entry_id)
        );
        let outcomes = memory.auto_add_outcomes().unwrap();
        assert_eq!(
            outcomes,
            AutoAddOutcomes {
                applied: 3,
                used: 1,
                undone: 1,
                replaced_within_week: 1,
            },
            "undo keeps the row, marked; the superseded entry stays history"
        );
    }

    #[test]
    fn rewrite_line_matches_indented_bullets_and_preserves_indent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("gotchas.md");
        std::fs::write(
            &path,
            "  - [p1] helpful=0 harmful=0 indented\n- [p2] helpful=0 harmful=0 plain\n",
        )
        .unwrap();
        rewrite_line(path.clone(), "p1", |line| {
            Ok(render_line(&MemoryEntry {
                helpful: 3,
                ..parse_entry(line, Tier::Project, "gotchas.md").unwrap()
            }))
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.starts_with("  - [p1] helpful=3 harmful=0 indented\n"),
            "{after}"
        );
        assert!(after.contains("- [p2] helpful=0 harmful=0 plain"));
    }

    /// #124: a waiting proposal survives a restart, surfaces once from
    /// another session, and rejected adds are remembered by text.
    #[test]
    fn pending_proposals_and_rejections_persist() {
        let tmp = tempfile::tempdir().unwrap();
        let (memory, _sessions) = store_holding(&tmp, HEALTH_LINES);
        let ops = vec![
            Op::Add {
                file: "gotchas.md".into(),
                text: "the `dev` container has  rust 1.92".into(),
                source: None,
                evidence: vec!["Cargo.toml".into()],
            },
            Op::Merge {
                keep: "p1".into(),
                drop: "p2".into(),
                text: "both".into(),
            },
        ];
        memory
            .save_pending(&PendingProposal {
                key: "k1".into(),
                session_id: 7,
                proposer: "ppq/glm".into(),
                flagged: false,
                trigger: "turn".into(),
                ops: ops.clone(),
            })
            .unwrap();
        assert!(
            memory.stale_pending(0, Some(7)).unwrap().is_empty(),
            "same session"
        );
        assert!(
            memory.stale_pending(1, Some(8)).unwrap().is_empty(),
            "not old enough"
        );
        let stale = memory.stale_pending(0, Some(8)).unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(
            stale[0].ops.iter().map(op_json).collect::<Vec<_>>(),
            ops.iter().map(op_json).collect::<Vec<_>>()
        );
        memory.mark_surfaced(&["k1".to_string()]).unwrap();
        assert!(
            memory.stale_pending(0, Some(8)).unwrap().is_empty(),
            "surfaced once"
        );
        memory.drop_pending("k1").unwrap();

        memory
            .record_review_from("ppq/glm", &ops[..1], false, Verdict::Rejected, "turn")
            .unwrap();
        let rejected = memory.rejected_adds(30).unwrap();
        assert!(
            rejected.contains("the dev container has rust 1.92"),
            "{rejected:?}"
        );
    }

    #[test]
    fn listed_ids_read_index_lines_and_search_hits_once_each() {
        let text = "- [p3] helpful=0 harmful=0 a fact\n[g2] gotchas.md: another\n\
                    - [p3] again\n[not an id] x\n[p4]no space\nplain text";
        assert_eq!(listed_ids(text), vec!["p3".to_string(), "g2".to_string()]);
    }

    #[test]
    fn promotion_inputs_counts_trials_and_bad_outcomes_honestly() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        let root = store.root(Tier::Project).to_string_lossy().into_owned();
        let dir = store.root(Tier::Project);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("gotchas.md"),
            "- [p103] helpful=0 harmful=0 old [source: 1; added: 2026-12-30] [superseded by: p201; valid until: 2027-01-02]\n             - [p104] helpful=0 harmful=0 old [source: 1; added: 2026-12-30] [superseded by: p202; valid until: 2027-01-29]\n             - [p201] helpful=0 harmful=0 new one [source: 1; added: 2027-01-02]\n             - [p202] helpful=0 harmful=0 new two [source: 1; added: 2027-01-29]\n",
        )
        .unwrap();

        store
            .store
            .with_connection(|c| {
                for (origin, verdict, trigger, reviewed_at) in [
                    ("extracted", "approved", "turn", "2026-12-30T10:00:00.000Z"),
                    ("extracted", "approved", "turn", "2026-12-30T10:01:00.000Z"),
                    ("extracted", "approved", "settle", "2026-12-30T10:02:00.000Z"),
                    ("extracted", "edited", "turn", "2026-12-30T10:03:00.000Z"),
                    ("extracted", "rejected", "turn", "2026-12-30T10:04:00.000Z"),
                    // Excluded: auto trigger, web origin, op != add, older than 90 days:
                    ("extracted", "rejected", "auto", "2026-12-30T10:05:00.000Z"),
                    ("web", "rejected", "turn", "2026-12-30T10:06:00.000Z"),
                    ("extracted", "rejected", "turn", "2026-08-01T10:06:00.000Z"),
                ] {
                    c.execute(
                        "INSERT INTO memory_reviews (proposer, op, origin, verdict, trigger, reviewed_at) \
                         VALUES ('test', 'add', ?1, ?2, ?3, ?4)",
                        rusqlite::params![origin, verdict, trigger, reviewed_at],
                    )?;
                }
                c.execute(
                    "INSERT INTO memory_reviews (proposer, op, origin, verdict, trigger, reviewed_at) \
                     VALUES ('test', 'archive', 'extracted', 'rejected', 'turn', '2026-12-30T10:07:00.000Z')",
                    [],
                )?;

                for (kind, eid, applied_at, undone_at) in [
                    ("add", "p101", "2026-12-30T09:00:00.000Z", None),
                    ("add", "p102", "2026-12-30T09:00:00.000Z", Some("2026-12-30T10:00:00.000Z")),
                    ("add", "p103", "2026-12-30T09:00:00.000Z", None),
                    ("add", "p104", "2026-12-30T09:00:00.000Z", None),
                    ("add", "p105", "2026-09-01T09:00:00.000Z", None), // older than 90 days
                    ("add", "p106", "2026-12-30T09:00:00.000Z", None), // other root (global)
                    ("supersede", "p103", "2027-01-02T09:00:00.000Z", None),
                ] {
                    let r = if eid == "p106" { "global-root" } else { root.as_str() };
                    c.execute(
                        "INSERT INTO memory_autoapplied (session_id, root, kind, entry_id, applied_at, undone_at, detail, op) \
                         VALUES (1, ?1, ?2, ?3, ?4, ?5, '', '{}')",
                        rusqlite::params![r, kind, eid, applied_at, undone_at],
                    )?;
                }
                // Duplicate row for p103 must not double-count it:
                c.execute(
                    "INSERT INTO memory_autoapplied (session_id, root, kind, entry_id, applied_at, detail, op) \
                     VALUES (1, ?1, 'add', 'p103', '2026-12-31T09:00:00.000Z', '', '{}')",
                    rusqlite::params![root],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .unwrap();

        // p101 clean, p102 undone, p103 superseded in 3 days (bad), p104 superseded in 30 days (good).
        let got = store.promotion_inputs_at("2027-01-15").unwrap();
        assert_eq!(
            got,
            (5, 3, 4, 2),
            "expected 5 reviewed, 3 approved, 4 distinct applied, 2 bad"
        );
        assert_eq!(
            store.promotion_inputs_at("2027-04-01").unwrap().0,
            0,
            "window is relative to now"
        );
    }

    #[test]
    fn days_between_counts_calendar_days() {
        assert_eq!(days_between("2026-11-01", "2026-11-03"), Some(2));
        assert_eq!(days_between("2026-02-27", "2026-03-01"), Some(2));
        assert_eq!(days_between("2025-12-31", "2026-01-01"), Some(1));
        assert_eq!(days_between("soon", "2026-01-01"), None);
    }

    #[test]
    fn the_correction_walk_names_the_edge_behind_a_flag() {
        let entry = |id: &str, source: &str| MemoryEntry {
            id: id.into(),
            file: "notes.md".into(),
            text: format!("entry {id}"),
            helpful: 0,
            harmful: 0,
            source_session: Some(source.into()),
            added_at: None,
            valid_until: None,
            superseded_by: None,
            links: Vec::new(),
            evidence: Vec::new(),
            recheck: Vec::new(),
        };
        let corrected = MemoryEntry {
            superseded_by: Some("p31".into()),
            valid_until: Some("2026-11-26".into()),
            ..entry("p12", "4")
        };
        let linked = MemoryEntry {
            links: vec![Link {
                relation: "builds_on".into(),
                to: "p12".into(),
            }],
            recheck: vec!["p12".into()],
            ..entry("p20", "9")
        };
        let sibling = MemoryEntry {
            recheck: vec!["p12".into(), "p99".into()],
            ..entry("p21", "4")
        };
        let entries = vec![corrected, linked, sibling];

        let walk = correction_walk(&entries, "p20");
        assert_eq!(walk.len(), 1);
        assert_eq!(
            walk[0].sentence(),
            "flagged because p12 was corrected (replaced by p31); p20 builds_on p12"
        );
        let walk = correction_walk(&entries, "p21");
        assert_eq!(walk[0].relation, "shares a source session with");
        assert_eq!(
            walk[1].relation, "rests on",
            "a vanished entry still explains the flag"
        );
        assert!(
            correction_walk(&entries, "p12").is_empty(),
            "no flag, no walk"
        );
    }

    #[test]
    fn scan_probe_sees_a_hand_written_line() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("gotchas.md"),
            "# Gotchas\n\n- [p1] helpful=0 harmful=0 the flake hides in teardown [source: 9; added: 2026-10-31]\n",
        )
        .unwrap();
        let store = MemoryStore::open(
            root,
            tmp.path().join("g"),
            Arc::new(crate::SessionStore::open(std::path::Path::new(":memory:")).unwrap()),
        );
        let scan = store.scan();
        assert_eq!(scan.len(), 1, "scan sees the line: {:?}", scan);
    }

    #[test]
    fn parse_and_render_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("gotchas.md"),
            "# Gotchas\n\n\
             - [p1] helpful=2 harmful=0 cite the flake before blaming the test [source: 388; added: 2026-07-11]\n\
             - [p2] helpful=0 harmful=1 never rm -rf the cache by default\n\
             - [p3] helpful=1 harmful=0 old advice [source: 12; added: 2026-01-01] [valid until: 2026-02-01]\n\
             prose and headings survive untouched\n",
        )
        .unwrap();
        let store = MemoryStore::open(
            root.clone(),
            tmp.path().join("g"),
            Arc::new(crate::SessionStore::open(std::path::Path::new(":memory:")).unwrap()),
        );
        let entries = store.scan();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, "p1");
        assert_eq!(entries[0].helpful, 2);
        assert_eq!(entries[0].source_session.as_deref(), Some("388"));
        assert_eq!(entries[0].added_at.as_deref(), Some("2026-07-11"));
        assert_eq!(entries[1].helpful, 0);
        assert_eq!(entries[2].valid_until.as_deref(), Some("2026-02-01"));
        // Round trip: rendering what was parsed reproduces the bytes.
        assert_eq!(
            render_line(&entries[0]),
            "- [p1] helpful=2 harmful=0 cite the flake before blaming the test [source: 388; added: 2026-07-11]"
        );
    }

    /// Two stores on the same roots (two tabs on one workspace) adding
    /// at once must never mint the same id.
    #[test]
    fn concurrent_writers_mint_unique_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let (store, _session) = store_with_roots(&tmp);
                std::thread::spawn(move || {
                    for n in 0..10 {
                        store
                            .apply(
                                &[Op::Add {
                                    file: "race.md".into(),
                                    text: format!("writer {writer} fact {n}"),
                                    source: None,
                                    evidence: Vec::new(),
                                }],
                                256,
                            )
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let (store, _session) = store_with_roots(&tmp);
        let entries = store.scan();
        assert_eq!(entries.len(), 40, "every add landed: {entries:?}");
        let mut ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 40, "unique ids");
    }

    #[test]
    fn apply_adds_updates_supersedes_within_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);

        let report = store
            .apply(
                &[
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "the flake is the teardown, not the test".into(),
                        source: Some("12".into()),
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "x".repeat(4096),
                        source: None,
                        evidence: Vec::new(),
                    },
                ],
                256,
            )
            .unwrap();
        assert_eq!(report.applied.len(), 1);
        assert_eq!(
            report.skipped.len(),
            1,
            "the oversized add is skipped, named in the report"
        );

        let entries = store.scan();
        assert_eq!(entries[0].id, "p1");
        assert!(entries[0].text.starts_with("the flake is the teardown"));

        let report = store
            .apply(
                &[
                    Op::Update {
                        id: "p1".into(),
                        text: "the flake is the teardown, always was".into(),
                    },
                    Op::Supersede {
                        id: "p1".into(),
                        by: None,
                    },
                    Op::Archive { id: "p999".into() },
                ],
                4096,
            )
            .unwrap();
        assert_eq!(report.applied.len(), 2);
        assert_eq!(
            report.skipped.len(),
            1,
            "retiring an unknown id is a reported skip"
        );

        // The file line carries the validity marker; the sidecar agrees.
        let file = std::fs::read_to_string(tmp.path().join("project-memory/gotchas.md")).unwrap();
        assert!(file.contains("[valid until: "));
        store.sync().unwrap();
        let hits = store.search("teardown", 10).unwrap();
        assert!(hits.is_empty(), "superseded entries never surface");
        let all = store.valid_entries("9999-12-31").unwrap();
        assert_eq!(
            all.len(),
            0,
            "everything retired: history queryable, recall empty"
        );
    }

    fn link_count(session: &crate::SessionStore) -> i64 {
        session
            .with_connection(|connection| {
                connection.query_row("SELECT count(*) FROM memory_links", [], |row| row.get(0))
            })
            .unwrap()
    }

    fn add(store: &MemoryStore, text: &str) {
        let report = store
            .apply(
                &[Op::Add {
                    file: "decisions.md".into(),
                    text: text.into(),
                    source: None,
                    evidence: Vec::new(),
                }],
                4096,
            )
            .unwrap();
        assert_eq!(report.applied.len(), 1);
    }

    #[test]
    fn sync_rebuilds_from_files_and_links_come_from_the_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        add(&store, "postgres over sqlite");
        add(&store, "the pool is sized for postgres");
        let report = store
            .apply(
                &[Op::Link {
                    from: "p2".into(),
                    to: "p1".into(),
                    relation: "BUILDS_ON".into(),
                }],
                16,
            )
            .unwrap();
        assert_eq!(report.applied.len(), 1);
        let path = tmp.path().join("project-memory/decisions.md");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("the pool is sized for postgres [links: builds_on p1]"));

        // A hand edit: the next sync picks it up (the hash changed).
        std::fs::write(
            &path,
            format!("{text}- [p1] helpful=9 harmful=9 tampered [source: 1; added: 2026-01-01]\n"),
        )
        .unwrap();
        store.sync().unwrap();
        let entries = store.scan();
        assert_eq!(entries.len(), 3, "the hand-written line parses too");
        assert_eq!(entries[2].helpful, 9);
        let hits = store.search("tampered", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "p1");
        assert_eq!(link_count(&session), 1);

        // The sidecar is derived: wiped, it comes back from the files,
        // links included, the way a clone's would.
        session
            .with_connection(|connection| {
                connection.execute_batch("DELETE FROM memory_links; DELETE FROM memory_files;")
            })
            .unwrap();
        store.sync().unwrap();
        assert_eq!(link_count(&session), 1);
        let hits = store.search("pool", 10).unwrap();
        assert_eq!(
            hits[0].links,
            vec![Link {
                relation: "builds_on".into(),
                to: "p1".into()
            }]
        );

        // Removing the link from the line removes it from the sidecar.
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(" [links: builds_on p1]", "")).unwrap();
        store.sync().unwrap();
        assert_eq!(link_count(&session), 0);
    }

    /// #169: an entry's subjects are what it is about, derived from its
    /// evidence and the code terms it names, and rebuilt whole on sync.
    #[test]
    fn subjects_are_derived_from_evidence_and_code_terms() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_holding(
            &tmp,
            "- [p1] helpful=0 harmful=0 `read_cited` resolves a cited path inside the workspace [evidence: gertie-core/src/memory.rs@0123456789ab] [source: added: 2026-11-01]\n\
             - [p2] helpful=0 harmful=0 a prose entry names nothing in particular [source: added: 2026-11-01]\n\
             - [p3] helpful=0 harmful=0 the pool is small [evidence: src/pool.rs@0123456789ab] [source: added: 2026-11-01]\n",
        );
        store.sync().unwrap();
        let subjects = |id: &str| -> Vec<String> {
            session
                .with_connection(|connection| {
                    connection
                        .prepare(
                            "SELECT subject FROM memory_subjects WHERE entry_id = ?1 \
                             ORDER BY subject",
                        )?
                        .query_map([id], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
        };
        assert_eq!(
            subjects("p1"),
            vec![
                "gertie-core/src/memory.rs".to_string(),
                "read_cited".to_string()
            ],
            "the cited file and the symbol the text names"
        );
        assert_eq!(
            subjects("p3"),
            vec!["src/pool.rs".to_string()],
            "a cited file is a subject on its own"
        );
        assert!(subjects("p2").is_empty(), "prose names nothing");
        assert_eq!(store.subject_coverage().unwrap(), (2, 3));

        // Derived, never written: rewriting the line rebuilds the rows,
        // and a subject the text dropped goes with it.
        let path = tmp.path().join("project-memory/gotchas.md");
        std::fs::write(
            &path,
            "- [p1] helpful=0 harmful=0 now about `parse_entry` [source: added: 2026-11-01]\n",
        )
        .unwrap();
        store.sync().unwrap();
        assert_eq!(subjects("p1"), vec!["parse_entry".to_string()]);
        assert_eq!(store.subject_coverage().unwrap(), (1, 1), "p2 and p3 left");

        // Wiped, it comes back from the files, the way a clone's would.
        session
            .with_connection(|connection| {
                connection.execute_batch("DELETE FROM memory_subjects; DELETE FROM memory_files;")
            })
            .unwrap();
        store.sync().unwrap();
        assert_eq!(subjects("p1"), vec!["parse_entry".to_string()]);
    }

    #[test]
    fn a_link_needs_two_real_ends_and_a_known_relation() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add(&store, "one");
        add(&store, "two");
        let link = |from: &str, to: &str, relation: &str| Op::Link {
            from: from.into(),
            to: to.into(),
            relation: relation.into(),
        };
        let report = store
            .apply(
                &[
                    link("p1", "p1", "solves"),
                    link("p1", "p9", "solves"),
                    link("p1", "p2", "inspires"),
                    link("p1", "p2", "solves"),
                    link("p1", "p2", "solves"),
                ],
                4096,
            )
            .unwrap();
        assert_eq!(report.skipped.len(), 3);
        let entries = store.scan();
        assert_eq!(entries[0].links.len(), 1, "a repeated link is a no-op");
    }

    #[test]
    fn a_supersede_names_its_replacement_on_the_line() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        add(&store, "old belief");
        add(&store, "new belief");
        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p1".into(),
                    by: Some("p2".into()),
                }],
                16,
            )
            .unwrap();
        assert_eq!(report.applied, vec!["supersede p1 by p2"]);
        let text = std::fs::read_to_string(tmp.path().join("project-memory/decisions.md")).unwrap();
        let today = store.today().unwrap();
        assert!(text.contains(&format!(
            "old belief [source: added: {today}] [superseded by: p2; valid until: {today}]"
        )));
        let entries = store.scan();
        assert_eq!(entries[0].superseded_by.as_deref(), Some("p2"));
        assert_eq!(entries[0].valid_until.as_deref(), Some(today.as_str()));
        // The sidecar carries the pointer too.
        let by: Option<String> = session
            .with_connection(|connection| {
                connection.query_row(
                    "SELECT superseded_by FROM memories WHERE id = 'p1'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(by.as_deref(), Some("p2"));

        // A replacement that does not exist, or the entry itself, is refused.
        add(&store, "third");
        let report = store
            .apply(
                &[
                    Op::Supersede {
                        id: "p3".into(),
                        by: Some("p77".into()),
                    },
                    Op::Supersede {
                        id: "p3".into(),
                        by: Some("p3".into()),
                    },
                ],
                16,
            )
            .unwrap();
        assert_eq!(report.skipped.len(), 2);
    }

    #[test]
    fn a_lone_add_is_what_its_batch_supersede_was_replaced_by() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add(&store, "use tabs");
        store
            .apply(
                &[
                    Op::Add {
                        file: "decisions.md".into(),
                        text: "use spaces".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Supersede {
                        id: "p1".into(),
                        by: None,
                    },
                ],
                4096,
            )
            .unwrap();
        assert_eq!(store.scan()[0].superseded_by.as_deref(), Some("p2"));

        // Two adds: no guess, the date alone.
        store
            .apply(
                &[
                    Op::Add {
                        file: "decisions.md".into(),
                        text: "a".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "decisions.md".into(),
                        text: "b".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Supersede {
                        id: "p2".into(),
                        by: None,
                    },
                ],
                4096,
            )
            .unwrap();
        let p2 = store
            .scan()
            .into_iter()
            .find(|entry| entry.id == "p2")
            .unwrap();
        assert!(p2.valid_until.is_some());
        assert_eq!(p2.superseded_by, None);
    }

    #[test]
    fn the_new_markers_round_trip_and_unknown_links_stay_text() {
        let line = "- [p4] helpful=1 harmful=0 the pool is tuned [links: builds_on p1, solves p2] \
                    [source: 12; added: 2026-11-01] [superseded by: p9; valid until: 2026-11-20]";
        let entry = parse_entry(line, Tier::Project, "decisions.md").unwrap();
        assert_eq!(entry.text, "the pool is tuned");
        assert_eq!(entry.links.len(), 2);
        assert_eq!(entry.superseded_by.as_deref(), Some("p9"));
        assert_eq!(entry.valid_until.as_deref(), Some("2026-11-20"));
        assert_eq!(render_line(&entry), line);

        let odd = "- [p5] helpful=0 harmful=0 see [links: inspired p1]";
        let entry = parse_entry(odd, Tier::Project, "decisions.md").unwrap();
        assert_eq!(entry.text, "see [links: inspired p1]");
        assert!(entry.links.is_empty());
    }

    #[test]
    fn the_evidence_hash_is_gits_blob_id() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(blob_hash(b"hello\n"), "ce013625030b");
        assert_eq!(blob_hash(b""), "e69de29bb2d1");
    }

    fn add_with_evidence(store: &MemoryStore, text: &str, evidence: &[&str]) -> ApplyReport {
        store
            .apply(
                &[Op::Add {
                    file: "decisions.md".into(),
                    text: text.into(),
                    source: None,
                    evidence: evidence.iter().map(|path| path.to_string()).collect(),
                }],
                4096,
            )
            .unwrap()
    }

    #[test]
    fn an_entry_cites_its_files_and_knows_when_they_change() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/pool.rs"), "const SIZE: u32 = 8;\n").unwrap();
        std::fs::write(tmp.path().join("README.md"), "readme\n").unwrap();
        add_with_evidence(
            &store,
            "the pool holds eight connections",
            &[
                "src/pool.rs",
                "./README.md",
                "../outside.rs",
                "src/missing.rs",
                "src/pool.rs",
            ],
        );
        let entry = store.scan().remove(0);
        assert_eq!(
            entry.evidence,
            vec![
                Evidence {
                    path: "src/pool.rs".into(),
                    hash: blob_hash(b"const SIZE: u32 = 8;\n"),
                },
                Evidence {
                    path: "README.md".into(),
                    hash: blob_hash(b"readme\n"),
                },
            ],
            "escaping, missing and repeated paths are dropped"
        );
        let line = std::fs::read_to_string(tmp.path().join("project-memory/decisions.md")).unwrap();
        assert!(line.contains(&format!(
            "[evidence: src/pool.rs@{}, README.md@{}]",
            blob_hash(b"const SIZE: u32 = 8;\n"),
            blob_hash(b"readme\n")
        )));
        assert!(store.changed_evidence(&entry).is_empty());
        assert!(!store.render_index(600).contains("evidence changed"));

        // The code moves: the entry is flagged, everywhere it is read.
        std::fs::write(tmp.path().join("src/pool.rs"), "const SIZE: u32 = 16;\n").unwrap();
        assert_eq!(store.changed_evidence(&entry), vec!["src/pool.rs"]);
        let index = store.render_index(600);
        assert!(index.contains("- [p1] the pool holds eight connections [evidence changed]"));
        assert!(index.contains("re-check before relying on them"));
        let hits = store.search("pool", 10).unwrap();
        assert_eq!(hits[0].evidence_changed, vec!["src/pool.rs"]);

        // Put back, the flag clears; deleted, it returns.
        std::fs::write(tmp.path().join("src/pool.rs"), "const SIZE: u32 = 8;\n").unwrap();
        assert!(store.changed_evidence(&entry).is_empty());
        std::fs::remove_file(tmp.path().join("README.md")).unwrap();
        assert_eq!(store.changed_evidence(&entry), vec!["README.md"]);
    }

    #[test]
    fn reverify_rerecords_the_hash_and_the_flag_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/pool.rs"), "const SIZE: u32 = 8;\n").unwrap();
        add_with_evidence(&store, "the pool holds eight connections", &["src/pool.rs"]);
        // The code moves: flagged on read.
        std::fs::write(tmp.path().join("src/pool.rs"), "const SIZE: u32 = 16;\n").unwrap();
        let entry = store.scan().remove(0);
        assert_eq!(store.changed_evidence(&entry), vec!["src/pool.rs"]);
        // The re-verify (a reread's claim): the hash re-records to the
        // file's current state, the flag clears, and the line carries
        // the new hash.
        let refreshed = store.reverify_evidence("p1").unwrap();
        assert_eq!(refreshed, vec!["src/pool.rs"]);
        let entry = store.scan().remove(0);
        assert!(store.changed_evidence(&entry).is_empty());
        assert_eq!(
            entry.evidence[0].hash,
            blob_hash(b"const SIZE: u32 = 16;\n")
        );
        let line = std::fs::read_to_string(tmp.path().join("project-memory/decisions.md")).unwrap();
        assert!(line.contains(&format!(
            "[evidence: src/pool.rs@{}]",
            blob_hash(b"const SIZE: u32 = 16;\n")
        )));
        // Idempotent: a current entry re-verifies to nothing.
        assert!(store.reverify_evidence("p1").unwrap().is_empty());
        // A vanished cite stays stale (a missing file is not a state
        // to re-record): the flag survives the re-verify, the living
        // cite's hash re-records.
        std::fs::write(tmp.path().join("src/other.rs"), "x\n").unwrap();
        add_with_evidence(&store, "two cites", &["src/pool.rs", "src/other.rs"]);
        std::fs::remove_file(tmp.path().join("src/pool.rs")).unwrap();
        std::fs::write(tmp.path().join("src/other.rs"), "y\n").unwrap();
        let refreshed = store.reverify_evidence("p2").unwrap();
        assert_eq!(refreshed, vec!["src/other.rs"]);
        let entry = store.scan().remove(0);
        assert_eq!(store.changed_evidence(&entry), vec!["src/pool.rs"]);
    }

    #[test]
    fn a_retired_entry_is_not_rechecked_and_a_merge_keeps_both_citations() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        std::fs::write(tmp.path().join("a.rs"), "a\n").unwrap();
        std::fs::write(tmp.path().join("b.rs"), "b\n").unwrap();
        add_with_evidence(&store, "first", &["a.rs"]);
        add_with_evidence(&store, "second", &["b.rs"]);
        store
            .apply(
                &[Op::Merge {
                    keep: "p1".into(),
                    drop: "p2".into(),
                    text: "both".into(),
                }],
                4096,
            )
            .unwrap();
        let entries = store.scan();
        let paths: Vec<&str> = entries[0]
            .evidence
            .iter()
            .map(|cited| cited.path.as_str())
            .collect();
        assert_eq!(paths, vec!["a.rs", "b.rs"]);
        // p2 is archived: its moved file is history, not a flag.
        std::fs::write(tmp.path().join("b.rs"), "changed\n").unwrap();
        assert!(store.changed_evidence(&entries[1]).is_empty());
        assert_eq!(store.changed_evidence(&entries[0]), vec!["b.rs"]);
    }

    #[test]
    fn a_hand_written_evidence_marker_parses_and_a_bad_one_stays_text() {
        let line = "- [p2] helpful=0 harmful=0 tuned [evidence: src/a.rs@ce013625030b, b.rs@e69de29bb2d1] [source: added: 2026-11-26]";
        let entry = parse_entry(line, Tier::Project, "decisions.md").unwrap();
        assert_eq!(entry.evidence.len(), 2);
        assert_eq!(render_line(&entry), line);
        let odd = "- [p3] helpful=0 harmful=0 see [evidence: just words]";
        let entry = parse_entry(odd, Tier::Project, "decisions.md").unwrap();
        assert!(entry.evidence.is_empty());
        assert_eq!(entry.text, "see [evidence: just words]");
    }

    fn add_from(store: &MemoryStore, text: &str, session: &str) {
        store
            .apply(
                &[Op::Add {
                    file: "decisions.md".into(),
                    text: text.into(),
                    source: Some(session.into()),
                    evidence: Vec::new(),
                }],
                4096,
            )
            .unwrap();
    }

    #[test]
    fn a_correction_flags_what_rested_on_it_one_hop_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add_from(&store, "the cache is per process", "10"); // p1, corrected
        add_from(&store, "so restarts start cold", "10"); // p2, sibling
        add_from(&store, "warm it at boot", "20"); // p3, builds_on p1
        add_from(&store, "logs go to stderr", "30"); // p4, unrelated
        add_from(&store, "see the cache notes", "40"); // p5, relates_to only
        add_from(&store, "the cache is shared", "50"); // p6, the replacement
        let link = |from: &str, relation: &str| Op::Link {
            from: from.into(),
            to: "p1".into(),
            relation: relation.into(),
        };
        store
            .apply(&[link("p3", "builds_on"), link("p5", "relates_to")], 64)
            .unwrap();
        // p6 rests on p1 as well, but it is the replacement: never flagged.
        store
            .apply(
                &[Op::Link {
                    from: "p6".into(),
                    to: "p1".into(),
                    relation: "solves".into(),
                }],
                16,
            )
            .unwrap();

        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p1".into(),
                    by: Some("p6".into()),
                }],
                16,
            )
            .unwrap();
        assert_eq!(
            report.flagged,
            vec![("p1".to_string(), vec!["p2".to_string(), "p3".to_string()])]
        );
        let entries = store.scan();
        let recheck = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .recheck
                .clone()
        };
        assert_eq!(recheck("p2"), vec!["p1"]);
        assert_eq!(recheck("p3"), vec!["p1"]);
        assert!(recheck("p4").is_empty());
        assert!(recheck("p5").is_empty());
        assert!(recheck("p6").is_empty());
        // Flags change no belief: text and validity are untouched.
        let p3 = entries.iter().find(|entry| entry.id == "p3").unwrap();
        assert_eq!(p3.text, "warm it at boot");
        assert!(p3.valid_until.is_none());
        let line = std::fs::read_to_string(tmp.path().join("project-memory/decisions.md")).unwrap();
        assert!(
            line.contains(
                "warm it at boot [links: builds_on p1] [recheck: p1] [source: 20; added: "
            )
        );
        assert!(line.contains("[recheck: p1]"));

        // The model sees the flag, in the index and on the hit.
        let index = store.render_index(600);
        assert!(index.contains("- [p3] warm it at boot [from: extracted] [recheck: p1]"));
        assert!(index.contains("[recheck: id] ones rested on an entry"));
        assert_eq!(store.search("boot", 10).unwrap()[0].recheck, vec!["p1"]);

        // One hop: superseding a flagged entry flags its own dependents
        // (none here), never re-walks p1's.
        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p3".into(),
                    by: None,
                }],
                16,
            )
            .unwrap();
        assert!(report.flagged.is_empty());

        // Keep clears the flag and only the flag.
        store.clear_recheck("p2").unwrap();
        let p2 = store
            .scan()
            .into_iter()
            .find(|entry| entry.id == "p2")
            .unwrap();
        assert!(p2.recheck.is_empty());
        assert_eq!(p2.text, "so restarts start cold");
    }

    #[test]
    fn numeric_session_id_reads_only_a_real_session_number() {
        assert_eq!(numeric_session_id(Some("34")), Some(34));
        assert_eq!(numeric_session_id(Some("34, web")), Some(34));
        assert_eq!(numeric_session_id(Some(" 34 , correction")), Some(34));
        for bad in [
            None,
            Some(""),
            Some("0"),
            Some("session"),
            Some("session, web"),
            Some("web"),
            Some("correction, web"),
            Some("12abc"),
        ] {
            assert_eq!(numeric_session_id(bad), None, "{bad:?} is not a session id");
        }
    }

    #[test]
    fn stamp_session_records_session_and_keeps_origin_tokens() {
        let mut ops = vec![
            Op::Add {
                file: "decisions.md".into(),
                text: "a".into(),
                source: Some("correction".into()),
                evidence: Vec::new(),
            },
            Op::Add {
                file: "decisions.md".into(),
                text: "b".into(),
                source: None,
                evidence: Vec::new(),
            },
            Op::Add {
                file: "decisions.md".into(),
                text: "c".into(),
                source: Some("<session ref>, web; added: yesterday".into()),
                evidence: Vec::new(),
            },
        ];
        stamp_session(&mut ops, 34);
        let sources: Vec<Option<String>> = ops
            .iter()
            .map(|op| match op {
                Op::Add { source, .. } => source.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            sources,
            vec![
                Some("34, correction".to_string()),
                Some("34".to_string()),
                Some("34, web".to_string()),
            ]
        );
        assert_eq!(Origin::of(sources[0].as_deref()), Origin::Correction);
        assert_eq!(Origin::of(sources[1].as_deref()), Origin::Extracted);
        assert_eq!(Origin::of(sources[2].as_deref()), Origin::Web);
        assert_eq!(numeric_session_id(sources[2].as_deref()), Some(34));
    }

    #[test]
    fn supersede_ignores_origin_labels_and_matches_real_sessions_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add_from(&store, "release notes rule", "session, web"); // p1 corrected
        add_from(&store, "unrelated also from a session", "session, web"); // p2 never flag
        add_from(&store, "plain session label", "session"); // p3 never flag
        add_from(&store, "link child", "9"); // p4 builds_on p1 -> flag
        add_from(&store, "sibling session", "34"); // p5 session 34 (not p1's) -> no
        add_from(&store, "sibling of corrected via link", "99"); // p6 builds_on p1 -> flag

        store
            .apply(
                &[
                    Op::Link {
                        from: "p4".into(),
                        to: "p1".into(),
                        relation: "builds_on".into(),
                    },
                    Op::Link {
                        from: "p6".into(),
                        to: "p1".into(),
                        relation: "solves".into(),
                    },
                ],
                64,
            )
            .unwrap();

        // Also check numeric session sibling against a numeric-session correction (p7).
        add_from(&store, "numeric fact", "34, web"); // p7
        add_from(&store, "sibling numeric fact", "34"); // p8 -> flags on p7 supersede
        add_from(&store, "web label only", "web"); // p9 -> never flags

        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p1".into(),
                    by: Some("p5".into()),
                }],
                64,
            )
            .unwrap();
        assert_eq!(
            report.flagged,
            vec![("p1".to_string(), vec!["p4".to_string(), "p6".to_string()])]
        );

        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p7".into(),
                    by: None,
                }],
                64,
            )
            .unwrap();
        assert_eq!(
            report.flagged,
            vec![("p7".to_string(), vec!["p5".to_string(), "p8".to_string()])],
            "only the shared numeric session siblings flag (p5 and p8 share 34)"
        );

        // Already archived dependents are skipped, and correction_walk agrees.
        store.apply(&[Op::Archive { id: "p6".into() }], 64).unwrap();
        let entries = store.scan();
        for flagged in ["p4", "p8"] {
            let walk = correction_walk(&entries, flagged);
            assert_eq!(walk.len(), 1, "{flagged} explains one correction");
        }
        assert_eq!(correction_walk(&entries, "p2").len(), 0);
        assert_eq!(correction_walk(&entries, "p3").len(), 0);
        assert_eq!(correction_walk(&entries, "p6").len(), 1);
    }

    #[test]
    fn recheck_round_trip_preserves_every_field() {
        let line = "- [p12] helpful=3 harmful=1 keep this text [links: builds_on p3, solves p4] [evidence: src/a.rs@abcd1234] [recheck: p9] [source: 34, web; added: 2026-12-01] [superseded by: p20; valid until: 2026-12-02]";
        let entry = parse_entry(line, Tier::Project, "decisions.md").expect("parses");
        let rerendered = render_line(&entry);
        assert_eq!(rerendered, line, "round-trips byte-identical");
        let cleared = render_line(&MemoryEntry {
            recheck: Vec::new(),
            ..entry.clone()
        });
        let parsed = parse_entry(&cleared, Tier::Project, "decisions.md").expect("parses");
        assert_eq!(parsed.text, entry.text);
        assert_eq!(parsed.helpful, 3);
        assert_eq!(parsed.harmful, 1);
        assert_eq!(parsed.links.len(), 2);
        assert_eq!(parsed.evidence, entry.evidence);
        assert_eq!(parsed.source_session, entry.source_session);
        assert_eq!(parsed.added_at, entry.added_at);
        assert_eq!(parsed.superseded_by, entry.superseded_by);
        assert_eq!(parsed.valid_until, entry.valid_until);
        assert!(parsed.recheck.is_empty());
    }

    #[test]
    fn one_time_recheck_cleanup_drops_false_flags_and_keeps_true_ones_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, sessions) = store_with_roots(&tmp);
        // Real entries so ids and links exist, plus handcrafted lines.
        add_from(&store, "target fact", "session, web"); // p1 (will be superseded)
        add_from(&store, "unrelated target", "session, web"); // p2 (stays live, unrelated)
        store
            .apply(
                &[Op::Add {
                    file: "decisions.md".into(),
                    text: "replacement".into(),
                    source: Some("session, web".into()),
                    evidence: Vec::new(),
                }],
                64,
            )
            .unwrap();
        store
            .apply(
                &[Op::Supersede {
                    id: "p1".into(),
                    by: Some("p3".into()),
                }],
                64,
            )
            .unwrap();

        let dir = tmp.path().join("project-memory");
        std::fs::write(
            dir.join("extra.md"),
            concat!(
                "- [p10] helpful=0 harmful=0 false recheck on superseded [recheck: p1] [source: session, web]\n",
                "- [p11] helpful=0 harmful=0 false recheck on unrelated [recheck: p2] [source: session, web]\n",
                "- [p12] helpful=0 harmful=0 true link recheck [links: builds_on p2] [recheck: p2] [source: session, web]\n",
                "- [p13] helpful=0 harmful=0 true session recheck [recheck: p14] [source: 34, web]\n",
                "- [p14] helpful=0 harmful=0 session neighbor [recheck: p15] [source: 34]\n",
                "- [p15] helpful=2 harmful=0 archived target [recheck: p2] [archived: 2026-12-01]\n",
                "- [p16] helpful=0 harmful=0 prose mentions [recheck: pN] mid sentence [source: hand]\n",
                "- [p17] helpful=0 harmful=0 linked to corrected entry [links: builds_on p1] [recheck: p1] [source: session]\n",
                "- [p18] helpful=0 harmful=0 points at archived entry [links: builds_on p15] [recheck: p15] [source: session]\n",
            ),
        )
        .unwrap();

        let prose_before = std::fs::read_to_string(dir.join("extra.md")).unwrap();
        // Index extra.md into SQLite without running the migration marker first:
        // seed the marker so the indexing sync skips cleanup, then remove the
        // marker and run the real sync() entry point.
        sessions
            .with_connection(|c| {
                c.execute(
                    "INSERT OR IGNORE INTO memory_migrations (name) VALUES (?1)",
                    rusqlite::params![format!(
                        "recheck_false_sources:{}",
                        store.root_key(Tier::Project)
                    )],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .unwrap();
        store.sync().unwrap();
        sessions
            .with_connection(|c| {
                c.execute(
                    "DELETE FROM memory_migrations WHERE name LIKE 'recheck_false_sources%'",
                    [],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .unwrap();

        store.sync().unwrap();

        let entries = store.scan();
        let get = |id: &str| entries.iter().find(|e| e.id == id).unwrap();
        assert!(get("p10").recheck.is_empty());
        assert!(get("p11").recheck.is_empty());
        assert_eq!(get("p12").recheck, vec!["p2"]);
        assert_eq!(get("p13").recheck, vec!["p14"]);
        assert_eq!(get("p14").recheck, Vec::<String>::new());
        assert_eq!(
            get("p15").recheck,
            vec!["p2"],
            "retired entries are left untouched"
        );
        assert_eq!(get("p16").recheck, Vec::<String>::new());
        assert_eq!(
            get("p17").recheck,
            vec!["p1"],
            "link to corrected (superseded) entry stays"
        );
        assert_eq!(
            get("p18").recheck,
            Vec::<String>::new(),
            "link to archived entry drops"
        );
        assert_eq!(get("p16").text, "prose mentions [recheck: pN] mid sentence");
        assert_eq!(get("p15").helpful, 2);

        let extra_after = std::fs::read_to_string(dir.join("extra.md")).unwrap();
        assert!(extra_after.contains("prose mentions [recheck: pN] mid sentence [source: hand]"));

        // Second run is a no-op (marker in memory_migrations), files untouched.
        let before_mtime = std::fs::metadata(dir.join("extra.md"))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(store.clean_false_rechecks().unwrap(), 0);
        store.sync().unwrap();
        let after_mtime = std::fs::metadata(dir.join("extra.md"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            before_mtime, after_mtime,
            "second sync does not rewrite files"
        );
        assert_ne!(prose_before, extra_after);
    }

    #[test]
    fn a_supersede_with_no_dependents_flags_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add_from(&store, "alone", "1");
        add_from(&store, "elsewhere", "2");
        let report = store
            .apply(
                &[Op::Supersede {
                    id: "p1".into(),
                    by: None,
                }],
                16,
            )
            .unwrap();
        assert!(report.flagged.is_empty());
        assert!(store.scan()[1].recheck.is_empty());
    }

    #[test]
    fn a_recheck_marker_round_trips_and_a_bad_one_stays_text() {
        let line =
            "- [p2] helpful=0 harmful=0 warm it [recheck: p1, g4] [source: 20; added: 2026-11-26]";
        let entry = parse_entry(line, Tier::Project, "decisions.md").unwrap();
        assert_eq!(entry.recheck, vec!["p1", "g4"]);
        assert_eq!(render_line(&entry), line);
        let odd = "- [p3] helpful=0 harmful=0 see [recheck: soon]";
        assert_eq!(
            parse_entry(odd, Tier::Project, "decisions.md")
                .unwrap()
                .text,
            "see [recheck: soon]"
        );
    }

    /// The ids and text the index holds for the project, with their file.
    fn indexed(session: &crate::SessionStore) -> Vec<(String, String, String)> {
        session
            .with_connection(|connection| {
                connection
                    .prepare("SELECT id, file, content FROM memories ORDER BY id")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
    }

    #[test]
    fn an_entry_moved_to_another_file_is_indexed_there() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        let root = tmp.path().join("project-memory");
        std::fs::create_dir_all(&root).unwrap();
        let line = "- [p1] helpful=0 harmful=0 tabs over spaces\n";
        std::fs::write(
            root.join("b.md"),
            format!("{line}- [p2] helpful=0 harmful=0 stays\n"),
        )
        .unwrap();
        store.sync().unwrap();
        // a.md is read first, while b.md's old rows are still there.
        std::fs::write(root.join("b.md"), "- [p2] helpful=0 harmful=0 stays\n").unwrap();
        std::fs::write(root.join("a.md"), line).unwrap();
        store.sync().expect("a moved entry is no clash");
        let files: Vec<_> = indexed(&session)
            .into_iter()
            .map(|(id, file, _)| (id, file))
            .collect();
        assert_eq!(
            files,
            [("p1".into(), "a.md".into()), ("p2".into(), "b.md".into())]
        );
    }

    #[test]
    fn an_id_in_two_files_never_fails_a_save() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        let root = tmp.path().join("project-memory");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.md"), "- [p1] helpful=0 harmful=0 the first\n").unwrap();
        store.sync().unwrap();
        std::fs::write(root.join("b.md"), "- [p1] helpful=0 harmful=0 the second\n").unwrap();
        store.sync().expect("a double id is no failure");
        store.sync().expect("nor is it the next time");
        assert_eq!(indexed(&session).len(), 1);
        assert_eq!(
            store.search("second", 5).unwrap().len(),
            1,
            "one row to find, not two"
        );
        // The double goes: the entry that stayed is found again, though
        // its own file never changed.
        std::fs::remove_file(root.join("b.md")).unwrap();
        store.sync().unwrap();
        assert_eq!(
            indexed(&session),
            [("p1".into(), "a.md".into(), "the first".into())]
        );
    }

    #[test]
    fn sidecar_only_links_move_into_the_files_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        add(&store, "one");
        add(&store, "two");
        // The pre-1.2 state: links in the sidecar, none on the lines,
        // and the migration not yet run.
        session
            .with_connection(|connection| {
                connection.execute_batch(
                    "DELETE FROM memory_migrations;
                     INSERT INTO memory_links (from_id, to_id, relation)
                         VALUES ('p2', 'p1', 'solves');
                     INSERT INTO memory_links (from_id, to_id, relation)
                         VALUES ('p2', 'p404', 'solves');",
                )
            })
            .unwrap();
        store.sync().unwrap();
        let entries = store.scan();
        assert_eq!(
            entries[1].links,
            vec![Link {
                relation: "solves".into(),
                to: "p1".into()
            }]
        );
        assert_eq!(link_count(&session), 1, "the dangling row is dropped");

        // Once: a link removed by hand afterwards stays removed.
        let path = tmp.path().join("project-memory/decisions.md");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(" [links: solves p1]", "")).unwrap();
        store.sync().unwrap();
        assert!(store.scan()[1].links.is_empty());
    }

    #[test]
    fn a_vanished_file_leaves_every_table() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, session) = store_with_roots(&tmp);
        store
            .apply(
                &[Op::Add {
                    file: "gotchas.md".into(),
                    text: "here today".into(),
                    source: None,
                    evidence: Vec::new(),
                }],
                4096,
            )
            .unwrap();
        assert_eq!(store.search("here today", 10).unwrap().len(), 1);

        std::fs::remove_dir_all(tmp.path().join("project-memory")).unwrap();
        store.sync().unwrap();
        assert!(
            store.search("here today", 10).unwrap().is_empty(),
            "the index must not recall what no longer exists"
        );
        let rows: i64 = session
            .with_connection(|connection| {
                connection.query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
            })
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn the_index_is_budgeted_whole_file_and_never_mid_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        let long = "a fairly long entry line meant to eat budget ".repeat(6);
        store
            .apply(
                &[
                    Op::Add {
                        file: "preferences.md".into(),
                        text: "tabs over spaces".into(),
                        source: None,
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "workflows.md".into(),
                        text: long,
                        source: None,
                        evidence: Vec::new(),
                    },
                ],
                4096,
            )
            .unwrap();
        let index = store.render_index(40);
        assert!(index.contains("tabs over spaces"));
        assert!(
            !index.contains("a fairly long"),
            "the overflowing section drops whole"
        );
        assert!(index.starts_with("# Memory"));
    }

    /// The index is a map (#37): every topic file appears, either with
    /// its strongest entries or as one line naming it, so the model
    /// knows what exists to search for.
    #[test]
    fn the_index_maps_every_file_and_orders_by_votes() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        let root = tmp.path().join("project-memory");
        std::fs::create_dir_all(&root).unwrap();
        let many: String = (1..=30)
            .map(|index| {
                let helpful = if index == 3 { 5 } else { 0 };
                format!(
                    "- [p{index}] helpful={helpful} harmful=0 gotcha number {index} about the build \
                     [source: added: 2026-11-01]\n"
                )
            })
            .collect();
        std::fs::write(root.join("gotchas.md"), format!("# Gotchas\n\n{many}")).unwrap();
        std::fs::write(
            root.join("status-column.md"),
            "# The status column and the riding card\n\n\
             - [p40] helpful=0 harmful=0 the riding card is one line [source: added: 2026-11-01]\n\
             - [p41] helpful=0 harmful=0 TOUCHED folds bash too [source: added: 2026-11-01]\n",
        )
        .unwrap();
        store.sync().unwrap();
        let index = store.render_index(200);
        let gotchas = index.find("## gotchas.md").expect("gotchas partly fits");
        let first = &index[gotchas..].lines().nth(1).unwrap();
        assert!(first.starts_with("- [p3]"), "votes first: {first}");
        assert!(
            index.contains("more in gotchas.md"),
            "the partial file says so:\n{index}"
        );
        assert!(
            index.contains("status-column.md (2 entries): The status column and the riding card"),
            "the file that did not fit is named with its heading:\n{index}"
        );
        assert!(
            index.len() / 4 <= 220,
            "the budget holds: {}",
            index.len() / 4
        );
    }

    /// The lint (#38): every shape that hides a fact from the store or
    /// breaks its structure is a finding with its file, line and fix.
    /// #125: a current entry that reads as status is a lint finding,
    /// so the existing ones surface in `gertie doctor`; a retired one
    /// is history and passes.
    #[test]
    fn the_lint_names_status_entries_that_are_still_current() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".gertie/memory");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("gotchas.md"),
            "- [p1] helpful=0 harmful=0 kumaOS 45.10.0 is not ready to release [source: added: 2026-12-02]\n\
             - [p2] helpful=0 harmful=0 v2.0 is not released yet [source: added: 2026-11-01] [archived: 2026-11-20]\n\
             - [p3] helpful=0 harmful=0 rebase onto origin when a push is rejected [source: added: 2026-11-01]\n",
        )
        .unwrap();
        let findings = lint_tier(&root, Tier::Project, Some(tmp.path()));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].message.contains("[p1] reads as status"),
            "{findings:?}"
        );
    }

    #[test]
    fn the_lint_names_every_bad_shape_and_passes_a_clean_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("memory");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(tmp.path().join("real.rs"), "x").unwrap();
        std::fs::write(
            root.join("clean.md"),
            "# Clean\n\n- [p1] helpful=0 harmful=0 a fact [evidence: real.rs@000000000000] [source: added: 2026-11-01]\n\
             - [p8] helpful=0 harmful=0 the grammar is `- [pN] helpful=N harmful=M text` [source: added: 2026-11-01]\n\
             - [p2] helpful=0 harmful=0 another [links: builds_on p1] [source: added: 2026-11-01]\n\
             - [p9] helpful=0 harmful=0 #124 the pace guard doubles the gap [source: added: 2026-11-01]\n",
        )
        .unwrap();
        assert!(lint_tier(&root, Tier::Project, Some(tmp.path())).is_empty());

        std::fs::write(
            root.join("bad.md"),
            "# Bad\n\
             - [p3] the counters are missing\n\
             - [p4] helpful=0 harmful=0 - [v1] helpful=0 harmful=0 wrapped twice [source: added: 2026-11-01]\n\
             - [p5] helpful=0 harmful=0 # A heading [source: added: 2026-11-01]\n\
             some prose the index cannot see\n\
             - [p1] helpful=0 harmful=0 a duplicate id [source: added: 2026-11-01]\n\
             - [p6] helpful=0 harmful=0 dangling [links: builds_on p99] [recheck: p98] [source: added: 2026-11-01] [superseded by: p97; valid until: 2026-11-02]\n\
             - [p7] helpful=0 harmful=0 cites a ghost [evidence: gone.rs@000000000000] [source: added: 2026-11-01]\n",
        )
        .unwrap();
        let findings = lint_tier(&root, Tier::Project, Some(tmp.path()));
        let said = |needle: &str| {
            findings
                .iter()
                .any(|finding| finding.message.contains(needle))
        };
        for needle in [
            "does not parse",
            "wrapped twice",
            "heading stored as an entry",
            "prose",
            "duplicate id p1",
            "p99",
            "p98",
            "p97",
            "gone.rs",
        ] {
            assert!(said(needle), "missing {needle:?} in {findings:#?}");
        }
        assert!(
            findings
                .iter()
                .all(|finding| finding.file == "bad.md" || finding.message.contains("p1"))
        );
        assert!(findings.iter().all(|finding| finding.line > 0));
    }

    /// Models search in natural language: other word forms, extra
    /// words, punctuation. The eval caught every query missing seeded
    /// entries, because MATCH took the raw text: all words required,
    /// no stemming, punctuation parsed as FTS syntax.
    /// #44: a correction starts one vote up; anything else at zero.
    #[test]
    fn a_correction_starts_one_vote_up() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(
            tmp.path().join("project-memory"),
            tmp.path().join("global"),
            std::sync::Arc::new(crate::SessionStore::open(Path::new(":memory:")).unwrap()),
        );
        let add = |text: &str, source: Option<&str>| Op::Add {
            file: "conventions.md".into(),
            text: text.into(),
            source: source.map(str::to_string),
            evidence: Vec::new(),
        };
        store
            .apply(
                &[
                    add(
                        "use cargo clean, never rm -rf target",
                        Some(CORRECTION_SOURCE),
                    ),
                    add("the build takes two minutes", Some("41")),
                ],
                4096,
            )
            .unwrap();
        let entries = store.scan();
        let votes = |needle: &str| {
            entries
                .iter()
                .find(|entry| entry.text.contains(needle))
                .map(|entry| (entry.helpful, entry.source_session.clone()))
                .unwrap()
        };
        assert_eq!(votes("cargo clean"), (1, Some("correction".into())));
        assert_eq!(votes("two minutes").0, 0);
    }

    /// The writer emits `[source: added: D]` for an entry with no
    /// session; the parser used to file the date as the source, so
    /// every such entry searched as "added -".
    #[test]
    fn a_sourceless_entry_keeps_its_date_through_a_round_trip() {
        let line = "- [p1] helpful=0 harmful=0 a fact [source: added: 2026-11-01]";
        let entry = parse_entry(line, Tier::Project, "x.md").unwrap();
        assert_eq!(entry.added_at.as_deref(), Some("2026-11-01"));
        assert_eq!(entry.source_session, None);
        assert_eq!(render_line(&entry), line);
        let both = parse_entry(
            "- [p2] helpful=0 harmful=0 b [source: 34; added: 2026-11-02]",
            Tier::Project,
            "x.md",
        )
        .unwrap();
        assert_eq!(both.source_session.as_deref(), Some("34"));
        assert_eq!(both.added_at.as_deref(), Some("2026-11-02"));
    }

    #[test]
    fn natural_queries_find_entries_in_other_word_forms() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project-memory");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("decisions.md"),
            "- [p1] helpful=0 harmful=0 release artifacts are signed with the maintainer's local GPG key [source: added: 2026-11-01]\n\
             - [p2] helpful=0 harmful=0 POOL_SIZE in src/pool.rs must stay 8: a larger pool deadlocks the teardown [source: added: 2026-11-01]\n\
             - [p3] helpful=0 harmful=0 the docs site builds with mdbook [source: added: 2026-11-01]\n",
        )
        .unwrap();
        let store = MemoryStore::open(
            project,
            tmp.path().join("global"),
            std::sync::Arc::new(crate::SessionStore::open(Path::new(":memory:")).unwrap()),
        );
        store.sync().unwrap();
        let first = |query: &str| {
            store
                .search(query, 10)
                .unwrap_or_else(|error| panic!("{query:?}: {error}"))
                .first()
                .map(|hit| hit.id.clone())
        };
        assert_eq!(first("release signing GPG key").as_deref(), Some("p1"));
        assert_eq!(first("how are releases signed?").as_deref(), Some("p1"));
        assert_eq!(first("POOL_SIZE throughput limit").as_deref(), Some("p2"));
        assert_eq!(first("pool size: deadlock (CI)").as_deref(), Some("p2"));
        assert_eq!(first("src/pool.rs").as_deref(), Some("p2"));
        // Syntax and noise never error, and stopwords alone match nothing.
        for query in [
            "AND OR NOT",
            "\"unbalanced",
            "a-b*c^d",
            "the of and",
            "",
            "NEAR(x y)",
        ] {
            store
                .search(query, 10)
                .unwrap_or_else(|error| panic!("{query:?}: {error}"));
        }
        assert!(store.search("the of and", 10).unwrap().is_empty());
    }

    #[test]
    fn a_custom_topic_file_still_reaches_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        store
            .apply(
                &[Op::Add {
                    file: "project-layout.md".into(),
                    text: "the tests live beside the code".into(),
                    source: None,
                    evidence: Vec::new(),
                }],
                4096,
            )
            .unwrap();
        assert!(store.render_index(4096).contains("project-layout.md"));
    }

    #[test]
    fn merge_consolidates_duplicates_and_keeps_both_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        store
            .apply(
                &[
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "cite the flake before blaming the test".into(),
                        source: Some("388".into()),
                        evidence: Vec::new(),
                    },
                    Op::Add {
                        file: "gotchas.md".into(),
                        text: "cite the flake before you blame the test".into(),
                        source: Some("401".into()),
                        evidence: Vec::new(),
                    },
                ],
                10_000,
            )
            .unwrap();
        let entries = store.scan();
        let mut ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
        ids.sort();
        assert_eq!(ids.len(), 2, "both entries exist pre-merge");
        // Merge the second into the first (first id survives).
        let report = store
            .apply(
                &[Op::Merge {
                    keep: ids[0].clone(),
                    drop: ids[1].clone(),
                    text: "cite the flake before blaming the test".into(),
                }],
                10_000,
            )
            .unwrap();
        assert_eq!(report.applied.len(), 1, "merge applied: {:?}", report);
        let after = store.scan();
        let live: Vec<_> = after.iter().filter(|e| e.valid_until.is_none()).collect();
        assert_eq!(live.len(), 1, "one live entry post-merge");
        assert_eq!(live[0].id, ids[0], "the survivor keeps its id");
        let sources = live[0].source_session.as_deref().unwrap_or("");
        assert!(
            sources.contains("388"),
            "survivor's source stays: {sources}"
        );
        assert!(sources.contains("401"), "loser's source joins: {sources}");
        // The loser is archived, not deleted: its line remains in the file.
        let text = std::fs::read_to_string(store.root(Tier::Project).join("gotchas.md")).unwrap();
        assert!(text.contains(&format!("- [{}]", ids[1])));
        assert!(text.contains("[archived:"));
    }

    #[test]
    fn cross_tier_merges_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        add_global(
            &store,
            "preferences.md",
            "cite the flake first",
            Some("388".into()),
        )
        .unwrap();
        store
            .apply(
                &[Op::Add {
                    file: "gotchas.md".into(),
                    text: "cite the flake first".into(),
                    source: Some("401".into()),
                    evidence: Vec::new(),
                }],
                10_000,
            )
            .unwrap();
        let entries = store.scan();
        let global = entries
            .iter()
            .find(|entry| entry.id.starts_with('g'))
            .unwrap();
        let project = entries
            .iter()
            .find(|entry| entry.id.starts_with('p'))
            .unwrap();
        let report = store
            .apply(
                &[Op::Merge {
                    keep: global.id.clone(),
                    drop: project.id.clone(),
                    text: "one text".into(),
                }],
                10_000,
            )
            .unwrap();
        assert!(report.applied.is_empty(), "cross-tier merge is skipped");
    }

    #[test]
    fn global_entries_get_their_own_sequence_and_root() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        store
            .apply(
                &[Op::Add {
                    file: "conventions.md".into(),
                    text: "project fact".into(),
                    source: None,
                    evidence: Vec::new(),
                }],
                4096,
            )
            .unwrap();
        add_global(&store, "preferences.md", "user prefers vim bindings", None).unwrap();
        let entries = store.scan();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "p1");
        assert_eq!(entries[1].id, "g1");
        // The global root holds it, the project root does not.
        assert!(tmp.path().join("global-memory/preferences.md").exists());
        assert!(!tmp.path().join("project-memory/preferences.md").exists());
    }

    #[test]
    fn hostile_file_names_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        for hostile in ["../escape.md", "MEMORY.md", "", "no-slash/inside.md"] {
            let report = store
                .apply(
                    &[Op::Add {
                        file: hostile.into(),
                        text: "x".into(),
                        source: None,
                        evidence: Vec::new(),
                    }],
                    4096,
                )
                .unwrap();
            assert_eq!(report.applied.len(), 0, "{hostile} must never be applied");
            assert_eq!(
                report.skipped.len(),
                1,
                "{hostile} must be named in the report"
            );
        }
        assert!(!tmp.path().join("escape.md").exists());
    }

    /// #45: the origin reads from the source mark; correction and verified beat web.
    #[test]
    fn an_entry_says_where_it_came_from() {
        assert_eq!(Origin::of(None), Origin::Direct);
        assert_eq!(Origin::of(Some("hand")), Origin::Direct);
        assert_eq!(Origin::of(Some("388")), Origin::Extracted);
        assert_eq!(Origin::of(Some("correction")), Origin::Correction);
        assert_eq!(Origin::of(Some("41, web")), Origin::Web);
        assert_eq!(Origin::of(Some("correction, web")), Origin::Correction);
        // A plain session ref plus web is still web.
        assert_eq!(Origin::of(Some("12, 41, web")), Origin::Web);
        let mut ops = vec![
            Op::Add {
                file: "gotchas.md".into(),
                text: "a".into(),
                source: Some("41".into()),
                evidence: Vec::new(),
            },
            Op::Add {
                file: "gotchas.md".into(),
                text: "b".into(),
                source: None,
                evidence: Vec::new(),
            },
            Op::Add {
                file: "gotchas.md".into(),
                text: "c".into(),
                source: Some("41, web".into()),
                evidence: Vec::new(),
            },
            Op::Archive { id: "p1".into() },
        ];
        mark_web(&mut ops);
        let sources: Vec<Option<String>> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Add { source, .. } => Some(source.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            sources,
            vec![
                Some("41, web".into()),
                Some("web".into()),
                Some("41, web".into())
            ]
        );
    }

    #[test]
    fn correction_and_verified_keep_their_origin_under_web_flags() {
        assert_eq!(
            Origin::of(Some("correction, web")).index_mark(),
            " [from: correction]"
        );
        assert_eq!(
            Origin::of(Some("session, web")).index_mark(),
            " [from: web, verify]"
        );

        let mut ops = vec![
            Op::Add {
                file: "f.md".into(),
                text: "rule".into(),
                source: Some("correction".into()),
                evidence: vec![],
            },
            Op::Add {
                file: "f.md".into(),
                text: "check".into(),
                source: Some("verified".into()),
                evidence: vec![],
            },
            Op::Add {
                file: "f.md".into(),
                text: "fact".into(),
                source: Some("34, extracted".into()),
                evidence: vec![],
            },
        ];
        mark_web(&mut ops);
        let src = |i: usize| match &ops[i] {
            Op::Add { source, .. } => source.as_deref(),
            _ => None,
        };
        assert_eq!(src(0), Some("correction"));
        assert_eq!(src(1), Some("verified"));
        assert_eq!(src(2), Some("34, extracted, web"));

        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_with_roots(&tmp);
        store
            .record_review(
                "test-model",
                &[
                    Op::Add {
                        file: "f.md".into(),
                        text: "rule".into(),
                        source: Some("correction".into()),
                        evidence: vec![],
                    },
                    Op::Add {
                        file: "f.md".into(),
                        text: "fact".into(),
                        source: None,
                        evidence: vec![],
                    },
                    Op::Link {
                        from: "p1".into(),
                        to: "p2".into(),
                        relation: "relates_to".into(),
                    },
                ],
                true,
                Verdict::Approved,
            )
            .unwrap();
        store
            .store
            .with_connection(|c| -> rusqlite::Result<()> {
                let mut stmt = c.prepare("SELECT origin FROM memory_reviews ORDER BY id")?;
                let rows: Vec<String> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(rows, vec!["correction", "web", "web"]);
                Ok(())
            })
            .unwrap();
    }

    /// #45: an approved web-flagged add writes the mark on its line, the
    /// mark survives a sidecar rebuild, the index and search show it,
    /// and the linter accepts the line.
    #[test]
    fn the_web_mark_survives_approval_and_a_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        let open = || {
            MemoryStore::open(
                root.clone(),
                tmp.path().join("g"),
                Arc::new(crate::SessionStore::open(std::path::Path::new(":memory:")).unwrap()),
            )
        };
        let store = open();
        let mut ops = vec![
            Op::Add {
                file: "gotchas.md".into(),
                text: "the retry limit is 7".into(),
                source: Some("41".into()),
                evidence: Vec::new(),
            },
            Op::Add {
                file: "gotchas.md".into(),
                text: "use the staging bucket".into(),
                source: None,
                evidence: Vec::new(),
            },
        ];
        mark_web(&mut ops);
        store.apply(&ops, 600).unwrap();
        store
            .apply(
                &[Op::Add {
                    file: "gotchas.md".into(),
                    text: "run the slow tests on fridays".into(),
                    source: Some(CORRECTION_SOURCE.into()),
                    evidence: Vec::new(),
                }],
                600,
            )
            .unwrap();
        let text = std::fs::read_to_string(root.join("gotchas.md")).unwrap();
        assert!(
            text.contains("the retry limit is 7 [source: 41, web; added: "),
            "{text}"
        );
        assert!(
            text.contains("use the staging bucket [source: web; added: "),
            "{text}"
        );

        // A fresh sidecar, built from the files alone.
        let rebuilt = open();
        rebuilt.sync().unwrap();
        let origins: Vec<(String, Origin)> = rebuilt
            .scan()
            .into_iter()
            .map(|entry| (entry.text.clone(), entry.origin()))
            .collect();
        assert!(origins.contains(&("the retry limit is 7".into(), Origin::Web)));
        assert!(origins.contains(&("run the slow tests on fridays".into(), Origin::Correction)));
        assert_eq!(rebuilt.search("retry", 5).unwrap()[0].origin, Origin::Web);
        let index = rebuilt.render_index(600);
        assert!(
            index.contains("the retry limit is 7 [from: web, verify]"),
            "{index}"
        );
        assert!(
            index.contains("run the slow tests on fridays [from: correction]"),
            "{index}"
        );
        assert!(lint_tier(&root, Tier::Project, None).is_empty());
    }

    /// #47: a procedure's text names the shared area, the commands and
    /// the check; its origin reads as verified.
    #[test]
    fn a_verified_procedure_reads_from_what_was_observed() {
        let files = |list: &[&str]| list.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        assert_eq!(
            procedure_text(
                "./scripts/build.sh test",
                &["cargo test -p gertie --test chat_input".into()],
                &files(&["gertie/src/chat/turn.rs", "gertie/src/chat/panes.rs"]),
            ),
            "after edits to gertie/src/chat/, `cargo test -p gertie --test chat_input` and the \
             project check `./scripts/build.sh test` passed"
        );
        assert_eq!(
            procedure_text("make check", &["make check".into()], &files(&["src/a.rs"])),
            "after edits to src/a.rs, the project check `make check` passed"
        );
        assert_eq!(
            procedure_text("make check", &[], &files(&["README.md", "src/a.rs"])),
            "after edits to README.md, src/a.rs, the project check `make check` passed"
        );
        assert_eq!(Origin::of(Some(VERIFIED_SOURCE)), Origin::Verified);
        assert_eq!(Origin::of(Some("verified, web")), Origin::Verified);
    }

    /// #49: every reviewed op is a row against its proposer; the stats
    /// count each proposer's last N, survive a reopen of the session
    /// store, and judge only with enough reviews.
    #[test]
    fn review_verdicts_are_kept_per_proposer() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("sessions.db");
        let open = || {
            MemoryStore::open(
                tmp.path().join("p"),
                tmp.path().join("g"),
                Arc::new(crate::SessionStore::open(&db).unwrap()),
            )
        };
        let add = |source: Option<&str>| Op::Add {
            file: "gotchas.md".into(),
            text: "x".into(),
            source: source.map(str::to_string),
            evidence: Vec::new(),
        };
        {
            let store = open();
            assert!(store.review_stats(50).is_empty());
            // A card of two ops, approved: two rows.
            store
                .record_review(
                    "ppq/cheap",
                    &[add(None), Op::Archive { id: "p1".into() }],
                    false,
                    Verdict::Edited,
                )
                .unwrap();
            for _ in 0..10 {
                store
                    .record_review("ppq/cheap", &[add(None)], false, Verdict::Rejected)
                    .unwrap();
            }
            store
                .record_review(
                    "gertie",
                    &[add(Some(VERIFIED_SOURCE))],
                    false,
                    Verdict::Approved,
                )
                .unwrap();
        }
        let store = open();
        let stats = store.review_stats(50);
        assert_eq!(
            stats,
            vec![
                ReviewStats {
                    proposer: "ppq/cheap".into(),
                    approved: 2,
                    reviewed: 12,
                    edited: 2
                },
                ReviewStats {
                    proposer: "gertie".into(),
                    approved: 1,
                    reviewed: 1,
                    edited: 0
                },
            ]
        );
        assert!(stats[0].mostly_rejected() && stats[0].percent() == 16);
        assert!(!stats[1].mostly_rejected(), "one review says nothing");
        // The window keeps the latest: the last 5 are all rejections.
        assert_eq!(store.review_stats(5)[0].approved, 0);
        // Doctor reads the same through the session store alone.
        let session = crate::SessionStore::open(&db).unwrap();
        assert_eq!(review_stats(&session, 50), stats);
        // Kinds and origins as recorded.
        assert_eq!(
            review_kind(&add(Some(CORRECTION_SOURCE)), false),
            ("add", "correction")
        );
        assert_eq!(review_kind(&add(None), true), ("add", "web"));
        assert_eq!(
            review_kind(&Op::Archive { id: "p1".into() }, false),
            ("archive", "extracted")
        );
    }

    /// #89: two projects over one session store each see their own
    /// entries and the shared global tier, ids may repeat across them,
    /// and one's sync never removes the other's rows.
    #[test]
    fn projects_sharing_a_session_store_keep_their_own_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = Arc::new(crate::SessionStore::open(&tmp.path().join("s.db")).unwrap());
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("prefs.md"),
            "# Prefs\n\n- [g1] helpful=0 harmful=0 the user likes short answers about widgets [source: hand; added: 2026-11-01]\n",
        )
        .unwrap();
        let project = |name: &str, text: &str| {
            let root = tmp.path().join(name).join(".gertie/memory");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("gotchas.md"),
                format!("# Gotchas\n\n- [p1] helpful=0 harmful=0 {text} [source: hand; added: 2026-11-01]\n"),
            )
            .unwrap();
            MemoryStore::open(root, global.clone(), sessions.clone())
        };
        let alpha = project("alpha", "alpha widgets build with make");
        let beta = project("beta", "beta widgets build with cargo");
        alpha.sync().unwrap();
        beta.sync().unwrap();
        // Alpha synced first; beta's sync must not have removed it.
        let texts = |store: &MemoryStore| {
            let mut texts: Vec<String> = store
                .search("widgets", 10)
                .unwrap()
                .into_iter()
                .map(|hit| hit.text)
                .collect();
            texts.sort();
            texts
        };
        assert_eq!(
            texts(&alpha),
            vec![
                "alpha widgets build with make",
                "the user likes short answers about widgets"
            ]
        );
        assert_eq!(
            texts(&beta),
            vec![
                "beta widgets build with cargo",
                "the user likes short answers about widgets"
            ]
        );
        // A change in one project leaves the other as it was.
        std::fs::remove_file(tmp.path().join("beta/.gertie/memory/gotchas.md")).unwrap();
        beta.sync().unwrap();
        alpha.sync().unwrap();
        assert_eq!(texts(&alpha).len(), 2);
        assert_eq!(
            texts(&beta),
            vec!["the user likes short answers about widgets"]
        );
        assert_eq!(
            alpha.valid_entries("2026-12-01").unwrap().len(),
            2,
            "valid_entries reads only alpha's and the global rows"
        );
    }

    /// A sidecar from before #89 (rows keyed by id alone) is dropped
    /// and rebuilt from the files on the next sync.
    #[test]
    fn an_unrooted_sidecar_is_rebuilt() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE memories (id TEXT PRIMARY KEY, tier TEXT NOT NULL,
                     file TEXT NOT NULL, content TEXT NOT NULL, helpful INTEGER NOT NULL DEFAULT 0,
                     harmful INTEGER NOT NULL DEFAULT 0, source_session TEXT, added_at TEXT,
                     valid_until TEXT, retrieved_at TEXT, superseded_by TEXT);
                 CREATE VIRTUAL TABLE memories_fts USING fts5(content, id UNINDEXED, tier UNINDEXED);
                 CREATE TABLE memory_files (path TEXT PRIMARY KEY, hash TEXT NOT NULL);
                 CREATE TABLE memory_links (from_id TEXT NOT NULL, to_id TEXT NOT NULL,
                     relation TEXT NOT NULL, PRIMARY KEY (from_id, to_id, relation));
                 INSERT INTO memories (id, tier, file, content) VALUES ('p1', 'project', 'a.md', 'x');
                 INSERT INTO memory_files (path, hash) VALUES ('/elsewhere/a.md', 'h');
                 INSERT INTO memory_links VALUES ('p1', 'p2', 'relates_to');",
            )
            .unwrap();
        migrate(&connection).unwrap();
        // Twice is a no-op.
        migrate(&connection).unwrap();
        let count = |sql: &str| -> i64 { connection.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM memories"), 0);
        assert_eq!(count("SELECT count(*) FROM memory_files"), 0);
        assert_eq!(
            count("SELECT count(*) FROM pragma_table_info('memories') WHERE name = 'root'"),
            1
        );
        // Old links stay for the one-time move into the files.
        assert_eq!(
            count("SELECT count(*) FROM memory_links WHERE root IS NULL"),
            1
        );
    }

    /// #90: an add goes to the nested project all its evidence lies in,
    /// with the evidence rewritten; anything else stays here.
    #[test]
    fn an_add_goes_to_the_project_its_evidence_is_in() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().to_path_buf();
        for project in ["projects/a", "projects/b"] {
            std::fs::create_dir_all(workspace.join(project).join(".gertie/memory")).unwrap();
        }
        std::fs::create_dir_all(workspace.join("projects/c/src")).unwrap();
        std::fs::create_dir_all(workspace.join(".gertie/memory")).unwrap();
        let paths = |list: &[&str]| list.iter().map(|path| path.to_string()).collect::<Vec<_>>();
        assert_eq!(
            nested_destination(
                &workspace,
                &paths(&["projects/a/src/x.rs", "projects/a/Cargo.toml"])
            ),
            Some((
                workspace.join("projects/a"),
                paths(&["src/x.rs", "Cargo.toml"])
            ))
        );
        for stays in [
            paths(&["projects/a/src/x.rs", "projects/b/src/y.rs"]),
            paths(&["projects/c/src/z.rs"]),
            paths(&["README.md"]),
            Vec::new(),
        ] {
            assert_eq!(nested_destination(&workspace, &stays), None, "{stays:?}");
        }
        assert_eq!(
            nearest_project(&workspace.join("projects/c/src"), Some(&workspace)),
            Some(workspace.clone())
        );
        assert_eq!(
            project_label(&workspace, &workspace.join("projects/a")),
            "projects/a"
        );

        let add = |text: &str, evidence: &[&str]| Op::Add {
            file: "gotchas.md".into(),
            text: text.into(),
            source: None,
            evidence: paths(evidence),
        };
        let ops = vec![
            add("a fact", &["projects/a/src/x.rs"]),
            add("b fact", &["projects/b/src/y.rs"]),
            add("here", &[]),
            Op::Archive { id: "p9".into() },
        ];
        let (own, nested) = route_ops(&workspace, &ops);
        assert_eq!(own.len(), 2, "the bare add and the archive stay");
        assert_eq!(nested.len(), 2);
        assert!(
            matches!(&nested[0].1[0], Op::Add { evidence, .. } if evidence == &paths(&["src/x.rs"]))
        );
        // A supersede paired with the batch's one add keeps it here.
        let (own, nested) = route_ops(
            &workspace,
            &[
                add("a fact", &["projects/a/src/x.rs"]),
                Op::Supersede {
                    id: "p1".into(),
                    by: None,
                },
            ],
        );
        assert_eq!((own.len(), nested.len()), (2, 0));
    }

    /// Applied through the project's store, a routed add lands in that
    /// project's file with evidence its own store can check.
    #[test]
    fn a_routed_add_is_written_where_it_belongs() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        let project = workspace.join("projects/a");
        std::fs::create_dir_all(project.join(".gertie/memory")).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/x.rs"), "fn x() {}\n").unwrap();
        std::fs::create_dir_all(workspace.join(".gertie/memory")).unwrap();
        let store = MemoryStore::open(
            workspace.join(".gertie/memory"),
            tmp.path().join("global"),
            Arc::new(crate::SessionStore::open(Path::new(":memory:")).unwrap()),
        );
        let (own, nested) = route_ops(
            &workspace,
            &[Op::Add {
                file: "gotchas.md".into(),
                text: "x is generated".into(),
                source: Some("12".into()),
                evidence: vec!["projects/a/src/x.rs".into()],
            }],
        );
        assert!(own.is_empty());
        let (dir, ops) = &nested[0];
        store.for_project(dir).apply(ops, 600).unwrap();
        let written = std::fs::read_to_string(project.join(".gertie/memory/gotchas.md")).unwrap();
        assert!(
            written.contains("x is generated [evidence: src/x.rs@"),
            "{written}"
        );
        assert!(
            store.scan().is_empty(),
            "nothing in the workspace's own tier"
        );
        let theirs = store.for_project(dir);
        assert!(theirs.scan()[0].evidence.iter().all(|cited| {
            theirs.changed_evidence(&theirs.scan()[0]).is_empty() && cited.path == "src/x.rs"
        }));
    }

    #[test]
    fn correction_origin_survives_stamp_session_with_helpful_vote_and_label() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        let mut ops = vec![Op::Add {
            file: "preferences.md".into(),
            text: "Prefer short answers".into(),
            source: Some(CORRECTION_SOURCE.into()),
            evidence: Vec::new(),
        }];
        stamp_session(&mut ops, 34);
        let report = store.apply(&ops, 1024).expect("apply correction");
        assert_eq!(
            report.added.len(),
            1,
            "apply wrote the correction: {report:?}"
        );
        let entries = store.scan();
        let entry = entries
            .iter()
            .find(|e| e.id == report.added[0])
            .expect("entry present");
        assert_eq!(entry.origin(), Origin::Correction);
        assert_eq!(
            entry.helpful, 1,
            "correction starts one vote up after stamping"
        );
    }

    #[test]
    fn clean_false_rechecks_runs_per_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let shared_sessions =
            Arc::new(crate::SessionStore::open(&db_dir.path().join("sessions.db")).unwrap());
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(tmp.path().join(name)).unwrap();
            std::fs::write(
                tmp.path().join(name).join("gotchas.md"),
                concat!(
                    "- [p1] helpful=0 harmful=0 corrected fact [source: 9] [superseded by: p9]\n",
                    "- [p2] helpful=0 harmful=0 other fact [source: 9]\n",
                    "- [p3] helpful=0 harmful=0 false recheck [recheck: p2] [source: 34, web]\n",
                    "- [p4] helpful=0 harmful=0 link recheck [links: builds_on p1] [recheck: p1] [source: session]\n",
                    "- [p5] helpful=0 harmful=0 sibling recheck [recheck: p2] [source: 9, web]\n",
                ),
            )
            .unwrap();
        }
        let store_a = MemoryStore::open(
            tmp.path().join("alpha"),
            global.clone(),
            shared_sessions.clone(),
        );
        store_a.sync().unwrap();
        // Second store on a different project root sharing sessions.db must
        // still run its own cleanup (per-root migration marker).
        let store_b = MemoryStore::open(tmp.path().join("beta"), global, shared_sessions);
        store_b.sync().unwrap();

        for store in [&store_a, &store_b] {
            let entries = store.scan();
            let get = |id: &str| entries.iter().find(|e| e.id == id).unwrap();
            assert!(get("p3").recheck.is_empty(), "unrelated false flag dropped");
            assert_eq!(get("p4").recheck, vec!["p1"], "link recheck kept");
            assert_eq!(
                get("p5").recheck,
                vec!["p2"],
                "live same-session recheck kept"
            );
        }
    }

    #[test]
    fn promotion_undo_window_counts_only_seven_day_undo_on_that_application() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _session) = store_with_roots(&tmp);
        let root = store.root(Tier::Project).to_string_lossy().into_owned();
        store.store.with_connection(|c| {
            for (eid, applied, undone) in [
                ("p201", "2027-01-10T09:00:00.000Z", Some("2027-01-20T09:00:00.000Z")),
                ("p202", "2027-01-10T09:00:00.000Z", Some("2027-01-15T09:00:00.000Z")),
            ] {
                c.execute(
                    "INSERT INTO memory_autoapplied (session_id, root, kind, entry_id, applied_at, undone_at, detail, op) \
                     VALUES (1, ?1, 'add', ?2, ?3, ?4, '', '{}')",
                    rusqlite::params![root, eid, applied, undone],
                )?;
            }
            Ok::<(), rusqlite::Error>(())
        }).unwrap();
        let got = store.promotion_inputs_at("2027-01-30").unwrap();
        assert_eq!(got.2, 2, "two distinct trials: {got:?}");
        assert_eq!(got.3, 1, "only the within-week undo counts as bad: {got:?}");
    }
}
