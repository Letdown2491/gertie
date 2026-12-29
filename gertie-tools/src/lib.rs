//! gertie-tools: gertie's built-in tools and MCP client.
//!
//! M2 ships the six local tools (read_file, write_file, edit_file, bash,
//! glob, grep). Web tools arrive with M1-leftover scope; MCP with M3.
//! All paths are workspace-root-relative and may not escape the root,
//! one sandbox rule, applied identically by every tool.

pub mod design_system;
pub mod imagegen;
pub mod images;
pub mod jobs;
pub mod mcp;
pub mod memory;
pub mod nostr;
mod page_proxy;
pub mod repo_map;
pub mod sandbox;
pub mod screenshot;
pub mod shape;
pub mod show;
pub mod skills;
pub mod slate;
pub mod templates;
pub mod walk;
pub mod web;
pub mod workspace_state;

use gertie_core::{Tool, ToolResult};
use serde::Deserialize;
use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;

/// Cap on text a tool will return in one result: the model's context is
/// the real constraint, and a huge blob is never what it needs.
const RESULT_CHAR_LIMIT: usize = 16_000;

/// Resolves `path` against the workspace root, refusing escapes. Absolute
/// paths under the root are fine; `..` walkouts are not.
fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
    let candidate = PathBuf::from(path);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    // Lexical containment: whatever remains after the root's prefix may
    // only use `..` to cancel normals it first added. (No symlink
    // resolution, that is M3's finer-grained permissions work.)
    let suffix = joined
        .strip_prefix(root)
        .map_err(|_| format!("path escapes the workspace: {path}"))?;
    let mut offset: isize = 0;
    for component in suffix.components() {
        match component {
            std::path::Component::ParentDir => offset -= 1,
            std::path::Component::Normal(_) => offset += 1,
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!("unsupported path: {path}"));
            }
        }
        if offset < 0 {
            return Err(format!("path escapes the workspace: {path}"));
        }
    }
    // Symlink hardening: lexical containment is not enough. A symlink
    // inside the workspace pointing out of it would turn an auto-approved
    // read, worse, an unapproved write, into filesystem access the
    // permission gate never saw. Whatever exists must canonicalize back
    // into the root. New files take their (canonicalized) parent's place.
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("workspace root: {error}"))?;
    let within = |target: &Path| -> Result<PathBuf, String> {
        if !target.starts_with(&canonical_root) {
            return Err(format!("path escapes the workspace: {path}"));
        }
        Ok(target.to_path_buf())
    };
    if let Ok(resolved) = joined.canonicalize() {
        return within(&resolved);
    }
    match joined.parent() {
        Some(parent) if parent.exists() => {
            let resolved_parent = parent
                .canonicalize()
                .map_err(|error| format!("{}: {error}", parent.display()))?;
            let file_name = joined
                .file_name()
                .ok_or_else(|| format!("unsupported path: {path}"))?;
            within(&resolved_parent.join(file_name))
        }
        // Parent missing too: canonicalize through the nearest
        // *existing* ancestor and join the nonexistent tail back on.
        // Returning the uncanonicalized path would leave a window
        // where a symlink planted in the not-yet-existing chain
        // redirects the write after the check.
        _ => {
            let mut ancestor = joined.clone();
            let mut tail = Vec::new();
            let resolved = loop {
                match ancestor.canonicalize() {
                    Ok(existing) => {
                        let mut resolved = existing;
                        for part in tail.iter().rev() {
                            resolved = resolved.join(part);
                        }
                        break resolved;
                    }
                    Err(_) => {
                        let Some(last) = ancestor.file_name().map(std::path::PathBuf::from) else {
                            // Walked past the root: nothing exists to
                            // traverse through; the caller's own error
                            // (and create_dir_all) handles it.
                            return Ok(joined);
                        };
                        let Some(parent) = ancestor.parent().map(std::path::Path::to_path_buf)
                        else {
                            return Ok(joined);
                        };
                        tail.push(last);
                        ancestor = parent;
                    }
                }
            };
            within(&resolved)
        }
    }
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: &str, tool: &str) -> Result<T, String> {
    serde_json::from_str(arguments).map_err(|error| {
        format!("{tool}: bad arguments ({error}); match the tool's parameter schema")
    })
}

/// pub(crate) so the MCP bridge shapes a server's answers the same
/// way: a third-party result is the same kind of transcript input.
pub(crate) fn limit(text: String) -> String {
    if text.chars().count() <= RESULT_CHAR_LIMIT {
        return text;
    }
    let truncated: String = text.chars().take(RESULT_CHAR_LIMIT).collect();
    format!("{truncated}\n… [truncated]")
}

/// A whole-file read has two failure modes `read_to_string` turns into
/// hangs and memory bloat: special files (a FIFO never ends, there is
/// no EOF coming) and oversize regular files (the model sees 16k chars
/// either way, nothing justifies an unbounded allocation). Both are
/// refused up front, by name.
const READ_FILE_CAP: u64 = 10 * 1024 * 1024;

fn check_readable_size(path: &Path, label: &str) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|error| format!("{label}: {error}"))?;
    if !meta.is_file() {
        return Err(format!(
            "{label}: not a regular file, gertie does not block on it"
        ));
    }
    if meta.len() > READ_FILE_CAP {
        return Err(format!(
            "{label}: too large for one read ({} MB, cap 10 MB); \
             range it with bash (head, tail, sed -n)",
            meta.len() / (1024 * 1024)
        ));
    }
    Ok(())
}

/// `text` percent-encoded per RFC 3986: unreserved bytes pass, and so
/// do the bytes in `keep` (`/` for a path); everything else goes hex.
pub(crate) fn percent_encode(text: &str, keep: &[u8]) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || keep.contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// A workspace file's text, under the same rules the read tools
/// follow: the path must resolve inside `root` (no escapes, symlinks
/// folded), and it must be a regular file under the read cap. For the
/// UI's previews (a write card's before-content), which must never
/// read what the tools themselves would refuse: a model-named
/// `/dev/zero` or a 10 GB log is a hang, not a preview.
pub fn read_workspace_file(root: &Path, path: &str) -> Result<String, String> {
    let resolved = resolve(root, path)?;
    check_readable_size(&resolved, path)?;
    std::fs::read_to_string(&resolved).map_err(|error| format!("{path}: {error}"))
}

/// Shared plumbing: every tool holds its workspace root and turns the
/// model's JSON into a result. Local file/process I/O is short and
/// synchronous by nature, but not *bounded* by anything but the
/// tool's own ceiling (bash: 300 s). The closure runs on its own OS
/// thread and hands the result back through a oneshot: a wedged call
/// pins one anonymous thread, never the executor's polling loop.
/// Cancellation drops the future and abandons the thread, each tool
/// still bounds its own work, so an orphan self-terminates. The
/// closure owns what it captures (call sites clone their roots and
/// arguments; all cheap) because a detached thread outlives the poll.
fn blocking<F>(run: F) -> Pin<Box<dyn Future<Output = ToolResult> + Send>>
where
    F: FnOnce() -> ToolResult + Send + 'static,
{
    Box::pin(async move { off_thread(run).await.unwrap_or_else(Err) })
}

/// Runs `run` on a thread of its own and waits for it without blocking
/// the runtime. The error is the message for a thread that panicked
/// (the only way the answer goes missing).
pub(crate) async fn off_thread<T, F>(run: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(run());
    });
    receiver
        .await
        .map_err(|_| "tool thread panicked".to_string())
}

/// A number no earlier call in this process returned, for naming a
/// file or folder of the moment: the clock's nanoseconds, nudged past
/// the last one when the clock hasn't moved.
pub fn unique_stamp() -> u128 {
    static LAST: std::sync::Mutex<u128> = std::sync::Mutex::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *last = now.max(*last + 1);
    *last
}

/// `blocking` for a tool that can stop early: the closure gets a flag
/// that turns true when the tool's future is dropped (the turn was
/// stopped), so a long-running child can be killed instead of running
/// on, unseen, to its timeout.
fn blocking_cancellable<F>(run: F) -> Pin<Box<dyn Future<Output = ToolResult> + Send>>
where
    F: FnOnce(&std::sync::atomic::AtomicBool) -> ToolResult + Send + 'static,
{
    struct RaiseOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for RaiseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    Box::pin(async move {
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _raise = RaiseOnDrop(cancelled.clone());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = sender.send(run(&cancelled));
        });
        match receiver.await {
            Ok(result) => result,
            // The sender only disappears if the thread panicked.
            Err(_) => Err("tool thread panicked".into()),
        }
    })
}

/// How long a stopped command gets to wind down after SIGTERM before
/// SIGKILL (#178). Long enough for `podman run` to pass the signal into
/// its container, which a SIGKILL'd client never does.
const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Stops a command and everything it started: the child leads its own
/// process group, so a `cargo build` under `sh -c` dies with the shell.
/// SIGTERM first, so what can clean up does (a container stops, a lock
/// is let go), then SIGKILL for whatever is left (#178). One syscall
/// each (#147, from #3 by mptfire): no `kill` program to find on PATH,
/// which a flatpak or a doctored PATH could lack or replace.
pub(crate) fn kill_group(child: &mut std::process::Child) {
    let group = child.id() as libc::pid_t;
    // SAFETY: killpg only sends a signal; the id is our own child's,
    // which leads its group (process_group(0) at spawn).
    unsafe {
        libc::killpg(group, libc::SIGTERM);
    }
    // Until the whole group is gone, not just its shell: in
    // `cd repo && ./build.sh` the shell dies at once, while the script
    // is still stopping its container.
    let deadline = std::time::Instant::now() + KILL_GRACE;
    while std::time::Instant::now() < deadline {
        // Reaps the shell, or its own zombie would keep the group.
        let shell_gone = matches!(child.try_wait(), Ok(Some(_)));
        // SAFETY: signal 0 only asks whether the group has anyone left.
        if shell_gone && unsafe { libc::killpg(group, 0) } != 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SAFETY: as above.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Environment names the config holds keys in (`api_key_env`): never
/// passed to a child, whatever they look like (#147).
static DENIED_ENV: std::sync::RwLock<std::collections::BTreeSet<String>> =
    std::sync::RwLock::new(std::collections::BTreeSet::new());

/// Names the user's config passes through though they look like
/// credentials (`[security] keep_env`, e.g. `GH_TOKEN` for `gh`).
static KEPT_ENV: std::sync::RwLock<std::collections::BTreeSet<String>> =
    std::sync::RwLock::new(std::collections::BTreeSet::new());

/// Tells the tools which environment names carry credentials (`denied`,
/// added to what is known; a removed endpoint's key stays denied for the
/// run) and which credential-shaped names the user lets through
/// (`kept`, replaced). Called at startup and on every settings reload.
pub fn set_credential_env(
    denied: impl IntoIterator<Item = String>,
    kept: impl IntoIterator<Item = String>,
) {
    if let Ok(mut known) = DENIED_ENV.write() {
        known.extend(denied.into_iter().filter(|name| !name.is_empty()));
    }
    if let Ok(mut known) = KEPT_ENV.write() {
        *known = kept.into_iter().collect();
    }
}

/// Whether a variable name reads as a credential: API_KEY, TOKEN,
/// SECRET, PASSWORD, PASSWD, CREDENTIAL or NSEC anywhere in it, case
/// aside (from #3 by mptfire). `TOKENIZERS_PARALLELISM` tunes a
/// tokenizer library and stays.
fn secret_shaped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper == "TOKENIZERS_PARALLELISM" {
        return false;
    }
    [
        "API_KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "NSEC",
    ]
    .iter()
    .any(|word| upper.contains(word))
}

/// The environment a child (a bash command, an MCP server) starts from
/// (#147): Gertie's own, less the credentials, so a command the model
/// runs can't read your API keys. A denylist, not an allowlist: PATH,
/// HOME, SSH_AUTH_SOCK, toolchain settings and the rest pass, so builds
/// and pushes work as they do in your shell. Names that aren't UTF-8
/// pass through untouched.
pub fn child_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let denied = DENIED_ENV.read().map(|set| set.clone()).unwrap_or_default();
    let kept = KEPT_ENV.read().map(|set| set.clone()).unwrap_or_default();
    std::env::vars_os()
        .filter(|(name, _)| match name.to_str() {
            Some(name) => kept.contains(name) || (!denied.contains(name) && !secret_shaped(name)),
            None => true,
        })
        .collect()
}

macro_rules! rooted {
    ($($ty:ident),* $(,)?) => {
        $(
            impl $ty {
                pub fn new(root: PathBuf) -> Self {
                    Self { root }
                }
            }
        )*
    };
}

rooted!(ReadFile, WriteFile, EditFile, Glob, Grep);

impl Bash {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            sandbox: None,
        }
    }
}

/// The structured question's registry entry. The agent loop
/// intercepts `ask_user` calls before any tool's `run` (the answer
/// rides the permission broker as deny-with-feedback, not a tool
/// result), so this type exists for the schema and the registry:
/// `run` never executes.
pub struct AskUser;

impl Tool for AskUser {
    fn name(&self) -> &'static str {
        "ask_user"
    }

    fn description(&self) -> String {
        "Ask the user a concrete question with clickable options when \
         the answer changes what you do next and you genuinely cannot \
         decide from context. Two to four short, distinct options; \
         allow_custom lets them type their own answer. Never use this \
         to escape thinking, to ask permission (the permission cards \
         do that), or to outsource a choice the context already \
         answers. For open-ended questions, ask in prose instead."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "the question, one sentence"},
                "options": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "two to four concrete answers"
                },
                "allow_custom": {"type": "boolean", "description": "let the user type their own answer"}
            },
            "required": ["question", "options"]
        })
    }

    fn run<'a>(
        &'a self,
        _arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        // Unreachable: the loop answers the ask before dispatch
        // reaches the registry.
        Box::pin(async { Err("ask_user is answered by the UI, never run".into()) })
    }
}

/// The plan (#69): the model's intended steps, which the person can see
/// and change. The loop answers it, like `ask_user`, so this holds only
/// its name and schema.
pub struct PlanTool;

impl Tool for PlanTool {
    fn name(&self) -> &'static str {
        gertie_core::PLAN_TOOL
    }

    fn description(&self) -> String {
        "Write or update the plan: a headline and the ordered steps, \
         shown to the user, who can change it while you work. Use it for \
         work of three or more steps, before you change anything; skip it \
         for small jobs and questions. When the user asks for a plan, \
         write it here in the same turn, and say with it what you would \
         do differently. It is for this chat's job: separate tasks for \
         later chats go on the Slate, if you have it. Send the whole list every time, \
         with each step's id once it has one. Steps are outcomes in plain \
         words, not commands. Keep exactly one step doing, and mark it \
         done as soon as it is, in the same reply as your next tool call: \
         a reply with only this call costs a whole round trip. The user \
         may add, reword, reorder or cross out steps: follow the plan as \
         they left it, and never do a step they crossed out."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "headline": {"type": "string", "description": "what will be true when it is done, a short sentence"},
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "integer", "description": "the step's id, from the last result; omit for a new step"},
                            "text": {"type": "string", "description": "the step, a short phrase"},
                            "state": {"type": "string", "enum": ["todo", "doing", "done", "blocked"]},
                            "note": {"type": "string", "description": "one short line, only if it helps"}
                        },
                        "required": ["text", "state"]
                    }
                }
            },
            "required": ["headline", "steps"]
        })
    }

    fn run<'a>(
        &'a self,
        _arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        Box::pin(async { Err("the plan is kept by the turn, never run".into()) })
    }
}

/// The status column's model-side surface: the model states its
/// goal and its next step, the column shows them. Read-only and
/// immediate, it rides a round the model was already making (no
/// extra request); the arguments are the whole payload, the result
/// only acknowledges. The description carries the discipline: set it
/// when the plan changes, never as per-turn boilerplate.
pub struct Status;

impl Tool for Status {
    fn name(&self) -> &'static str {
        "status"
    }

    fn description(&self) -> String {
        "State your current goal and next step for the status column \
         beside the transcript. Call it when the goal sharpens or the \
         next step changes, typically at the start of multi-step work \
         and when the plan shifts, never as per-turn boilerplate. \
         Send it alongside your next tool call, never alone: a reply \
         with only this call costs a whole round trip. \
         Both fields are short: the goal one sentence, the next step \
         a phrase. Omit a field to keep what you said before."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "what this work is for, one sentence"},
                "next": {"type": "string", "description": "the next concrete step, a short phrase"}
            }
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let arguments = arguments.to_string();
        Box::pin(async move {
            let parsed: serde_json::Value = serde_json::from_str(&arguments)
                .map_err(|error| format!("status: bad arguments ({error})"))?;
            let has = |key: &str| {
                parsed
                    .get(key)
                    .and_then(|value| value.as_str())
                    .is_some_and(|text| !text.trim().is_empty())
            };
            if !has("goal") && !has("next") {
                return Err("status: give a goal, a next step, or both".into());
            }
            Ok("status noted".into())
        })
    }
}

pub struct ReadFile {
    root: PathBuf,
}

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

pub struct WriteFile {
    root: PathBuf,
}

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

pub struct EditFile {
    root: PathBuf,
}

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

pub struct Bash {
    root: PathBuf,
    /// Kernel sandbox (Landlock) for children; None = unsandboxed (the
    /// default, the permission gate is the safety net).
    sandbox: Option<Arc<sandbox::Sandbox>>,
}

/// Hard-blocked command shapes, checked before the approval card. The
/// bar: a pattern must be something *no* legitimate workspace command
/// matches, a false positive here is worse than one more click, because
/// the vet result never reaches a human. Anything debatable stays in the
/// prompt tier.
const DENY_PATTERNS: &[(&str, &str)] = &[
    // `rm -rf /`, `rm -fr /*`, and spaced-flag variants aimed at the root.
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rf][a-zA-Z]*\s+(/|/\*)\s*(;|$)",
        "recursive delete at the filesystem root",
    ),
    // The home directory and the workspace root deserve the same guard:
    // `rm -rf ~`, `rm -rf .`, `rm -rf ..`, bare `rm -rf *`.
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rf][a-zA-Z]*\s+~?/?\s*(;|$|&&|\|\|)",
        "recursive delete of the home directory",
    ),
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rf][a-zA-Z]*\s+\.{1,2}/?\s*(;|$|&&|\|\|)",
        "recursive delete of the current directory",
    ),
    (
        r"\brm\s+(-[a-zA-Z]+\s+)*-[a-zA-Z]*[rf][a-zA-Z]*\s+\*\s*(;|$)",
        "bare recursive delete of the workspace",
    ),
    (r"\bmkfs(\.\w+)?\b", "filesystem formatting"),
    (r"\bdd\b[^|;]*\bof=/dev/", "raw block-device write"),
    (r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;", "fork bomb"),
    (r"chmod\s+(-R\s+)?777\s+/\s*(;|$)", "world-writable root"),
    (
        r">\s*/dev/(sd[a-z]|nvme\d+n\d+|hd[a-z])\b",
        "block-device clobber",
    ),
];

/// Writes `bytes` to `path` atomically: the content goes to a fresh temp
/// file in the target's own directory, and only a completed write is
/// renamed over the target. `rename` is atomic on one filesystem, so a
/// write that fails partway (a full disk, a killed process) leaves the
/// target byte-identical instead of truncated, and a reader never sees a
/// half-written file.
///
/// The `O_NOFOLLOW` posture holds: a target that is already a symlink is
/// refused by name, and the rename itself never follows a final-component
/// symlink, so a link raced in after the check is replaced rather than
/// written through. The temp file is created fresh (`create_new`) with
/// `O_NOFOLLOW` too, so a planted link at the temp name can't capture it.
fn write_file_atomic(path: &Path, label: &str, bytes: &[u8]) -> Result<(), String> {
    write_atomic(path, label, |file| std::io::Write::write_all(file, bytes))
}

/// The shape `write_file_atomic` and its failure-path test share: `fill`
/// writes the content into the temp file beside the target, and only a
/// successful `fill` is renamed into place. A `fill` that fails removes
/// the temp and leaves the target untouched.
fn write_atomic<F>(path: &Path, label: &str, fill: F) -> Result<(), String>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()>,
{
    use std::os::unix::fs::OpenOptionsExt as _;
    // resolve() folds a pre-existing final-component link into its target
    // before this point, so a link seen here was planted after the check
    // (or handed in directly). Refuse rather than clobber it; the rename
    // below is the real guard, since it never follows a final-component
    // symlink.
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "{label}: is a symlink, gertie does not write through links"
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    // Dot-named and stamped, so it is hidden from glob/grep and cannot
    // collide with a concurrent write or a second gertie instance.
    let temporary = parent.join(format!(".{name}.{}.tmp", unique_stamp()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| format!("{label}: {error}"))?;
    let written = fill(&mut file);
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("{label}: {error}"));
    }
    // A fresh temp file takes the umask's mode (0644 usually); an
    // overwrite must keep the target's, or replacing an executable drops
    // its bit and a 0600 file widens to 0644.
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&temporary, meta.permissions());
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("{label}: {error}")
    })
}

/// The deny list, compiled once. The vet runs on every bash call (the
/// hottest security path in the app), and `Regex::new` is not cheap:
/// a process-lifetime `OnceLock` buys lock-free reads after the first
/// call. A malformed pattern here is a compile-time review failure
/// anyway; the lock panics loudly rather than silently disabling the
/// guard.
fn deny_patterns() -> &'static [(regex::Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        DENY_PATTERNS
            .iter()
            .map(|(pattern, reason)| {
                (
                    regex::Regex::new(pattern).unwrap_or_else(|error| {
                        panic!("DENY_PATTERNS[{pattern}] is invalid: {error}")
                    }),
                    *reason,
                )
            })
            .collect()
    })
}

#[derive(Deserialize)]
struct BashArgs {
    command: String,
    /// Seconds; 30 by default. Killed (and reported) when exceeded.
    #[serde(default)]
    timeout: Option<u64>,
    /// Start it as a background job (#177): the call returns at once
    /// with a job id, and the `job` tool reports on it.
    #[serde(default)]
    background: bool,
    /// Set by the agent loop, never the schema (#155): the call runs
    /// with no card, so its sandbox keeps it off the files that run
    /// later. A model that sends it only makes its own call stricter.
    #[serde(default, rename = "_unasked")]
    unasked: bool,
}

/// The note a guarded command's result carries when it touched a file
/// that runs later (#155).
fn run_later_note(undone: &[String]) -> String {
    format!(
        "\n\n[undone: this command changed {}, which run{} later outside the sandbox. \
         A command that runs without asking may not touch these. Make the change with \
         write_file or edit_file, which ask the user first.]",
        undone.join(", "),
        if undone.len() == 1 { "s" } else { "" }
    )
}

pub struct Glob {
    root: PathBuf,
}

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
}

pub struct Grep {
    root: PathBuf,
}

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    /// Subdirectory to search, root by default.
    #[serde(default)]
    path: Option<String>,
}

/// Builds the local tools against one workspace root.
pub fn builtin_tools(root: &Path) -> gertie_core::ToolRegistry {
    builtin_tools_with(root, None)
}

/// Same, with an optional bash sandbox (opt-in Landlock isolation).
pub fn builtin_tools_with(
    root: &Path,
    sandbox: Option<Arc<sandbox::Sandbox>>,
) -> gertie_core::ToolRegistry {
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ReadFile { root: root.into() }),
        Arc::new(WriteFile { root: root.into() }),
        Arc::new(EditFile { root: root.into() }),
        Arc::new(Bash {
            root: root.into(),
            sandbox,
        }),
        Arc::new(jobs::JobTool::new(root)),
        Arc::new(Glob { root: root.into() }),
        Arc::new(Grep { root: root.into() }),
        Arc::new(repo_map::RepoMapTool::new(root)),
        Arc::new(screenshot::Screenshot::new(root)),
        Arc::new(show::Show::new(root)),
    ];
    let map: std::collections::BTreeMap<String, Arc<dyn Tool>> = tools
        .into_iter()
        .map(|tool| (tool.name().to_string(), tool))
        .collect();
    Arc::new(map)
}

/// An image file as the model sees it: the text names it and its
/// size, the data URL is the picture, fitted for the wire.
fn read_image(path: &Path, label: &str) -> Result<(String, String), String> {
    let meta = std::fs::metadata(path).map_err(|error| format!("{label}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("{label}: not a regular file"));
    }
    if meta.len() > images::MAX_IMAGE_BYTES {
        return Err(format!(
            "{label}: too large to show ({} MB, cap {} MB)",
            meta.len() / (1024 * 1024),
            images::MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{label}: {error}"))?;
    let fitted = images::fit(&bytes).map_err(|error| format!("{label}: {error}"))?;
    Ok((
        format!(
            "{label}: image, {} ({} KB).",
            fitted.describe(),
            meta.len() / 1024
        ),
        fitted.data_url,
    ))
}

impl Tool for ReadFile {
    /// Reads only: it may run beside the reply's other reads (#134).
    fn alongside(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> String {
        "Read a file from the workspace. Returns the content with 1-based \
         line numbers. Use offset/limit for long files. An image (png, jpg, \
         gif, webp) comes back as the picture itself."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "workspace-relative path"},
                "offset": {"type": "integer", "description": "1-based first line"},
                "limit": {"type": "integer", "description": "max lines to read"}
            },
            "required": ["path"]
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: ReadArgs = parse(&arguments, "read_file")?;
            let path = resolve(&root, &args.path)?;
            if images::is_image_path(&path) {
                // Pictures go through run_with_images; a caller that
                // only takes text learns what it is instead of reading
                // a decode error.
                return Ok(format!(
                    "{} is an image; this caller can only take text",
                    args.path
                ));
            }
            check_readable_size(&path, &args.path)?;
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", args.path))?;

            let skip = args.offset.unwrap_or(1).saturating_sub(1) as usize;
            let numbered: Vec<String> = text
                .lines()
                .skip(skip)
                .enumerate()
                .take(args.limit.unwrap_or(u64::MAX) as usize)
                .map(|(index, line)| format!("{:>6}  {line}", skip + index + 1))
                .collect();
            Ok(limit(numbered.join("\n")))
        })
    }

    /// An image opens as a picture (#50): fitted for the wire, with
    /// the text saying what it is. Everything else reads as text.
    fn run_with_images<'a>(
        &'a self,
        call: &'a gertie_core::ToolCall,
        progress: &'a gertie_core::WorkerProgress,
        turn_token: Option<gertie_core::TurnToken>,
    ) -> Pin<Box<dyn Future<Output = (ToolResult, Vec<String>)> + Send + 'a>> {
        let picture = serde_json::from_str::<ReadArgs>(&call.arguments)
            .ok()
            .and_then(|args| {
                let path = resolve(&self.root, &args.path).ok()?;
                images::is_image_path(&path).then_some((args.path, path))
            });
        let Some((label, path)) = picture else {
            return Box::pin(async move {
                (
                    self.run_with_call(call, progress, turn_token).await,
                    Vec::new(),
                )
            });
        };
        Box::pin(async move {
            match off_thread(move || read_image(&path, &label))
                .await
                .and_then(|read| read)
            {
                Ok((text, image)) => (Ok(text), vec![image]),
                Err(error) => (Err(error), Vec::new()),
            }
        })
    }
}

impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> String {
        "Create or overwrite a file with the given content. The prior \
         version is checkpointed automatically; use edit_file to change \
         part of an existing file."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "workspace-relative path"},
                "content": {"type": "string", "description": "full file content"}
            },
            "required": ["path", "content"]
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: WriteArgs = parse(&arguments, "write_file")?;
            let path = resolve(&root, &args.path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            let existed = path.exists();
            write_file_atomic(&path, &args.path, args.content.as_bytes())?;
            Ok(format!(
                "{} {} ({} bytes)",
                if existed { "overwrote" } else { "created" },
                args.path,
                args.content.len()
            ))
        })
    }
}

impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }

    fn terse_description(&self) -> String {
        "Replace exact text in a file; old_str must match exactly once.".into()
    }

    fn description(&self) -> String {
        "Replace exact text in a file. old_text must match exactly once \
         unless replace_all is set, the edit is rejected otherwise, with \
         the match count, so you can correct the anchor. Checkpointed \
         automatically."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "workspace-relative path"},
                "old_text": {"type": "string", "description": "exact text to replace"},
                "new_text": {"type": "string", "description": "replacement text"},
                "replace_all": {"type": "boolean", "description": "replace every occurrence (default false)"}
            },
            "required": ["path", "old_text", "new_text"]
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: EditArgs = parse(&arguments, "edit_file")?;
            let path = resolve(&root, &args.path)?;
            check_readable_size(&path, &args.path)?;
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", args.path))?;

            let count = text.matches(&args.old_text).count();
            if args.old_text.is_empty() {
                return Err("edit_file: old_text is empty".into());
            }
            if count == 0 {
                return Err(format!(
                    "edit_file: old_text not found in {}, read the file and anchor on exact text",
                    args.path
                ));
            }
            if count > 1 && !args.replace_all {
                return Err(format!(
                    "edit_file: old_text matches {count} times in {}; \
                     include more surrounding text or set replace_all",
                    args.path
                ));
            }

            let edited = if args.replace_all {
                text.replace(&args.old_text, &args.new_text)
            } else {
                text.replacen(&args.old_text, &args.new_text, 1)
            };
            write_file_atomic(&path, &args.path, edited.as_bytes())?;
            Ok(format!(
                "edited {} ({count} occurrence{})",
                args.path,
                if count == 1 { "" } else { "s" }
            ))
        })
    }
}

/// The longest a foreground command runs before it is stopped. Longer
/// work runs as a background job (#177).
pub(crate) const MAX_TIMEOUT_SECS: u64 = 300;

/// How long a finished command's pipes may stay open (a backgrounded
/// child holding them) before bash returns what it has.
const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(400);

/// Bytes kept per pipe, from each end. A long build's verdict is at
/// its end: past the head the drain keeps a rolling tail (and keeps
/// reading, so the child never blocks), and the middle is what goes.
const DRAIN_HEAD: usize = 1024 * 1024;
const DRAIN_TAIL: usize = 1024 * 1024;

/// One pipe's kept output: the head, a rolling tail, and how many bytes
/// fell out between them.
#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: u64,
}

impl Captured {
    fn push(&mut self, mut chunk: &[u8]) {
        let room = DRAIN_HEAD.saturating_sub(self.head.len());
        let (head, rest) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(head);
        chunk = rest;
        self.tail.extend(chunk);
        let excess = self.tail.len().saturating_sub(DRAIN_TAIL);
        if excess > 0 {
            self.tail.drain(..excess);
            self.dropped += excess as u64;
        }
    }

    fn text(&self) -> String {
        let mut bytes = self.head.clone();
        if self.dropped > 0 {
            bytes.extend_from_slice(
                format!("\n… [{} bytes of output omitted] …\n", self.dropped).as_bytes(),
            );
        }
        bytes.extend(self.tail.iter());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// One pipe read to EOF on its own thread, into a shared buffer the
/// caller can take from at any time, finished or not.
pub(crate) struct Drain {
    buffer: Arc<std::sync::Mutex<Captured>>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl Drain {
    pub(crate) fn start(pipe: Option<impl std::io::Read + Send + 'static>) -> Self {
        let buffer = Arc::new(std::sync::Mutex::new(Captured::default()));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(pipe.is_none()));
        if let Some(mut pipe) = pipe {
            let (buffer, done) = (buffer.clone(), done.clone());
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buffer.lock().unwrap().push(&chunk[..n]),
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
        Self { buffer, done }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn text(&self) -> String {
        self.buffer.lock().unwrap().text()
    }
}

impl Tool for Bash {
    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> String {
        "Run a shell command in the workspace via `sh -c`. Output \
         (stdout and stderr) is captured and truncated; a command is \
         stopped at its timeout, 30s by default and 300s at most. For \
         anything that may run longer (a cold build, a full test suite), \
         set `background: true`: the call returns a job id at once, and \
         the `job` tool waits for it and reports its exit status and \
         output. Don't use `&`, nohup or pgrep for this. Requires \
         approval. Give a `description`: a few plain words saying what \
         the command does, shown to the person watching."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "the shell command"},
                "description": {"type": "string", "description": "what the command does, in a few plain words for the person watching, e.g. \"Read the config loader\" or \"Run the tests\""},
                "timeout": {"type": "integer", "description": "seconds before the command is stopped (default 30, at most 300)"},
                "background": {"type": "boolean", "description": "run as a background job with no timeout; check it with the job tool"}
            },
            "required": ["command"]
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    fn vet(&self, arguments: &str) -> Result<(), String> {
        let command = serde_json::from_str::<serde_json::Value>(arguments)
            .ok()
            .and_then(|value| {
                value
                    .get("command")
                    .and_then(|c| c.as_str())
                    .map(String::from)
            })
            .unwrap_or_default();
        for (re, reason) in deny_patterns() {
            if re.is_match(&command) {
                return Err(format!("command matches a hard-blocked pattern ({reason})"));
            }
        }
        Ok(())
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let sandbox = self.sandbox.clone();
        let arguments = arguments.to_string();
        blocking_cancellable(move |cancelled| {
            let args: BashArgs = parse(&arguments, "bash")?;
            if args.background {
                // A job outlives the call, so it would outlive the
                // run-later guard too (#155): only a call you approved
                // may leave something running.
                if args.unasked && sandbox.is_some() {
                    return Err("bash: background jobs need an approved call; this one ran \
                                without a card, so run it in the foreground"
                        .into());
                }
                return jobs::start(&root, sandbox.as_deref(), &args.command);
            }
            // Unasked and sandboxed: the run-later files are guarded
            // (#155), bound read-only where the kernel allows and put
            // back after the run either way.
            let guard = (args.unasked && sandbox.is_some())
                .then(|| crate::sandbox::RunLaterGuard::take(&root));
            let result = run_bash(&root, sandbox.as_deref(), &args, guard.is_some(), cancelled);
            let undone = guard.map(|guard| guard.restore()).unwrap_or_default();
            if undone.is_empty() {
                return result;
            }
            let note = run_later_note(&undone);
            match result {
                Ok(text) => Ok(text + &note),
                Err(text) => Err(text + &note),
            }
        })
    }
}

/// `sh -c command` in the workspace, its output piped, without your
/// keys, leading its own process group so a stop reaches all it starts.
pub(crate) fn spawn_shell(
    root: &Path,
    sandbox: Option<&crate::sandbox::Sandbox>,
    script: &str,
    guard_run_later: bool,
) -> Result<std::process::Child, String> {
    let mut command = std::process::Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Without your keys (#147).
        .env_clear()
        .envs(child_env());
    // Its own process group, so a kill reaches what it starts.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    if let Some(sandbox) = sandbox {
        sandbox.apply_guarded(&mut command, guard_run_later)?;
    }
    command.spawn().map_err(|error| format!("bash: {error}"))
}

/// One bash run: spawn, drain, wait, kill on timeout or stop.
fn run_bash(
    root: &Path,
    sandbox: Option<&crate::sandbox::Sandbox>,
    args: &BashArgs,
    guard_run_later: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> ToolResult {
    let asked = args.timeout.unwrap_or(30);
    let child = spawn_shell(root, sandbox, &args.command, guard_run_later)?;
    let timeout = std::time::Duration::from_secs(asked.clamp(1, MAX_TIMEOUT_SECS));
    // A cut-down timeout is said, not silent (#176): the model asked for
    // longer for a reason, and the way to get it is a background job.
    let capped = (asked > MAX_TIMEOUT_SECS).then(|| {
        format!(
            "(asked for {asked}s; {MAX_TIMEOUT_SECS}s is the most a foreground command gets. \
             For longer, run it with background: true and check it with the job tool.)"
        )
    });

    wait_for(child, &args.command, timeout, capped, cancelled)
}

/// How long a worktree's setup command may take: a cold install on a
/// slow line, not a server someone forgot to put in the background.
const SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Runs the user's own setup command in a new worktree (#22), the way
/// bash runs one: without your keys, its output shaped and capped.
/// Outside the sandbox, since it's yours and installs reach for caches.
pub fn run_setup(root: &Path, command: &str) -> ToolResult {
    let child = spawn_shell(root, None, command, false)?;
    let never = std::sync::atomic::AtomicBool::new(false);
    let output = wait_for(child, command, SETUP_TIMEOUT, None, &never)?;
    match output.starts_with("exit ") {
        true => Err(output),
        false => Ok(output),
    }
}

fn wait_for(
    mut child: std::process::Child,
    command: &str,
    timeout: std::time::Duration,
    capped: Option<String>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> ToolResult {
    // Drain both pipes while the command runs: a child that
    // writes more than the pipe buffer (64 KB) blocks until
    // someone reads, so reading only after exit deadlocked
    // every chatty command into a timeout.
    let stdout = Drain::start(child.stdout.take());
    let stderr = Drain::start(child.stderr.take());
    let collect = |stdout: &Drain, stderr: &Drain| {
        // A backgrounded grandchild can hold a pipe open past
        // the shell's exit: wait briefly, then take what came.
        let deadline = std::time::Instant::now() + DRAIN_GRACE;
        while !(stdout.done() && stderr.done()) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut output = stdout.text();
        output.push_str(&stderr.text());
        output
    };
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = collect(&stdout, &stderr);
                // Shape once, here: the model-visible string and
                // the persisted string are the same string.
                let summary = limit(shape::shape(command, output.trim_end()));
                let text = if !status.success() {
                    format!("exit {status}:\n{summary}")
                } else if summary.is_empty() {
                    "(no output)".into()
                } else {
                    summary
                };
                return Ok(match &capped {
                    Some(note) => format!("{text}\n{note}"),
                    None => text,
                });
            }
            Ok(None) if cancelled.load(std::sync::atomic::Ordering::SeqCst) => {
                kill_group(&mut child);
                return Err("bash: stopped".into());
            }
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                kill_group(&mut child);
                let output = collect(&stdout, &stderr);
                let partial = limit(output.trim_end().to_string());
                let mut message = format!("bash: timed out after {}s", timeout.as_secs());
                if let Some(note) = &capped {
                    message.push(' ');
                    message.push_str(note);
                } else {
                    message.push_str(
                        ". For a long command, run it with background: true and check it \
                         with the job tool.",
                    );
                }
                if !partial.is_empty() {
                    message.push_str(&format!("\noutput so far:\n{partial}"));
                }
                return Err(message);
            }
            Err(error) => return Err(format!("bash: {error}")),
        }
    }
}

impl Tool for Glob {
    /// Reads only: it may run beside the reply's other reads (#134).
    fn alongside(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "glob"
    }

    fn terse_description(&self) -> String {
        "Find files by glob pattern, relative to the workspace root.".into()
    }

    fn description(&self) -> String {
        "Find files by glob pattern relative to the workspace root, \
         e.g. `src/**/*.rs`. Returns workspace-relative paths, sorted. \
         Build output and dependencies (target/, node_modules/, ...) are \
         skipped unless the pattern starts inside them."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "glob pattern, workspace-relative"}
            },
            "required": ["pattern"]
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: GlobArgs = parse(&arguments, "glob")?;
            glob_files(&root, &args.pattern)
        })
    }
}

/// Most paths a glob answer lists: past this the model needs a
/// narrower pattern, not a longer list.
const GLOB_MATCHES: usize = 1000;

/// The glob tool's walk: from the pattern's literal directory, through
/// the shared walker (no symlinks followed, build output skipped below
/// the base), matching workspace-relative paths.
fn glob_files(root: &Path, pattern: &str) -> ToolResult {
    let mut pattern = pattern.trim().trim_start_matches("./").to_string();
    // An absolute pattern inside the workspace is a relative one.
    if Path::new(&pattern).is_absolute() {
        pattern = match Path::new(&pattern).strip_prefix(root) {
            Ok(rest) => rest.to_string_lossy().into_owned(),
            Err(_) => return Err(format!("path escapes the workspace: {pattern}")),
        };
    }
    let prefix = walk::literal_prefix(&pattern);
    // Containment (lexical and through symlinks) for where the walk
    // starts; the walk itself never leaves it.
    let base = resolve(root, if prefix.is_empty() { "." } else { prefix })?;
    let matcher =
        glob::Pattern::new(&pattern).map_err(|error| format!("glob: bad pattern ({error})"))?;
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    let mut matches: Vec<String> = Vec::new();
    let mut capped = false;
    for entry in walk::files(&base, true) {
        // Relative to the base, then prefixed: `resolve` canonicalizes
        // the base, and the root may not be canonical (`/home` is a
        // link to `/var/home` on some systems).
        let Some(below) = walk::relative(&base, entry.path()) else {
            continue;
        };
        let relative = match (prefix.is_empty(), below.is_empty()) {
            (true, _) => below,
            (false, true) => prefix.to_string(),
            (false, false) => format!("{prefix}/{below}"),
        };
        if !matcher.matches_with(&relative, options) {
            continue;
        }
        if matches.len() == GLOB_MATCHES {
            capped = true;
            break;
        }
        matches.push(relative);
    }
    matches.sort();
    if matches.is_empty() {
        return Ok("(no matches)".into());
    }
    let mut out = matches.join("\n");
    if capped {
        out.push_str(&format!(
            "\n… [stopped at {GLOB_MATCHES} matches: narrow the pattern]"
        ));
    }
    Ok(limit(out))
}

/// Files larger than this are skipped by grep.
const GREP_FILE_BYTES: u64 = 4 * 1024 * 1024;

impl Tool for Grep {
    /// Reads only: it may run beside the reply's other reads (#134).
    fn alongside(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> String {
        "Search file contents with a regular expression across the \
         workspace (skips binary and very large files, hidden dirs, build \
         output and dependencies such as target/ and node_modules/). \
         Returns `path:line: text` matches."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "regular expression"},
                "path": {"type": "string", "description": "subdirectory to search (default: workspace root)"}
            },
            "required": ["pattern"]
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: GrepArgs = parse(&arguments, "grep")?;
            let pattern = regex::Regex::new(&args.pattern)
                .map_err(|error| format!("grep: bad pattern ({error})"))?;
            let base = match &args.path {
                Some(path) => resolve(&root, path)?,
                None => root.clone(),
            };

            let mut matches: Vec<String> = Vec::new();
            for entry in walk::files(&base, false) {
                // A data dump or a disk image is not source: reading it
                // whole would stall the tool and the memory with it.
                if entry
                    .metadata()
                    .map_or(true, |meta| meta.len() > GREP_FILE_BYTES)
                {
                    continue;
                }
                let Ok(mut file) = std::fs::File::open(entry.path()) else {
                    continue;
                };
                let mut content = String::new();
                if file.read_to_string(&mut content).is_err() {
                    continue; // binary or non-UTF-8: not grep's business
                }
                for (index, line) in content.lines().enumerate() {
                    if pattern.is_match(line) {
                        // A single minified line would eat the context
                        // window; cap each match.
                        let line: String = line.trim_end().chars().take(200).collect();
                        matches.push(format!(
                            "{}:{}: {}",
                            entry
                                .path()
                                .strip_prefix(&root)
                                .unwrap_or(entry.path())
                                .display(),
                            index + 1,
                            line
                        ));
                        if matches.len() >= 200 {
                            return Ok(limit(format!(
                                "{}\n… [stopped at 200 matches]",
                                matches.join("\n")
                            )));
                        }
                    }
                }
            }
            Ok(limit(if matches.is_empty() {
                "(no matches)".into()
            } else {
                matches.join("\n")
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    use gertie_core::testing::block_on as await_sync;

    #[test]
    fn read_file_opens_an_image_as_a_picture() {
        let dir = workspace();
        let image = image::RgbImage::from_pixel(40, 30, image::Rgb([200, 10, 10]));
        image.save(dir.path().join("logo.png")).unwrap();
        let tools = builtin_tools(dir.path());
        let read = tools.get("read_file").unwrap();
        let call = gertie_core::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"logo.png"}"#.into(),
        };
        let progress = gertie_core::WorkerProgress::default();
        let (text, images) = await_sync(read.run_with_images(&call, &progress, None));
        let text = text.unwrap();
        assert!(text.starts_with("logo.png: image, 40x30"), "{text}");
        assert_eq!(images.len(), 1);
        assert!(images[0].starts_with("data:image/png;base64,"));

        // Text still reads as text, with no images.
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let call = gertie_core::ToolCall {
            arguments: r#"{"path":"a.txt"}"#.into(),
            ..call
        };
        let (text, images) = await_sync(read.run_with_images(&call, &progress, None));
        assert!(text.unwrap().contains("hello"));
        assert!(images.is_empty());

        // A broken image is an error, not a picture.
        std::fs::write(dir.path().join("broken.png"), "not a png").unwrap();
        let call = gertie_core::ToolCall {
            arguments: r#"{"path":"broken.png"}"#.into(),
            ..call
        };
        let (refused, images) = await_sync(read.run_with_images(&call, &progress, None));
        assert!(refused.unwrap_err().starts_with("broken.png:"));
        assert!(images.is_empty());
    }

    #[test]
    fn resolve_containment_math() {
        let dir = workspace();
        let root = dir.path().to_path_buf();
        assert!(resolve(&root, "a.txt").is_ok());
        assert!(resolve(&root, "src/../lib.rs").is_ok());
        assert!(resolve(&root, "../../etc/passwd").is_err());
        assert!(resolve(&root, "/etc/passwd").is_err());
        // Absolute under the root is allowed.
        assert!(resolve(&root, &root.join("a.txt").to_string_lossy()).is_ok());
    }

    #[test]
    fn a_new_path_resolves_through_the_nearest_existing_ancestor() {
        let dir = workspace();
        // The root reached through a symlink, the spelling the caller
        // uses is not the disk's.
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(dir.path(), &link).unwrap();
            // Deeply new: the path, its parent, and its grandparent do
            // not exist. The old fallback returned the uncanonicalized
            // spelling, a window for a later-planted symlink. It must
            // come back canonicalized: nearest existing ancestor
            // (the root, through the link) with the tail joined on.
            let resolved = resolve(&link, "a/b/c.txt").unwrap();
            let canonical_root = dir.path().canonicalize().unwrap();
            assert!(
                resolved.starts_with(&canonical_root),
                "resolved through the link's spelling: {resolved:?}"
            );
            assert_eq!(resolved, canonical_root.join("a").join("b").join("c.txt"));
        }
    }

    #[test]
    fn read_file_numbers_lines_and_respects_offset() {
        let dir = workspace();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let tool = ReadFile::new(dir.path().into());

        let all = await_sync(tool.run(r#"{"path": "a.txt"}"#)).unwrap();
        assert!(all.contains("1  one"));
        assert!(all.contains("3  three"));

        let tail = await_sync(tool.run(r#"{"path": "a.txt", "offset": 2}"#)).unwrap();
        assert!(tail.contains("2  two"));
        assert!(!tail.contains("one"));
    }

    /// The reads are bounded. A whole-file read has no ceiling today:
    /// an 11 GB log (or a FIFO, which never ends) is the model's
    /// problem and the process's memory. Oversize is refused with the
    /// ranged-read escape hatch; special files are refused outright.
    #[test]
    fn oversized_reads_are_refused_with_the_ranged_escape() {
        let dir = workspace();
        let big = dir.path().join("big.log");
        std::fs::write(&big, vec![b'a'; 11 * 1024 * 1024]).unwrap();
        let tool = ReadFile::new(dir.path().into());

        let refused = await_sync(tool.run(r#"{"path": "big.log"}"#)).unwrap_err();
        assert!(
            refused.contains("too large"),
            "an oversize read must refuse by name: {refused}"
        );
        // The offset/limit path reads the same file through the same
        // open: the refusal is about the file, not the arguments.
        let ranged = await_sync(tool.run(r#"{"path": "big.log", "limit": 5}"#)).unwrap_err();
        assert!(ranged.contains("too large"));

        // edit_file reads the whole file too, same ceiling.
        let editor = EditFile::new(dir.path().into());
        let edit_refused =
            await_sync(editor.run(r#"{"path": "big.log", "old_text": "a", "new_text": "b"}"#))
                .unwrap_err();
        assert!(edit_refused.contains("too large"), "{edit_refused}");
    }

    /// A FIFO (or any special file) would hang a whole-file read
    /// forever: there is no EOF coming. The read tools refuse
    /// non-regular files instead of wedging a tool thread.
    #[cfg(unix)]
    #[test]
    fn special_files_are_refused_not_wedged() {
        let dir = workspace();
        let fifo = dir.path().join("pipe");
        nix_stub_mkfifo(&fifo);
        let tool = ReadFile::new(dir.path().into());
        let refused = await_sync(tool.run(r#"{"path": "pipe"}"#)).unwrap_err();
        assert!(refused.contains("not a regular file"), "{refused}");
    }

    /// mkfifo(2) without a libc dependency in the tests: a shell out
    /// is fine in a test this shape.
    #[cfg(unix)]
    fn nix_stub_mkfifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo available on unix test hosts");
        assert!(status.success());
    }

    #[test]
    fn paths_may_not_escape_the_workspace() {
        let dir = workspace();
        let tool = ReadFile::new(dir.path().into());
        let result = await_sync(tool.run(r#"{"path": "../../etc/passwd"}"#));
        assert!(result.unwrap_err().contains("escapes the workspace"));
    }

    /// The race this closes: resolve() canonicalizes at one instant,
    /// the write happens at another, and a symlink planted into that
    /// window used to become the write target (outside the checked
    /// path). The atomic primitive refuses a symlinked final component
    /// whatever the timing; pre-existing links are a different,
    /// deterministic case (resolve() folds them into their target before
    /// any permission decision, and that target is inside the checked
    /// workspace).
    #[test]
    fn the_write_primitive_refuses_symlinks_atomically() {
        let dir = workspace();
        std::fs::write(dir.path().join("real.txt"), "real").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.path().join("link")).unwrap();

        let refused = write_file_atomic(&dir.path().join("link"), "link", b"clobber");
        assert!(
            refused.is_err(),
            "the write primitive must not write through a symlink"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("real.txt")).unwrap(),
            "real",
            "the link's target must stay untouched"
        );

        // New files and ordinary files write exactly as before.
        assert!(write_file_atomic(&dir.path().join("brand-new.txt"), "new", b"fresh").is_ok());
        assert!(write_file_atomic(&dir.path().join("real.txt"), "real", b"again").is_ok());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("real.txt")).unwrap(),
            "again"
        );
    }

    /// #182: a write that dies after the temp file is open (a full disk,
    /// a killed process) must leave the target byte-identical, not
    /// truncated. `fill` stands in for the failing write: the temp is
    /// discarded and the original is untouched.
    #[test]
    fn a_failed_write_leaves_the_target_untouched() {
        let dir = workspace();
        let target = dir.path().join("keep.txt");
        std::fs::write(&target, "original").unwrap();

        let failed = write_atomic(&target, "keep.txt", |file| {
            std::io::Write::write_all(file, b"half a file")?;
            Err(std::io::Error::other("disk full"))
        });
        let message = failed.unwrap_err();
        assert!(message.contains("disk full"), "{message}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "original",
            "the target must stay byte-identical after a failed write"
        );

        // No temp file left behind beside it.
        let strays: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(strays.is_empty(), "a temp file was left behind: {strays:?}");
    }

    /// A fresh temp file takes the umask's mode; an overwrite must keep
    /// the target's, or replacing an executable drops its bit.
    #[test]
    fn an_overwrite_keeps_the_targets_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = workspace();
        let target = dir.path().join("run.sh");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();

        write_file_atomic(&target, "run.sh", b"new").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the executable bit must survive an overwrite");
    }

    /// #147 (from #3 by mptfire): a command the model runs can't read
    /// your keys. Credential-shaped names and the config's own key
    /// names are withheld; `keep_env` lets one through; the working set
    /// stays.
    #[test]
    fn bash_children_start_without_credentials() {
        // SAFETY: test-only, names unique to this test.
        unsafe {
            std::env::set_var("GERTIE_T147_API_KEY", "shaped");
            std::env::set_var("GERTIE_T147_PLAIN", "configured");
            std::env::set_var("GERTIE_T147_TOKEN", "kept");
            std::env::set_var("GERTIE_T147_VISIBLE", "fine");
        }
        set_credential_env(
            ["GERTIE_T147_PLAIN".to_string()],
            ["GERTIE_T147_TOKEN".to_string()],
        );
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let seen = await_sync(tool.run(r#"{"command": "env"}"#)).unwrap();
        assert!(!seen.contains("shaped"), "a key-shaped name leaked");
        assert!(!seen.contains("configured"), "an api_key_env name leaked");
        assert!(
            seen.contains("GERTIE_T147_TOKEN=kept"),
            "keep_env lets it through"
        );
        assert!(
            seen.contains("GERTIE_T147_VISIBLE=fine"),
            "ordinary names pass"
        );
        assert!(seen.contains("PATH="), "the working set stays");
        assert!(secret_shaped("BRAVE_API_KEY") && secret_shaped("gh_token"));
        assert!(!secret_shaped("TOKENIZERS_PARALLELISM") && !secret_shaped("SSH_AUTH_SOCK"));
    }

    /// #147: a timeout takes the whole tree, not just `sh`.
    #[test]
    fn a_timeout_kills_what_the_command_started() {
        let dir = workspace();
        let marker = dir.path().join("survived");
        let tool = Bash::new(dir.path().into());
        let command = format!("(sleep 3 && touch {}) & sleep 30", marker.display());
        let result = await_sync(
            tool.run(&serde_json::json!({ "command": command, "timeout": 1 }).to_string()),
        );
        assert!(result.unwrap_err().contains("timed out"));
        std::thread::sleep(std::time::Duration::from_secs(4));
        assert!(!marker.exists(), "a grandchild outlived the timeout");
    }

    #[test]
    fn symlinks_may_not_smuggle_paths_out_of_the_workspace() {
        let dir = workspace();
        let root = dir.path().to_path_buf();
        std::os::unix::fs::symlink("/etc", dir.path().join("escape")).unwrap();
        // Read through the symlink: refused even though the lexical path
        // never leaves the root.
        let reader = ReadFile::new(root.clone());
        let result = await_sync(reader.run(r#"{"path": "escape/passwd"}"#));
        assert!(result.unwrap_err().contains("escapes the workspace"));

        // A symlinked *file* equally.
        std::os::unix::fs::symlink("/etc/hostname", dir.path().join("host")).unwrap();
        let result = await_sync(reader.run(r#"{"path": "host"}"#));
        assert!(result.unwrap_err().contains("escapes the workspace"));

        // And the canonical view of the root itself stays readable.
        std::fs::write(dir.path().join("real.txt"), "here").unwrap();
        assert!(resolve(&root, "real.txt").is_ok());
    }

    #[test]
    fn edit_file_rejects_ambiguous_and_missing_anchors() {
        let dir = workspace();
        std::fs::write(dir.path().join("a.txt"), "x\nx\n").unwrap();
        let tool = EditFile::new(dir.path().into());

        let ambiguous =
            await_sync(tool.run(r#"{"path": "a.txt", "old_text": "x", "new_text": "y"}"#))
                .unwrap_err();
        assert!(ambiguous.contains("2 times"));

        let missing =
            await_sync(tool.run(r#"{"path": "a.txt", "old_text": "zzz", "new_text": "y"}"#))
                .unwrap_err();
        assert!(missing.contains("not found"));

        await_sync(
            tool.run(r#"{"path": "a.txt", "old_text": "x", "new_text": "y", "replace_all": true}"#),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "y\ny\n"
        );
    }

    #[test]
    fn bash_captures_output_and_exit_status() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());

        let hello = await_sync(tool.run(r#"{"command": "echo hello"}"#)).unwrap();
        assert_eq!(hello, "hello");

        let failed = await_sync(tool.run(r#"{"command": "echo boom >&2; exit 3"}"#)).unwrap();
        assert!(failed.starts_with("exit ") && failed.contains("boom"));
    }

    #[test]
    fn bash_times_out() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let result = await_sync(tool.run(r#"{"command": "sleep 5", "timeout": 1}"#));
        assert!(result.unwrap_err().contains("timed out"));
    }

    #[test]
    fn bash_drains_output_larger_than_the_pipe_buffer() {
        // Either pipe overfilled blocks the child until someone reads:
        // both must come back as answers, not timeouts.
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        for target in ["", " >&2"] {
            let command = format!("head -c 200000 /dev/zero | tr '\\0' x{target}");
            let arguments = serde_json::json!({"command": command, "timeout": 5}).to_string();
            let output = await_sync(tool.run(&arguments))
                .unwrap_or_else(|error| panic!("{command}: {error}"));
            assert!(
                output.starts_with("xxxx"),
                "{command}: {}",
                &output[..output.len().min(80)]
            );
        }
    }

    #[test]
    fn a_backgrounded_child_holding_the_pipe_does_not_hold_the_call() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let started = std::time::Instant::now();
        let output =
            await_sync(tool.run(r#"{"command": "sleep 20 & echo started", "timeout": 10}"#))
                .expect("the shell exits at once");
        assert!(output.contains("started"), "{output}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    /// #176: a timeout past the cap is cut down out loud, with the way
    /// to run longer.
    #[test]
    fn a_capped_timeout_says_so() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let output =
            await_sync(tool.run(r#"{"command": "echo hi", "timeout": 3000}"#)).expect("echo runs");
        assert!(output.contains("hi"), "{output}");
        assert!(
            output.contains("asked for 3000s; 300s is the most"),
            "{output}"
        );
        assert!(output.contains("background: true"), "{output}");

        let plain = await_sync(tool.run(r#"{"command": "echo hi", "timeout": 60}"#)).unwrap();
        assert_eq!(plain, "hi");
    }

    /// #178: a stop sends SIGTERM first, so a command can clean up (a
    /// build stops its container) before anything is SIGKILLed.
    #[test]
    fn a_timeout_lets_the_command_clean_up_first() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let error =
            await_sync(tool.run(
                r#"{"command": "trap 'echo cleaned-up; exit 0' TERM; sleep 30", "timeout": 1}"#,
            ))
            .expect_err("the timeout fires");
        assert!(error.contains("cleaned-up"), "{error}");
    }

    /// The same for a command inside another: the shell that leads the
    /// group dies at once, and the script it ran still gets its time.
    #[test]
    fn a_wrapped_command_cleans_up_too() {
        let dir = workspace();
        std::fs::write(
            dir.path().join("inner.sh"),
            "trap 'sleep 0.5; touch cleaned; exit 0' TERM\nsleep 30 & wait\n",
        )
        .unwrap();
        let tool = Bash::new(dir.path().into());
        await_sync(tool.run(r#"{"command": "cd . && sh inner.sh; true", "timeout": 1}"#))
            .expect_err("the timeout fires");
        assert!(
            dir.path().join("cleaned").exists(),
            "the script was cut off"
        );
    }

    #[test]
    fn a_timed_out_command_returns_its_output_so_far() {
        let dir = workspace();
        let tool = Bash::new(dir.path().into());
        let error = await_sync(tool.run(r#"{"command": "echo progress; sleep 20", "timeout": 1}"#))
            .expect_err("the timeout fires");
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("progress"), "{error}");
    }

    #[test]
    fn a_dropped_bash_call_kills_its_command() {
        let dir = workspace();
        let marker = dir.path().join("marker");
        let tool = Bash::new(dir.path().into());
        // The subshell is a grandchild: only a group kill reaches it.
        let command = format!(
            r#"{{"command": "(sleep 1; touch {}) & wait"}}"#,
            marker.display()
        );
        let mut future = tool.run(&command);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        // One poll starts the command; the drop is the stopped turn.
        assert!(future.as_mut().poll(&mut context).is_pending());
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(future);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!marker.exists(), "the stopped command ran on");
    }

    #[test]
    fn destructive_commands_are_hard_blocked_before_any_prompt() {
        let tool = Bash::new("/tmp".into());
        for command in [
            r#"{"command": "rm -rf /"}"#,
            r#"{"command": "cd /tmp && rm -fr /*"}"#,
            r#"{"command": "rm -rf ~"}"#,
            r#"{"command": "rm -rf ~/"}"#,
            r#"{"command": "sudo rm -rf /"}"#,
            r#"{"command": "rm -rf ."}"#,
            r#"{"command": "rm -rf .."}"#,
            r#"{"command": "rm -rf *"}"#,
            r#"{"command": "mkfs.ext4 /dev/sda1"}"#,
            r#"{"command": "dd if=zero of=/dev/sda"}"#,
            r#"{"command": ":(){ :|:& };:"}"#,
            r#"{"command": "chmod -R 777 /"}"#,
        ] {
            let blocked = tool.vet(command).unwrap_err();
            assert!(blocked.contains("hard-blocked"), "{command}: {blocked}");
        }
    }

    #[test]
    fn legitimate_commands_pass_the_vet() {
        let tool = Bash::new("/tmp".into());
        for command in [
            r#"{"command": "rm -rf ./build"}"#,
            r#"{"command": "cat README.md | grep reboot"}"#,
            r#"{"command": "ls -la && cargo test"}"#,
            r#"{"command": "echo shutdown hooks in src/main.rs"}"#,
        ] {
            tool.vet(command)
                .unwrap_or_else(|e| panic!("{command}: {e}"));
        }
    }

    /// A directory symlink out of the workspace is never followed, and
    /// build output is skipped unless the pattern starts inside it.
    #[cfg(unix)]
    #[test]
    fn glob_stays_in_the_workspace_and_out_of_build_output() {
        let dir = workspace();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("target/debug/b.rs"), "").unwrap();
        let tool = Glob::new(dir.path().into());
        let all = await_sync(tool.run(r#"{"pattern": "**/*.rs"}"#)).unwrap();
        assert_eq!(all, "src/a.rs");
        let built = await_sync(tool.run(r#"{"pattern": "target/**/*.rs"}"#)).unwrap();
        assert_eq!(built, "target/debug/b.rs");
        let linked = await_sync(tool.run(r#"{"pattern": "link/*.rs"}"#));
        assert!(
            linked.is_err(),
            "a base through a link out is refused: {linked:?}"
        );
        let escape = await_sync(tool.run(r#"{"pattern": "../**/*.rs"}"#));
        assert!(escape.is_err());
    }

    /// A huge output keeps its head and its end (where a build's
    /// verdict is); the middle is what goes, and says so.
    #[test]
    fn captured_output_keeps_both_ends() {
        let mut captured = Captured::default();
        captured.push(b"START\n");
        let filler = vec![b'x'; 8192];
        for _ in 0..(3 * 1024 * 1024 / 8192) {
            captured.push(&filler);
        }
        captured.push(b"\nerror: the verdict\n");
        let text = captured.text();
        assert!(text.starts_with("START"));
        assert!(text.ends_with("error: the verdict\n"));
        assert!(text.contains("bytes of output omitted"));
        assert!(text.len() <= DRAIN_HEAD + DRAIN_TAIL + 64);
    }

    #[test]
    fn glob_and_grep_find_what_they_should() {
        let dir = workspace();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "// helper\n").unwrap();
        std::fs::write(dir.path().join("notes.md"), "# notes\n").unwrap();
        let glob_tool = Glob::new(dir.path().into());
        let grep_tool = Grep::new(dir.path().into());

        let rs_files = await_sync(glob_tool.run(r#"{"pattern": "src/*.rs"}"#)).unwrap();
        assert_eq!(rs_files, "src/lib.rs\nsrc/main.rs");

        let hits = await_sync(grep_tool.run(r#"{"pattern": "helper"}"#)).unwrap();
        assert!(hits.contains("src/lib.rs:1"));
    }
}
