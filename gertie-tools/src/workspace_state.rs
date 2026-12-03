//! The workspace state a turn starts with (#55): the facts most turns
//! open by fetching (branch, dirty files, commits since the last tag,
//! the last check, the toolchain the project pins), gathered before the
//! turn so the model doesn't spend a round on `git status`.
//!
//! Small on purpose: capped lists, a hard character cap, and a clean
//! repository is a few lines. Anything git can't answer (no git, not a
//! repository, a timeout) is left out, never guessed.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The block's hard cap, in characters (about 300 tokens).
pub const MAX_CHARS: usize = 1_200;
/// Dirty files listed before "and N more".
const MAX_DIRTY: usize = 12;
/// Commits since the tag listed before "and N more".
const MAX_COMMITS: usize = 8;

/// The last project check this session ran: passed or not, and how long
/// ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastCheck {
    pub passed: bool,
    pub ago: Duration,
}

/// The state's body, or None when there is nothing to say.
pub fn gather(root: &Path, last_check: Option<LastCheck>) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(status) = git(root, &["status", "--porcelain=v2", "--branch"]) {
        lines.extend(branch_lines(&status));
        if let Some(tag) = git(root, &["describe", "--tags", "--abbrev=0"]) {
            let tag = tag.trim();
            let range = format!("{tag}..HEAD");
            let log = git(root, &["log", "--oneline", "--no-decorate", &range]).unwrap_or_default();
            lines.push(commits_line(tag, &log));
        }
    }
    if let Some(check) = last_check {
        lines.push(format!(
            "last check: {}, {} ago",
            if check.passed { "passed" } else { "failed" },
            spoken(check.ago)
        ));
    }
    let pins = pins(root);
    if !pins.is_empty() {
        lines.push(format!("toolchain: {}", pins.join("; ")));
    }
    if lines.is_empty() {
        return None;
    }
    Some(capped(&lines.join("\n")))
}

/// The biggest workspace file the state reads: pins and AGENTS.md are
/// small, anything larger is not what it looks for.
const SMALL_FILE: u64 = 256 * 1024;

/// A workspace file the state reads (a pin, AGENTS.md, a containerfile
/// it names), under the read tools' rules: inside the workspace, a
/// regular file, and small. This runs unasked at every turn start, so
/// a FIFO or a link to /dev/zero under one of these names in a cloned
/// repo must not hang the turn or fill memory.
fn small_file(root: &Path, name: &str) -> Option<String> {
    let path = crate::resolve(root, name).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > SMALL_FILE {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// Runs git in the workspace, quietly and without taking the index
/// lock; None for any failure. It runs unasked at every turn start, so
/// the repo's own config must not be able to run a program through it:
/// core.fsmonitor is the one `git status` would start, and the command
/// line's setting beats the repo's.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `git status --porcelain=v2 --branch` → the branch line and the dirty
/// files.
fn branch_lines(status: &str) -> Vec<String> {
    let mut head = None;
    let mut upstream = None;
    let mut ahead_behind = None;
    let mut dirty: Vec<String> = Vec::new();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            head = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            upstream = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            let mut parts = rest.split_whitespace();
            let ahead = parts.next().unwrap_or("+0").trim_start_matches('+');
            let behind = parts.next().unwrap_or("-0").trim_start_matches('-');
            ahead_behind = Some((ahead.to_string(), behind.to_string()));
        } else if let Some(entry) = dirty_entry(line) {
            dirty.push(entry);
        }
    }
    let mut lines = Vec::new();
    let mut branch = match head.as_deref() {
        Some("(detached)") | None => "branch: detached HEAD".to_string(),
        Some(head) => format!("branch: {head}"),
    };
    match (upstream, ahead_behind) {
        (Some(upstream), Some((ahead, behind))) => {
            branch.push_str(&format!(
                " (upstream {upstream}, {ahead} ahead, {behind} behind)"
            ));
        }
        (Some(upstream), None) => branch.push_str(&format!(" (upstream {upstream})")),
        _ => branch.push_str(" (no upstream)"),
    }
    lines.push(branch);
    if dirty.is_empty() {
        lines.push("working tree: clean".into());
    } else {
        let total = dirty.len();
        let mut shown: Vec<String> = dirty.into_iter().take(MAX_DIRTY).collect();
        if total > MAX_DIRTY {
            shown.push(format!("and {} more", total - MAX_DIRTY));
        }
        lines.push(format!("uncommitted ({total}): {}", shown.join(", ")));
    }
    lines
}

/// One porcelain v2 entry as "M src/a.rs", "?? notes.txt".
fn dirty_entry(line: &str) -> Option<String> {
    let (code, path) = match line.as_bytes().first()? {
        b'1' => {
            let fields: Vec<&str> = line.splitn(9, ' ').collect();
            (fields.get(1)?.to_string(), fields.get(8)?.to_string())
        }
        b'2' => {
            let fields: Vec<&str> = line.splitn(10, ' ').collect();
            let path = fields.get(9)?.split('\t').next()?.to_string();
            (fields.get(1)?.to_string(), path)
        }
        b'u' => {
            let fields: Vec<&str> = line.splitn(11, ' ').collect();
            ("U".to_string(), fields.get(10)?.to_string())
        }
        b'?' => ("??".to_string(), line.get(2..)?.to_string()),
        _ => return None,
    };
    let code: String = code.chars().filter(|c| *c != '.').collect();
    Some(format!("{code} {path}"))
}

fn commits_line(tag: &str, log: &str) -> String {
    let commits: Vec<&str> = log.lines().filter(|line| !line.trim().is_empty()).collect();
    if commits.is_empty() {
        return format!("commits since {tag}: none");
    }
    let mut shown: Vec<String> = commits
        .iter()
        .take(MAX_COMMITS)
        .map(|line| gertie_core::text::prefix_chars(line, 72).to_string())
        .collect();
    if commits.len() > MAX_COMMITS {
        shown.push(format!("and {} more", commits.len() - MAX_COMMITS));
    }
    format!(
        "commits since {tag} ({}): {}",
        commits.len(),
        shown.join(" | ")
    )
}

/// The toolchain pins the project declares: file names and values.
fn pins(root: &Path) -> Vec<String> {
    let first_line = |name: &str| {
        let text = small_file(root, name)?;
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))?;
        Some(format!(
            "{name} {}",
            gertie_core::text::prefix_chars(line, 60)
        ))
    };
    let mut pins = Vec::new();
    if let Some(text) = small_file(root, "rust-toolchain.toml") {
        let channel = text.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "channel").then(|| value.trim().trim_matches('"').to_string())
        });
        if let Some(channel) = channel {
            pins.push(format!("rust-toolchain.toml channel {channel}"));
        }
    } else if let Some(pin) = first_line("rust-toolchain") {
        pins.push(pin);
    }
    for name in [
        ".nvmrc",
        ".node-version",
        ".python-version",
        ".ruby-version",
    ] {
        if let Some(pin) = first_line(name) {
            pins.push(pin);
        }
    }
    if let Some(text) = small_file(root, ".tool-versions") {
        let tools: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .take(4)
            .collect();
        if !tools.is_empty() {
            pins.push(format!(".tool-versions {}", tools.join(", ")));
        }
    }
    pins.extend(named_containerfiles(root));
    pins
}

/// Containerfiles AGENTS.md names, with the image each builds from.
fn named_containerfiles(root: &Path) -> Vec<String> {
    let Some(agents) = small_file(root, "AGENTS.md") else {
        return Vec::new();
    };
    let mut found: Vec<String> = Vec::new();
    for word in agents.split_whitespace() {
        // Quotes, backticks, a sentence's period, a leading "./": a
        // name starts and ends with a letter, digit, - or _.
        let word = word.trim_matches(|c: char| !(c.is_alphanumeric() || "-_".contains(c)));
        let lowered = word.to_lowercase();
        let named = lowered.ends_with("containerfile")
            || lowered.ends_with("dockerfile")
            || lowered.ends_with(".containerfile")
            || lowered.ends_with(".dockerfile");
        if !named || word.contains("..") || found.iter().any(|f| f == word) {
            continue;
        }
        found.push(word.to_string());
    }
    found
        .into_iter()
        .take(2)
        .filter_map(|name| {
            let text = small_file(root, &name)?;
            let from = text
                .lines()
                .map(str::trim)
                .find(|line| line.to_uppercase().starts_with("FROM "))?;
            Some(format!(
                "{name} {}",
                gertie_core::text::prefix_chars(from, 80)
            ))
        })
        .collect()
}

/// 90 seconds → "1 minute"; 3 hours → "3 hours".
fn spoken(ago: Duration) -> String {
    let minutes = ago.as_secs() / 60;
    let (count, unit) = match minutes {
        0 => return "under a minute".into(),
        1..=59 => (minutes, "minute"),
        60..=1439 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// The block within its cap, cut at a line and said so.
fn capped(body: &str) -> String {
    if body.chars().count() <= MAX_CHARS {
        return body.to_string();
    }
    let mut kept = String::new();
    for line in body.lines() {
        let line = gertie_core::text::prefix_chars(line, MAX_CHARS - 20);
        if kept.chars().count() + line.chars().count() + 1 > MAX_CHARS - 12 {
            break;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
    }
    kept.push_str("\n[cut short]");
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pin that isn't a small regular file is skipped, never read: a
    /// FIFO would block the turn, a link out of the workspace or to a
    /// device is not the project's pin.
    #[test]
    fn pins_read_only_small_regular_files_inside() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".nvmrc"), "20\n").unwrap();
        assert_eq!(small_file(root, ".nvmrc").as_deref(), Some("20\n"));
        std::fs::write(
            root.join(".tool-versions"),
            "x".repeat(SMALL_FILE as usize + 1),
        )
        .unwrap();
        assert_eq!(small_file(root, ".tool-versions"), None, "too big");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/zero", root.join(".python-version")).unwrap();
            assert_eq!(small_file(root, ".python-version"), None, "a device");
            let fifo = root.join(".ruby-version");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            if made.is_ok_and(|status| status.success()) {
                assert_eq!(small_file(root, ".ruby-version"), None, "a FIFO");
            }
        }
        assert_eq!(small_file(root, "../outside"), None, "outside");
    }

    #[test]
    fn porcelain_reads_as_a_branch_line_and_dirty_files() {
        let status = "# branch.oid 5acfda0\n\
                      # branch.head fix/thing\n\
                      # branch.upstream origin/fix/thing\n\
                      # branch.ab +2 -1\n\
                      1 .M N... 100644 100644 100644 aaa bbb src/a.rs\n\
                      1 A. N... 000000 100644 100644 000 ccc src/new file.rs\n\
                      2 R. N... 100644 100644 100644 ddd eee R100 src/b.rs\tsrc/old.rs\n\
                      ? notes.txt\n";
        assert_eq!(
            branch_lines(status),
            vec![
                "branch: fix/thing (upstream origin/fix/thing, 2 ahead, 1 behind)".to_string(),
                "uncommitted (4): M src/a.rs, A src/new file.rs, R src/b.rs, ?? notes.txt"
                    .to_string(),
            ]
        );
        assert_eq!(
            branch_lines("# branch.head main\n"),
            vec![
                "branch: main (no upstream)".to_string(),
                "working tree: clean".to_string()
            ]
        );
    }

    #[test]
    fn long_lists_are_capped_with_a_count() {
        let status: String = (0..20).map(|n| format!("? f{n}.txt\n")).collect();
        let lines = branch_lines(&format!("# branch.head main\n{status}"));
        assert!(lines[1].starts_with("uncommitted (20): ?? f0.txt"));
        assert!(lines[1].ends_with("and 8 more"), "{}", lines[1]);
        let log: String = (0..11).map(|n| format!("abc{n} commit {n}\n")).collect();
        let line = commits_line("v1.0", &log);
        assert!(line.starts_with("commits since v1.0 (11): abc0 commit 0"));
        assert!(line.ends_with("and 3 more"));
        assert_eq!(commits_line("v1.0", ""), "commits since v1.0: none");
    }

    #[test]
    fn the_block_never_passes_its_cap() {
        let body = (0..100)
            .map(|n| format!("line {n} {}", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        let cut = capped(&body);
        assert!(cut.chars().count() <= MAX_CHARS);
        assert!(cut.ends_with("[cut short]"));
    }

    #[test]
    fn pins_and_named_containerfiles_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.89\"\n",
        )
        .unwrap();
        std::fs::write(root.join(".nvmrc"), "20.11\n").unwrap();
        std::fs::create_dir(root.join("containers")).unwrap();
        std::fs::write(
            root.join("containers/dev.containerfile"),
            "# dev image\nFROM docker.io/rust:1.89\nRUN true\n",
        )
        .unwrap();
        std::fs::write(
            root.join("AGENTS.md"),
            "Build in `containers/dev.containerfile`.\n",
        )
        .unwrap();
        assert_eq!(
            pins(root),
            vec![
                "rust-toolchain.toml channel 1.89".to_string(),
                ".nvmrc 20.11".to_string(),
                "containers/dev.containerfile FROM docker.io/rust:1.89".to_string(),
            ]
        );
    }

    #[test]
    fn a_folder_that_is_not_a_repository_says_only_what_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(gather(dir.path(), None), None);
        let check = LastCheck {
            passed: false,
            ago: Duration::from_secs(150),
        };
        assert_eq!(
            gather(dir.path(), Some(check)).as_deref(),
            Some("last check: failed, 2 minutes ago")
        );
    }
}
