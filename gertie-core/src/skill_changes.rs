//! Skill changes: the record of every proposed change to a skill, and the
//! only writer for skill files (#123).
//!
//! Skills are Markdown, and content history alone cannot say why a procedure
//! changed, which session justified it, or whether a proposal was accepted. This
//! module keeps that story beside the sidecar's other tables and owns the write
//! path, so no other code writes a skill file behind the record's back.
//!
//! Shape of a change:
//!
//! - [`SkillChangeStore::begin`] captures the prior bytes of every file the
//!   change will touch, stores the proposed bytes it was given, and inserts a
//!   `proposed` row.
//! - [`SkillChangeStore::settle`] records the human's verdict on that row.
//! - [`SkillChangeStore::apply`] writes the stored proposed bytes, then records
//!   the hashes it actually wrote. A write that fails partway is taken back, so
//!   a skill is never left half changed.
//! - [`SkillChangeStore::rollback`] puts the prior bytes back, and refuses when
//!   the file moved since apply rather than clobbering a hand edit.
//!
//! Prior and proposed bytes are content-addressed by full sha256 under
//! `<dir>/objects/`, a sibling of the snapshot store's own objects, so the
//! bytes `apply` writes are the ones `begin` stored rather than a second copy.
//! Not the snapshot store itself:
//! `SnapshotStore::prune` in `gertie-core/src/snapshot.rs` is session-scoped and
//! `SnapshotStore::restore_under` refuses to write outside a workspace root,
//! while a user-level skill lives outside every workspace.
//!
//! Hashing is per file, never per directory. `materialize_builtin_skills` in
//! `gertie/src/bootstrap.rs` rewrites the writing skill's `voice.md` cache on
//! every launch, so a directory hash would churn under a change that touched
//! nothing, and a rollback would read the churn as a hand edit.
//!
//! A row outlives the session that justified it. The session rides `source_ref`
//! as text with no foreign key. `SessionStore::delete_session` in
//! `gertie-core/src/lib.rs` clears it, since session ids are used again, and
//! leaves the chat's last title in `source_title` as the citation. Only the bytes of a
//! rejected proposal are ever dropped, by [`SkillChangeStore::retain_rejected`];
//! an applied change keeps what a rollback needs.
//!
//! Built-in materialization stays outside the record. `materialize_skill` is
//! write-if-absent at launch, with no session and no human verdict to record, so
//! it is not a change; this API is the only writer for a change to a skill.

use crate::SessionStore;
use crate::memory::Verdict;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The largest skill file the record reads or writes. Skills are Markdown;
/// anything past this is not one.
const MAX_SKILL_FILE: u64 = 4 * 1024 * 1024;

/// The file that makes a directory a skill.
const SKILL_FILE: &str = "SKILL.md";

/// Objects younger than this survive retention whatever the rows say, same
/// story as the snapshot store's prune: `begin` writes the object before its
/// row, and a concurrent begin must not lose one.
const YOUNG_OBJECT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Identifies one change set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChangeId(pub i64);

impl std::fmt::Display for ChangeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Which of the two skill roots a change targets. The sidecar is shared across
/// workspaces, so `root` keys the record and the scope only says what kind of
/// root it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::User => "user",
        }
    }

    fn from_name(name: &str) -> Scope {
        if name == "user" {
            Scope::User
        } else {
            Scope::Project
        }
    }
}

/// Where a proposal came from. The kind says how to read `source_ref`: a
/// session id, a path, a URL, or nothing at all for a hand edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Session,
    Document,
    Url,
    Hand,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Session => "session",
            SourceKind::Document => "document",
            SourceKind::Url => "url",
            SourceKind::Hand => "hand",
        }
    }

    fn from_name(name: &str) -> SourceKind {
        match name {
            "document" => SourceKind::Document,
            "url" => SourceKind::Url,
            "hand" => SourceKind::Hand,
            _ => SourceKind::Session,
        }
    }
}

/// A skills root: one directory holding one directory per skill, the same two
/// roots `gertie_tools::skills::discover` reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRoot {
    pub scope: Scope,
    pub path: PathBuf,
}

impl SkillRoot {
    /// `<workspace>/.gertie/skills`.
    pub fn project(workspace: &Path) -> Self {
        Self {
            scope: Scope::Project,
            path: workspace.join(".gertie/skills"),
        }
    }

    /// `<config dir>/skills`, beside `config.toml`.
    pub fn user(config_dir: &Path) -> Self {
        Self {
            scope: Scope::User,
            path: config_dir.join("skills"),
        }
    }

    /// The key the record is stored under. The path is kept as the caller
    /// gives it, so every caller of one root passes the same absolute path.
    fn key(&self) -> String {
        self.path.display().to_string()
    }

    /// The directory holding `skill`, checked as a slug so a name cannot walk
    /// out of the root. Same rule `parse_skill` in `gertie-tools/src/skills.rs`
    /// applies.
    pub fn skill_dir(&self, skill: &str) -> Result<PathBuf, SkillChangeError> {
        let ok = !skill.is_empty()
            && !skill.chars().next().is_some_and(|c| c.is_ascii_digit())
            && skill
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Err(SkillChangeError::BadSkill(skill.to_string()));
        }
        Ok(self.path.join(skill))
    }

    /// Refuses a target with a symlink anywhere from the root down. For a
    /// project that includes `.gertie/skills` itself, which a model can
    /// plant; the user's own root may be a link, as dotfiles often are.
    fn refuse_links(&self, target: &Path) -> Result<(), SkillChangeError> {
        let trusted = match self.scope {
            Scope::Project => self.path.ancestors().nth(2).unwrap_or(&self.path),
            Scope::User => &self.path,
        };
        for part in target
            .ancestors()
            .take_while(|part| *part != trusted && part.starts_with(trusted))
        {
            if std::fs::symlink_metadata(part).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(SkillChangeError::Linked(part.display().to_string()));
            }
        }
        Ok(())
    }
}

/// One change set: what was proposed, by whom, why, and how it ended.
#[derive(Clone, Debug)]
pub struct Change {
    pub id: ChangeId,
    pub root: SkillRoot,
    pub skill: String,
    /// What asked for the change: "learn", "extract", "hand".
    pub origin: String,
    pub source_kind: SourceKind,
    /// A session id, a path or a URL, read per `source_kind`.
    pub source_ref: Option<String>,
    /// The citation a person reads, kept after the session is gone.
    pub source_title: Option<String>,
    pub reason: String,
    /// The model or endpoint that proposed it.
    pub proposer: String,
    pub outcome: Outcome,
    pub proposed_at: String,
    pub reviewed_at: Option<String>,
    pub rolled_back_at: Option<String>,
    /// Set just before `apply` writes, counting up: an apply was begun, and
    /// when, against the others. None before, and again once a failed apply
    /// was taken back.
    pub apply_order: Option<i64>,
    pub files: Vec<ChangeFile>,
}

impl Change {
    /// Whether `apply` wrote bytes for any file of this change. Derived from
    /// the recorded after-hashes, never from a separate flag, so a partial
    /// apply reads as applied for exactly the files that landed.
    pub fn is_applied(&self) -> bool {
        self.files.iter().any(|file| file.after_hash.is_some())
    }

    pub fn is_rolled_back(&self) -> bool {
        self.rolled_back_at.is_some()
    }

    /// Whether `other` was saved over this change, so it has to be rolled
    /// back first: it wrote one of the same files, or it added to a skill that
    /// this change created.
    pub fn is_under(&self, other: &Change) -> bool {
        let order = |change: &Change| (change.apply_order.unwrap_or(0), change.id.0);
        let created = self
            .files
            .iter()
            .any(|file| file.path == SKILL_FILE && file.before_hash.is_none());
        self.skill == other.skill
            && self.root.path == other.root.path
            && other.is_applied()
            && !other.is_rolled_back()
            && order(other) > order(self)
            && (created
                || other
                    .files
                    .iter()
                    .any(|file| self.files.iter().any(|own| own.path == file.path)))
    }

    /// The session this change came from, when it came from one.
    pub fn source_session(&self) -> Option<crate::SessionId> {
        if self.source_kind != SourceKind::Session {
            return None;
        }
        self.source_ref
            .as_deref()?
            .parse()
            .ok()
            .map(crate::SessionId)
    }
}

/// One file of a change set. `before_*` answer None for a file that did not
/// exist when the change began (a creation), `after_hash` answers None until
/// apply writes the file.
#[derive(Clone, Debug)]
pub struct ChangeFile {
    pub path: String,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    /// The object holding the prior bytes, under the store's `objects` dir.
    pub before_blob: Option<String>,
    /// The hash of the proposed bytes, as `begin` recorded them.
    pub proposed_hash: Option<String>,
    /// The object holding the proposed bytes, under the store's `objects` dir.
    pub proposed_blob: Option<String>,
    /// The hash of the bytes the human was shown at review time, when the
    /// review surface recorded them. `apply` refuses bytes that differ.
    pub reviewed_hash: Option<String>,
}

/// The verdict recorded on a change. Same vocabulary as the memory review
/// record, minus `proposed`, which is the state before anyone answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Proposed,
    Approved,
    Edited,
    Rejected,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Proposed => "proposed",
            Outcome::Approved => "approved",
            Outcome::Edited => "edited",
            Outcome::Rejected => "rejected",
        }
    }

    fn from_name(name: &str) -> Outcome {
        match name {
            "approved" => Outcome::Approved,
            "edited" => Outcome::Edited,
            "rejected" => Outcome::Rejected,
            _ => Outcome::Proposed,
        }
    }
}

/// What one [`SkillChangeStore::begin`] needs. `files` is every file the change
/// set will touch, as the sanitized bytes to write: a workspace-free relative
/// path inside the skill's directory and the content that would land there.
#[derive(Clone, Debug)]
pub struct ChangeRequest {
    pub root: SkillRoot,
    pub skill: String,
    pub origin: String,
    pub source_kind: SourceKind,
    pub source_ref: Option<String>,
    pub source_title: Option<String>,
    pub reason: String,
    pub proposer: String,
    pub files: Vec<ProposedFile>,
}

impl ChangeRequest {
    /// Cites a session as the source, the common case for #119's `/learn`.
    pub fn with_session(mut self, session: crate::SessionId, title: &str) -> Self {
        self.source_kind = SourceKind::Session;
        self.source_ref = Some(session.0.to_string());
        self.source_title = Some(title.to_string());
        self
    }
}

/// What [`SkillChangeStore::retain_rejected`] dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Rejected file rows whose blob reference was cleared.
    pub rows: usize,
    /// Object files unlinked because no row names them.
    pub objects: usize,
    pub bytes: u64,
}

#[derive(Debug)]
pub enum SkillChangeError {
    Io(std::io::Error),
    Db(rusqlite::Error),
    /// The skill name is not a slug, so it cannot name a directory.
    BadSkill(String),
    /// A file path is absolute, holds a `..`, or isn't written plainly.
    BadPath(String),
    /// One change names the path both as a file and as a folder.
    PathClash(String),
    /// The change would leave files in a skill that has no SKILL.md.
    NoSkillFile(String),
    /// The skill, its directory or a file in it is a symlink, so a write
    /// could land somewhere else.
    Linked(String),
    /// A file is larger than [`MAX_SKILL_FILE`].
    TooLarge {
        path: String,
        bytes: u64,
    },
    UnknownChange(ChangeId),
    UnknownFile {
        change: ChangeId,
        path: String,
    },
    /// `apply` before anyone settled the change.
    NotSettled(ChangeId),
    /// `apply` on a change the human refused.
    Rejected(ChangeId),
    AlreadySettled(ChangeId),
    AlreadyApplied(ChangeId),
    AlreadyRolledBack(ChangeId),
    /// `rollback` on a change that never wrote anything.
    NotApplied(ChangeId),
    /// `rollback` on a change a later one was saved over.
    LaterFirst(ChangeId),
    /// The file changed on disk since the change was proposed, so the diff
    /// the human read is stale and apply would clobber an edit.
    MovedSinceProposed {
        path: String,
    },
    /// The bytes at apply differ from the ones the human reviewed.
    ChangedSinceReview {
        path: String,
    },
    /// The file changed on disk since apply, so a rollback would clobber a
    /// hand edit. Nothing is written.
    Edited {
        path: String,
    },
    /// The stored bytes are gone from the object store, or damaged.
    MissingBlob {
        path: String,
    },
}

impl From<std::io::Error> for SkillChangeError {
    fn from(error: std::io::Error) -> Self {
        SkillChangeError::Io(error)
    }
}

impl From<rusqlite::Error> for SkillChangeError {
    fn from(error: rusqlite::Error) -> Self {
        SkillChangeError::Db(error)
    }
}

impl std::fmt::Display for SkillChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SkillChangeError::Io(error) => write!(f, "{error}"),
            SkillChangeError::Db(error) => write!(f, "{error}"),
            SkillChangeError::BadSkill(skill) => write!(f, "`{skill}` is not a skill slug"),
            SkillChangeError::BadPath(path) => {
                write!(f, "`{path}` is not a plain path inside the skill")
            }
            SkillChangeError::PathClash(path) => {
                write!(f, "`{path}` can't be both a file and a folder")
            }
            SkillChangeError::NoSkillFile(skill) => {
                write!(f, "the skill `{skill}` no longer has a SKILL.md")
            }
            SkillChangeError::Linked(path) => {
                write!(
                    f,
                    "`{path}` is a symlink; skills are not written through links"
                )
            }
            SkillChangeError::TooLarge { path, bytes } => {
                write!(f, "`{path}` is {bytes} bytes, past the skill file cap")
            }
            SkillChangeError::UnknownChange(id) => write!(f, "no skill change {id}"),
            SkillChangeError::UnknownFile { change, path } => {
                write!(f, "change {change} has no file `{path}`")
            }
            SkillChangeError::NotSettled(id) => {
                write!(f, "change {id} has no verdict yet; settle it first")
            }
            SkillChangeError::Rejected(id) => {
                write!(f, "change {id} was rejected; nothing is written")
            }
            SkillChangeError::AlreadySettled(id) => write!(f, "change {id} is already settled"),
            SkillChangeError::AlreadyApplied(id) => write!(f, "change {id} is already applied"),
            SkillChangeError::AlreadyRolledBack(id) => {
                write!(f, "change {id} is already rolled back")
            }
            SkillChangeError::NotApplied(id) => {
                write!(f, "change {id} wrote nothing to roll back")
            }
            SkillChangeError::LaterFirst(later) => {
                write!(
                    f,
                    "change {later} was saved over it; roll that one back first"
                )
            }
            SkillChangeError::MovedSinceProposed { path } => write!(
                f,
                "`{path}` changed on disk since this was proposed; refusing to overwrite it"
            ),
            SkillChangeError::ChangedSinceReview { path } => {
                write!(f, "`{path}` is not what was reviewed; refusing to write")
            }
            SkillChangeError::Edited { path } => write!(
                f,
                "`{path}` changed on disk since the change was applied; refusing to overwrite it"
            ),
            SkillChangeError::MissingBlob { path } => {
                write!(f, "the stored bytes of `{path}` are gone or damaged")
            }
        }
    }
}

impl std::error::Error for SkillChangeError {}

/// One file's captured prior bytes and stored proposed bytes, between the
/// object writes and the row insert in [`SkillChangeStore::begin`].
struct CapturedFile {
    path: String,
    before_hash: Option<String>,
    before_blob: Option<String>,
    proposed_hash: String,
    proposed_blob: String,
}

/// The skill change record, over the shared sidecar. One store per process is
/// enough; `open` reads nothing and creates only the objects directory.
pub struct SkillChangeStore {
    objects: PathBuf,
    store: Arc<SessionStore>,
}

impl SkillChangeStore {
    /// Opens the store rooted at `dir`, typically
    /// `~/.local/share/gertie/skill-changes`. The tables ride `sessions.db`,
    /// created by [`migrate`] at `SessionStore::open` time.
    pub fn open(dir: &Path, store: Arc<SessionStore>) -> Result<Self, SkillChangeError> {
        let objects = dir.join("objects");
        std::fs::create_dir_all(&objects)?;
        Ok(Self { objects, store })
    }

    /// Where the content-addressed prior and proposed bytes live.
    pub fn objects_dir(&self) -> &Path {
        &self.objects
    }

    /// Captures the prior bytes of every file in the request, stores the
    /// proposed bytes the caller computed, and opens a `proposed` change set.
    /// Reads and object writes happen before the lock, so only the row inserts
    /// hold it.
    pub fn begin(&self, request: &ChangeRequest) -> Result<ChangeId, SkillChangeError> {
        let skill_dir = request.root.skill_dir(&request.skill)?;
        check_paths(&request.files)?;
        let mut paths: Vec<String> = Vec::new();
        let mut prior: Vec<CapturedFile> = Vec::new();
        for file in &request.files {
            let path = &file.path;
            let target = skill_file(&skill_dir, path)?;
            request.root.refuse_links(&target)?;
            if paths.iter().any(|known| known == path) {
                continue;
            }
            let captured = match capture(&target)? {
                Some((hash, bytes)) => {
                    let blob = self.write_object(&hash, &bytes)?;
                    (Some(hash), Some(blob))
                }
                None => (None, None),
            };
            // The proposed bytes are content-addressed too, by the same rule:
            // a proposal equal to the prior bytes costs one object, not two.
            let proposed_bytes = file.content.as_bytes();
            if proposed_bytes.len() as u64 > MAX_SKILL_FILE {
                return Err(SkillChangeError::TooLarge {
                    path: path.clone(),
                    bytes: proposed_bytes.len() as u64,
                });
            }
            let proposed_hash = sha256(proposed_bytes);
            let proposed_blob = self.write_object(&proposed_hash, proposed_bytes)?;
            paths.push(path.clone());
            prior.push(CapturedFile {
                path: path.clone(),
                before_hash: captured.0,
                before_blob: captured.1,
                proposed_hash,
                proposed_blob,
            });
        }
        let id = self.store.with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            transaction.execute(
                "INSERT INTO skill_changes
                     (root, scope, skill, origin, source_kind, source_ref, source_title,
                      reason, proposer, outcome)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'proposed')",
                rusqlite::params![
                    request.root.key(),
                    request.root.scope.as_str(),
                    request.skill,
                    request.origin,
                    request.source_kind.as_str(),
                    request.source_ref,
                    request.source_title,
                    request.reason,
                    request.proposer,
                ],
            )?;
            let id = ChangeId(transaction.last_insert_rowid());
            for file in &prior {
                transaction.execute(
                    "INSERT INTO skill_change_files
                         (change_id, path, before_hash, before_blob, proposed_hash, proposed_blob)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        id.0,
                        file.path,
                        file.before_hash,
                        file.before_blob,
                        file.proposed_hash,
                        file.proposed_blob
                    ],
                )?;
            }
            transaction.commit()?;
            Ok::<ChangeId, SkillChangeError>(id)
        })?;
        Ok(id)
    }

    /// Records the human's verdict on a proposed change. One verdict per
    /// change: the record is history, so a second answer is refused rather
    /// than overwriting the first. The exception is a yes that never reached
    /// the disk, which can still be let go: a save that can't succeed would
    /// otherwise wait forever.
    pub fn settle(&self, id: ChangeId, verdict: Verdict) -> Result<(), SkillChangeError> {
        let outcome = match verdict {
            Verdict::Approved => Outcome::Approved,
            Verdict::Edited => Outcome::Edited,
            Verdict::Rejected => Outcome::Rejected,
        };
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        let unsaved = matches!(change.outcome, Outcome::Approved | Outcome::Edited)
            && !change.is_applied()
            && !change.is_rolled_back();
        if change.outcome != Outcome::Proposed && !(unsaved && outcome == Outcome::Rejected) {
            return Err(SkillChangeError::AlreadySettled(id));
        }
        if unsaved && change.apply_order.is_some() {
            self.take_back(&change)?;
        }
        self.store.with_connection(|connection| {
            // The outcome it was read with, so two answers can't both land.
            let settled = connection.execute(
                "UPDATE skill_changes
                 SET outcome = ?2, apply_order = NULL,
                     reviewed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id = ?1 AND outcome = ?3",
                rusqlite::params![id.0, outcome.as_str(), change.outcome.as_str()],
            )?;
            if settled == 0 {
                return Err(SkillChangeError::AlreadySettled(id));
            }
            Ok(())
        })
    }

    /// Undoes an apply that was cut off, by a crash or by a failure it could
    /// not take back itself: a file still holding the proposed bytes gets its
    /// prior ones. One edited since is the user's, and stays.
    fn take_back(&self, change: &Change) -> Result<(), SkillChangeError> {
        let skill_dir = change.root.skill_dir(&change.skill)?;
        for file in &change.files {
            let target = skill_file(&skill_dir, &file.path)?;
            change.root.refuse_links(&target)?;
            let current = capture(&target)?.map(|(hash, _)| hash);
            if current.is_some() && current == file.proposed_hash && current != file.before_hash {
                put(&target, self.prior(file)?.as_deref(), &skill_dir)?;
            }
        }
        Ok(())
    }

    /// Records the hash of the bytes the human was shown for one file, as the
    /// review surface renders the diff. `apply` then refuses bytes that differ,
    /// so what landed is what was read.
    pub fn mark_reviewed(
        &self,
        id: ChangeId,
        path: &str,
        bytes: &[u8],
    ) -> Result<(), SkillChangeError> {
        let hash = sha256(bytes);
        self.store.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE skill_change_files SET reviewed_hash = ?3
                 WHERE change_id = ?1 AND path = ?2",
                rusqlite::params![id.0, path, hash],
            )?;
            if changed == 0 {
                return Err(SkillChangeError::UnknownFile {
                    change: id,
                    path: path.to_string(),
                });
            }
            Ok(())
        })
    }

    /// Whether `apply` could write this change now, everything but the
    /// verdict: asked before one is given, so a yes that can't be kept is
    /// never recorded.
    pub fn check(&self, id: ChangeId) -> Result<(), SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        self.writes(&change).map(|_| ())
    }

    /// Every write an apply makes, in order, resolved and checked before the
    /// first. The bytes come from the store, so what lands is exactly what
    /// `begin` recorded, not a second copy from the caller.
    fn writes(&self, change: &Change) -> Result<Vec<Step>, SkillChangeError> {
        let skill_dir = change.root.skill_dir(&change.skill)?;
        let mut steps = Vec::new();
        for file in &change.files {
            let target = skill_file(&skill_dir, &file.path)?;
            change.root.refuse_links(&target)?;
            let Some(bytes) = self.proposed_bytes(change.id, &file.path)? else {
                return Err(SkillChangeError::MissingBlob {
                    path: file.path.clone(),
                });
            };
            if let Some(reviewed) = &file.reviewed_hash
                && *reviewed != sha256(&bytes)
            {
                return Err(SkillChangeError::ChangedSinceReview {
                    path: file.path.clone(),
                });
            }
            steps.push(Step {
                target,
                new: Some(bytes),
                old: self.prior(file)?,
            });
        }
        if let Some(path) = self.moved(change.id)?.into_iter().next() {
            return Err(SkillChangeError::MovedSinceProposed { path });
        }
        if !change.files.iter().any(|file| file.path == SKILL_FILE)
            && !skill_dir.join(SKILL_FILE).is_file()
        {
            return Err(SkillChangeError::NoSkillFile(change.skill.clone()));
        }
        Ok(steps)
    }

    /// Writes the change's stored proposed bytes to disk, then records the
    /// hashes actually written. All of it lands or none: every file is checked
    /// first, and a write that fails takes the earlier ones back. A change that
    /// was never settled, or was rejected, is refused: the verdict is the gate.
    pub fn apply(&self, id: ChangeId) -> Result<(), SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        match change.outcome {
            Outcome::Proposed => return Err(SkillChangeError::NotSettled(id)),
            Outcome::Rejected => return Err(SkillChangeError::Rejected(id)),
            Outcome::Approved | Outcome::Edited => {}
        }
        if change.is_rolled_back() {
            return Err(SkillChangeError::AlreadyRolledBack(id));
        }
        if change.is_applied() {
            return Err(SkillChangeError::AlreadyApplied(id));
        }
        let steps = self.writes(&change)?;
        let skill_dir = change.root.skill_dir(&change.skill)?;
        // On the record before the first write, so what a crash leaves behind
        // is known to be ours and not a hand edit that reads the same.
        self.store.with_connection(|connection| {
            connection.execute(
                "UPDATE skill_changes
                 SET apply_order = (SELECT COALESCE(MAX(apply_order), 0) + 1 FROM skill_changes)
                 WHERE id = ?1",
                [id.0],
            )
        })?;
        let recorded = run(&steps, &skill_dir, || {
            self.store.with_connection(|connection| {
                let transaction = connection.unchecked_transaction()?;
                for (file, step) in change.files.iter().zip(&steps) {
                    transaction.execute(
                        "UPDATE skill_change_files SET after_hash = ?3
                         WHERE change_id = ?1 AND path = ?2",
                        rusqlite::params![id.0, file.path, step.new.as_deref().map(sha256)],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
        });
        recorded.map_err(|(error, taken_back)| {
            if taken_back {
                // Nothing of it is on disk. Left set, a retry only allows more.
                let _ = self.store.with_connection(|connection| {
                    connection.execute(
                        "UPDATE skill_changes SET apply_order = NULL WHERE id = ?1",
                        [id.0],
                    )
                });
            }
            error
        })
    }

    /// Puts the prior bytes back, byte for byte, all of them or none. A file
    /// whose content is neither what apply wrote nor what was there before is a
    /// hand edit: refused, never overwritten. One that already reads as it did
    /// before is done, so a rollback that was cut off can be finished. A file
    /// the change created is removed again. A change that a later one was saved
    /// over is refused until that one is rolled back.
    pub fn rollback(&self, id: ChangeId) -> Result<(), SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        if change.is_rolled_back() {
            return Err(SkillChangeError::AlreadyRolledBack(id));
        }
        if !change.is_applied() {
            return Err(SkillChangeError::NotApplied(id));
        }
        if let Some(later) = self
            .changes_for(&change.root, &change.skill)?
            .iter()
            .find(|other| change.is_under(other))
        {
            return Err(SkillChangeError::LaterFirst(later.id));
        }
        let skill_dir = change.root.skill_dir(&change.skill)?;
        // Read and check every file before writing any of them.
        let mut steps = Vec::new();
        for file in change.files.iter().filter(|file| file.after_hash.is_some()) {
            let target = skill_file(&skill_dir, &file.path)?;
            change.root.refuse_links(&target)?;
            let (current, bytes) = capture(&target)?.unzip();
            if current == file.before_hash {
                // Nothing to write, but a directory may be left to clear.
                if current.is_none() {
                    steps.push(Step {
                        target,
                        new: None,
                        old: None,
                    });
                }
                continue;
            }
            if current != file.after_hash {
                return Err(SkillChangeError::Edited {
                    path: file.path.clone(),
                });
            }
            steps.push(Step {
                target,
                new: self.prior(file)?,
                old: bytes,
            });
        }
        run(&steps, &skill_dir, || {
            self.store.with_connection(|connection| {
                connection.execute(
                    "UPDATE skill_changes
                     SET rolled_back_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     WHERE id = ?1",
                    [id.0],
                )?;
                Ok(())
            })
        })
        .map_err(|(error, _)| error)
    }

    /// One change set, files in path order.
    pub fn change(&self, id: ChangeId) -> Result<Option<Change>, SkillChangeError> {
        self.store
            .with_connection(|connection| read_change(connection, id).map_err(SkillChangeError::Db))
    }

    /// Every change under a root, newest first, whichever skill it is for.
    pub fn changes_in(&self, root: &SkillRoot) -> Result<Vec<Change>, SkillChangeError> {
        self.store.with_connection(|connection| {
            let mut statement = connection
                .prepare("SELECT id FROM skill_changes WHERE root = ?1 ORDER BY id DESC")?;
            let ids = statement
                .query_map([root.key()], |row| Ok(ChangeId(row.get(0)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut changes = Vec::new();
            for id in ids {
                changes.extend(read_change(connection, id)?);
            }
            Ok(changes)
        })
    }

    /// A skill's changes, newest first. Empty for a skill with no rows, which
    /// is the ordinary state of every skill installed by hand.
    pub fn changes_for(
        &self,
        root: &SkillRoot,
        skill: &str,
    ) -> Result<Vec<Change>, SkillChangeError> {
        let ids: Vec<ChangeId> = self.store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id FROM skill_changes WHERE root = ?1 AND skill = ?2 ORDER BY id DESC",
            )?;
            let rows = statement.query_map(rusqlite::params![root.key(), skill], |row| {
                Ok(ChangeId(row.get(0)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(SkillChangeError::Db)
        })?;
        let mut changes = Vec::new();
        for id in ids {
            if let Some(change) = self.change(id)? {
                changes.push(change);
            }
        }
        Ok(changes)
    }

    /// The prior bytes of one file of a change, for a review panel's diff.
    /// None for a file that did not exist when the change began.
    pub fn prior_bytes(
        &self,
        id: ChangeId,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SkillChangeError> {
        let blob: Option<String> = self.store.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT before_blob FROM skill_change_files
                     WHERE change_id = ?1 AND path = ?2",
                    rusqlite::params![id.0, path],
                    |row| row.get(0),
                )
                .map_err(SkillChangeError::Db)
        })?;
        match blob {
            Some(blob) => self.object(&blob, path).map(Some),
            None => Ok(None),
        }
    }

    /// The proposed bytes of one file of a change, exactly as `begin` recorded
    /// them. None when the column is null (a rejected change whose bytes were
    /// swept), a `Db` error for a path outside the set, same as [`Self::prior_bytes`].
    pub fn proposed_bytes(
        &self,
        id: ChangeId,
        path: &str,
    ) -> Result<Option<Vec<u8>>, SkillChangeError> {
        let blob: Option<String> = self.store.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT proposed_blob FROM skill_change_files
                     WHERE change_id = ?1 AND path = ?2",
                    rusqlite::params![id.0, path],
                    |row| row.get(0),
                )
                .map_err(SkillChangeError::Db)
        })?;
        match blob {
            Some(blob) => self.object(&blob, path).map(Some),
            None => Ok(None),
        }
    }

    /// What a file held before the change, None when it wasn't there.
    fn prior(&self, file: &ChangeFile) -> Result<Option<Vec<u8>>, SkillChangeError> {
        match (&file.before_hash, &file.before_blob) {
            (None, _) => Ok(None),
            (Some(_), Some(blob)) => self.object(blob, &file.path).map(Some),
            (Some(_), None) => Err(SkillChangeError::MissingBlob {
                path: file.path.clone(),
            }),
        }
    }

    /// A stored object's bytes, held to the hash that names it: a damaged one
    /// must not be written over a skill. `path` is the file it is for.
    fn object(&self, blob: &str, path: &str) -> Result<Vec<u8>, SkillChangeError> {
        std::fs::read(self.objects.join(blob))
            .ok()
            .filter(|bytes| sha256(bytes) == blob)
            .ok_or_else(|| SkillChangeError::MissingBlob {
                path: path.to_string(),
            })
    }

    /// The files whose bytes on disk are no longer the ones the change was
    /// proposed against: what makes a waiting proposal's diff stale. Once an
    /// apply was begun, a file that holds the proposed bytes hasn't moved, so
    /// one that was cut off can be tried again. Before that they are someone
    /// else's, and a rollback would take them away.
    pub fn moved(&self, id: ChangeId) -> Result<Vec<String>, SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        let skill_dir = change.root.skill_dir(&change.skill)?;
        let mut moved = Vec::new();
        for file in &change.files {
            let current = capture(&skill_file(&skill_dir, &file.path)?)?.map(|(hash, _)| hash);
            let ours =
                change.apply_order.is_some() && current.is_some() && current == file.proposed_hash;
            if current != file.before_hash && !ours {
                moved.push(file.path.clone());
            }
        }
        Ok(moved)
    }

    /// The title of the session a proposal came from, for its citation.
    pub fn session_title(&self, session: crate::SessionId) -> Option<String> {
        self.store.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT title FROM sessions WHERE id = ?1",
                    [session.0 as i64],
                    |row| row.get(0),
                )
                .ok()
        })
    }

    /// The day of one of the record's timestamps where the user is, as
    /// "2026-12-29".
    pub fn local_day(&self, stamp: &str) -> Option<String> {
        self.store.with_connection(|connection| {
            connection
                .query_row("SELECT date(?1, 'localtime')", [stamp], |row| row.get(0))
                .ok()
                .flatten()
        })
    }

    /// The applied files whose bytes no longer match what apply wrote. What a
    /// rollback refusal names, and what a history panel shows as drifted. A
    /// rolled-back change has nothing applied left to drift, so it answers
    /// empty.
    pub fn drift(&self, id: ChangeId) -> Result<Vec<String>, SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        if change.is_rolled_back() {
            return Ok(Vec::new());
        }
        let skill_dir = change.root.skill_dir(&change.skill)?;
        let mut drifted = Vec::new();
        for file in change.files.iter().filter(|file| file.after_hash.is_some()) {
            let target = skill_file(&skill_dir, &file.path)?;
            change.root.refuse_links(&target)?;
            let current = capture(&target)?.map(|(hash, _)| hash);
            if current.as_ref() != file.after_hash.as_ref() {
                drifted.push(file.path.clone());
            }
        }
        Ok(drifted)
    }

    /// Drops the stored bytes of proposals rejected over `window_days` ago.
    /// A rejection writes nothing to disk, so those blobs exist only to show
    /// what the file looked like when the proposal arrived and what was
    /// proposed; the row and its hashes stay, so the refusal is still on the
    /// record. An applied change is never touched, whatever its age: its
    /// `before_blob` is what rollback reads. Objects younger than
    /// [`YOUNG_OBJECT`] are spared, so a begin racing this pass cannot lose one.
    pub fn retain_rejected(&self, window_days: i64) -> Result<RetentionReport, SkillChangeError> {
        let mut report = RetentionReport::default();
        // A creation has a null `before_blob` but a proposed one, so a
        // candidate is any rejected file with either column set.
        let candidates: Vec<(i64, String)> = self.store.with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            let rows: Vec<(i64, String)> = {
                let mut statement = transaction.prepare(
                    "SELECT f.change_id, f.path
                     FROM skill_change_files f
                     JOIN skill_changes c ON c.id = f.change_id
                     WHERE c.outcome = 'rejected'
                       AND (f.before_blob IS NOT NULL OR f.proposed_blob IS NOT NULL)
                       AND COALESCE(c.reviewed_at, c.proposed_at) < strftime('%Y-%m-%dT%H:%M:%fZ','now', ?1)",
                )?;
                let rows = statement
                    .query_map(rusqlite::params![format!("-{window_days} days")], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (change_id, path) in &rows {
                transaction.execute(
                    "UPDATE skill_change_files SET before_blob = NULL, proposed_blob = NULL
                     WHERE change_id = ?1 AND path = ?2",
                    rusqlite::params![change_id, path],
                )?;
            }
            transaction.commit()?;
            Ok::<Vec<(i64, String)>, SkillChangeError>(rows)
        })?;
        report.rows = candidates.len();
        // The sweep spares any object still named by a row, either column:
        // an approved change's proposed bytes must survive.
        let referenced: std::collections::HashSet<String> =
            self.store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT before_blob FROM skill_change_files WHERE before_blob IS NOT NULL
                     UNION
                     SELECT proposed_blob FROM skill_change_files WHERE proposed_blob IS NOT NULL",
                )?;
                let rows = statement.query_map([], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<_>>()
            })?;
        for entry in std::fs::read_dir(&self.objects)?.flatten() {
            let path = entry.path();
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if referenced.contains(&name) {
                continue;
            }
            let young = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .and_then(|modified| {
                    modified
                        .elapsed()
                        .map_err(|error| std::io::Error::other(error.to_string()))
                })
                .map(|age| age < YOUNG_OBJECT)
                .unwrap_or(true);
            if young {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                report.bytes += meta.len();
            }
            if std::fs::remove_file(&path).is_ok() {
                report.objects += 1;
            }
        }
        Ok(report)
    }

    /// Writes `bytes` under `objects/<hash>` if it is not already there. Full
    /// sha256, deduplicated: a re-begin over unchanged bytes costs one stat.
    fn write_object(&self, hash: &str, bytes: &[u8]) -> Result<String, SkillChangeError> {
        let object = self.objects.join(hash);
        if std::fs::read(&object).is_ok_and(|held| held == bytes) {
            // Freshen it, so a retention pass racing this begin (it spares
            // young objects) cannot take it before the row lands.
            let _ = std::fs::File::options()
                .write(true)
                .open(&object)
                .and_then(|file| file.set_modified(std::time::SystemTime::now()));
            return Ok(hash.to_string());
        }
        write_atomically(&object, bytes)?;
        Ok(hash.to_string())
    }
}

/// One change set and its files, read on a held connection.
fn read_change(connection: &Connection, id: ChangeId) -> Result<Option<Change>, rusqlite::Error> {
    let row = connection
        .query_row(
            "SELECT root, scope, skill, origin, source_kind, source_ref, source_title,
                    reason, proposer, outcome, proposed_at, reviewed_at, rolled_back_at,
                    apply_order
             FROM skill_changes WHERE id = ?1",
            [id.0],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, Option<i64>>(13)?,
                ))
            },
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            error => Err(error),
        })?;
    let Some((
        root,
        scope,
        skill,
        origin,
        source_kind,
        source_ref,
        source_title,
        reason,
        proposer,
        outcome,
        proposed_at,
        reviewed_at,
        rolled_back_at,
        apply_order,
    )) = row
    else {
        return Ok(None);
    };
    let files = {
        let mut statement = connection.prepare(
            "SELECT path, before_hash, after_hash, before_blob, proposed_hash, proposed_blob,
                    reviewed_hash
             FROM skill_change_files WHERE change_id = ?1 ORDER BY path",
        )?;
        let rows = statement.query_map([id.0], |row| {
            Ok(ChangeFile {
                path: row.get(0)?,
                before_hash: row.get(1)?,
                after_hash: row.get(2)?,
                before_blob: row.get(3)?,
                proposed_hash: row.get(4)?,
                proposed_blob: row.get(5)?,
                reviewed_hash: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(Some(Change {
        id,
        root: SkillRoot {
            scope: Scope::from_name(&scope),
            path: PathBuf::from(root),
        },
        skill,
        origin,
        source_kind: SourceKind::from_name(&source_kind),
        source_ref,
        source_title,
        reason,
        proposer,
        outcome: Outcome::from_name(&outcome),
        proposed_at,
        reviewed_at,
        rolled_back_at,
        apply_order,
        files,
    }))
}

/// The sidecar tables. `SessionStore::open` runs this, so every store that has memory has this record
/// too. No foreign key to `sessions`: a change row outlives its session on
/// purpose, and the FK pragma is on.
pub(crate) fn migrate(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS skill_changes (
             id INTEGER PRIMARY KEY,
             root TEXT NOT NULL,
             scope TEXT NOT NULL,
             skill TEXT NOT NULL,
             origin TEXT NOT NULL,
             source_kind TEXT NOT NULL,
             source_ref TEXT,
             source_title TEXT,
             reason TEXT NOT NULL,
             proposer TEXT NOT NULL,
             outcome TEXT NOT NULL DEFAULT 'proposed',
             proposed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
             reviewed_at TEXT,
             rolled_back_at TEXT,
             apply_order INTEGER
         );
         CREATE INDEX IF NOT EXISTS skill_changes_by_skill
             ON skill_changes(root, skill, id);
         CREATE TABLE IF NOT EXISTS skill_change_files (
             change_id INTEGER NOT NULL REFERENCES skill_changes(id) ON DELETE CASCADE,
             path TEXT NOT NULL,
             before_hash TEXT,
             after_hash TEXT,
             before_blob TEXT,
             proposed_hash TEXT,
             proposed_blob TEXT,
             reviewed_hash TEXT,
             PRIMARY KEY (change_id, path)
         );",
    )?;
    // Added after the tables first existed, so a live sidecar needs them added
    // in place: CREATE TABLE IF NOT EXISTS leaves an existing table as it was.
    for (table, column, kind) in [
        ("skill_change_files", "proposed_hash", "TEXT"),
        ("skill_change_files", "proposed_blob", "TEXT"),
        ("skill_changes", "apply_order", "INTEGER"),
    ] {
        let has = || {
            connection
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('{table}') WHERE name = '{column}'"
                ))?
                .exists([])
        };
        if !has()?
            && let Err(error) = connection.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"),
                [],
            )
            // Another Gertie opening the same file may have been first.
            && !has()?
        {
            return Err(error);
        }
    }
    Ok(())
}

/// A change file's path, checked to stay inside the skill's directory, so
/// `skill_dir.join(path)` cannot climb out.
fn skill_file(skill_dir: &Path, path: &str) -> Result<PathBuf, SkillChangeError> {
    if !is_skill_relative(path) {
        return Err(SkillChangeError::BadPath(path.to_string()));
    }
    Ok(skill_dir.join(path))
}

/// The paths of one change: each plain, and none a folder of another.
fn check_paths(files: &[ProposedFile]) -> Result<(), SkillChangeError> {
    for file in files {
        if !is_skill_relative(&file.path) {
            return Err(SkillChangeError::BadPath(file.path.clone()));
        }
        let clashes = |other: &ProposedFile| {
            other.path != file.path && Path::new(&other.path).starts_with(&file.path)
        };
        if files.iter().any(clashes) {
            return Err(SkillChangeError::PathClash(file.path.clone()));
        }
    }
    Ok(())
}

/// One file's write: what it is to hold and what it held, None for no file.
struct Step {
    target: PathBuf,
    new: Option<Vec<u8>>,
    old: Option<Vec<u8>>,
}

/// Writes every step, then runs `record`. When either fails the steps already
/// written are taken back, and the error says whether that worked too.
fn run(
    steps: &[Step],
    skill_dir: &Path,
    record: impl FnOnce() -> Result<(), SkillChangeError>,
) -> Result<(), (SkillChangeError, bool)> {
    // Every one is tried, whatever became of the others.
    let take_back = |steps: &[Step]| {
        let mut all = true;
        for step in steps.iter().rev() {
            all &= put(&step.target, step.old.as_deref(), skill_dir).is_ok();
        }
        all
    };
    for (at, step) in steps.iter().enumerate() {
        if let Err(error) = put(&step.target, step.new.as_deref(), skill_dir) {
            // The failed step wrote no file, but may have made its directory.
            let made = if step.old.is_none() { at + 1 } else { at };
            return Err((error, take_back(&steps[..made])));
        }
    }
    record().map_err(|error| (error, take_back(steps)))
}

/// Makes `target` hold `bytes`, or not exist. A removal takes the directories
/// it empties, up to the skill's own: the loader would warn about a skill with
/// no SKILL.md on every launch.
fn put(target: &Path, bytes: Option<&[u8]>, skill_dir: &Path) -> Result<(), SkillChangeError> {
    let Some(bytes) = bytes else {
        match std::fs::remove_file(target) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        for directory in target
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(skill_dir))
        {
            match std::fs::remove_dir(directory) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => break,
                _ => {}
            }
        }
        return Ok(());
    };
    write_atomically(target, bytes)
}

/// A file's current bytes and their sha256, None when the file is not there.
/// A file past [`MAX_SKILL_FILE`] is refused rather than read into memory.
fn capture(target: &Path) -> Result<Option<(String, Vec<u8>)>, SkillChangeError> {
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SkillChangeError::Io(error)),
    };
    if !metadata.is_file() {
        return Err(SkillChangeError::BadPath(target.display().to_string()));
    }
    if metadata.len() > MAX_SKILL_FILE {
        return Err(SkillChangeError::TooLarge {
            path: target.display().to_string(),
            bytes: metadata.len(),
        });
    }
    let bytes = std::fs::read(target)?;
    let hash = sha256(&bytes);
    Ok(Some((hash, bytes)))
}

/// Write-then-rename, so a crash cannot leave a truncated skill file that the
/// loader would read as the real thing. The temporary's name is new each time
/// and must not exist, so a link planted there is never written through.
fn write_atomically(target: &Path, bytes: &[u8]) -> Result<(), SkillChangeError> {
    if bytes.len() as u64 > MAX_SKILL_FILE {
        return Err(SkillChangeError::TooLarge {
            path: target.display().to_string(),
            bytes: bytes.len() as u64,
        });
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(test)]
    tests::fail_if_told(target)?;
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let count = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = target.with_file_name(format!(
        ".gertie-{}-{stamp}-{count}.tmp",
        std::process::id()
    ));
    let mut file = std::fs::File::create_new(&temporary)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| match std::fs::metadata(target) {
            // An overwrite keeps the file's mode, as the file tools do.
            Ok(meta) => file.set_permissions(meta.permissions()),
            Err(_) => Ok(()),
        })
        // On the disk before the name is, or a power cut leaves an empty file.
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, target));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(written?)
}

/// The full sha256 of `bytes`, the address of a prior-bytes object.
fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A skill file as a model proposed it: a path relative to the skill's own
/// directory, and the text that would land there. What
/// [`sanitize_skill_files`] takes, and what a review surface shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposedFile {
    pub path: String,
    pub content: String,
}

/// Stands in for a machine-specific absolute path (the home directory, the
/// workspace root, a temporary directory).
pub const HOME_PLACEHOLDER: &str = "<home>";
pub const WORKSPACE_PLACEHOLDER: &str = "<workspace>";
pub const TMP_PLACEHOLDER: &str = "<tmp>";

/// Stands in for a value that looks like a secret.
pub const SECRET_PLACEHOLDER: &str = "<redacted>";

/// The names whose value is a secret whatever the value looks like. Matched
/// case-insensitively against the left side of an assignment.
const SECRET_NAMES: &[&str] = &[
    "API_KEY",
    "APIKEY",
    "API_TOKEN",
    "ACCESS_TOKEN",
    "AUTH_TOKEN",
    "BEARER",
    "CLIENT_SECRET",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "SECRET",
    "TOKEN",
];

/// The shortest hex run that is a token rather than a number (a sha256 is 64,
/// a uuid's run 32): shorter ones are ordinary text, a git short hash included.
const HEX_TOKEN_MIN: usize = 32;

/// The shortest base64-ish run that is a token rather than a word.
const B64_TOKEN_MIN: usize = 40;

/// Generalizes a proposed skill file's text: machine-specific absolute paths
/// become stable placeholders, and values that look like secrets are dropped
/// in favour of [`SECRET_PLACEHOLDER`]. Pure; `home` and `workspace` are the
/// paths to generalize, None when unknown. Returns the text and one note per
/// kind of change, for the model and the review surface to say out loud.
pub fn sanitize_text(
    text: &str,
    home: Option<&Path>,
    workspace: Option<&Path>,
) -> (String, Vec<String>) {
    let mut notes: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out = text.to_string();
    // The workspace first: it often sits under the home dir, and
    // `<workspace>` says more to a reader than `<home>/projects/x`.
    let mut passes: Vec<(String, &str)> = Vec::new();
    if let Some(workspace) = workspace {
        let workspace = workspace.to_string_lossy().into_owned();
        if !workspace.is_empty() {
            passes.push((workspace, WORKSPACE_PLACEHOLDER));
        }
    }
    if let Some(home) = home {
        let home = home.to_string_lossy().into_owned();
        if !home.is_empty() {
            passes.push((home, HOME_PLACEHOLDER));
        }
    }
    let mut passes: Vec<(String, &str, After)> = passes
        .into_iter()
        .map(|(path, placeholder)| (path, placeholder, After::Boundary))
        .collect();
    // The shapes a path takes when the home dir is not the one running now:
    // another user's, another machine's (an atomic Fedora keeps homes under
    // `/var/home`), and the shell's shorthand for it.
    for homes in ["/var/home/", "/home/", "/Users/"] {
        passes.push((homes.to_string(), HOME_PLACEHOLDER, After::DropName));
    }
    passes.push(("/tmp/".to_string(), TMP_PLACEHOLDER, After::KeepName));
    passes.push(("~/".to_string(), HOME_PLACEHOLDER, After::KeepName));
    for (prefix, placeholder, after) in passes {
        let (next, count) = generalize_path(&out, &prefix, placeholder, after);
        if count > 0 {
            notes.insert(format!("generalized {count} path(s) to {placeholder}"));
            out = next;
        }
    }
    let (next, dropped, redacted) = redact_secrets(&out);
    if dropped > 0 {
        notes.insert(format!("dropped {dropped} line(s) that were only a secret"));
    }
    if redacted > 0 {
        notes.insert(format!("redacted {redacted} secret-looking value(s)"));
    }
    out = next;
    (out, notes.into_iter().collect())
}

/// Sanitizes a whole proposal: every file's text through [`sanitize_text`],
/// and every path checked as a plain relative path inside the skill. The
/// path rule is belt-and-braces with [`SkillChangeStore::begin`]'s own, here
/// because this is where the model can still be told to fix it.
pub fn sanitize_skill_files(
    files: &[ProposedFile],
    home: Option<&Path>,
    workspace: Option<&Path>,
) -> Result<(Vec<ProposedFile>, Vec<String>), SkillChangeError> {
    let mut notes: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(files.len());
    check_paths(files)?;
    for file in files {
        let (content, file_notes) = sanitize_text(&file.content, home, workspace);
        notes.extend(file_notes);
        out.push(ProposedFile {
            path: file.path.clone(),
            content,
        });
    }
    Ok((out, notes.into_iter().collect()))
}

/// Whether `path` is a plain relative path: not empty, not absolute, made of
/// ordinary components only (no `..`, no `.`, no root), and spelled the one way
/// they join up. Two spellings of one file would be two files to the record.
fn is_skill_relative(path: &str) -> bool {
    let parts = Path::new(path).components();
    !path.is_empty()
        && parts
            .clone()
            .all(|part| matches!(part, Component::Normal(_)))
        && parts.collect::<PathBuf>().as_os_str() == path
}

/// What [`generalize_path`] does with the text after a prefix.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// The prefix is a whole path (`/home/martin`): it matches only where a
    /// path boundary follows, and what follows stays.
    Boundary,
    /// The prefix is a directory (`/tmp/`) and the name after it is the
    /// path's own: `/tmp/a/b` reads `<tmp>/a/b`.
    KeepName,
    /// The prefix holds one directory per user (`/home/`), so the name after
    /// it is part of what the placeholder hides: `/home/ana/b` reads
    /// `<home>/b`.
    DropName,
}

/// Replaces `prefix` with `replacement`, wherever the prefix really names a
/// path: not in the middle of a longer one (`/srv/home/x`) or of a URL.
/// Returns the new text and how many occurrences changed.
fn generalize_path(
    text: &str,
    prefix: &str,
    replacement: &str,
    after_prefix: After,
) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    let mut count = 0;
    while let Some(found) = text[from..].find(prefix) {
        let at = from + found;
        let end = at + prefix.len();
        let after = &text[end..];
        let name = after
            .find(|c: char| !is_path_char(c) || c == '/')
            .unwrap_or(after.len());
        let matched = !inside_a_path(&text[..at])
            && match after_prefix {
                After::Boundary => name == 0,
                After::KeepName | After::DropName => name > 0,
            };
        out.push_str(&text[from..at]);
        if matched {
            out.push_str(replacement);
            count += 1;
        } else {
            out.push_str(prefix);
        }
        from = end;
        if matched && after_prefix == After::KeepName {
            out.push('/');
        }
        if matched && after_prefix == After::DropName {
            from += name;
        }
    }
    out.push_str(&text[from..]);
    (out, count)
}

/// Whether what comes right before a match is the start of the same path or
/// URL, or a placeholder an earlier pass left.
fn inside_a_path(before: &str) -> bool {
    if [HOME_PLACEHOLDER, WORKSPACE_PLACEHOLDER, TMP_PLACEHOLDER]
        .iter()
        .any(|placeholder| before.ends_with(placeholder))
    {
        return true;
    }
    let word = before
        .rfind(|c: char| !is_path_char(c) || c == '=')
        .map_or(before, |at| {
            &before[at + before[at..].chars().next().map_or(1, char::len_utf8)..]
        });
    word.starts_with(['/', '.', '~'])
}

/// Whether `c` can be part of the path segment that follows a root: the
/// characters that end a path in prose are not (`/home/x`, `/home/x:`, and
/// `/home/x.` all end the segment at the same place).
fn is_path_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '`' | '"' | '\'' | ')' | '(' | ',' | ';' | ':' | '<' | '>' | '|' | '*'
        )
}

/// Drops or replaces secret-looking text, line by line: a `NAME=value`
/// assignment whose name says secret keeps the name and loses the value, a
/// private key block goes whole, and a token standing on its own line takes
/// its line with it. Returns the text, how many lines were dropped, and how
/// many values were redacted in place.
fn redact_secrets(text: &str) -> (String, usize, usize) {
    let mut out: Vec<String> = Vec::new();
    let mut dropped = 0;
    let mut redacted = 0;
    let mut in_private_key = false;
    for line in text.lines() {
        if in_private_key {
            dropped += 1;
            if line.contains("-----END") {
                in_private_key = false;
                out.push("[redacted: a private key was removed]".to_string());
            }
            continue;
        }
        if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
            in_private_key = true;
            dropped += 1;
            continue;
        }
        let (assigned, values) = redact_assignments(line);
        // What an assignment left standing is still looked through for keys.
        let (next, count) = redact_tokens(&assigned);
        if count > 0 && is_only_token(line) {
            dropped += 1;
            continue;
        }
        redacted += values + count;
        out.push(next);
    }
    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    (joined, dropped, redacted)
}

/// `NAME=value` (also `NAME: value`, `NAME = "value"`) where NAME says secret:
/// the name and the spacing around its separator stay, the value becomes
/// [`SECRET_PLACEHOLDER`]. Every assignment on the line is looked at. Returns
/// the line and how many values went.
///
/// A value in quotes ends at its quote. A line that is only the assignment, as
/// in a config file, loses all the rest, since a passphrase holds spaces. In a
/// sentence or a command only the value's own word goes, so the step survives.
fn redact_assignments(line: &str) -> (String, usize) {
    let is_separator = |c: char| matches!(c, '=' | ':');
    let mut out = String::with_capacity(line.len());
    let mut count = 0;
    let mut rest = line;
    while let Some(at) = rest.find(is_separator) {
        let (name, after) = rest.split_at(at);
        // `==` and `:=` are one separator.
        let value = after.trim_start_matches(|c: char| is_separator(c) || c.is_whitespace());
        let separator = &after[..after.len() - value.len()];
        out.push_str(name);
        out.push_str(separator);
        rest = value;
        let upper = name.to_ascii_uppercase();
        // `Token::new` is code, not an assignment.
        if separator.starts_with("::")
            || value.is_empty()
            || !SECRET_NAMES.iter().any(|secret| upper.contains(secret))
        {
            continue;
        }
        let first_on_line = name.len() + after.len() == line.len();
        let lone = first_on_line
            && name
                .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '*'))
                .split_whitespace()
                .count()
                == 1
            // `TOKEN=x ./run.sh` is a command; `TOKEN = x` and `token: x` are not.
            && separator != "=";
        // The word without what closes around it: `export TOKEN=x` in backticks.
        let word = || {
            let word = &value[..value.find(char::is_whitespace).unwrap_or(value.len())];
            let bare = word.trim_end_matches(['`', '"', '\'', ')', '}', ',', ';']);
            if bare.is_empty() {
                word.len()
            } else {
                bare.len()
            }
        };
        let end = match value.chars().next() {
            Some(quote @ ('"' | '\'' | '`')) => closing_quote(value, quote).unwrap_or(value.len()),
            _ if lone => value.len(),
            _ => word(),
        };
        out.push_str(SECRET_PLACEHOLDER);
        count += 1;
        rest = &value[end..];
    }
    out.push_str(rest);
    (out, count)
}

/// Just past the quote that closes the one `text` opens with, a backslash
/// keeping the next character inside.
fn closing_quote(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            c if c == quote => return Some(at + c.len_utf8()),
            _ => {}
        }
    }
    None
}

/// Replaces every secret-looking token in the line with [`SECRET_PLACEHOLDER`],
/// leaving the line's spacing exactly as it was.
fn redact_tokens(line: &str) -> (String, usize) {
    let mut out = String::with_capacity(line.len());
    let mut count = 0;
    let mut start: Option<usize> = None;
    for (index, c) in line.char_indices() {
        if c.is_whitespace() {
            if let Some(from) = start.take() {
                push_word(&line[from..index], &mut out, &mut count);
            }
            out.push(c);
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(from) = start {
        push_word(&line[from..], &mut out, &mut count);
    }
    (out, count)
}

/// One word of a line into `out`: the placeholder when it looks like a
/// credential, the word itself otherwise.
fn push_word(word: &str, out: &mut String, count: &mut usize) {
    if looks_like_secret(word) {
        out.push_str(SECRET_PLACEHOLDER);
        *count += 1;
    } else {
        out.push_str(word);
    }
}

/// Whether the line, trimmed, is a single word (nothing else on it). A token
/// that is a line's whole content is dropped rather than redacted in place:
/// nothing around it needs the placeholder.
fn is_only_token(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some() && words.next().is_none()
}

/// Whether `word` looks like a credential rather than text. Deliberately
/// generous: a false positive costs a placeholder, a false negative costs a
/// leaked key in a skill file.
fn looks_like_secret(word: &str) -> bool {
    let token = word.trim_matches(|c: char| {
        !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '+' | '/' | '=')
    });
    if token.len() < 16 {
        return false;
    }
    // Provider-prefixed keys (`sk-…`, `ghp_…`, `AKIA…`, `xoxb-…`) are secrets
    // whatever their length past the prefix.
    for prefix in ["sk-", "sk_live_", "ghp_", "github_pat_", "xoxb-", "AKIA"] {
        if token.starts_with(prefix) {
            return true;
        }
    }
    if token.len() >= HEX_TOKEN_MIN && token.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    // A long base64-ish run with both letters and digits is a key, not a word.
    token.len() >= B64_TOKEN_MIN
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='))
        && token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_ascii_uppercase())
        && token.chars().any(|c| c.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn machine_paths_generalize_to_placeholders() {
        let (text, notes) = sanitize_text(
            "run /home/martin/Documents/gertie/scripts/release.sh, logs in /tmp/out.log, \
             and the cache at ~/.cache/gertie",
            Some(Path::new("/home/martin")),
            Some(Path::new("/home/martin/Documents/gertie")),
        );
        assert!(
            text.contains("<workspace>/scripts/release.sh"),
            "the workspace wins over the home dir it sits under: {text}"
        );
        assert!(text.contains("<tmp>/out.log"), "{text}");
        assert!(text.contains("<home>/.cache/gertie"), "{text}");
        assert!(!text.contains("/home/martin"), "{text}");
        assert!(
            notes
                .iter()
                .any(|note| note.contains(WORKSPACE_PLACEHOLDER)),
            "the change is said out loud: {notes:?}"
        );
    }

    #[test]
    fn another_machines_paths_generalize_too() {
        let (text, _) = sanitize_text(
            "`/Users/someone/projects/app` and /home/other/work",
            None,
            None,
        );
        assert!(text.contains("`<home>/projects/app`"), "{text}");
        assert!(text.contains("and <home>/work"), "{text}");
        assert!(
            !text.contains("someone") && !text.contains("other"),
            "{text}"
        );
        let (text, _) = sanitize_text(
            "HOME=/var/home/ana, see https://x.test/home/page/1 and /srv/home/web/a",
            Some(Path::new("/home/ana")),
            None,
        );
        assert_eq!(
            text, "HOME=<home>, see https://x.test/home/page/1 and /srv/home/web/a",
            "a URL and a longer path are not a home directory"
        );
    }

    #[test]
    fn the_user_name_becomes_the_placeholder_and_prose_survives() {
        let (text, _) = sanitize_text("copy /home/x/report.csv, then ship", None, None);
        assert!(text.contains("copy <home>/report.csv, then ship"), "{text}");
    }

    #[test]
    fn secret_assignments_keep_the_name_and_lose_the_value() {
        let (text, notes) = sanitize_text(
            "export API_KEY=sk-live-9f8e7d6c5b4a39281706\n\
             GITHUB_TOKEN: ghp_0123456789abcdefghijklmnopqrstuvwx\n\
             a plain line stays",
            None,
            None,
        );
        assert!(text.contains("export API_KEY=<redacted>"), "{text}");
        assert!(text.contains("GITHUB_TOKEN: <redacted>"), "{text}");
        assert!(text.contains("a plain line stays"), "{text}");
        assert!(!text.contains("sk-live-9f8e7d6c5b4a39281706"), "{text}");
        assert!(!text.contains("ghp_0123456789"), "{text}");
        assert!(!notes.is_empty(), "the change is said out loud");
    }

    #[test]
    fn only_the_secret_goes_and_the_step_around_it_stays() {
        for (line, want) in [
            (
                "Steps: export TOKEN=abc123 and run the script",
                "Steps: export TOKEN=<redacted> and run the script",
            ),
            (
                "TOKEN=abc123 ./run.sh --fast",
                "TOKEN=<redacted> ./run.sh --fast",
            ),
            (
                "curl -u me --password='a b' https://x.test",
                "curl -u me --password=<redacted> https://x.test",
            ),
            (
                r#"{"password": "a \"b\" c", "port": 1}"#,
                r#"{"password": <redacted>, "port": 1}"#,
            ),
            // Every assignment on the line, not only the first.
            (
                "HOST=a TOKEN=b SECRET=c go",
                "HOST=a TOKEN=<redacted> SECRET=<redacted> go",
            ),
            (
                "the database password: hunter2",
                "the database password: <redacted>",
            ),
            // On its own, a value may hold spaces: all of it goes.
            (
                "  password: correct horse battery",
                "  password: <redacted>",
            ),
            ("- PASSWORD = correct horse", "- PASSWORD = <redacted>"),
            ("PASSWORD='never closed it", "PASSWORD=<redacted>"),
            ("if token == abc123 then", "if token == <redacted> then"),
            // A key later on the line is still caught.
            (
                "TOKEN=x use sk-live-9f8e7d6c5b4a39281706",
                "TOKEN=<redacted> use <redacted>",
            ),
            ("Set the password:", "Set the password:"),
            (
                "run `export TOKEN=abc`, then go",
                "run `export TOKEN=<redacted>`, then go",
            ),
            ("call Token::new(x) first", "call Token::new(x) first"),
        ] {
            assert_eq!(sanitize_text(line, None, None).0, want, "from `{line}`");
        }
    }

    #[test]
    fn a_bare_token_loses_its_line_and_a_private_key_goes_whole() {
        let (text, notes) = sanitize_text(
            "set the key:\n\
             4f3c2b1a9e8d7c6b5a4938271605f4e3d2c1b0a99887766554433221100aabb\n\
             done\n\
             -----BEGIN OPENSSH PRIVATE KEY-----\n\
             b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB\n\
             -----END OPENSSH PRIVATE KEY-----\n",
            None,
            None,
        );
        assert!(
            !text.contains("4f3c2b1a9e8d7c6b5a4938271605f4e3d2c1b0a9"),
            "{text}"
        );
        assert!(text.contains("set the key:"), "{text}");
        assert!(text.contains("done"), "{text}");
        assert!(!text.contains("b3BlbnZz"), "{text}");
        assert!(
            text.contains("[redacted: a private key was removed]"),
            "{text}"
        );
        assert!(!notes.is_empty());
    }

    #[test]
    fn a_long_hex_or_base64_run_is_treated_as_a_key() {
        // A bare token of key length is a credential as far as this can tell,
        // so its line goes; the cost of a false positive is a placeholder.
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let (text, _) = sanitize_text(&format!("the object is {digest}"), None, None);
        assert!(!text.contains(digest), "{text}");
        assert!(text.contains("the object is"), "the rest of the line stays");

        let b64 = "dGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIDEyMzQ1Njc4OTAxMjM0";
        let (text, _) = sanitize_text(&format!("Authorization: {b64}"), None, None);
        assert!(!text.contains(b64), "{text}");
    }

    #[test]
    fn proposed_paths_must_stay_inside_the_skill() {
        let file = |path: &str| ProposedFile {
            path: path.to_string(),
            content: "body".into(),
        };
        assert!(sanitize_skill_files(&[file("SKILL.md")], None, None).is_ok());
        assert!(sanitize_skill_files(&[file("reference/steps.md")], None, None).is_ok());
        for bad in ["../escape.md", "/etc/passwd", "a/../../b.md", "", "./x.md"] {
            assert!(
                matches!(
                    sanitize_skill_files(&[file(bad)], None, None),
                    Err(SkillChangeError::BadPath(_))
                ),
                "`{bad}` must be refused"
            );
        }
    }

    #[test]
    fn sanitizing_a_proposal_returns_cleaned_files_and_notes() {
        let files = vec![ProposedFile {
            path: "SKILL.md".into(),
            content: "run /home/martin/work/release.sh with API_KEY=abcdef1234567890\n".into(),
        }];
        let (clean, notes) = sanitize_skill_files(
            &files,
            Some(Path::new("/home/martin")),
            Some(Path::new("/home/martin/work")),
        )
        .unwrap();
        assert_eq!(clean.len(), 1);
        assert!(clean[0].content.contains("<workspace>/release.sh"));
        assert!(clean[0].content.contains("API_KEY=<redacted>"));
        assert!(
            clean[0].content.ends_with('\n'),
            "the trailing newline stays"
        );
        assert!(notes.len() >= 2, "{notes:?}");
    }

    fn store_in(dir: &Path) -> (SkillChangeStore, Arc<SessionStore>) {
        let sessions = Arc::new(SessionStore::open(Path::new(":memory:")).unwrap());
        let store = SkillChangeStore::open(&dir.join("skill-changes"), sessions.clone()).unwrap();
        (store, sessions)
    }

    /// A workspace with one skill holding two files, plus an unrelated cache
    /// file the launch path rewrites.
    fn workspace(tmp: &Path) -> SkillRoot {
        let root = SkillRoot::project(tmp);
        let skill = root.skill_dir("alpha").unwrap();
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: alpha\ndescription: use when alpha\n---\nbody v1\n",
        )
        .unwrap();
        std::fs::write(skill.join("reference.md"), "reference v1\n").unwrap();
        std::fs::write(skill.join("voice.md"), "voice sample\n").unwrap();
        root
    }

    fn request(root: &SkillRoot, files: &[(&str, &str)]) -> ChangeRequest {
        ChangeRequest {
            root: root.clone(),
            skill: "alpha".to_string(),
            origin: "learn".to_string(),
            source_kind: SourceKind::Hand,
            source_ref: None,
            source_title: None,
            reason: "the release steps moved".to_string(),
            proposer: "test".to_string(),
            files: files
                .iter()
                .map(|(path, content)| ProposedFile {
                    path: path.to_string(),
                    content: content.to_string(),
                })
                .collect(),
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(".gertie/skills/alpha").join(name)).unwrap()
    }

    /// How many objects the store holds.
    fn objects(store: &SkillChangeStore) -> usize {
        std::fs::read_dir(store.objects_dir())
            .unwrap()
            .flatten()
            .count()
    }

    /// Waits past the millisecond `proposed_at` resolves to, so a zero-day
    /// retention window sees the row as older than now.
    fn a_moment() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    /// Ages every object past [`YOUNG_OBJECT`], so a sweep will take it.
    fn age_objects(store: &SkillChangeStore) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for entry in std::fs::read_dir(store.objects_dir()).unwrap() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_modified(old).unwrap();
        }
    }

    #[test]
    fn a_link_anywhere_in_a_skill_is_refused_and_nothing_lands_outside() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("SKILL.md");
        let linked = |result: Result<(), SkillChangeError>| {
            assert!(
                matches!(result, Err(SkillChangeError::Linked(_))),
                "{result:?}"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "mine");
        };
        std::fs::write(&victim, "mine").unwrap();

        // Planted before the proposal: the file, its directory, the skill,
        // and the project's whole skills directory.
        for (link, to, path) in [
            (
                ".gertie/skills/alpha/SKILL.md",
                victim.as_path(),
                "SKILL.md",
            ),
            (".gertie/skills/alpha/docs", outside.path(), "docs/SKILL.md"),
            (".gertie/skills/alpha", outside.path(), "SKILL.md"),
            (".gertie/skills", outside.path(), "SKILL.md"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (store, _sessions) = store_in(tmp.path());
            let root = workspace(tmp.path());
            let link = tmp.path().join(link);
            if link.is_dir() {
                std::fs::remove_dir_all(&link).unwrap();
            } else {
                let _ = std::fs::remove_file(&link);
            }
            symlink(to, &link).unwrap();
            linked(
                store
                    .begin(&request(&root, &[(path, "theirs")]))
                    .map(|_| ()),
            );
        }

        // Planted after it, before the save and before the rollback.
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let docs = root.skill_dir("alpha").unwrap().join("docs");
        let id = store
            .begin(&request(&root, &[("docs/SKILL.md", "theirs")]))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        symlink(outside.path(), &docs).unwrap();
        linked(store.apply(id));
        std::fs::remove_file(&docs).unwrap();
        store.apply(id).unwrap();
        std::fs::rename(&docs, tmp.path().join("moved")).unwrap();
        symlink(outside.path(), &docs).unwrap();
        linked(store.rollback(id));
    }

    #[test]
    fn a_save_ignores_a_link_at_the_old_temporary_name_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, "mine").unwrap();
        std::os::unix::fs::symlink(&victim, skill.join(".SKILL.md.tmp")).unwrap();
        let target = skill.join("SKILL.md");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2")]))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store.apply(id).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "body v2");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn an_applied_multi_file_change_rolls_back_byte_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let before_skill = std::fs::read(skill.join("SKILL.md")).unwrap();
        let before_reference = std::fs::read(skill.join("reference.md")).unwrap();

        // Three files: an edit, a rewrite, and a creation. The proposed bytes
        // go in at begin; apply reads them back from the store.
        let new_skill = "---\nname: alpha\ndescription: use when alpha\n---\nbody v2\n";
        let new_reference = "reference v2\n";
        let new_notes = "notes the procedure needs\n";
        let id = store
            .begin(&request(
                &root,
                &[
                    ("SKILL.md", new_skill),
                    ("reference.md", new_reference),
                    ("notes.md", new_notes),
                ],
            ))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        for (path, content) in [
            ("SKILL.md", new_skill),
            ("reference.md", new_reference),
            ("notes.md", new_notes),
        ] {
            store.mark_reviewed(id, path, content.as_bytes()).unwrap();
        }
        store.apply(id).unwrap();
        assert_eq!(
            read(tmp.path(), "SKILL.md"),
            "---\nname: alpha\ndescription: use when alpha\n---\nbody v2\n"
        );
        assert_eq!(read(tmp.path(), "notes.md"), "notes the procedure needs\n");

        store.rollback(id).unwrap();
        assert_eq!(std::fs::read(skill.join("SKILL.md")).unwrap(), before_skill);
        assert_eq!(
            std::fs::read(skill.join("reference.md")).unwrap(),
            before_reference
        );
        assert!(
            !skill.join("notes.md").exists(),
            "a creation is removed again"
        );
        let change = store.change(id).unwrap().unwrap();
        assert!(change.is_applied());
        assert!(change.is_rolled_back());
        assert_eq!(
            change.outcome,
            Outcome::Approved,
            "the verdict is not rewritten"
        );
        assert_eq!(store.drift(id).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn hashing_is_per_file_not_whole_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let before_skill = std::fs::read(skill.join("SKILL.md")).unwrap();

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store.apply(id).unwrap();
        // The launch path rewrites the writing skill's voice.md cache every
        // launch; that must not read as a hand edit to SKILL.md.
        std::fs::write(skill.join("voice.md"), "a different voice, rewritten\n").unwrap();
        assert_eq!(store.drift(id).unwrap(), Vec::<String>::new());
        store.rollback(id).unwrap();
        assert_eq!(std::fs::read(skill.join("SKILL.md")).unwrap(), before_skill);
        assert_eq!(
            read(tmp.path(), "voice.md"),
            "a different voice, rewritten\n",
            "the unrelated cache file is left alone"
        );
    }

    #[test]
    fn a_rejected_proposal_leaves_a_row_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let before = std::fs::read(skill.join("SKILL.md")).unwrap();

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(id, Verdict::Rejected).unwrap();
        let refused = store.apply(id);
        assert!(matches!(refused, Err(SkillChangeError::Rejected(_))));
        assert_eq!(std::fs::read(skill.join("SKILL.md")).unwrap(), before);

        let change = store.change(id).unwrap().unwrap();
        assert_eq!(change.outcome, Outcome::Rejected);
        assert!(change.reviewed_at.is_some());
        assert!(!change.is_applied());
        assert_eq!(change.files.len(), 1);
        assert!(change.files[0].before_hash.is_some());
        assert!(
            change.files[0].proposed_blob.is_some(),
            "the proposed bytes are on the record"
        );
        assert!(change.files[0].after_hash.is_none());
        assert_eq!(store.changes_for(&root, "alpha").unwrap().len(), 1);
    }

    #[test]
    fn a_hand_edit_between_apply_and_rollback_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store.apply(id).unwrap();
        std::fs::write(skill.join("SKILL.md"), "the human edited this\n").unwrap();

        let refused = store.rollback(id);
        assert!(matches!(refused, Err(SkillChangeError::Edited { .. })));
        assert_eq!(read(tmp.path(), "SKILL.md"), "the human edited this\n");
        assert_eq!(store.drift(id).unwrap(), vec!["SKILL.md".to_string()]);
        assert!(!store.change(id).unwrap().unwrap().is_rolled_back());
    }

    /// An edit made while the proposal waited is not on the diff the human
    /// read: apply keeps it.
    #[test]
    fn an_edit_while_a_proposal_waits_refuses_the_apply() {
        let dir = tempfile::tempdir().unwrap();
        let store = SkillChangeStore::open(
            &dir.path().join("skill-changes"),
            Arc::new(SessionStore::open(Path::new(":memory:")).unwrap()),
        )
        .unwrap();
        let root = SkillRoot::project(dir.path());
        let skill = root.path.join("alpha");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "v1\n").unwrap();
        let id = store
            .begin(&request(&root, &[("SKILL.md", "v2\n")]))
            .unwrap();
        assert!(store.moved(id).unwrap().is_empty());

        std::fs::write(skill.join("SKILL.md"), "mine\n").unwrap();
        assert_eq!(store.moved(id).unwrap(), vec!["SKILL.md".to_string()]);
        store.settle(id, Verdict::Approved).unwrap();
        assert!(matches!(
            store.apply(id),
            Err(SkillChangeError::MovedSinceProposed { .. })
        ));
        assert_eq!(read(dir.path(), "SKILL.md"), "mine\n");

        // Put back, the same yes goes through.
        std::fs::write(skill.join("SKILL.md"), "v1\n").unwrap();
        store.apply(id).unwrap();
        assert_eq!(read(dir.path(), "SKILL.md"), "v2\n");
    }

    #[test]
    fn a_removed_file_refuses_a_rollback_too() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store.apply(id).unwrap();
        std::fs::remove_file(skill.join("SKILL.md")).unwrap();
        assert!(matches!(
            store.rollback(id),
            Err(SkillChangeError::Edited { .. })
        ));
    }

    #[test]
    fn a_skill_the_record_never_touched_is_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let before = read(tmp.path(), "SKILL.md");
        assert!(
            store.changes_for(&root, "alpha").unwrap().is_empty(),
            "zero rows is the ordinary state"
        );
        assert_eq!(read(tmp.path(), "SKILL.md"), before);
    }

    #[test]
    fn apply_is_gated_on_a_verdict_and_on_what_was_reviewed() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        assert!(matches!(
            store.apply(id),
            Err(SkillChangeError::NotSettled(_))
        ));
        // What the human is shown differs from what begin stored: apply
        // refuses, rather than writing something unreviewed.
        store
            .mark_reviewed(id, "SKILL.md", b"the reviewed bytes\n")
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        assert!(matches!(
            store.apply(id),
            Err(SkillChangeError::ChangedSinceReview { .. })
        ));
        store.mark_reviewed(id, "SKILL.md", b"body v2\n").unwrap();
        store.apply(id).unwrap();
        assert!(matches!(
            store.apply(id),
            Err(SkillChangeError::AlreadyApplied(_))
        ));
        assert!(matches!(
            store.settle(id, Verdict::Rejected),
            Err(SkillChangeError::AlreadySettled(_))
        ));
    }

    #[test]
    fn a_path_that_climbs_out_of_the_skill_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        for hostile in ["../alpha/SKILL.md", "/etc/passwd", "a/../../SKILL.md", ""] {
            let mut req = request(&root, &[]);
            req.files = vec![ProposedFile {
                path: hostile.to_string(),
                content: "body".to_string(),
            }];
            assert!(
                matches!(store.begin(&req), Err(SkillChangeError::BadPath(_))),
                "{hostile}"
            );
        }
        let mut req = request(&root, &[("SKILL.md", "body v2\n")]);
        req.skill = "../alpha".to_string();
        assert!(matches!(
            store.begin(&req),
            Err(SkillChangeError::BadSkill(_))
        ));
    }

    #[test]
    fn prior_bytes_are_content_addressed_and_deduplicated() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        let first = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        let second = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        // Two objects: one holds SKILL.md's prior bytes (what is on disk), the
        // other the proposed bytes begin was given. Both begins reuse them.
        assert_eq!(objects(&store), 2, "one object per distinct byte string");
        let hash = store.change(first).unwrap().unwrap().files[0]
            .before_hash
            .clone()
            .unwrap();
        assert_eq!(hash.len(), 64, "full sha256");
        assert_eq!(
            store.prior_bytes(second, "SKILL.md").unwrap().unwrap(),
            std::fs::read(root.skill_dir("alpha").unwrap().join("SKILL.md")).unwrap()
        );
        assert!(
            store.prior_bytes(second, "notes.md").is_err(),
            "a path outside the set is not a blob lookup"
        );
    }

    #[test]
    fn proposed_bytes_are_the_bytes_begin_was_given() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        let id = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        assert_eq!(
            store.proposed_bytes(id, "SKILL.md").unwrap().unwrap(),
            b"body v2\n",
            "the store hands back exactly what begin was given"
        );
        assert!(
            store.proposed_bytes(id, "notes.md").is_err(),
            "a path outside the set is not a blob lookup"
        );
    }

    #[test]
    fn apply_writes_the_stored_proposed_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        // The caller hands begin its bytes and never passes them to apply.
        let id = store
            .begin(&request(
                &root,
                &[
                    (
                        "SKILL.md",
                        "---\nname: alpha\ndescription: use when alpha\n---\nbody v2\n",
                    ),
                    ("notes.md", "notes the procedure needs\n"),
                ],
            ))
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store.apply(id).unwrap();
        assert_eq!(
            read(tmp.path(), "SKILL.md"),
            "---\nname: alpha\ndescription: use when alpha\n---\nbody v2\n"
        );
        assert_eq!(read(tmp.path(), "notes.md"), "notes the procedure needs\n");
    }

    #[test]
    fn rejected_blobs_are_retained_by_age_and_shared_ones_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        // Two changes over the same prior bytes and the same proposed bytes:
        // one rejected, one approved and applied. Dedup means one object holds
        // the prior bytes and one the proposal, and both changes name both.
        let rejected = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(rejected, Verdict::Rejected).unwrap();
        let approved = store
            .begin(&request(&root, &[("SKILL.md", "body v2\n")]))
            .unwrap();
        store.settle(approved, Verdict::Approved).unwrap();
        store.apply(approved).unwrap();
        assert_eq!(objects(&store), 2, "the two changes share both objects");

        // Age the objects past the young-object grace, then sweep with no
        // window at all.
        age_objects(&store);
        let report = store.retain_rejected(0).unwrap();
        assert_eq!(report.rows, 1, "the rejected row's blob references");
        assert_eq!(report.objects, 0, "still referenced by the applied change");
        assert_eq!(objects(&store), 2);

        // Once the applied change is gone from the picture, the bytes go.
        store
            .store
            .with_connection(|connection| {
                connection.execute(
                    "DELETE FROM skill_change_files WHERE change_id = ?1",
                    [approved.0],
                )
            })
            .unwrap();
        let report = store.retain_rejected(0).unwrap();
        assert_eq!(report.objects, 2, "the prior bytes and the proposal");
        assert_eq!(
            report.bytes,
            ("---\nname: alpha\ndescription: use when alpha\n---\nbody v1\n".len()
                + "body v2\n".len()) as u64
        );
        assert_eq!(objects(&store), 0);

        let change = store.change(rejected).unwrap().unwrap();
        assert_eq!(change.outcome, Outcome::Rejected, "the row stays");
        assert!(change.files[0].before_hash.is_some(), "the hash stays");
        assert!(change.files[0].before_blob.is_none(), "only the bytes go");
        assert!(
            change.files[0].proposed_blob.is_none(),
            "the proposed bytes go too"
        );
        assert_eq!(
            store.retain_rejected(0).unwrap(),
            RetentionReport::default()
        );
    }

    #[test]
    fn a_rejected_proposals_proposed_bytes_go_while_an_approved_ones_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        // Distinct proposals, so each is its own object: the prior SKILL.md,
        // the rejected proposal, and the approved proposal.
        let rejected = store
            .begin(&request(&root, &[("SKILL.md", "rejected body\n")]))
            .unwrap();
        store.settle(rejected, Verdict::Rejected).unwrap();
        let approved = store
            .begin(&request(&root, &[("SKILL.md", "approved body\n")]))
            .unwrap();
        store.settle(approved, Verdict::Approved).unwrap();
        store.apply(approved).unwrap();
        assert_eq!(objects(&store), 3);

        age_objects(&store);
        a_moment();
        let report = store.retain_rejected(0).unwrap();
        assert_eq!(report.rows, 1, "the rejected row");
        assert_eq!(
            report.objects, 1,
            "the rejected proposal's object goes; the approved one stays"
        );
        assert_eq!(objects(&store), 2);
        assert!(
            store
                .proposed_bytes(rejected, "SKILL.md")
                .unwrap()
                .is_none(),
            "the rejected proposal's bytes are gone"
        );
        assert_eq!(
            store.proposed_bytes(approved, "SKILL.md").unwrap().unwrap(),
            b"approved body\n",
            "the approved proposal's bytes survive"
        );
    }

    #[test]
    fn a_rejected_creation_is_a_retention_candidate_too() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        // A creation has no prior bytes, so only the proposed column names an
        // object: the candidate predicate must fire on either column.
        let id = store
            .begin(&request(
                &root,
                &[("notes.md", "notes the procedure needs\n")],
            ))
            .unwrap();
        store.settle(id, Verdict::Rejected).unwrap();
        let change = store.change(id).unwrap().unwrap();
        assert!(change.files[0].before_blob.is_none());
        assert!(change.files[0].proposed_blob.is_some());

        age_objects(&store);
        a_moment();
        let report = store.retain_rejected(0).unwrap();
        assert_eq!(
            report.rows, 1,
            "the candidate predicate fires on proposed_blob"
        );
        assert_eq!(report.objects, 1);
        assert!(store.proposed_bytes(id, "notes.md").unwrap().is_none());
    }

    #[test]
    fn a_sidecar_predating_the_proposed_columns_gains_them() {
        let connection = Connection::open_in_memory().unwrap();
        // The table as it shipped before this change: no proposed columns.
        connection
            .execute_batch(
                "CREATE TABLE skill_changes (
                     id INTEGER PRIMARY KEY,
                     root TEXT NOT NULL,
                     scope TEXT NOT NULL,
                     skill TEXT NOT NULL,
                     origin TEXT NOT NULL,
                     source_kind TEXT NOT NULL,
                     source_ref TEXT,
                     source_title TEXT,
                     reason TEXT NOT NULL,
                     proposer TEXT NOT NULL,
                     outcome TEXT NOT NULL DEFAULT 'proposed',
                     proposed_at TEXT NOT NULL,
                     reviewed_at TEXT,
                     rolled_back_at TEXT
                 );
                 CREATE TABLE skill_change_files (
                     change_id INTEGER NOT NULL,
                     path TEXT NOT NULL,
                     before_hash TEXT,
                     after_hash TEXT,
                     before_blob TEXT,
                     reviewed_hash TEXT,
                     PRIMARY KEY (change_id, path)
                 );",
            )
            .unwrap();
        migrate(&connection).unwrap();
        let columns: Vec<String> = connection
            .prepare("SELECT name FROM pragma_table_info('skill_change_files')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            columns.contains(&"proposed_hash".to_string()),
            "{columns:?}"
        );
        assert!(
            columns.contains(&"proposed_blob".to_string()),
            "{columns:?}"
        );
        assert!(
            columns.contains(&"before_blob".to_string()),
            "the existing columns stay: {columns:?}"
        );
        // Running it again is a no-op, not a duplicate-column error.
        migrate(&connection).unwrap();
    }

    #[test]
    fn a_change_row_outlives_its_session() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let session = sessions.create_session("the release").unwrap();
        let mut req = request(&root, &[("SKILL.md", "body v2\n")]);
        req = req.with_session(session, "the release");
        req.source_kind = SourceKind::Session;
        let id = store.begin(&req).unwrap();
        sessions.with_connection(|connection| {
            connection
                .execute("UPDATE sessions SET title = 'the 2.8 release'", [])
                .unwrap()
        });
        sessions.delete_session(session).unwrap();

        let change = store.change(id).unwrap().unwrap();
        assert_eq!(change.source_title.as_deref(), Some("the 2.8 release"));
        // Ids are used again: the next chat must not get the credit.
        assert_eq!(sessions.create_session("holiday plans").unwrap(), session);
        assert_eq!(change.source_session(), None);
        assert_eq!(change.outcome, Outcome::Proposed);
    }

    #[test]
    fn a_large_file_is_refused_rather_than_read() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let big = skill.join("huge.md");
        std::fs::write(&big, vec![b'x'; (MAX_SKILL_FILE + 1) as usize]).unwrap();
        assert!(matches!(
            store.begin(&request(&root, &[("huge.md", "small body")])),
            Err(SkillChangeError::TooLarge { .. })
        ));
        let _ = std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600));
    }

    type E = SkillChangeError;
    const V1: &str = "---\nname: alpha\ndescription: use when alpha\n---\nbody v1\n";

    fn get(dir: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(".gertie/skills/alpha").join(name)).ok()
    }

    fn put(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(".gertie/skills/alpha").join(name), text).unwrap();
    }

    fn approve(store: &SkillChangeStore, root: &SkillRoot, files: &[(&str, &str)]) -> ChangeId {
        let id = store.begin(&request(root, files)).unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        id
    }

    thread_local! {
        static FAILING: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
    }

    /// Called before each write: fails the ones [`block`] named, as a full disk would.
    pub(super) fn fail_if_told(target: &Path) -> std::io::Result<()> {
        match FAILING.with_borrow(|name| name.is_some_and(|name| target.ends_with(name))) {
            true => Err(std::io::ErrorKind::StorageFull.into()),
            false => Ok(()),
        }
    }

    /// Fails every write of `name` until [`unblock`].
    fn block(name: &'static str) {
        FAILING.set(Some(name));
    }

    fn unblock() {
        FAILING.set(None);
    }

    macro_rules! setup {
        ($tmp:ident, $store:ident, $root:ident, $sessions:ident) => {
            let $tmp = tempfile::tempdir().unwrap();
            let ($store, $sessions) = store_in($tmp.path());
            let $root = workspace($tmp.path());
            let _ = &$sessions;
        };
    }

    #[test]

    fn every_step_out_of_order_is_refused() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = store.begin(&request(&root, &[("SKILL.md", "v2")])).unwrap();
        assert!(matches!(store.apply(id), Err(E::NotSettled(_))));
        assert!(matches!(store.rollback(id), Err(E::NotApplied(_))));
        store.settle(id, Verdict::Approved).unwrap();
        assert!(matches!(
            store.settle(id, Verdict::Approved),
            Err(E::AlreadySettled(_))
        ));
        assert!(matches!(store.rollback(id), Err(E::NotApplied(_))));
        store.apply(id).unwrap();
        assert!(matches!(store.apply(id), Err(E::AlreadyApplied(_))));
        assert!(matches!(
            store.settle(id, Verdict::Rejected),
            Err(E::AlreadySettled(_))
        ));
        store.rollback(id).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert!(matches!(store.rollback(id), Err(E::AlreadyRolledBack(_))));
        assert!(matches!(store.apply(id), Err(E::AlreadyRolledBack(_))));
        let no = store.begin(&request(&root, &[("SKILL.md", "v3")])).unwrap();
        store.settle(no, Verdict::Rejected).unwrap();
        assert!(matches!(store.apply(no), Err(E::Rejected(_))));
        assert!(matches!(
            store.settle(no, Verdict::Approved),
            Err(E::AlreadySettled(_))
        ));
        assert!(matches!(store.rollback(no), Err(E::NotApplied(_))));
        let ghost = ChangeId(999);
        assert!(matches!(store.apply(ghost), Err(E::UnknownChange(_))));
        assert!(matches!(store.rollback(ghost), Err(E::UnknownChange(_))));
        assert!(matches!(
            store.settle(ghost, Verdict::Approved),
            Err(E::UnknownChange(_))
        ));
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
    }

    #[test]

    fn a_hand_change_before_the_save_refuses_all_of_it() {
        for case in ["edit", "delete", "create"] {
            setup!(tmp, store, root, s);
            let p = tmp.path();
            let id = approve(
                &store,
                &root,
                &[("SKILL.md", "v2"), ("new.md", "n"), ("reference.md", "r2")],
            );
            let hit = match case {
                "edit" => {
                    put(p, "reference.md", "mine");
                    "reference.md"
                }
                "delete" => {
                    std::fs::remove_file(p.join(".gertie/skills/alpha/reference.md")).unwrap();
                    "reference.md"
                }
                _ => {
                    put(p, "new.md", "mine");
                    "new.md"
                }
            };
            assert!(
                matches!(store.apply(id), Err(E::MovedSinceProposed { path }) if path == hit),
                "{case}"
            );
            assert_eq!(get(p, "SKILL.md").unwrap(), V1, "{case}: nothing landed");
            assert!(!store.change(id).unwrap().unwrap().is_applied());
        }
    }

    #[test]

    fn a_hand_change_before_the_rollback_refuses_all_of_it() {
        for case in ["edit", "delete", "edit-created"] {
            setup!(tmp, store, root, s);
            let p = tmp.path();
            let id = approve(
                &store,
                &root,
                &[("SKILL.md", "v2"), ("new.md", "n"), ("reference.md", "r2")],
            );
            store.apply(id).unwrap();
            let dir = p.join(".gertie/skills/alpha");
            let hit = match case {
                "edit" => {
                    put(p, "reference.md", "mine");
                    "reference.md"
                }
                "delete" => {
                    std::fs::remove_file(dir.join("reference.md")).unwrap();
                    "reference.md"
                }
                _ => {
                    put(p, "new.md", "mine");
                    "new.md"
                }
            };
            assert!(
                matches!(store.rollback(id), Err(E::Edited { path }) if path == hit),
                "{case}"
            );
            assert_eq!(
                get(p, "SKILL.md").unwrap(),
                "v2",
                "{case}: nothing restored"
            );
            assert_eq!(store.drift(id).unwrap(), vec![hit.to_string()]);
        }
    }

    #[test]

    fn a_file_written_by_hand_with_the_same_text_is_not_ours_to_remove() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("new.md", "same")]);
        put(p, "new.md", "same"); // the person wrote it themselves
        let applied = store.apply(id);
        let rolled = store.rollback(id);
        assert_eq!(
            get(p, "new.md").as_deref(),
            Some("same"),
            "apply={applied:?} rollback={rolled:?}"
        );
    }

    #[test]

    fn two_proposals_from_one_base_save_one_at_a_time() {
        for first_is_a in [true, false] {
            setup!(tmp, store, root, s);
            let p = tmp.path();
            let a = approve(&store, &root, &[("SKILL.md", "A")]);
            let b = approve(&store, &root, &[("SKILL.md", "B")]);
            let (x, y, yt) = if first_is_a { (a, b, "B") } else { (b, a, "A") };
            store.apply(x).unwrap();
            assert!(matches!(store.apply(y), Err(E::MovedSinceProposed { .. })));
            store.rollback(x).unwrap();
            store.apply(y).unwrap();
            assert_eq!(get(p, "SKILL.md").unwrap(), yt);
            assert!(matches!(store.rollback(x), Err(E::AlreadyRolledBack(_))));
            store.rollback(y).unwrap();
            assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        }
    }

    #[test]

    fn stacked_changes_roll_back_newest_first_only() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let a = approve(&store, &root, &[("SKILL.md", "A"), ("one.md", "1")]);
        store.apply(a).unwrap();
        let b = approve(&store, &root, &[("SKILL.md", "B"), ("two.md", "2")]);
        store.apply(b).unwrap();
        assert!(matches!(store.rollback(a), Err(E::LaterFirst(later)) if later == b));
        assert_eq!(get(p, "one.md").unwrap(), "1");
        store.rollback(b).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), "A");
        assert_eq!(get(p, "two.md"), None);
        store.rollback(a).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert_eq!(get(p, "one.md"), None);
    }

    #[test]

    fn the_same_text_twice_is_saved_once_and_undone_once() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let a = approve(&store, &root, &[("SKILL.md", "v2")]);
        let b = approve(&store, &root, &[("SKILL.md", "v2")]);
        store.apply(a).unwrap();
        assert!(matches!(store.apply(b), Err(E::MovedSinceProposed { .. })));
        store.settle(b, Verdict::Rejected).unwrap();
        assert_eq!(
            get(p, "SKILL.md").unwrap(),
            "v2",
            "letting it go leaves the first"
        );
        store.rollback(a).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
    }

    #[test]

    fn an_older_change_waits_for_the_later_ones_whatever_the_file_reads() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let mut ids = vec![];
        for text in ["v2", V1, "v2"] {
            let id = approve(&store, &root, &[("SKILL.md", text)]);
            store.apply(id).unwrap();
            ids.push(id);
        }
        assert!(matches!(store.rollback(ids[0]), Err(E::LaterFirst(_))));
        for id in ids.into_iter().rev() {
            store.rollback(id).unwrap();
        }
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
    }

    /// Later is by when it was saved, not when it was proposed.
    #[test]

    fn the_order_that_counts_is_the_order_of_saving() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let first = approve(&store, &root, &[("SKILL.md", "A")]);
        let second = approve(&store, &root, &[("SKILL.md", "B")]);
        store.apply(second).unwrap();
        put(p, "SKILL.md", V1);
        store.apply(first).unwrap();
        assert!(matches!(store.rollback(second), Err(E::LaterFirst(over)) if over == first));
        store.rollback(first).unwrap();
        store.rollback(second).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
    }

    #[test]

    fn a_refinement_is_refused_once_its_skill_was_undone() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _s) = store_in(tmp.path());
        let root = SkillRoot::project(tmp.path());
        let create = approve(&store, &root, &[("SKILL.md", V1)]);
        store.apply(create).unwrap();
        let refine = approve(&store, &root, &[("reference.md", "more")]);
        store.rollback(create).unwrap();
        let applied = store.apply(refine);
        assert!(matches!(applied, Err(E::NoSkillFile(_))), "{applied:?}");
        assert!(store.check(refine).is_err());
        store.settle(refine, Verdict::Rejected).unwrap();
        assert!(
            !root.skill_dir("alpha").unwrap().exists() || get(tmp.path(), "SKILL.md").is_some(),
            "apply={applied:?}, SKILL.md={:?}, reference.md={:?}",
            get(tmp.path(), "SKILL.md"),
            get(tmp.path(), "reference.md")
        );
    }

    #[test]

    fn a_creation_is_undone_after_what_was_added_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _s) = store_in(tmp.path());
        let root = SkillRoot::project(tmp.path());
        let create = approve(&store, &root, &[("SKILL.md", V1)]);
        store.apply(create).unwrap();
        let refine = approve(&store, &root, &[("reference.md", "more")]);
        store.apply(refine).unwrap();
        let r = store.rollback(create);
        assert!(matches!(r, Err(E::LaterFirst(_))), "{r:?}");
        store.rollback(refine).unwrap();
        store.rollback(create).unwrap();
        assert!(!root.skill_dir("alpha").unwrap().exists());
        assert!(
            get(tmp.path(), "reference.md").is_none(),
            "rollback={r:?}, SKILL.md={:?}, reference.md={:?}",
            get(tmp.path(), "SKILL.md"),
            get(tmp.path(), "reference.md")
        );
    }

    #[test]

    fn a_save_that_fails_partway_is_taken_back_and_can_be_retried() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(
            &store,
            &root,
            &[
                ("SKILL.md", "v2"),
                ("docs/a.md", "a"),
                ("reference.md", "r2"),
            ],
        );
        for name in ["reference.md", "a.md"] {
            block(name);
            let e = store.apply(id);
            unblock();
            assert!(matches!(e, Err(E::Io(_))), "{e:?}");
            assert_eq!(get(p, "SKILL.md").unwrap(), V1, "{name}");
            assert_eq!(get(p, "reference.md").unwrap(), "reference v1\n");
            assert!(
                !p.join(".gertie/skills/alpha/docs").exists(),
                "no empty folder stays"
            );
            let change = store.change(id).unwrap().unwrap();
            assert!(!change.is_applied() && change.apply_order.is_none());
        }
        store.apply(id).unwrap();
        store.rollback(id).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert_eq!(get(p, "reference.md").unwrap(), "reference v1\n");
        assert!(!p.join(".gertie/skills/alpha/docs").exists());
    }

    /// What a crash partway leaves: one file written, nothing recorded.
    #[test]

    fn a_save_cut_off_by_a_crash_can_be_retried_or_let_go() {
        for retry in [true, false] {
            setup!(tmp, store, root, s);
            let p = tmp.path();
            let id = approve(
                &store,
                &root,
                &[("SKILL.md", "v2"), ("new.md", "n"), ("reference.md", "r2")],
            );
            store
                .store
                .with_connection(|c| c.execute("UPDATE skill_changes SET apply_order = 1", []))
                .unwrap();
            put(p, "SKILL.md", "v2");
            put(p, "new.md", "n");
            if retry {
                store.apply(id).unwrap();
                assert_eq!(get(p, "reference.md").unwrap(), "r2");
                store.rollback(id).unwrap();
            } else {
                put(p, "reference.md", "mine");
                assert!(matches!(store.apply(id), Err(E::MovedSinceProposed { .. })));
                store.settle(id, Verdict::Rejected).unwrap();
                assert_eq!(
                    get(p, "reference.md").unwrap(),
                    "mine",
                    "an edit since stays"
                );
            }
            assert_eq!(get(p, "SKILL.md").unwrap(), V1, "retry={retry}");
            assert_eq!(get(p, "new.md"), None, "retry={retry}");
        }
    }

    #[test]

    fn a_yes_that_can_never_be_saved_can_be_let_go() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2"), ("reference.md", "r2")]);
        put(p, "SKILL.md", "fixed by hand");
        assert!(matches!(store.apply(id), Err(E::MovedSinceProposed { .. })));
        store.settle(id, Verdict::Rejected).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), "fixed by hand");
        assert_eq!(
            store.change(id).unwrap().unwrap().outcome,
            Outcome::Rejected
        );
    }

    #[test]

    fn a_rollback_that_fails_partway_is_taken_back_and_can_be_retried() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2"), ("reference.md", "r2")]);
        store.apply(id).unwrap();
        block("reference.md");
        let first = store.rollback(id);
        unblock();
        assert!(matches!(first, Err(E::Io(_))), "{first:?}");
        assert_eq!(get(p, "SKILL.md").unwrap(), "v2", "not half of each");
        // A crash there instead leaves one file restored: that finishes too.
        put(p, "SKILL.md", V1);
        store.rollback(id).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert_eq!(get(p, "reference.md").unwrap(), "reference v1\n");
    }

    /// A file the change made, removed by hand since, is already as it was.
    #[test]

    fn a_rollback_accepts_a_created_file_that_is_already_gone() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2"), ("docs/new.md", "n")]);
        store.apply(id).unwrap();
        std::fs::remove_file(p.join(".gertie/skills/alpha/docs/new.md")).unwrap();
        store.rollback(id).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert!(!p.join(".gertie/skills/alpha/docs").exists());
    }

    fn trigger(store: &SkillChangeStore, on: &str, table: &str) {
        store.store.with_connection(|c| c.execute_batch(&if on.is_empty() { "DROP TRIGGER stop".to_string() } else {
        format!("CREATE TRIGGER stop BEFORE UPDATE OF {on} ON {table} BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END") })).unwrap();
    }

    #[test]

    fn a_rollback_whose_record_write_failed_can_be_retried() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2")]);
        store.apply(id).unwrap();
        trigger(&store, "rolled_back_at", "skill_changes");
        let first = store.rollback(id);
        trigger(&store, "", "");
        let second = store.rollback(id);
        assert!(
            second.is_ok(),
            "first={first:?}; retry={second:?}; SKILL.md back to v1={}",
            get(p, "SKILL.md").unwrap() == V1
        );
    }

    #[test]

    fn a_save_whose_record_write_failed_is_taken_back() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2"), ("new.md", "n")]);
        trigger(&store, "after_hash", "skill_change_files");
        assert!(store.apply(id).is_err());
        assert_eq!(
            get(p, "SKILL.md").unwrap(),
            V1,
            "off the record, off the disk"
        );
        assert_eq!(get(p, "new.md"), None);
        trigger(&store, "", "");
        store.apply(id).unwrap();
        store.rollback(id).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        assert_eq!(get(p, "new.md"), None);
    }

    #[test]

    fn a_path_is_written_one_way_and_is_a_file_or_a_folder() {
        setup!(tmp, store, root, s);
        let proposed = |paths: &[&str]| -> Vec<ProposedFile> {
            paths
                .iter()
                .map(|path| ProposedFile {
                    path: path.to_string(),
                    content: "x".into(),
                })
                .collect()
        };
        for paths in [
            &["SKILL.md", "docs", "docs/steps.md"][..],
            &["docs/steps.md", "docs"],
        ] {
            let refused = sanitize_skill_files(&proposed(paths), None, None);
            assert!(
                matches!(&refused, Err(E::PathClash(path)) if path == "docs"),
                "{refused:?}"
            );
            let mut request = request(&root, &[]);
            request.files = proposed(paths);
            assert!(matches!(store.begin(&request), Err(E::PathClash(_))));
        }
        for path in ["docs/./steps.md", "docs//steps.md", "docs/"] {
            assert!(
                matches!(
                    sanitize_skill_files(&proposed(&[path]), None, None),
                    Err(E::BadPath(_))
                ),
                "{path}"
            );
            assert!(
                matches!(
                    store.begin(&request(&root, &[(path, "x")])),
                    Err(E::BadPath(_))
                ),
                "{path}"
            );
        }
        assert!(
            sanitize_skill_files(
                &proposed(&["docs/a.md", "docs/b.md", "docs.md"]),
                None,
                None
            )
            .is_ok()
        );
    }

    #[test]

    fn retention_spares_every_object_another_change_needs() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let mk = |f: &[(&str, &str)]| store.begin(&request(&root, f)).unwrap();
        // One rejected change per content the others need.
        let rej1 = mk(&[("SKILL.md", "applied"), ("reference.md", "pending")]);
        let rej2 = mk(&[("SKILL.md", "approved"), ("reference.md", "undone")]);
        store.settle(rej1, Verdict::Rejected).unwrap();
        store.settle(rej2, Verdict::Rejected).unwrap();
        let undone = approve(&store, &root, &[("reference.md", "undone")]);
        store.apply(undone).unwrap();
        store.rollback(undone).unwrap();
        let pending = mk(&[("reference.md", "pending")]);
        let approved = approve(&store, &root, &[("voice.md", "approved")]);
        let applied = approve(&store, &root, &[("SKILL.md", "applied")]);
        store.apply(applied).unwrap();
        age_objects(&store);
        a_moment();
        let report = store.retain_rejected(0).unwrap();
        assert_eq!((report.rows, report.objects), (4, 0));
        assert_eq!(
            store
                .proposed_bytes(undone, "reference.md")
                .unwrap()
                .unwrap(),
            b"undone"
        );
        assert!(store.prior_bytes(undone, "reference.md").unwrap().is_some());
        store.rollback(applied).unwrap();
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        store.apply(approved).unwrap();
        store.settle(pending, Verdict::Approved).unwrap();
        store.apply(pending).unwrap();
        store.rollback(pending).unwrap();
        store.rollback(approved).unwrap();
        assert_eq!(get(p, "voice.md").unwrap(), "voice sample\n");
    }

    #[test]

    fn a_begin_reusing_an_old_orphan_freshens_it() {
        setup!(tmp, store, root, s);
        let rej = store.begin(&request(&root, &[("SKILL.md", "x")])).unwrap();
        store.settle(rej, Verdict::Rejected).unwrap();
        age_objects(&store);
        // What begin does before its row lands.
        store.write_object(&sha256(b"x"), b"x").unwrap();
        a_moment();
        store.retain_rejected(0).unwrap();
        assert!(store.objects_dir().join(sha256(b"x")).exists());
    }

    #[test]

    fn the_window_counts_from_the_refusal() {
        setup!(tmp, store, root, s);
        let id = store.begin(&request(&root, &[("SKILL.md", "x")])).unwrap();
        store.store.with_connection(|c| c.execute("UPDATE skill_changes SET proposed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-40 days')", [])).unwrap();
        store.settle(id, Verdict::Rejected).unwrap();
        age_objects(&store);
        let r = store.retain_rejected(30).unwrap();
        assert_eq!(r.rows, 0, "refused a moment ago, swept already: {r:?}");
        store
            .store
            .with_connection(|c| {
                c.execute("UPDATE skill_changes SET reviewed_at = proposed_at", [])
            })
            .unwrap();
        assert_eq!(store.retain_rejected(30).unwrap().rows, 1);
    }

    #[test]

    fn a_damaged_object_is_never_written_over_a_skill() {
        setup!(tmp, store, root, s);
        let id = approve(&store, &root, &[("SKILL.md", "v2")]);
        store.apply(id).unwrap();
        let blob = store.change(id).unwrap().unwrap().files[0]
            .before_blob
            .clone()
            .unwrap();
        std::fs::write(store.objects_dir().join(blob), "").unwrap(); // a power cut before the data landed
        let r = store.rollback(id);
        assert!(matches!(r, Err(E::MissingBlob { .. })), "{r:?}");
        assert_eq!(get(tmp.path(), "SKILL.md").unwrap(), "v2");
        // Proposing over the same bytes again mends the object.
        put(tmp.path(), "SKILL.md", V1);
        store.begin(&request(&root, &[("SKILL.md", "v3")])).unwrap();
        put(tmp.path(), "SKILL.md", "v2");
        store.rollback(id).unwrap();
        assert_eq!(get(tmp.path(), "SKILL.md").unwrap(), V1);
    }

    #[test]

    fn two_proposals_at_once_do_not_collide() {
        let mut errors = vec![];
        for round in 0..25 {
            setup!(tmp, store, root, s);
            let text = format!("{round}").repeat(20000);
            let text = text.as_str();
            std::thread::scope(|scope| {
                let hs: Vec<_> = (0..4)
                    .map(|_| {
                        let (store, root) = (&store, &root);
                        scope.spawn(move || store.begin(&request(root, &[("SKILL.md", text)])))
                    })
                    .collect();
                for h in hs {
                    if let Err(e) = h.join().unwrap() {
                        errors.push(e.to_string());
                    }
                }
            });
        }
        assert!(
            errors.is_empty(),
            "{} of 100 begins failed, e.g. {:?}",
            errors.len(),
            errors.first()
        );
    }

    #[test]

    fn a_missing_object_refuses_before_any_write() {
        setup!(tmp, store, root, s);
        let p = tmp.path();
        let id = approve(&store, &root, &[("SKILL.md", "v2"), ("reference.md", "r2")]);
        let c = store.change(id).unwrap().unwrap();
        let blob = store
            .objects_dir()
            .join(c.files[1].proposed_blob.clone().unwrap());
        let kept = std::fs::read(&blob).unwrap();
        std::fs::remove_file(&blob).unwrap();
        assert!(store.apply(id).is_err());
        assert_eq!(get(p, "SKILL.md").unwrap(), V1);
        std::fs::write(&blob, kept).unwrap();
        store.apply(id).unwrap();
        std::fs::remove_file(
            store
                .objects_dir()
                .join(c.files[1].before_blob.clone().unwrap()),
        )
        .unwrap();
        assert!(matches!(store.rollback(id), Err(E::MissingBlob { .. })));
        assert_eq!(get(p, "SKILL.md").unwrap(), "v2");
    }

    /// Takes a database back to before the proposed bytes were stored, or, for
    /// `released`, to 2.7.0, which had no skill record at all.
    fn age_schema(db: &Path, released: bool) {
        Connection::open(db)
            .unwrap()
            .execute_batch(if released {
                "DROP TABLE skill_change_files; DROP TABLE skill_changes;"
            } else {
                "ALTER TABLE skill_change_files DROP COLUMN proposed_hash;
         ALTER TABLE skill_change_files DROP COLUMN proposed_blob;
         ALTER TABLE skill_changes DROP COLUMN apply_order;"
            })
            .unwrap();
    }

    fn on_disk(dir: &Path) -> SkillChangeStore {
        let sessions = SessionStore::open(&dir.join("sessions.db")).unwrap();
        SkillChangeStore::open(&dir.join("skill-changes"), Arc::new(sessions)).unwrap()
    }

    #[test]

    fn an_older_database_opens_and_its_rows_still_work() {
        for released in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let p = tmp.path();
            let root = workspace(p);
            let (applied, approved, pending) = {
                let store = on_disk(p);
                store.store.create_session("first chat").unwrap();
                let applied = approve(&store, &root, &[("SKILL.md", "v2"), ("made.md", "m")]);
                store.apply(applied).unwrap();
                let approved = approve(&store, &root, &[("voice.md", "v2")]);
                let pending = store
                    .begin(&request(&root, &[("reference.md", "r2")]))
                    .unwrap();
                (applied, approved, pending)
            };
            age_schema(&p.join("sessions.db"), released);
            for _ in 0..2 {
                on_disk(p);
            }
            let store = on_disk(p);
            assert_eq!(store.store.list_sessions().unwrap()[0].title, "first chat");
            if released {
                assert!(store.changes_in(&root).unwrap().is_empty());
            } else {
                assert_eq!(store.changes_in(&root).unwrap().len(), 3);
                assert!(matches!(store.apply(approved), Err(E::MissingBlob { .. })));
                std::fs::remove_file(p.join(".gertie/skills/alpha/voice.md")).unwrap();
                assert_eq!(store.moved(approved).unwrap(), ["voice.md"]);
                store.settle(approved, Verdict::Rejected).unwrap();
                store.settle(pending, Verdict::Rejected).unwrap();
                store.rollback(applied).unwrap();
                assert_eq!(get(p, "SKILL.md").unwrap(), V1);
                assert_eq!(get(p, "made.md"), None);
            }
            let id = approve(&store, &root, &[("reference.md", "r3")]);
            store.apply(id).unwrap();
            store.rollback(id).unwrap();
            assert_eq!(get(p, "reference.md").unwrap(), "reference v1\n");
        }
    }

    #[test]

    fn two_gerties_can_open_an_older_database_at_once() {
        for _ in 0..15 {
            let tmp = tempfile::tempdir().unwrap();
            let db = tmp.path().join("sessions.db");
            drop(SessionStore::open(&db).unwrap());
            age_schema(&db, false);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        let connection = Connection::open(&db).unwrap();
                        connection
                            .busy_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                        migrate(&connection).unwrap();
                    });
                }
            });
        }
    }
}
