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
//!   change will touch and inserts a `proposed` row.
//! - [`SkillChangeStore::settle`] records the human's verdict on that row.
//! - [`SkillChangeStore::apply`] writes the bytes, then records the hashes it
//!   actually wrote.
//! - [`SkillChangeStore::rollback`] puts the prior bytes back, and refuses when
//!   the file moved since apply rather than clobbering a hand edit.
//!
//! Prior bytes are content-addressed by full sha256 under `<dir>/objects/`, a
//! sibling of the snapshot store's own objects. Not the snapshot store itself:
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
//! as text with no foreign key, and `source_title` keeps the citation readable
//! after the chat is deleted; `SessionStore::delete_session` in
//! `gertie-core/src/lib.rs` never touches these tables. Only the bytes of a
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

/// What one [`SkillChangeStore::begin`] needs. `paths` is every file the change
/// set will touch, workspace-free relative paths inside the skill's directory.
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
    pub paths: Vec<String>,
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
    /// A file path is absolute, holds a `..`, or resolves outside the skill.
    BadPath(String),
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
    /// A file of the change set got no bytes at apply time.
    MissingBytes {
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
    /// The prior bytes are gone from the object store.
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
                write!(f, "`{path}` does not stay inside the skill")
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
            SkillChangeError::MissingBytes { path } => {
                write!(f, "apply got no bytes for `{path}`")
            }
            SkillChangeError::ChangedSinceReview { path } => {
                write!(f, "`{path}` is not what was reviewed; refusing to write")
            }
            SkillChangeError::Edited { path } => write!(
                f,
                "`{path}` changed on disk since the change was applied; refusing to overwrite it"
            ),
            SkillChangeError::MissingBlob { path } => {
                write!(f, "the prior bytes of `{path}` are gone from the store")
            }
        }
    }
}

impl std::error::Error for SkillChangeError {}

/// The skill change record, over the shared sidecar. One store per process is
/// enough; `open` reads nothing and creates only the objects directory.
pub struct SkillChangeStore {
    objects: PathBuf,
    store: Arc<SessionStore>,
}

impl SkillChangeStore {
    /// Opens the store rooted at `dir`, typically
    /// `~/.local/share/gertie/skill-changes`. The tables ride `sessions.db`,
    /// created by [`crate::memory::migrate`] at `SessionStore::open` time.
    pub fn open(dir: &Path, store: Arc<SessionStore>) -> Result<Self, SkillChangeError> {
        let objects = dir.join("objects");
        std::fs::create_dir_all(&objects)?;
        Ok(Self { objects, store })
    }

    /// Where the content-addressed prior bytes live.
    pub fn objects_dir(&self) -> &Path {
        &self.objects
    }

    /// Captures the prior bytes of every file in the request and opens a
    /// `proposed` change set. Reads and object writes happen before the lock,
    /// so only the row inserts hold it.
    pub fn begin(&self, request: &ChangeRequest) -> Result<ChangeId, SkillChangeError> {
        let skill_dir = request.root.skill_dir(&request.skill)?;
        let mut paths: Vec<String> = Vec::new();
        let mut prior: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        for path in &request.paths {
            let target = skill_file(&skill_dir, path)?;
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
            paths.push(path.clone());
            prior.push((path.clone(), captured.0, captured.1));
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
            for (path, before_hash, before_blob) in &prior {
                transaction.execute(
                    "INSERT INTO skill_change_files (change_id, path, before_hash, before_blob)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![id.0, path, before_hash, before_blob],
                )?;
            }
            transaction.commit()?;
            Ok::<ChangeId, SkillChangeError>(id)
        })?;
        Ok(id)
    }

    /// Records the human's verdict on a proposed change. One verdict per
    /// change: the record is history, so a second answer is refused rather
    /// than overwriting the first.
    pub fn settle(&self, id: ChangeId, verdict: Verdict) -> Result<(), SkillChangeError> {
        let outcome = match verdict {
            Verdict::Approved => Outcome::Approved,
            Verdict::Edited => Outcome::Edited,
            Verdict::Rejected => Outcome::Rejected,
        };
        self.store.with_connection(|connection| {
            let current: Option<String> = connection
                .query_row(
                    "SELECT outcome FROM skill_changes WHERE id = ?1",
                    [id.0],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })?;
            let Some(current) = current else {
                return Err(SkillChangeError::UnknownChange(id));
            };
            if Outcome::from_name(&current) != Outcome::Proposed {
                return Err(SkillChangeError::AlreadySettled(id));
            }
            connection.execute(
                "UPDATE skill_changes
                 SET outcome = ?2, reviewed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id = ?1",
                rusqlite::params![id.0, outcome.as_str()],
            )?;
            Ok(())
        })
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

    /// Writes the change's bytes to disk, then records the hashes actually
    /// written. Every file of the change set must get bytes, so a partial apply
    /// is refused instead of landing half a change. A change that was never
    /// settled, or was rejected, is refused: the verdict is the gate.
    pub fn apply(&self, id: ChangeId, files: &[(String, Vec<u8>)]) -> Result<(), SkillChangeError> {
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
        let skill_dir = change.root.skill_dir(&change.skill)?;
        // Every file the set names, in order, resolved and checked before
        // anything is written.
        let mut writes: Vec<(String, PathBuf, &[u8])> = Vec::new();
        for file in &change.files {
            let target = skill_file(&skill_dir, &file.path)?;
            let Some((_, bytes)) = files.iter().find(|(path, _)| path == &file.path) else {
                return Err(SkillChangeError::MissingBytes {
                    path: file.path.clone(),
                });
            };
            if let Some(reviewed) = &file.reviewed_hash
                && *reviewed != sha256(bytes)
            {
                return Err(SkillChangeError::ChangedSinceReview {
                    path: file.path.clone(),
                });
            }
            writes.push((file.path.clone(), target, bytes.as_slice()));
        }
        for (_, target, bytes) in &writes {
            write_atomically(target, bytes)?;
        }
        self.store.with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            for (path, _, bytes) in &writes {
                transaction.execute(
                    "UPDATE skill_change_files SET after_hash = ?3
                     WHERE change_id = ?1 AND path = ?2",
                    rusqlite::params![id.0, path, sha256(bytes)],
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// Puts the prior bytes back, byte for byte. A file whose content no longer
    /// matches the hash apply recorded is refused, never overwritten, and so is
    /// a file that was removed by hand. A file the change created is removed
    /// again. Files that never landed (a partial apply) are left alone.
    pub fn rollback(&self, id: ChangeId) -> Result<(), SkillChangeError> {
        let change = self
            .change(id)?
            .ok_or(SkillChangeError::UnknownChange(id))?;
        if change.is_rolled_back() {
            return Err(SkillChangeError::AlreadyRolledBack(id));
        }
        let applied: Vec<&ChangeFile> = change
            .files
            .iter()
            .filter(|file| file.after_hash.is_some())
            .collect();
        if applied.is_empty() {
            return Err(SkillChangeError::NotApplied(id));
        }
        let skill_dir = change.root.skill_dir(&change.skill)?;
        // Read and check every file before writing any of them, so a refusal
        // halfway through cannot leave a half-restored skill.
        let mut restores: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
        for file in &applied {
            let target = skill_file(&skill_dir, &file.path)?;
            // The file must still hold exactly what apply wrote. Gone from
            // disk, or changed: a hand edit, which a restore must not undo.
            let unchanged =
                capture(&target)?.is_some_and(|(hash, _)| Some(&hash) == file.after_hash.as_ref());
            if !unchanged {
                return Err(SkillChangeError::Edited {
                    path: file.path.clone(),
                });
            }
            let prior = match &file.before_blob {
                Some(blob) => Some(std::fs::read(self.objects.join(blob)).map_err(|_| {
                    SkillChangeError::MissingBlob {
                        path: file.path.clone(),
                    }
                })?),
                None => None,
            };
            restores.push((target, prior));
        }
        for (target, prior) in &restores {
            match prior {
                Some(bytes) => write_atomically(target, bytes)?,
                None => match std::fs::remove_file(target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(SkillChangeError::Io(error)),
                },
            }
        }
        self.store.with_connection(|connection| {
            connection.execute(
                "UPDATE skill_changes
                 SET rolled_back_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id = ?1",
                [id.0],
            )?;
            Ok(())
        })
    }

    /// One change set, files in path order.
    pub fn change(&self, id: ChangeId) -> Result<Option<Change>, SkillChangeError> {
        self.store
            .with_connection(|connection| read_change(connection, id).map_err(SkillChangeError::Db))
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
            Some(blob) => Ok(Some(std::fs::read(self.objects.join(blob))?)),
            None => Ok(None),
        }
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
            let current = capture(&target)?.map(|(hash, _)| hash);
            if current.as_ref() != file.after_hash.as_ref() {
                drifted.push(file.path.clone());
            }
        }
        Ok(drifted)
    }

    /// Drops the prior bytes of rejected proposals older than `window_days`.
    /// A rejection writes nothing to disk, so those blobs exist only to show
    /// what the file looked like when the proposal arrived; the row and its
    /// hashes stay, so the refusal is still on the record. An applied change is
    /// never touched, whatever its age: its blob is what rollback reads.
    /// Objects younger than [`YOUNG_OBJECT`] are spared, so a begin racing this
    /// pass cannot lose one.
    pub fn retain_rejected(&self, window_days: i64) -> Result<RetentionReport, SkillChangeError> {
        let mut report = RetentionReport::default();
        let candidates: Vec<(i64, String, String)> = self.store.with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            let rows: Vec<(i64, String, String)> = {
                let mut statement = transaction.prepare(
                    "SELECT f.change_id, f.path, f.before_blob
                     FROM skill_change_files f
                     JOIN skill_changes c ON c.id = f.change_id
                     WHERE c.outcome = 'rejected'
                       AND f.before_blob IS NOT NULL
                       AND c.proposed_at < strftime('%Y-%m-%dT%H:%M:%fZ','now', ?1)",
                )?;
                let rows = statement
                    .query_map(rusqlite::params![format!("-{window_days} days")], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (change_id, path, _) in &rows {
                transaction.execute(
                    "UPDATE skill_change_files SET before_blob = NULL
                     WHERE change_id = ?1 AND path = ?2",
                    rusqlite::params![change_id, path],
                )?;
            }
            transaction.commit()?;
            Ok::<Vec<(i64, String, String)>, SkillChangeError>(rows)
        })?;
        report.rows = candidates.len();
        let referenced: std::collections::HashSet<String> =
            self.store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT before_blob FROM skill_change_files WHERE before_blob IS NOT NULL",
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
        if object.exists() {
            // Freshen it, so a retention pass racing this begin (it spares
            // young objects) cannot take it before the row lands.
            let _ = std::fs::File::options()
                .write(true)
                .open(&object)
                .and_then(|file| file.set_modified(std::time::SystemTime::now()));
            return Ok(hash.to_string());
        }
        let temporary = self.objects.join(format!(".{hash}.tmp"));
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        drop(file);
        std::fs::rename(&temporary, &object)?;
        Ok(hash.to_string())
    }
}

/// One change set and its files, read on a held connection.
fn read_change(connection: &Connection, id: ChangeId) -> Result<Option<Change>, rusqlite::Error> {
    let row = connection
        .query_row(
            "SELECT root, scope, skill, origin, source_kind, source_ref, source_title,
                    reason, proposer, outcome, proposed_at, reviewed_at, rolled_back_at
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
    )) = row
    else {
        return Ok(None);
    };
    let files = {
        let mut statement = connection.prepare(
            "SELECT path, before_hash, after_hash, before_blob, reviewed_hash
             FROM skill_change_files WHERE change_id = ?1 ORDER BY path",
        )?;
        let rows = statement.query_map([id.0], |row| {
            Ok(ChangeFile {
                path: row.get(0)?,
                before_hash: row.get(1)?,
                after_hash: row.get(2)?,
                before_blob: row.get(3)?,
                reviewed_hash: row.get(4)?,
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
        files,
    }))
}

/// The sidecar tables. Called from [`crate::memory::migrate`], which
/// `SessionStore::open` runs, so every store that has memory has this record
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
             rolled_back_at TEXT
         );
         CREATE INDEX IF NOT EXISTS skill_changes_by_skill
             ON skill_changes(root, skill, id);
         CREATE TABLE IF NOT EXISTS skill_change_files (
             change_id INTEGER NOT NULL REFERENCES skill_changes(id) ON DELETE CASCADE,
             path TEXT NOT NULL,
             before_hash TEXT,
             after_hash TEXT,
             before_blob TEXT,
             reviewed_hash TEXT,
             PRIMARY KEY (change_id, path)
         );",
    )
}

/// A change file's path, checked to stay inside the skill's directory: no
/// absolute path, no `.` or `..` component, so `skill_dir.join(path)` cannot
/// climb out.
fn skill_file(skill_dir: &Path, path: &str) -> Result<PathBuf, SkillChangeError> {
    if path.is_empty() {
        return Err(SkillChangeError::BadPath(path.to_string()));
    }
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(SkillChangeError::BadPath(path.to_string()));
    }
    Ok(skill_dir.join(relative))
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
/// loader would read as the real thing.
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
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "skill".to_string());
    let temporary = target.with_file_name(format!(".{name}.tmp"));
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    drop(file);
    std::fs::rename(&temporary, target)?;
    Ok(())
}

/// The full sha256 of `bytes`, the address of a prior-bytes object.
fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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

    fn request(root: &SkillRoot, paths: &[&str]) -> ChangeRequest {
        ChangeRequest {
            root: root.clone(),
            skill: "alpha".to_string(),
            origin: "learn".to_string(),
            source_kind: SourceKind::Hand,
            source_ref: None,
            source_title: None,
            reason: "the release steps moved".to_string(),
            proposer: "test".to_string(),
            paths: paths.iter().map(|path| path.to_string()).collect(),
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(".gertie/skills/alpha").join(name)).unwrap()
    }

    #[test]
    fn an_applied_multi_file_change_rolls_back_byte_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();
        let before_skill = std::fs::read(skill.join("SKILL.md")).unwrap();
        let before_reference = std::fs::read(skill.join("reference.md")).unwrap();

        // Three files: an edit, a rewrite, and a creation.
        let id = store
            .begin(&request(&root, &["SKILL.md", "reference.md", "notes.md"]))
            .unwrap();
        let new_skill = b"---\nname: alpha\ndescription: use when alpha\n---\nbody v2\n".to_vec();
        let new_reference = b"reference v2\n".to_vec();
        let new_notes = b"notes the procedure needs\n".to_vec();
        store.settle(id, Verdict::Approved).unwrap();
        for (path, bytes) in [
            ("SKILL.md", &new_skill),
            ("reference.md", &new_reference),
            ("notes.md", &new_notes),
        ] {
            store.mark_reviewed(id, path, bytes).unwrap();
        }
        store
            .apply(
                id,
                &[
                    ("SKILL.md".to_string(), new_skill),
                    ("reference.md".to_string(), new_reference),
                    ("notes.md".to_string(), new_notes),
                ],
            )
            .unwrap();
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

        let id = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store
            .apply(id, &[("SKILL.md".to_string(), b"body v2\n".to_vec())])
            .unwrap();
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

        let id = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(id, Verdict::Rejected).unwrap();
        let refused = store.apply(id, &[("SKILL.md".to_string(), b"body v2\n".to_vec())]);
        assert!(matches!(refused, Err(SkillChangeError::Rejected(_))));
        assert_eq!(std::fs::read(skill.join("SKILL.md")).unwrap(), before);

        let change = store.change(id).unwrap().unwrap();
        assert_eq!(change.outcome, Outcome::Rejected);
        assert!(change.reviewed_at.is_some());
        assert!(!change.is_applied());
        assert_eq!(change.files.len(), 1);
        assert!(change.files[0].before_hash.is_some());
        assert!(change.files[0].after_hash.is_none());
        assert_eq!(store.changes_for(&root, "alpha").unwrap().len(), 1);
    }

    #[test]
    fn a_hand_edit_between_apply_and_rollback_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();

        let id = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store
            .apply(id, &[("SKILL.md".to_string(), b"body v2\n".to_vec())])
            .unwrap();
        std::fs::write(skill.join("SKILL.md"), "the human edited this\n").unwrap();

        let refused = store.rollback(id);
        assert!(matches!(refused, Err(SkillChangeError::Edited { .. })));
        assert_eq!(read(tmp.path(), "SKILL.md"), "the human edited this\n");
        assert_eq!(store.drift(id).unwrap(), vec!["SKILL.md".to_string()]);
        assert!(!store.change(id).unwrap().unwrap().is_rolled_back());
    }

    #[test]
    fn a_removed_file_refuses_a_rollback_too() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let skill = root.skill_dir("alpha").unwrap();

        let id = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        store
            .apply(id, &[("SKILL.md".to_string(), b"body v2\n".to_vec())])
            .unwrap();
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

        let id = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        assert!(matches!(
            store.apply(id, &[("SKILL.md".to_string(), b"body v2\n".to_vec())]),
            Err(SkillChangeError::NotSettled(_))
        ));
        store
            .mark_reviewed(id, "SKILL.md", b"the reviewed bytes\n")
            .unwrap();
        store.settle(id, Verdict::Approved).unwrap();
        assert!(matches!(
            store.apply(
                id,
                &[("SKILL.md".to_string(), b"something else\n".to_vec())]
            ),
            Err(SkillChangeError::ChangedSinceReview { .. })
        ));
        assert!(matches!(
            store.apply(id, &[]),
            Err(SkillChangeError::MissingBytes { .. })
        ));
        store
            .apply(
                id,
                &[("SKILL.md".to_string(), b"the reviewed bytes\n".to_vec())],
            )
            .unwrap();
        assert!(matches!(
            store.apply(
                id,
                &[("SKILL.md".to_string(), b"the reviewed bytes\n".to_vec())]
            ),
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
            req.paths = vec![hostile.to_string()];
            assert!(
                matches!(store.begin(&req), Err(SkillChangeError::BadPath(_))),
                "{hostile}"
            );
        }
        let mut req = request(&root, &["SKILL.md"]);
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

        let first = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        let second = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        let objects: Vec<_> = std::fs::read_dir(store.objects_dir())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(objects.len(), 1, "one object for identical bytes");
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
    fn rejected_blobs_are_retained_by_age_and_shared_ones_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());

        // Two changes over the same prior bytes: one rejected, one approved
        // and applied. Dedup means one object serves both.
        let rejected = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(rejected, Verdict::Rejected).unwrap();
        let approved = store.begin(&request(&root, &["SKILL.md"])).unwrap();
        store.settle(approved, Verdict::Approved).unwrap();
        store
            .apply(approved, &[("SKILL.md".to_string(), b"body v2\n".to_vec())])
            .unwrap();
        let objects = || {
            std::fs::read_dir(store.objects_dir())
                .unwrap()
                .flatten()
                .count()
        };
        assert_eq!(objects(), 1, "the two changes share one object");

        // Age the object past the young-object grace, then sweep with no
        // window at all.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for entry in std::fs::read_dir(store.objects_dir()).unwrap() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_modified(old).unwrap();
        }
        let report = store.retain_rejected(0).unwrap();
        assert_eq!(report.rows, 1, "the rejected row's blob reference");
        assert_eq!(report.objects, 0, "still referenced by the applied change");
        assert_eq!(objects(), 1);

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
        assert_eq!(report.objects, 1);
        assert_eq!(
            report.bytes,
            "---\nname: alpha\ndescription: use when alpha\n---\nbody v1\n".len() as u64
        );
        assert_eq!(objects(), 0);

        let change = store.change(rejected).unwrap().unwrap();
        assert_eq!(change.outcome, Outcome::Rejected, "the row stays");
        assert!(change.files[0].before_hash.is_some(), "the hash stays");
        assert!(change.files[0].before_blob.is_none(), "only the bytes go");
        assert_eq!(
            store.retain_rejected(0).unwrap(),
            RetentionReport::default()
        );
    }

    #[test]
    fn a_change_row_outlives_its_session() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, sessions) = store_in(tmp.path());
        let root = workspace(tmp.path());
        let session = sessions.create_session("the release").unwrap();
        let mut req = request(&root, &["SKILL.md"]);
        req = req.with_session(session, "the release");
        req.source_kind = SourceKind::Session;
        let id = store.begin(&req).unwrap();
        sessions.delete_session(session).unwrap();

        let change = store.change(id).unwrap().unwrap();
        assert_eq!(change.source_session(), Some(session));
        assert_eq!(change.source_title.as_deref(), Some("the release"));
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
            store.begin(&request(&root, &["huge.md"])),
            Err(SkillChangeError::TooLarge { .. })
        ));
        let _ = std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600));
    }
}
