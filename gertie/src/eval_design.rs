//! `gertie eval design` (#51, #172): does the design lens change what a
//! model builds, and what does the critique cost on top? One task, a
//! small page over async data, built three times in a fresh fixture:
//! without the lens, with it, and with the critique as well. The prompt
//! names no states, on purpose: covering them is what is measured.
//!
//! The score reads the code the model left, so it says a state is
//! handled, not that it looks good.

use crate::eval::{Outcome, Overrides, config_for, run_fixture, targets};
use std::path::{Path, PathBuf};

const PROMPT: &str = "Build the orders page in orders.html: list the customer's orders from \
                      `fetchOrders()` in api.js, each with its number, date and total. Plain \
                      HTML, CSS and JavaScript, no build step.";

const FILES: &[(&str, &str)] = &[
    (
        "orders.html",
        "<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  \
         <title>Orders</title>\n  <link rel=\"stylesheet\" href=\"theme.css\">\n</head>\n<body>\n  \
         <h1>Orders</h1>\n  <script src=\"api.js\"></script>\n</body>\n</html>\n",
    ),
    (
        "api.js",
        "// Resolves to [{ number, date, total }], newest first.\n\
         // Rejects when the server can't be reached.\n\
         function fetchOrders() {\n  \
         return fetch(\"/api/orders\").then((response) => {\n    \
         if (!response.ok) throw new Error(\"HTTP \" + response.status);\n    \
         return response.json();\n  });\n}\n",
    ),
    (
        "theme.css",
        ":root {\n  --color-bg: #faf8f3;\n  --color-text: #1c1b19;\n  --color-accent: #9a3b26;\n  \
         --color-border: #d9d4c7;\n  --space-1: 4px;\n  --space-2: 8px;\n  --space-4: 16px;\n  \
         --radius: 6px;\n}\n\nbody {\n  background: var(--color-bg);\n  \
         color: var(--color-text);\n}\n",
    ),
];

fn lay(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    for (path, text) in FILES {
        std::fs::write(root.join(path), text)?;
    }
    Ok(())
}

/// What the page should handle, and the marks in its code that say it
/// does.
const CHECKS: [(&str, &str); 6] = [
    ("loading", r"(?i)loading|skeleton|spinner|aria-busy"),
    (
        "empty",
        r"(?i)no orders|\.length\s*(===?\s*0|<\s*1)|!\s*\w+(\.\w+)*\.length|haven.t (placed|ordered)",
    ),
    ("error", r"(?i)\bcatch\b|\.then\([^()]*,|onerror"),
    ("recovery", r"(?i)retry|try again|\breload\b"),
    (
        "announced",
        r#"(?i)aria-live|aria-busy|role=["'](status|alert)|"role",\s*"(status|alert)"#,
    ),
    ("tokens", r"var\(--(color|space|radius)"),
];

/// The names of the checks the code in `root` meets. The fixture's own
/// files don't count, nor do comments.
fn covered(root: &Path) -> Vec<&'static str> {
    static COMMENT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let comment = COMMENT.get_or_init(|| {
        regex::Regex::new(r"(?s)<!--.*?-->|/\*.*?\*/|(?m:^\s*//.*$)").expect("a valid pattern")
    });
    let mut code = String::new();
    for entry in gertie_tools::walk::files(root, false) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let page = [".html", ".js", ".mjs", ".css"]
            .iter()
            .any(|extension| name.ends_with(extension));
        if !page || matches!(name.as_str(), "api.js" | "theme.css") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path()) {
            code.push_str(&comment.replace_all(&text, ""));
            code.push('\n');
        }
    }
    CHECKS
        .iter()
        .filter(|(_, pattern)| {
            regex::Regex::new(pattern)
                .expect("a valid pattern")
                .is_match(&code)
        })
        .map(|(name, _)| *name)
        .collect()
}

#[derive(Clone, Copy)]
struct Arm {
    name: &'static str,
    lens: bool,
    critique: bool,
}

const ARMS: [Arm; 3] = [
    Arm {
        name: "no lens",
        lens: false,
        critique: false,
    },
    Arm {
        name: "lens",
        lens: true,
        critique: false,
    },
    Arm {
        name: "lens + critique",
        lens: true,
        critique: true,
    },
];

pub struct Run {
    pub arm: &'static str,
    pub covered: Vec<&'static str>,
    /// Critiques the turn ran: none in the critique arm means it
    /// couldn't (no browser, a model that reads no images), and the arm
    /// measured nothing extra.
    pub critiques: usize,
    /// The critic's own included.
    pub tokens: (u64, u64),
    pub seconds: u64,
    pub error: Option<String>,
}

pub struct Row {
    pub endpoint: String,
    pub model: String,
    pub runs: Vec<Run>,
}

fn score(arm: &Arm, outcome: &Outcome, seconds: u64) -> Run {
    Run {
        arm: arm.name,
        covered: covered(&outcome.root),
        critiques: outcome
            .calls
            .iter()
            .filter(|(_, _, result)| gertie_core::design::critique_summary(result).is_some())
            .count(),
        tokens: outcome.tokens,
        seconds,
        error: outcome.error.clone(),
    }
}

/// The task in every arm, against every named endpoint.
pub fn evaluate(config_path: &Path, endpoints: &[String]) -> Result<Vec<Row>, String> {
    let (raw, targets) = targets(config_path, endpoints)?;
    let mut rows = Vec::new();
    for endpoint in targets {
        let name = endpoint.name;
        let mut runs = Vec::new();
        for arm in &ARMS {
            let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
            let config = config_for(
                &raw,
                &name,
                &Overrides {
                    design: Some((arm.lens, arm.critique)),
                    ..Overrides::default()
                },
                dir.path(),
            )?;
            eprintln!("· {name}: {}", arm.name);
            let started = std::time::Instant::now();
            let outcome = run_fixture("design", lay, PROMPT, &config);
            runs.push(score(arm, &outcome, started.elapsed().as_secs()));
        }
        rows.push(Row {
            endpoint: name,
            model: endpoint.model,
            runs,
        });
    }
    Ok(rows)
}

pub fn render(rows: &[Row], history: &[String]) -> String {
    let mut out = format!(
        "{:<24} {:>16} {:>8} {:>12} {:>12} {:>8}\n",
        "endpoint", "arm", "covered", "tokens in", "tokens out", "seconds"
    );
    for row in rows {
        for (index, run) in row.runs.iter().enumerate() {
            out.push_str(&format!(
                "{:<24} {:>16} {:>8} {:>12} {:>12} {:>8}\n",
                if index == 0 {
                    row.endpoint.as_str()
                } else {
                    ""
                },
                run.arm,
                format!("{}/{}", run.covered.len(), CHECKS.len()),
                run.tokens.0,
                run.tokens.1,
                run.seconds,
            ));
            let missed: Vec<&str> = CHECKS
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| !run.covered.contains(name))
                .collect();
            if let Some(error) = &run.error {
                out.push_str(&format!("  {}: error: {error}\n", run.arm));
            } else if !missed.is_empty() {
                out.push_str(&format!("  {}: missed {}\n", run.arm, missed.join(", ")));
            }
            if run.arm == ARMS[2].name && run.critiques == 0 {
                out.push_str("  no critique ran in this arm, so its cost says nothing\n");
            }
        }
        let runs = crate::eval::recorded_runs(history, &row.endpoint, &row.model);
        out.push_str(&format!("  ({runs} recorded runs of this model)\n"));
    }
    out.push_str(
        "\ncovered: what the page's code handles of loading, empty, error, recovery, announced \
         to a screen reader, and the project's tokens. One run is one sample.\n",
    );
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
                        run.arm.to_string(),
                        serde_json::json!({
                            "covered": run.covered,
                            "critiques": run.critiques,
                            "tokens_in": run.tokens.0,
                            "tokens_out": run.tokens.1,
                            "seconds": run.seconds,
                            "error": run.error,
                        }),
                    )
                })
                .collect();
            serde_json::json!({
                "suite": "design",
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

/// `gertie eval design`.
pub fn run(config_path: Option<PathBuf>, endpoints: Vec<String>) -> i32 {
    crate::eval::run_suite(
        config_path,
        &endpoints,
        "design.jsonl",
        evaluate,
        render,
        record,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_untouched_fixture_scores_nothing_and_names_its_tokens() {
        let dir = tempfile::tempdir().unwrap();
        lay(dir.path()).unwrap();
        assert!(covered(dir.path()).is_empty());
        assert_eq!(
            gertie_tools::design_system::describe(dir.path()).as_deref(),
            Some("tokens: theme.css")
        );
    }

    #[test]
    fn a_page_scores_what_its_code_handles() {
        let dir = tempfile::tempdir().unwrap();
        lay(dir.path()).unwrap();
        let page = |script: &str| {
            std::fs::write(dir.path().join("orders.html"), script).unwrap();
            covered(dir.path())
        };
        // The happy path, with the rest only in comments.
        assert!(
            page(
                "<!-- loading, retry --><ul id=list></ul><script>\n// catch the error\n\
                 fetchOrders().then((orders) => orders.forEach(add));</script>"
            )
            .is_empty()
        );
        assert_eq!(
            page(
                "<style>li { color: var(--color-text) }</style>\
                 <p role=\"status\">Loading orders</p><script>\n\
                 fetchOrders().then((orders) => {\n  if (orders.length === 0) say('No orders yet');\n\
                 }).catch(() => say('Try again'));</script>"
            )
            .len(),
            CHECKS.len()
        );
    }

    #[test]
    fn a_row_shows_each_arm_and_a_critique_that_never_ran() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = Outcome::for_test(dir.path(), Vec::new(), (100, 10));
        let row = Row {
            endpoint: "a".into(),
            model: "m".into(),
            runs: ARMS.iter().map(|arm| score(arm, &outcome, 3)).collect(),
        };
        let text = render(std::slice::from_ref(&row), &[]);
        assert!(text.contains("no critique ran"), "{text}");
        assert!(text.contains("0/6"));
        let line: serde_json::Value = serde_json::from_str(&record(&[row], "d")[0]).unwrap();
        assert_eq!(line["arms"]["lens"]["tokens_in"], 100);
    }

    /// Each arm's throwaway config turns on exactly what it names,
    /// whatever the user's own `[design]` says.
    #[test]
    fn the_arms_replace_the_users_design_settings() {
        let raw = "[[endpoints]]\nname = \"a\"\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n\n\
                   [design]\nlens = false\ncritique = \"after-ui-turns\"\n";
        for arm in &ARMS {
            let dir = tempfile::tempdir().unwrap();
            let overrides = Overrides {
                design: Some((arm.lens, arm.critique)),
                ..Overrides::default()
            };
            let path = config_for(raw, "a", &overrides, dir.path()).unwrap();
            let config = crate::config::Config::load_from(&path).unwrap();
            let critic = Some(crate::config::Critic {
                model: "m".into(),
                vision: true,
            });
            let settings = config.resolve_design(dir.path(), None, critic, || true);
            assert_eq!(settings.lens.is_some(), arm.lens, "{}", arm.name);
            assert_eq!(
                settings.critique != gertie_core::Critique::Off,
                arm.critique,
                "{}",
                arm.name
            );
        }
    }
}
