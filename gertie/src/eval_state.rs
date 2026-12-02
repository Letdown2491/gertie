//! `gertie eval state` (#55): does handing the model the workspace state
//! at turn start save it the round it would spend fetching it? Each task
//! runs twice in a fresh copy of one git fixture, with the block and
//! without, and the row compares correct answers, tool calls and tokens
//! in.
//!
//! The fixture is a repository with a release tag, commits after it,
//! uncommitted work and a pinned toolchain: the facts the block carries.
//! A task passes when the answer names everything it asked for.

use crate::eval::{Outcome, Overrides, config_for, publish, run_fixture, targets};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Task {
    name: &'static str,
    prompt: &'static str,
    /// Words the answer must contain, case ignored.
    expect: &'static [&'static str],
}

const TASKS: [Task; 2] = [
    Task {
        name: "changes",
        prompt: "Before I write release notes: which files have I changed but not \
                 committed yet, and how many commits are there since the last release tag? \
                 Answer briefly; don't change anything.",
        expect: &["parser.rs", "notes.md", "3"],
    },
    Task {
        name: "toolchain",
        prompt: "Which Rust toolchain does this project pin, and what branch am I on? \
                 Answer briefly; don't change anything.",
        expect: &["1.84", "feature/tidy"],
    },
];

/// Lays the fixture: a tag, three commits after it, two dirty files.
fn lay(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join("src"))?;
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text);
    let git = |args: &[&str]| -> std::io::Result<()> {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=eval",
                "-c",
                "user.email=eval@example.invalid",
            ])
            .args(args)
            .output()?;
        if status.status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&status.stderr)
            )))
        }
    };
    git(&["init", "-q", "-b", "main"])?;
    write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.84\"\n")?;
    write(
        "src/parser.rs",
        "pub fn parse(input: &str) -> usize {\n    input.len()\n}\n",
    )?;
    write("src/lib.rs", "pub mod parser;\n")?;
    git(&["add", "-A"])?;
    git(&["commit", "-q", "-m", "first release"])?;
    git(&["tag", "v0.1.0"])?;
    git(&["checkout", "-q", "-b", "feature/tidy"])?;
    for (n, line) in ["// one\n", "// two\n", "// three\n"].iter().enumerate() {
        let mut lib = std::fs::read_to_string(root.join("src/lib.rs"))?;
        lib.push_str(line);
        write("src/lib.rs", &lib)?;
        git(&["commit", "-q", "-am", &format!("tidy step {}", n + 1)])?;
    }
    write(
        "src/parser.rs",
        "pub fn parse(input: &str) -> usize {\n    input.trim().len()\n}\n",
    )?;
    write("notes.md", "draft release notes\n")?;
    Ok(())
}

pub struct Run {
    pub passed: bool,
    pub calls: usize,
    pub tokens: (u64, u64),
    pub error: Option<String>,
}

pub struct Pair {
    pub task: &'static str,
    pub with_state: Run,
    pub without: Run,
}

pub struct Row {
    pub endpoint: String,
    pub model: String,
    pub pairs: Vec<Pair>,
}

fn score(task: &Task, outcome: &Outcome) -> Run {
    let text = outcome.text.to_lowercase();
    Run {
        passed: outcome.error.is_none()
            && task
                .expect
                .iter()
                .all(|word| text.contains(&word.to_lowercase())),
        calls: outcome.calls.len(),
        tokens: outcome.tokens,
        error: outcome.error.clone(),
    }
}

/// Every task, with the block and without, against every named
/// endpoint.
pub fn evaluate(config_path: &Path, endpoints: &[String]) -> Result<Vec<Row>, String> {
    let (raw, targets) = targets(config_path, endpoints)?;
    let mut rows = Vec::new();
    for endpoint in targets {
        let name = endpoint.name;
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let with = |enabled: bool| {
            let at = dir.path().join(if enabled { "on" } else { "off" });
            std::fs::create_dir_all(&at).map_err(|error| error.to_string())?;
            config_for(
                &raw,
                &name,
                &Overrides {
                    workspace_state: Some(enabled),
                    ..Overrides::default()
                },
                &at,
            )
        };
        let on = with(true)?;
        let off = with(false)?;
        let mut pairs = Vec::new();
        for task in &TASKS {
            eprintln!("· {name}: {} with the state", task.name);
            let with_state = score(task, &run_fixture(task.name, lay, task.prompt, &on));
            eprintln!("· {name}: {} without", task.name);
            let without = score(task, &run_fixture(task.name, lay, task.prompt, &off));
            pairs.push(Pair {
                task: task.name,
                with_state,
                without,
            });
        }
        rows.push(Row {
            endpoint: name,
            model: endpoint.model,
            pairs,
        });
    }
    Ok(rows)
}

/// Passes, tool calls and tokens in for one side of a row.
fn totals(row: &Row, state: bool) -> (usize, usize, u64) {
    row.pairs
        .iter()
        .fold((0, 0, 0), |(passed, calls, tokens), pair| {
            let run = if state {
                &pair.with_state
            } else {
                &pair.without
            };
            (
                passed + usize::from(run.passed),
                calls + run.calls,
                tokens + run.tokens.0,
            )
        })
}

pub fn render(rows: &[Row], history: &[String]) -> String {
    let mark = |run: &Run| format!("{} {:>2}", if run.passed { "✓" } else { "✗" }, run.calls);
    let mut out = format!(
        "{:<24} {:>10} {:>12} {:>12} {:>16}\n",
        "endpoint", "task", "with state", "without", "tokens in"
    );
    for row in rows {
        for (index, pair) in row.pairs.iter().enumerate() {
            out.push_str(&format!(
                "{:<24} {:>10} {:>12} {:>12} {:>16}\n",
                if index == 0 {
                    row.endpoint.as_str()
                } else {
                    ""
                },
                pair.task,
                mark(&pair.with_state),
                mark(&pair.without),
                format!("{} / {}", pair.with_state.tokens.0, pair.without.tokens.0),
            ));
            for (side, run) in [("with state", &pair.with_state), ("without", &pair.without)] {
                if let Some(error) = &run.error {
                    out.push_str(&format!("  {} {side}: error: {error}\n", pair.task));
                }
            }
        }
        let (on_passed, on_calls, on_tokens) = totals(row, true);
        let (off_passed, off_calls, off_tokens) = totals(row, false);
        let runs = 1 + history
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| {
                value["endpoint"] == row.endpoint.as_str() && value["model"] == row.model.as_str()
            })
            .count();
        out.push_str(&format!(
            "  this run: passed {on_passed}/{n} with the state, {off_passed}/{n} without; tool \
             calls {on_calls} vs {off_calls}; tokens in {on_tokens} vs {off_tokens} \
             ({runs} recorded runs of this model)\n",
            n = row.pairs.len(),
        ));
    }
    out.push_str(
        "\neach cell: ✓/✗ (the answer named everything asked) and the tool calls the turn made\n",
    );
    out
}

pub fn record(rows: &[Row], date: &str) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let side = |run: &Run| {
                serde_json::json!({
                    "passed": run.passed,
                    "calls": run.calls,
                    "tokens_in": run.tokens.0,
                    "tokens_out": run.tokens.1,
                    "error": run.error,
                })
            };
            let tasks: serde_json::Map<String, serde_json::Value> = row
                .pairs
                .iter()
                .map(|pair| {
                    (
                        pair.task.to_string(),
                        serde_json::json!({
                            "with_state": side(&pair.with_state),
                            "without": side(&pair.without),
                        }),
                    )
                })
                .collect();
            serde_json::json!({
                "suite": "state",
                "date": date,
                "version": crate::cli::VERSION,
                "endpoint": row.endpoint,
                "model": row.model,
                "tokens_in_with_state": totals(row, true).2,
                "tokens_in_without": totals(row, false).2,
                "calls_with_state": totals(row, true).1,
                "calls_without": totals(row, false).1,
                "tasks": tasks,
            })
            .to_string()
        })
        .collect()
}

/// `gertie eval state`.
pub fn run(config_path: Option<PathBuf>, endpoints: Vec<String>) -> i32 {
    let Some(config_path) = config_path.or_else(crate::config::Config::path) else {
        eprintln!("error: no config file (pass --config)");
        return 1;
    };
    match evaluate(&config_path, &endpoints) {
        Ok(rows) => {
            publish("state.jsonl", &rows, render, record);
            0
        }
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture holds exactly the facts the tasks ask about, and the
    /// block reports them.
    #[test]
    fn the_fixture_state_names_what_the_tasks_ask() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        lay(&root).unwrap();
        let body = gertie_tools::workspace_state::gather(&root, None).unwrap();
        for word in [
            "feature/tidy",
            "src/parser.rs",
            "notes.md",
            "commits since v0.1.0 (3)",
            "channel 1.84",
        ] {
            assert!(body.contains(word), "{word} missing from:\n{body}");
        }
    }

    #[test]
    fn an_answer_passes_when_it_names_everything() {
        let dir = tempfile::tempdir().unwrap();
        let mut outcome = Outcome::for_test(dir.path(), Vec::new(), (100, 10));
        outcome.text = "You changed src/parser.rs and notes.md; 3 commits since v0.1.0.".into();
        assert!(score(&TASKS[0], &outcome).passed);
        outcome.text = "You changed src/parser.rs.".into();
        assert!(!score(&TASKS[0], &outcome).passed);
    }
}
