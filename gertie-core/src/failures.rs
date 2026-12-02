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

/// Counts failures in one turn.
#[derive(Default)]
pub struct Guard {
    counts: HashMap<(String, String, String), usize>,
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
            self.stuck = Some(describe(call));
        }
        (*count == NOTE_AT).then(|| {
            format!(
                "\n\n[gertie: this has failed {NOTE_AT} times the same way. Change approach, \
                 or ask the user.]"
            )
        })
    }

    /// The call the turn is stuck on, once one failed `PAUSE_AT` times.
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
        assert_eq!(guard.stuck(), Some("bash cargo test"));
        // A different error is a different failure.
        let mut other = Guard::default();
        for line in ["exit 1:\nA", "exit 1:\nB", "exit 1:\nC"] {
            assert_eq!(other.record(&call, line), None);
        }
    }
}
