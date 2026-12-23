//! Repeated failures (#56): a model failing the same way over and over
//! is told so, then paused; and failures a later call resolved stop
//! riding every request.
//!
//! A failure's signature is its tool, the call's normalized target (the
//! command for bash, the path for file tools, the arguments otherwise)
//! and the error's first meaningful line. Two calls failing with the
//! same signature are the model repeating itself.

use crate::Role;
use crate::request::{ToolCall, WireMessage};
use std::collections::HashMap;

/// The third identical failure in a turn carries a note.
pub const NOTE_AT: usize = 3;
/// The fifth pauses the turn.
pub const PAUSE_AT: usize = 5;

/// The same successful call with the same result, nothing new between:
/// told at the fourth, paused at the eighth.
pub const REPEAT_NOTE_AT: usize = 4;
pub const REPEAT_PAUSE_AT: usize = 8;

/// How a stuck pause's message opens: the chat reads it to say so.
pub const STUCK_OPENING: &str = "Gertie is stuck on ";

/// What a collapsed failure's result starts with.
pub(crate) const COLLAPSED_OPENING: &str = "[gertie: this call failed with: ";

/// The first meaningful line of a failed result, None for a result
/// that worked. A failure is an error the tool reported or a command
/// that exited nonzero; a person's refusal is not the model failing.
pub fn failure_line(result: &str) -> Option<String> {
    let rest = if let Some(rest) = result.strip_prefix("error:") {
        rest
    } else if result.starts_with("exit ") {
        // "exit N:\n<output>": the output's first line says what went
        // wrong; the header alone when there is none.
        match result.split_once('\n') {
            Some((_, output)) if !output.trim().is_empty() => output,
            _ => result,
        }
    } else {
        return None;
    };
    let line = rest
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();
    Some(crate::text::prefix_chars(&line, 160).to_string())
}

/// The call's target, normalized so trivial differences (spacing, key
/// order) don't make two identical attempts look different.
pub fn call_key(call: &ToolCall) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(&call.arguments).ok();
    let field = |key: &str| {
        value
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(|value| value.as_str())
    };
    if let Some(command) = field("command") {
        return command.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    if let Some(path) = field("path") {
        return path.trim_start_matches("./").to_string();
    }
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| call.arguments.trim().to_string())
}

/// A short name for what a call was doing, for the note and the pause.
pub fn describe(call: &ToolCall) -> String {
    let key = call_key(call);
    format!("{} {}", call.name, crate::text::prefix_chars(&key, 80))
}

/// Counts failures and repeats in one turn.
#[derive(Default)]
pub struct Guard {
    counts: HashMap<(String, String, String), usize>,
    /// Every edit made and answer given this turn, and how often each
    /// answer came since the last new one of either.
    seen: std::collections::HashSet<u64>,
    repeats: HashMap<u64, usize>,
    /// Edits that worked, by arguments. The same one twice means it was
    /// undone in between.
    edits: HashMap<u64, usize>,
    stuck: Option<String>,
}

impl Guard {
    /// Records a call's result; returns the note the result should
    /// carry, if any.
    pub fn record(&mut self, call: &ToolCall, result: &str) -> Option<String> {
        let line = failure_line(result)?;
        let count = self
            .counts
            .entry((call.name.clone(), call_key(call), line))
            .or_insert(0);
        *count += 1;
        if *count >= PAUSE_AT && self.stuck.is_none() {
            self.stuck = Some(format!(
                "{}: it failed {PAUSE_AT} times the same way",
                describe(call)
            ));
        }
        (*count == NOTE_AT).then(|| {
            format!(
                "\n\n[gertie: this has failed {NOTE_AT} times the same way. Change approach, \
                 or ask the user.]"
            )
        })
    }

    /// Records a call that worked (#179): an edit made, undone and made
    /// again, or a call that keeps answering the same with nothing new
    /// in between. Waiting on something is neither. A picture is part of
    /// the answer: a browser says the same words about every page.
    pub fn record_success(
        &mut self,
        call: &ToolCall,
        result: &str,
        images: &[String],
        edit: bool,
    ) -> Option<String> {
        if failure_line(result).is_some() || crate::progress::waits(call) {
            return None;
        }
        let mut parts = vec![call.name.as_str(), call.arguments.as_str()];
        if !edit {
            parts.push(result);
            parts.extend(images.iter().map(String::as_str));
        }
        let key = crate::progress::fingerprint(&parts);
        // Code just edited, or an answer not heard before: a check that
        // is still clean after it says something.
        if self.seen.insert(key) {
            self.repeats.clear();
        }
        if edit {
            let count = self.edits.entry(key).or_insert(0);
            *count += 1;
            if *count >= PAUSE_AT && self.stuck.is_none() {
                self.stuck = Some(format!(
                    "{}: it made the same edit {PAUSE_AT} times, undoing it in between",
                    describe(call)
                ));
            }
            return (*count == NOTE_AT).then(|| {
                format!(
                    "\n\n[gertie: you have made this exact edit {NOTE_AT} times this turn, \
                     undoing it in between. Decide which version is right and why, or ask the \
                     user.]"
                )
            });
        }
        let count = self.repeats.entry(key).or_insert(0);
        *count += 1;
        if *count >= REPEAT_PAUSE_AT && self.stuck.is_none() {
            self.stuck = Some(format!(
                "{}: it gave the same answer {REPEAT_PAUSE_AT} times",
                describe(call)
            ));
        }
        (*count == REPEAT_NOTE_AT).then(|| {
            format!(
                "\n\n[gertie: this call has given the same answer {REPEAT_NOTE_AT} times. You \
                 already have it: use it, or try something else.]"
            )
        })
    }

    /// What the turn is stuck on, and how it shows.
    pub fn stuck(&self) -> Option<&str> {
        self.stuck.as_deref()
    }
}

/// A failed result a later call resolved, and what it collapses to.
pub(crate) struct Resolved {
    pub index: usize,
    pub replacement: String,
}

/// Failed results whose target failed at least twice and then worked:
/// each collapses to one line. Pure over history, so a resumed session
/// finds the same set. A single failure, or one never resolved, stays.
pub(crate) fn resolved_in(history: &[WireMessage]) -> Vec<Resolved> {
    let mut calls: HashMap<&str, &ToolCall> = HashMap::new();
    // (tool, key) → indexes of failed results so far.
    let mut failed: HashMap<(String, String), Vec<(usize, String)>> = HashMap::new();
    let mut resolved = Vec::new();
    for (index, message) in history.iter().enumerate() {
        for call in &message.tool_calls {
            calls.insert(call.id.as_str(), call);
        }
        if message.role != Role::Tool {
            continue;
        }
        let (Some(content), Some(call)) = (
            message.content.as_deref(),
            message.tool_call_id.as_deref().and_then(|id| calls.get(id)),
        ) else {
            continue;
        };
        if content.starts_with(COLLAPSED_OPENING) || call.id.starts_with("gertie-check") {
            continue;
        }
        let key = (call.name.clone(), call_key(call));
        match failure_line(content) {
            Some(line) => failed.entry(key).or_default().push((index, line)),
            None => {
                let Some(earlier) = failed.remove(&key) else {
                    continue;
                };
                if earlier.len() < 2 {
                    continue;
                }
                let count = earlier.len();
                for (at, line) in earlier {
                    let replacement = format!(
                        "{COLLAPSED_OPENING}{line}; it failed {count} times this way and a \
                         later call worked, so gertie removed the full output to save \
                         tokens]"
                    );
                    let original = history[at].content.as_deref().map_or(0, str::len);
                    if replacement.len() < original {
                        resolved.push(Resolved {
                            index: at,
                            replacement,
                        });
                    }
                }
            }
        }
    }
    resolved.sort_by_key(|item| item.index);
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(command: &str) -> ToolCall {
        ToolCall {
            id: "b".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": command }).to_string(),
        }
    }

    #[test]
    fn a_failure_reads_as_its_first_meaningful_line() {
        assert_eq!(
            failure_line("exit 1:\n\nerror[E0425]: cannot find value `x`\n  --> src/a.rs"),
            Some("error[E0425]: cannot find value `x`".into())
        );
        assert_eq!(failure_line("exit 2:\n"), Some("exit 2:".into()));
        assert_eq!(
            failure_line("error: no such file: a.rs"),
            Some("no such file: a.rs".into())
        );
        assert_eq!(failure_line("all good"), None);
        assert_eq!(failure_line("denied by user"), None);
    }

    #[test]
    fn spacing_does_not_make_a_different_attempt() {
        assert_eq!(
            call_key(&bash("cargo  test  -p a")),
            call_key(&bash("cargo test -p a"))
        );
        let edit = |path: &str| ToolCall {
            id: "e".into(),
            name: "edit_file".into(),
            arguments: serde_json::json!({ "path": path, "old": "a" }).to_string(),
        };
        assert_eq!(call_key(&edit("./src/a.rs")), "src/a.rs");
    }

    #[test]
    fn the_third_failure_gets_a_note_and_the_fifth_is_stuck() {
        let mut guard = Guard::default();
        let call = bash("cargo test");
        let failed = "exit 101:\ntest a ... FAILED";
        assert_eq!(guard.record(&call, failed), None);
        assert_eq!(guard.record(&call, failed), None);
        assert!(
            guard
                .record(&call, failed)
                .is_some_and(|note| note.contains("3 times"))
        );
        assert_eq!(guard.record(&call, failed), None);
        assert!(guard.stuck().is_none());
        guard.record(&call, failed);
        assert_eq!(
            guard.stuck(),
            Some("bash cargo test: it failed 5 times the same way")
        );
        // A different error is a different failure.
        let mut other = Guard::default();
        for line in ["exit 1:\nA", "exit 1:\nB", "exit 1:\nC"] {
            assert_eq!(other.record(&call, line), None);
        }
    }

    #[test]
    fn the_same_answer_and_the_same_edit_are_loops_too() {
        let mut guard = Guard::default();
        let status = bash("git status");
        let notes: Vec<bool> = (0..7)
            .map(|_| guard.record_success(&status, "clean", &[], false).is_some())
            .collect();
        assert_eq!(notes, [false, false, false, true, false, false, false]);
        assert!(guard.stuck().is_none());
        guard.record_success(&status, "clean", &[], false);
        assert!(guard.stuck().unwrap().contains("same answer 8 times"));

        // Something new in between, another answer, or a wait: no loop.
        let mut guard = Guard::default();
        for n in 0..20 {
            guard.record_success(&status, "clean", &[], false);
            guard.record_success(&bash(&format!("make step{n}")), "ok", &[], false);
            guard.record_success(&bash("date"), &n.to_string(), &[], false);
            guard.record_success(&bash("sleep 30; gh run list"), "queued", &[], false);
        }
        assert!(guard.stuck().is_none());

        // An edit made, undone, and made again.
        let mut guard = Guard::default();
        let edit = |old: &str, new: &str| ToolCall {
            id: "e".into(),
            name: "edit_file".into(),
            arguments: serde_json::json!({"path": "a.rs", "old": old, "new": new}).to_string(),
        };
        let mut noted = 0;
        for _ in 0..5 {
            noted += usize::from(
                guard
                    .record_success(&edit("a", "b"), "edited", &[], true)
                    .is_some(),
            );
            guard.record_success(&edit("b", "a"), "edited", &[], true);
        }
        assert_eq!(noted, 1);
        assert!(guard.stuck().unwrap().contains("same edit 5 times"));
    }

    /// 2.6.0 audit: edit, check, edit, check. The check says the same
    /// each time because the work is fine.
    #[test]
    fn a_clean_check_between_edits_is_no_loop() {
        let mut guard = Guard::default();
        for n in 0..20 {
            let edit = ToolCall {
                id: "e".into(),
                name: "edit_file".into(),
                arguments: serde_json::json!({"path": "a.rs", "new": n}).to_string(),
            };
            assert_eq!(guard.record_success(&edit, "edited", &[], true), None);
            assert_eq!(
                guard.record_success(&bash("tsc"), "clean", &[], false),
                None
            );
        }
        assert!(guard.stuck().is_none());
    }

    #[test]
    fn another_picture_is_another_answer() {
        let shot = ToolCall {
            id: "s".into(),
            name: "mcp_x_screenshot".into(),
            arguments: "{}".into(),
        };
        let mut guard = Guard::default();
        for n in 0..20 {
            assert_eq!(
                guard.record_success(&shot, "Took it.", &[n.to_string()], false),
                None
            );
        }
        assert!(guard.stuck().is_none());
        for _ in 0..REPEAT_PAUSE_AT {
            guard.record_success(&shot, "Took it.", &["same".into()], false);
        }
        assert!(guard.stuck().is_some());
    }
}
