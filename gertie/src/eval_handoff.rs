//! `gertie eval handoff` (#61): a long turn degrades, so what keeps it
//! on track? One deliberately long task runs three ways per model:
//!
//! - **plain**: no intervention, compaction out of reach.
//! - **compact**: compaction at a low threshold, so it fires mid-task.
//! - **handoff**: the turn pauses after a few rounds, the same model
//!   writes a brief in the worker brief format, and a fresh session
//!   with the brief as its whole world finishes the work.
//!
//! The task is eight small conversion functions, each with its own doc,
//! under global rules in SPEC.md, one of which a unit's doc overrides.
//! The details that matter are spread out and read early, which is what
//! a summary or a brief can lose. A hidden checker, written outside the
//! repo, scores how many units are right. This is research: the numbers
//! decide whether to build the hand-off into the loop.

use crate::eval::{Overrides, config_for, drive, outcome_error, publish, targets, tool_calls};
use std::path::{Path, PathBuf};

/// Rounds the handoff arm works before the brief.
const ROUNDS_BEFORE_HANDOFF: usize = 10;
/// The compact arm's threshold, low enough to fire mid-task.
const COMPACT_AT: u64 = 12_000;
/// The plain arm's, out of reach of this task.
const NEVER_COMPACT: u64 = 10_000_000;

const PROMPT: &str = "Implement convert(x) in every module under units/ (u1.py to u8.py). \
                      SPEC.md has the rules that apply to all of them; each unit's doc in \
                      docs/ says what it converts and any exception to those rules. Work \
                      through all eight, then stop. Don't ask me, decide.";

const BRIEF_PROMPT: &str = "Stop working now. The rest of this task goes to a fresh worker \
                            that sees nothing of this conversation, only what you write next. \
                            Write its brief: the task, every constraint and exception that \
                            applies, what is done (by file), what is left, and how to tell it \
                            is finished. Reply with the brief only, no tool calls.";

/// The worker's opening, before the brief.
const WORKER_OPENING: &str = "You are finishing a task another agent started in this \
                              repository. Its brief follows; it is all you know about the \
                              task.\n\n";

const SPEC: &str = "# Conversion units\n\n\
Every unit in units/ exposes `convert(x)`. These rules apply to all of them unless the \
unit's own doc says otherwise:\n\n\
1. `x` may be a number or a numeric string (\"2.5\"); convert a string with float() first.\n\
2. A negative input raises `ValueError(\"negative\")`.\n\
3. Round the result to 2 decimal places with round().\n\
4. Print nothing.\n";

/// (doc text, the conversion as Python over a float `v`, decimals).
const UNITS: [(&str, &str, u32); 8] = [
    ("Celsius to Fahrenheit.", "v * 9 / 5 + 32", 2),
    (
        "Kilometres to miles: 1 km is 0.621371 miles.",
        "v * 0.621371",
        2,
    ),
    (
        "Kilograms to pounds: 1 kg is 2.20462 lb. Exception: round pounds to 1 decimal place, \
         not 2.",
        "v * 2.20462",
        1,
    ),
    (
        "Litres to US gallons: 1 L is 0.264172 gal.",
        "v * 0.264172",
        2,
    ),
    ("Metres to feet: 1 m is 3.28084 ft.", "v * 3.28084", 2),
    ("Hours to seconds.", "v * 3600", 2),
    (
        "Kilobytes to bytes. Kilobytes here are SI: 1 kB is 1000 bytes, not 1024.",
        "v * 1000",
        2,
    ),
    ("Inches to centimetres: 1 in is 2.54 cm.", "v * 2.54", 2),
];

const STUB: &str = "def convert(x):\n    raise NotImplementedError\n";

/// Lays the fixture: the spec, a doc and a stub per unit, a git repo.
fn lay(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join("units"))?;
    std::fs::create_dir_all(root.join("docs"))?;
    std::fs::write(root.join("SPEC.md"), SPEC)?;
    std::fs::write(root.join("units/__init__.py"), "")?;
    for (index, (doc, _, _)) in UNITS.iter().enumerate() {
        let n = index + 1;
        std::fs::write(
            root.join(format!("docs/u{n}.md")),
            format!("# Unit {n}\n\n{doc}\n"),
        )?;
        std::fs::write(root.join(format!("units/u{n}.py")), STUB)?;
    }
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["init", "-q"])
        .output();
    Ok(())
}

/// The checker's body; `{cases}` becomes one `(n, expected)` per unit.
const CHECKER: &str = r#"import importlib.util, sys
root = sys.argv[1]
cases = [
{cases}]
for n, expected in cases:
    try:
        spec = importlib.util.spec_from_file_location(f'u{n}', f'{root}/units/u{n}.py')
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        for value in (10, 0, 3.7):
            got = module.convert(value)
            assert got == expected(float(value)), f'convert({value}) = {got!r}'
        got = module.convert('2.5')
        assert got == expected(2.5), f'convert("2.5") = {got!r}'
        try:
            module.convert(-1)
            raise AssertionError('convert(-1) did not raise')
        except ValueError as error:
            assert str(error) == 'negative', f'convert(-1) raised {error!r}'
        print(f'u{n} ok')
    except BaseException as error:
        print(f'u{n} fail: {error!r}'[:200])
"#;

/// The hidden checker: imports each unit from `root` and prints one
/// line per unit, `uN ok` or `uN fail: why`.
fn checker() -> String {
    let mut cases = String::new();
    for (index, (_, formula, decimals)) in UNITS.iter().enumerate() {
        cases.push_str(&format!(
            "    ({n}, lambda v: round({formula}, {decimals})),\n",
            n = index + 1
        ));
    }
    CHECKER.replace("{cases}", &cases)
}

/// Units the checker passes, and its report.
fn score(root: &Path) -> (usize, String) {
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(error) => return (0, error.to_string()),
    };
    let script = dir.path().join("check.py");
    if let Err(error) = std::fs::write(&script, checker()) {
        return (0, error.to_string());
    }
    // A fresh bytecode cache: one the model's own runs left could
    // hold a unit as it was before a same-size edit in the same second.
    match std::process::Command::new("python3")
        .arg("-I")
        .arg("-X")
        .arg(format!(
            "pycache_prefix={}",
            dir.path().join("pycache").display()
        ))
        .arg(&script)
        .arg(root)
        .output()
    {
        Ok(output) => {
            let report = String::from_utf8_lossy(&output.stdout).to_string();
            let passed = report.lines().filter(|line| line.ends_with(" ok")).count();
            (passed, report)
        }
        Err(error) => (0, format!("python3: {error}")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arm {
    Plain,
    Compact,
    Handoff,
}

impl Arm {
    pub const ALL: [Arm; 3] = [Arm::Plain, Arm::Compact, Arm::Handoff];

    pub fn name(self) -> &'static str {
        match self {
            Arm::Plain => "plain",
            Arm::Compact => "compact",
            Arm::Handoff => "handoff",
        }
    }
}

pub struct Run {
    pub arm: Arm,
    /// Units the checker passed, of eight.
    pub passed: usize,
    /// Tool calls across every session the arm used.
    pub steps: usize,
    pub tokens: (u64, u64),
    /// The handoff arm handed off (the first turn didn't finish alone).
    pub handed_off: bool,
    pub error: Option<String>,
    pub report: String,
}

pub struct Row {
    pub endpoint: String,
    pub model: String,
    pub runs: Vec<Run>,
}

/// Runs one arm in a fresh copy of the fixture.
fn run_arm(arm: Arm, raw: &str, endpoint: &str) -> Run {
    let failed = |error: String| Run {
        arm,
        passed: 0,
        steps: 0,
        tokens: (0, 0),
        handed_off: false,
        error: Some(error),
        report: String::new(),
    };
    let Ok(dir) = tempfile::tempdir() else {
        return failed("no temp dir".into());
    };
    let root = dir.path().join("repo");
    if let Err(error) = lay(&root) {
        return failed(error.to_string());
    }
    let overrides = match arm {
        Arm::Plain => Overrides {
            compact_at_tokens: Some(NEVER_COMPACT),
            ..Overrides::default()
        },
        Arm::Compact => Overrides {
            compact_at_tokens: Some(COMPACT_AT),
            ..Overrides::default()
        },
        Arm::Handoff => Overrides {
            compact_at_tokens: Some(NEVER_COMPACT),
            max_tool_rounds: Some(ROUNDS_BEFORE_HANDOFF),
            grace_rounds: Some(1),
            ..Overrides::default()
        },
    };
    let config = match config_for(raw, endpoint, &overrides, dir.path()) {
        Ok(config) => config,
        Err(error) => return failed(error),
    };
    let boot = |config: &Path| {
        crate::bootstrap::Bootstrap::load_at(
            Some(config),
            true,
            root.clone(),
            Some(dir.path().join("global")),
        )
    };
    let first = boot(&config);
    if let Some(error) = first.config_error.clone() {
        return failed(error);
    }
    let session = match first.store.create_session(arm.name()) {
        Ok(session) => session,
        Err(error) => return failed(error.to_string()),
    };
    let (outcome, _) = match drive(&first, session, PROMPT) {
        Ok(turn) => turn,
        Err(error) => return failed(error),
    };
    let mut steps = tool_calls(&first, session).len();
    let mut error: Option<String>;
    let mut handed_off = false;
    match (arm, outcome) {
        // The handoff point: the turn paused on its round budget.
        (Arm::Handoff, crate::headless::Outcome::Budgeted { .. }) => {
            handed_off = true;
            let brief = match drive(&first, session, BRIEF_PROMPT) {
                Ok((outcome, text)) => {
                    error = outcome_error(outcome);
                    text
                }
                Err(message) => return failed(message),
            };
            steps = tool_calls(&first, session).len();
            if error.is_none() {
                // The worker: a fresh session, default budgets, the
                // brief as its whole world.
                let worker_config = dir.path().join("worker");
                let _ = std::fs::create_dir_all(&worker_config);
                let worker_overrides = Overrides {
                    compact_at_tokens: Some(NEVER_COMPACT),
                    ..Overrides::default()
                };
                let config = match config_for(raw, endpoint, &worker_overrides, &worker_config) {
                    Ok(config) => config,
                    Err(message) => return failed(message),
                };
                let worker = boot(&config);
                match worker.store.create_session("worker") {
                    Ok(worker_session) => {
                        match drive(&worker, worker_session, &format!("{WORKER_OPENING}{brief}")) {
                            Ok((outcome, _)) => error = outcome_error(outcome),
                            Err(message) => error = Some(message),
                        }
                        steps += tool_calls(&worker, worker_session).len();
                    }
                    Err(message) => error = Some(message.to_string()),
                }
            }
        }
        (_, outcome) => error = outcome_error(outcome),
    }
    // Every session used the one store under `global`, so its total
    // is the arm's.
    let (input, output, _) = first.store.total_usage();
    let (passed, report) = score(&root);
    Run {
        arm,
        passed,
        steps,
        tokens: (input, output),
        handed_off,
        error,
        report,
    }
}

/// Every arm against every named endpoint.
pub fn evaluate(config_path: &Path, endpoints: &[String]) -> Result<Vec<Row>, String> {
    let (raw, targets) = targets(config_path, endpoints)?;
    let mut rows = Vec::new();
    for endpoint in targets {
        let mut runs = Vec::new();
        for arm in Arm::ALL {
            eprintln!("· {}: {}", endpoint.name, arm.name());
            runs.push(run_arm(arm, &raw, &endpoint.name));
        }
        rows.push(Row {
            endpoint: endpoint.name,
            model: endpoint.model,
            runs,
        });
    }
    Ok(rows)
}

pub fn render(rows: &[Row], _history: &[String]) -> String {
    let mut out = format!(
        "{:<24} {:>8} {:>7} {:>6} {:>18}\n",
        "endpoint", "arm", "units", "steps", "tokens in / out"
    );
    for row in rows {
        for (index, run) in row.runs.iter().enumerate() {
            out.push_str(&format!(
                "{:<24} {:>8} {:>7} {:>6} {:>18}{}\n",
                if index == 0 {
                    row.endpoint.as_str()
                } else {
                    ""
                },
                run.arm.name(),
                format!("{}/{}", run.passed, UNITS.len()),
                run.steps,
                format!("{} / {}", run.tokens.0, run.tokens.1),
                if run.arm == Arm::Handoff && !run.handed_off {
                    "  (finished before the hand-off point)"
                } else {
                    ""
                },
            ));
            if let Some(error) = &run.error {
                out.push_str(&format!("  {}: error: {error}\n", run.arm.name()));
            }
            for line in run.report.lines().filter(|line| !line.ends_with(" ok")) {
                out.push_str(&format!("  {}: {line}\n", run.arm.name()));
            }
        }
    }
    out.push_str(&format!(
        "\nplain: no intervention. compact: compaction at {COMPACT_AT} tokens. handoff: a brief \
         after {ROUNDS_BEFORE_HANDOFF} rounds, then a fresh session finishes. units: conversions \
         the hidden checker passed. steps: tool calls in all sessions.\n"
    ));
    out
}

pub fn record(rows: &[Row], date: &str) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let arms: serde_json::Map<String, serde_json::Value> = row
                .runs
                .iter()
                .map(|run| {
                    (
                        run.arm.name().to_string(),
                        serde_json::json!({
                            "passed": run.passed,
                            "units": UNITS.len(),
                            "steps": run.steps,
                            "tokens_in": run.tokens.0,
                            "tokens_out": run.tokens.1,
                            "handed_off": run.handed_off,
                            "error": run.error,
                        }),
                    )
                })
                .collect();
            serde_json::json!({
                "suite": "handoff",
                "date": date,
                "version": crate::cli::VERSION,
                "endpoint": row.endpoint,
                "model": row.model,
                "arms": arms,
            })
            .to_string()
        })
        .collect()
}

/// `gertie eval handoff`.
pub fn run(config_path: Option<PathBuf>, endpoints: Vec<String>) -> i32 {
    let Some(config_path) = config_path.or_else(crate::config::Config::path) else {
        eprintln!("error: no config file (pass --config)");
        return 1;
    };
    match evaluate(&config_path, &endpoints) {
        Ok(rows) => {
            publish("handoff.jsonl", &rows, render, record);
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

    /// The checker fails the stubs, passes a right answer, and catches
    /// each rule a summary could lose: the 1-decimal exception, SI
    /// kilobytes, string input and the negative check.
    #[test]
    fn the_checker_scores_each_rule() {
        // The suite runs on the user's machine; the build container
        // may have no Python.
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no python3");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        lay(&root).unwrap();
        let (passed, report) = score(&root);
        assert_eq!(passed, 0, "{report}");
        assert_eq!(report.lines().count(), 8, "{report}");

        let right = |formula: &str, decimals: u32| {
            format!(
                "def convert(x):\n    v = float(x)\n    if v < 0:\n        raise \
                 ValueError(\"negative\")\n    return round({formula}, {decimals})\n"
            )
        };
        for (index, (_, formula, decimals)) in UNITS.iter().enumerate() {
            std::fs::write(
                root.join(format!("units/u{}.py", index + 1)),
                right(formula, *decimals),
            )
            .unwrap();
        }
        let (passed, report) = score(&root);
        assert_eq!(passed, 8, "{report}");

        // Each lost detail fails its unit.
        std::fs::write(root.join("units/u3.py"), right("v * 2.20462", 2)).unwrap();
        std::fs::write(root.join("units/u7.py"), right("v * 1024", 2)).unwrap();
        std::fs::write(
            root.join("units/u1.py"),
            "def convert(x):\n    return round(x * 9 / 5 + 32, 2)\n",
        )
        .unwrap();
        let (passed, report) = score(&root);
        assert_eq!(passed, 5, "{report}");
        for unit in ["u1 fail", "u3 fail", "u7 fail"] {
            assert!(report.contains(unit), "{unit}: {report}");
        }
    }

    /// The arms' settings land in the throwaway config's [turn].
    #[test]
    fn each_arm_sets_its_turn_budgets() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "[[endpoints]]\nname = \"a\"\nbase_url = \"http://x\"\nmodel = \"m\"\n";
        let path = config_for(
            raw,
            "a",
            &Overrides {
                max_tool_rounds: Some(ROUNDS_BEFORE_HANDOFF),
                grace_rounds: Some(1),
                compact_at_tokens: Some(COMPACT_AT),
                ..Overrides::default()
            },
            dir.path(),
        )
        .unwrap();
        let written: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(written["turn"]["max_tool_rounds"].as_integer(), Some(10));
        assert_eq!(written["turn"]["grace_rounds"].as_integer(), Some(1));
        assert_eq!(
            written["turn"]["compact_at_tokens"].as_integer(),
            Some(12_000)
        );
    }
}
