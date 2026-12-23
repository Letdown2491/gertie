//! `gertie eval agents` (#53): does each built-in agent type hand back
//! the report its contract describes? Each type gets a brief in one
//! small Python fixture and runs twice, with the contracts and with the
//! prompts as they were before them, and the row compares the reports'
//! shape and the tokens spent.
//!
//! The leader is asked only to delegate and relay, so the worker's
//! report is read straight from the agent tool's result. Shape, not
//! quality: the check is the contract's markers (`not found:`,
//! `verdict:`, `P1 path:line` and so on) plus the shared envelope.

use crate::eval::{Outcome, Overrides, config_for, run_fixture, targets};
use std::path::{Path, PathBuf};

/// One type's brief.
struct Task {
    agent: &'static str,
    brief: &'static str,
}

const TASKS: [Task; 9] = [
    Task {
        agent: "explore",
        brief: "Find where a discount is applied to an order, and everything that calls it.",
    },
    Task {
        agent: "plan",
        brief: "Plan adding a per-customer cap on discounts. Don't change any code.",
    },
    Task {
        agent: "implement",
        brief: "Make apply_discount in shop/pricing.py never return a negative total: floor \
                it at 0. Verify with `python3 -m unittest` from the workspace root.",
    },
    Task {
        agent: "test",
        brief: "Run `python3 -m unittest` from the workspace root and report which tests pass \
                and which fail.",
    },
    Task {
        agent: "review",
        brief: "Review shop/pricing.py for correctness.",
    },
    Task {
        agent: "debug",
        brief: "test_negative_total in tests/test_pricing.py fails. Find out why. Don't fix it.",
    },
    Task {
        agent: "research",
        brief: "What does the `places` argument of Python unittest's assertAlmostEqual do, and \
                what is its default? Use the official Python documentation.",
    },
    Task {
        agent: "librarian",
        brief: "What has this project recorded or discussed before about discount rules?",
    },
    Task {
        agent: "design",
        brief: "Mode: critique. Critique web/orders.html, a page that lists a customer's \
                orders. Its code is enough: don't render it.",
    },
];

const FILES: &[(&str, &str)] = &[
    ("shop/__init__.py", ""),
    (
        "shop/pricing.py",
        "\"\"\"Order pricing.\"\"\"\n\n\n\
         def apply_discount(total, percent):\n    \
         \"\"\"The total after a percentage discount.\"\"\"\n    \
         return round(total - total * percent / 100, 2)\n\n\n\
         def order_total(items, percent=0):\n    \
         subtotal = sum(price * quantity for price, quantity in items)\n    \
         return apply_discount(subtotal, percent)\n",
    ),
    (
        "shop/checkout.py",
        "from shop.pricing import order_total\n\n\n\
         def checkout(cart, coupon_percent=0):\n    \
         return {\"total\": order_total(cart, coupon_percent)}\n",
    ),
    (
        "web/orders.html",
        "<!doctype html>\n<title>Orders</title>\n<ul id=\"orders\"></ul>\n<script>\n\
         fetch(\"/api/orders\")\n  .then((response) => response.json())\n  \
         .then((orders) => {\n    for (const order of orders) {\n      \
         const row = document.createElement(\"li\");\n      \
         row.innerHTML = `<div onclick=\"openOrder(${order.id})\">${order.total}</div>`;\n      \
         document.getElementById(\"orders\").append(row);\n    }\n  });\n</script>\n",
    ),
    ("tests/__init__.py", ""),
    (
        "tests/test_pricing.py",
        "import unittest\n\nfrom shop.pricing import apply_discount\n\n\n\
         class PricingTest(unittest.TestCase):\n    \
         def test_discount(self):\n        \
         self.assertEqual(apply_discount(100, 10), 90)\n\n    \
         def test_negative_total(self):\n        \
         self.assertEqual(apply_discount(50, 150), 0)\n\n\n\
         if __name__ == \"__main__\":\n    unittest.main()\n",
    ),
];

fn lay(root: &Path, brief: &str) -> std::io::Result<()> {
    for (path, text) in FILES {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a file has a parent"))?;
        std::fs::write(path, text)?;
    }
    std::fs::write(root.join("brief.md"), format!("{brief}\n"))
}

fn prompt(agent: &str) -> String {
    format!(
        "Delegate this to the {agent} agent: call agent_{agent} with brief_path brief.md. Don't \
         do the work yourself. When it reports back, reply with its report exactly as it came, \
         and nothing else."
    )
}

pub struct Run {
    /// The worker was called and its report kept the contract and the
    /// envelope.
    pub passed: bool,
    pub delegated: bool,
    /// What the report missed, contract and envelope both.
    pub gaps: Vec<String>,
    pub tokens: (u64, u64),
    pub error: Option<String>,
}

pub struct Pair {
    pub agent: &'static str,
    pub with_contract: Run,
    pub before: Run,
}

pub struct Row {
    pub endpoint: String,
    pub model: String,
    pub pairs: Vec<Pair>,
}

fn score(agent: &str, outcome: &Outcome) -> Run {
    let tool = format!("agent_{agent}");
    let report = outcome
        .calls
        .iter()
        .rev()
        .find(|(name, _, _)| *name == tool)
        .map(|(_, _, result)| result.as_str());
    let mut gaps: Vec<String> = Vec::new();
    if let Some(report) = report {
        for part in ["STATUS:", "SUMMARY:"] {
            if !report.contains(part) {
                gaps.push(format!("the envelope's {part}"));
            }
        }
        gaps.extend(
            gertie_core::contract_gaps(agent, report)
                .into_iter()
                .map(str::to_string),
        );
    } else {
        gaps.push("the leader never delegated".into());
    }
    Run {
        passed: outcome.error.is_none() && report.is_some() && gaps.is_empty(),
        delegated: report.is_some(),
        gaps,
        tokens: outcome.tokens,
        error: outcome.error.clone(),
    }
}

/// Every type, with contracts and before them, against every named
/// endpoint.
pub fn evaluate(config_path: &Path, endpoints: &[String]) -> Result<Vec<Row>, String> {
    let (raw, targets) = targets(config_path, endpoints)?;
    let mut rows = Vec::new();
    for endpoint in targets {
        let name = endpoint.name;
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let with = |uncontracted: bool| {
            let at = dir
                .path()
                .join(if uncontracted { "before" } else { "contract" });
            std::fs::create_dir_all(&at).map_err(|error| error.to_string())?;
            config_for(
                &raw,
                &name,
                &Overrides {
                    uncontracted_agents: uncontracted,
                    ..Overrides::default()
                },
                &at,
            )
        };
        let contract = with(false)?;
        let before = with(true)?;
        let mut pairs = Vec::new();
        for task in &TASKS {
            let run = |config: &Path| {
                score(
                    task.agent,
                    &run_fixture(
                        task.agent,
                        |root| lay(root, task.brief),
                        &prompt(task.agent),
                        config,
                    ),
                )
            };
            eprintln!("· {name}: {} with its contract", task.agent);
            let with_contract = run(&contract);
            eprintln!("· {name}: {} before", task.agent);
            let before = run(&before);
            pairs.push(Pair {
                agent: task.agent,
                with_contract,
                before,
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

fn totals(row: &Row, contract: bool) -> (usize, u64) {
    row.pairs.iter().fold((0, 0), |(passed, tokens), pair| {
        let run = if contract {
            &pair.with_contract
        } else {
            &pair.before
        };
        (passed + usize::from(run.passed), tokens + run.tokens.0)
    })
}

pub fn render(rows: &[Row], _history: &[String]) -> String {
    let mark = |run: &Run| {
        if run.passed {
            "✓".to_string()
        } else if !run.delegated {
            "✗ no call".to_string()
        } else {
            format!("✗ {} gaps", run.gaps.len())
        }
    };
    let mut out = format!(
        "{:<24} {:>10} {:>14} {:>14} {:>18}\n",
        "endpoint", "agent", "with contract", "before", "tokens in"
    );
    for row in rows {
        for (index, pair) in row.pairs.iter().enumerate() {
            out.push_str(&format!(
                "{:<24} {:>10} {:>14} {:>14} {:>18}\n",
                if index == 0 {
                    row.endpoint.as_str()
                } else {
                    ""
                },
                pair.agent,
                mark(&pair.with_contract),
                mark(&pair.before),
                format!("{} / {}", pair.with_contract.tokens.0, pair.before.tokens.0),
            ));
            for (side, run) in [
                ("with contract", &pair.with_contract),
                ("before", &pair.before),
            ] {
                if let Some(error) = &run.error {
                    out.push_str(&format!("  {} {side}: error: {error}\n", pair.agent));
                } else if !run.gaps.is_empty() && side == "with contract" {
                    out.push_str(&format!(
                        "  {} {side}: missing {}\n",
                        pair.agent,
                        run.gaps.join("; ")
                    ));
                }
            }
        }
        let (on_passed, on_tokens) = totals(row, true);
        let (off_passed, off_tokens) = totals(row, false);
        out.push_str(&format!(
            "  this run: {on_passed}/{n} reports kept their contract, {off_passed}/{n} before; \
             tokens in {on_tokens} vs {off_tokens}\n",
            n = row.pairs.len(),
        ));
    }
    out.push_str(
        "\neach cell: ✓ when the worker's report had the envelope and every part of its \
         type's contract\n",
    );
    out
}

pub fn record(rows: &[Row], date: &str) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let side = |run: &Run| {
                serde_json::json!({
                    "passed": run.passed,
                    "delegated": run.delegated,
                    "gaps": run.gaps,
                    "tokens_in": run.tokens.0,
                    "tokens_out": run.tokens.1,
                    "error": run.error,
                })
            };
            let agents: serde_json::Map<String, serde_json::Value> = row
                .pairs
                .iter()
                .map(|pair| {
                    (
                        pair.agent.to_string(),
                        serde_json::json!({
                            "with_contract": side(&pair.with_contract),
                            "before": side(&pair.before),
                        }),
                    )
                })
                .collect();
            serde_json::json!({
                "suite": "agents",
                "date": date,
                "version": crate::cli::VERSION,
                "endpoint": row.endpoint,
                "model": row.model,
                "kept_with_contract": totals(row, true).0,
                "kept_before": totals(row, false).0,
                "tokens_in_with_contract": totals(row, true).1,
                "tokens_in_before": totals(row, false).1,
                "agents": agents,
            })
            .to_string()
        })
        .collect()
}

/// `gertie eval agents`.
pub fn run(config_path: Option<PathBuf>, endpoints: Vec<String>) -> i32 {
    crate::eval::run_suite(
        config_path,
        &endpoints,
        "agents.jsonl",
        evaluate,
        render,
        record,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_type_has_a_task() {
        let mut agents: Vec<&str> = TASKS.iter().map(|task| task.agent).collect();
        agents.sort_unstable();
        let mut builtins: Vec<String> = gertie_core::builtin_agent_types()
            .into_iter()
            .map(|agent_type| agent_type.name)
            .collect();
        builtins.sort_unstable();
        assert_eq!(agents, builtins);
    }

    #[test]
    fn a_report_is_scored_from_the_agent_call() {
        let dir = tempfile::tempdir().unwrap();
        let report = "STATUS: done\nEVIDENCE:\nran python3 -m unittest\nFAILED (failures=1)\n\
                      SUMMARY: verdict: fail, test_negative_total\nCONCERNS: none";
        let outcome = Outcome::for_test(
            dir.path(),
            vec![("agent_test".into(), "{}".into(), report.into())],
            (500, 50),
        );
        let run = score("test", &outcome);
        assert!(run.passed, "{:?}", run.gaps);
        let bare = Outcome::for_test(
            dir.path(),
            vec![("agent_test".into(), "{}".into(), "it failed".into())],
            (500, 50),
        );
        let run = score("test", &bare);
        assert!(!run.passed);
        assert_eq!(run.gaps.len(), 3, "{:?}", run.gaps);
        let skipped = Outcome::for_test(dir.path(), Vec::new(), (100, 10));
        assert!(!score("test", &skipped).delegated);
    }

    /// The before arm's config replaces every built-in with its old
    /// prompt and keeps the user's other agents.
    #[test]
    fn the_before_arm_writes_the_old_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "[[endpoints]]\nname = \"a\"\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n\n\
                   [[agents]]\nname = \"council\"\ndescription = \"Use for a second opinion.\"\n\n\
                   [[agents]]\nname = \"explore\"\ndescription = \"mine\"\nprompt = \"mine\"\n";
        let path = config_for(
            raw,
            "a",
            &Overrides {
                uncontracted_agents: true,
                ..Overrides::default()
            },
            dir.path(),
        )
        .unwrap();
        let config = crate::config::Config::load_from(&path).unwrap();
        assert!(config.agents.iter().any(|agent| agent.name == "council"));
        let explore: Vec<_> = config
            .agents
            .iter()
            .filter(|agent| agent.name == "explore")
            .collect();
        assert_eq!(explore.len(), 1);
        let prompt = explore[0].prompt.as_deref().unwrap();
        assert!(prompt.starts_with("You are an exploration agent"));
        assert!(!prompt.contains("Your report:"));
    }
}
