//! Human-facing tool naming: what the model is *doing*, not the wire name.
//!
//! The transcript is for people. A card that says `⚙ read_file` and dumps
//! twelve raw lines tells the user what the model sees; one that says
//! "Reading `src/chat.rs`" with a one-line outcome tells them what is
//! happening. The raw output stays available behind the expander; this
//! module only picks the friendly face.

/// One tool call's friendly label. `running` picks the tense: gerund
/// while it executes ("Reading…"), past tense once it's finished ("Read").
pub fn action_label(name: &str, arguments: &str, running: bool) -> String {
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            // The label is human-facing and the arguments are
            // model-chosen: bidirectional or zero-width characters
            // could make the card show a path that is not the path.
            .map(gertie_core::strip_invisible)
            .unwrap_or_default()
    };
    let tense = |doing: String, done: String| {
        if running { doing } else { done }
    };

    // Whittle a command down for inline display; the full command stays
    // in the raw output. Trailing dots, literal or a previous ellipsis,
    // read as a truncation artifact sitting next to our own `…`: strip
    // them, then add exactly one.
    let short = |text: &str, cap: usize| {
        let one_line = text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("");
        let trimmed = one_line.trim().trim_end_matches(['.', '…', ' ']);
        let mut short: String = trimmed.chars().take(cap).collect();
        if trimmed.chars().count() > cap {
            short.push('…');
        }
        short
    };

    let label = if name == gertie_core::design::CRITIC && args.get("brief").is_some() {
        // Only the harness passes a brief inline: its own critique (#172).
        tense(
            "Critiquing the design".to_string(),
            "Critiqued the design".to_string(),
        )
    } else if let Some(agent) = name.strip_prefix("agent_") {
        tense(
            format!("Running the {agent} agent"),
            format!("Ran the {agent} agent"),
        )
    } else {
        match name {
            "read_file" => {
                let path = field("path");
                tense(format!("Reading `{path}`"), format!("Read `{path}`"))
            }
            "write_file" => {
                let path = field("path");
                tense(format!("Writing `{path}`"), format!("Wrote `{path}`"))
            }
            "edit_file" => {
                let path = field("path");
                tense(format!("Editing `{path}`"), format!("Edited `{path}`"))
            }
            "bash" => {
                let mut command = short(&field("command"), 96);
                // The first line of a longer command, without its slash.
                if let Some(line) = command.strip_suffix('\\') {
                    command = line.trim_end().to_string();
                }
                tense(format!("Running `{command}`"), format!("Ran `{command}`"))
            }
            "job" => {
                let id = args
                    .get("id")
                    .and_then(|value| value.as_u64())
                    .map(|id| id.to_string())
                    .unwrap_or_default();
                let stop = args.get("stop").and_then(|value| value.as_bool()) == Some(true);
                if id.is_empty() {
                    tense("Listing jobs".into(), "Listed jobs".into())
                } else if stop {
                    tense(format!("Stopping job {id}"), format!("Stopped job {id}"))
                } else {
                    tense(
                        format!("Checking on job {id}"),
                        format!("Checked on job {id}"),
                    )
                }
            }
            "glob" => {
                let pattern = short(&field("pattern"), 72);
                tense(
                    format!("Finding files matching `{pattern}`"),
                    format!("Found files matching `{pattern}`"),
                )
            }
            "grep" => {
                let pattern = short(&field("pattern"), 72);
                tense(
                    format!("Searching for `{pattern}`"),
                    format!("Searched for `{pattern}`"),
                )
            }
            "web_search" => {
                let query = short(&field("query"), 96);
                tense(
                    format!("Searching the web for \u{201c}{query}\u{201d}"),
                    format!("Searched the web for \u{201c}{query}\u{201d}"),
                )
            }
            "web_fetch" => {
                let url = short(&field("url"), 96);
                tense(format!("Fetching {url}"), format!("Fetched {url}"))
            }
            "show" => {
                let path = field("path");
                tense(format!("Showing `{path}`"), format!("Showed `{path}`"))
            }
            "screenshot" => {
                // The source the capture names: the page, the window,
                // or the screen.
                let what = if !field("url").is_empty() {
                    short(&field("url"), 96)
                } else if !field("window").is_empty() {
                    format!("the {} window", short(&field("window"), 72))
                } else {
                    "the screen".to_string()
                };
                tense(
                    format!("Taking a screenshot of {what}"),
                    format!("Took a screenshot of {what}"),
                )
            }
            "nostr_read" => {
                let what = match field("action").as_str() {
                    "profile" => "a nostr profile".to_string(),
                    "notes" => "nostr notes".to_string(),
                    "thread" => "a nostr thread".to_string(),
                    "mentions" => "your nostr mentions".to_string(),
                    "feed" => "your nostr feed".to_string(),
                    "search" => {
                        let query = short(&field("query"), 72);
                        return tense(
                            format!("Searching nostr for \u{201c}{query}\u{201d}"),
                            format!("Searched nostr for \u{201c}{query}\u{201d}"),
                        );
                    }
                    _ => "nostr".to_string(),
                };
                tense(format!("Reading {what}"), format!("Read {what}"))
            }
            "generate_image" => tense("Drawing a picture".into(), "Drew a picture".into()),
            "nostr_post" => match field("action").as_str() {
                "reply" => tense("Replying on nostr".into(), "Replied on nostr".into()),
                "react" => tense("Reacting on nostr".into(), "Reacted on nostr".into()),
                "repost" => tense("Reposting on nostr".into(), "Reposted on nostr".into()),
                _ => tense("Posting to nostr".into(), "Posted to nostr".into()),
            },
            "search_history" => {
                let query = short(&field("query"), 96);
                tense(
                    format!("Searching past chats for `{query}`"),
                    format!("Searched past chats for `{query}`"),
                )
            }
            "load_skill" => {
                let skill = field("skill");
                tense(
                    format!("Loading the `{skill}` skill"),
                    format!("Loaded the `{skill}` skill"),
                )
            }
            gertie_tools::skills::PROPOSE_SKILL => {
                let skill = field("name");
                tense(
                    format!("Proposing the `{skill}` skill"),
                    format!("Proposed the `{skill}` skill"),
                )
            }
            "ask_user" => {
                // The question is prose, the model's words sanitized at
                // the loop's parse, so quotes not backticks.
                let question = short(&field("question"), 96);
                tense(
                    format!("Asking you \u{201c}{question}\u{201d}"),
                    format!("Asked you \u{201c}{question}\u{201d}"),
                )
            }
            gertie_tools::slate::SLATE => {
                let changes = ["add", "edit", "remove", "order"].iter().any(|key| {
                    args.get(key)
                        .and_then(|list| list.as_array())
                        .is_some_and(|list| !list.is_empty())
                });
                if changes {
                    tense("Changing the Slate".into(), "Changed the Slate".into())
                } else {
                    tense("Reading the Slate".into(), "Read the Slate".into())
                }
            }
            gertie_tools::slate::START_CARDS => {
                let many = args
                    .get("ids")
                    .and_then(|ids| ids.as_array())
                    .is_some_and(|ids| ids.len() > 1);
                let cards = if many { "cards" } else { "a card" };
                tense(
                    format!("Starting {cards} from the Slate"),
                    format!("Started {cards} from the Slate"),
                )
            }
            gertie_core::PLAN_TOOL => tense("Writing the plan".into(), "Updated the plan".into()),
            "status" => {
                let next = short(&field("next"), 96);
                if next.is_empty() {
                    tense("Noting the goal".into(), "Noted the goal".into())
                } else {
                    tense(format!("Next: {next}"), format!("Next: {next}"))
                }
            }
            other => {
                let humanized = humanize_name(other);
                tense(format!("Running {humanized}"), format!("Ran {humanized}"))
            }
        }
    };

    // A missing argument leaves an empty slot in the label ("Reading ``",
    // "Fetching " with nothing after), usually because the arguments
    // haven't streamed in yet. Read as a plain verb instead of a hole.
    let label =
        if label.contains("``") || label.contains("\u{201c}\u{201d}") || label.ends_with(' ') {
            let humanized = humanize_name(name);
            tense(format!("Running {humanized}"), format!("Ran {humanized}"))
        } else {
            label
        };
    // The running tense's trailing ellipsis: only when the label does
    // not already wear one. A truncated command's own `…` does the
    // duty (the spinner and the clock carry "still going"), two in a
    // row read as a stutter.
    if running && !label.ends_with('…') {
        format!("{label}…")
    } else {
        label
    }
}

/// A step in words for the work log (#141). A shell command reads as
/// what it does: the model's `description` when it gave one, else
/// Gertie's reading of the command ([`crate::shell_words`]); every
/// other tool reads as [`action_label`]. Never for an approval: a
/// command waiting on the human shows itself, not anyone's account of
/// it.
pub fn step_words(name: &str, arguments: &str, running: bool) -> String {
    if name != "bash" {
        return action_label(name, arguments, running);
    }
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |key: &str| {
        args.get(key)
            .and_then(|value| value.as_str())
            .map(gertie_core::strip_invisible)
            .unwrap_or_default()
    };
    let described = field("description");
    let described = described.lines().next().unwrap_or_default().trim();
    let words = if described.is_empty() {
        crate::shell_words::describe(&field("command"), running)
    } else {
        let mut chars = described.trim_end_matches(['.', '…']).chars();
        let mut text: String = chars
            .next()
            .map(|c| c.to_uppercase().chain(chars.by_ref().take(95)).collect())
            .unwrap_or_default();
        if chars.next().is_some() {
            text.push('…');
        }
        Some(text)
    };
    match words {
        Some(words) if running && !words.ends_with('…') => format!("{words}…"),
        Some(words) => words,
        None => action_label(name, arguments, running),
    }
}

/// MCP tools arrive as `mcp_{server}_{tool}`; everything else is
/// snake_case. Either way the card should read like words, not wiring.
fn humanize_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("mcp_") {
        return format!("the {} MCP tool", rest.replace('_', " "));
    }
    name.replace('_', " ")
}

/// Whether a finished tool result reads as a failure: the card's
/// danger face and the collapsed-run counts share one predicate, so a
/// failure can never round away into a success.
pub fn result_failed(result: &str) -> bool {
    result.starts_with("error:")
        || result.starts_with("exit ")
        || result.starts_with("blocked by policy")
        || result.ends_with("denied by user")
}

/// The collapsed face of a run of finished tool calls: counts the
/// cards themselves back, never guesses. A run of one tool reads
/// "Ran 3× read_file", a mix reads "Ran 4 tool calls", and failures
/// ride the line whenever there are any.
pub fn tool_run_summary(names: &[&str], failed: usize) -> String {
    let count = names.len();
    let mut label = if count > 0 && names.iter().all(|name| *name == names[0]) {
        format!("Ran {count}× {}", names[0])
    } else {
        format!("Ran {count} tool calls")
    };
    if failed > 0 {
        label.push_str(&format!(", {failed} failed"));
    }
    label
}

/// A friendly one-line outcome for a finished tool call: the summary
/// line under the label. Raw output stays behind the expander.
pub fn result_summary(name: &str, result: &str) -> String {
    let failed = result_failed(result);
    let line_count = result.lines().count();

    if failed {
        let first = result.lines().next().unwrap_or("");
        // The tool's own words run "exit exit status: 2:".
        if let Some(code) = first
            .strip_prefix("exit exit status: ")
            .or_else(|| first.strip_prefix("exit exit code: "))
        {
            return format!("exit {}", code.trim_end_matches(':'));
        }
        let mut summary: String = first.chars().take(120).collect();
        if first.chars().count() > 120 {
            summary.push('…');
        }
        return summary;
    }

    // By name too: any tool can return text that opens the same way.
    if name == gertie_core::design::CRITIC
        && let Some(summary) = gertie_core::design::critique_summary(result)
    {
        return summary;
    }
    if let Some(agent) = name.strip_prefix("agent_") {
        let status = result
            .lines()
            .find(|line| line.trim_start().starts_with("STATUS:"))
            .and_then(|line| line.split_once(':').map(|(_, rest)| rest.trim()))
            .unwrap_or("done");
        return format!("{agent} agent finished ({status})");
    }

    match name {
        // "job 3: still running after 12s: `…`": the state, which a line
        // count would hide.
        "job" if result.starts_with("job ") => result
            .lines()
            .next()
            .and_then(|head| head.split_once(": "))
            .and_then(|(_, state)| state.split(": `").next())
            .unwrap_or("done")
            .to_string(),
        "read_file" => format!(
            "{line_count} line{}",
            if line_count == 1 { "" } else { "s" }
        ),
        "grep" | "search_history" => {
            if result.trim() == "(no matches)" {
                "no matches".into()
            } else {
                format!(
                    "{line_count} match{}",
                    if line_count == 1 { "" } else { "es" }
                )
            }
        }
        "glob" => {
            if result.trim() == "(no matches)" {
                "no matches".into()
            } else {
                format!(
                    "{line_count} file{}",
                    if line_count == 1 { "" } else { "s" }
                )
            }
        }
        "bash" => {
            if result.trim() == "(no output)" {
                "done, no output".into()
            } else {
                let first = result.lines().next().unwrap_or("");
                let mut summary: String = first.chars().take(120).collect();
                if first.chars().count() > 120 {
                    summary.push('…');
                }
                summary
            }
        }
        _ => {
            // write_file, edit_file, web_fetch, load_skill, MCP: the tool
            // already speaks in outcomes ("edited src/x.rs (1 occurrence)").
            let first = result.lines().next().unwrap_or("");
            let mut summary: String = first.chars().take(120).collect();
            if first.chars().count() > 120 {
                summary.push('…');
            }
            summary
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_use_tense_and_paths() {
        assert_eq!(
            action_label("read_file", r#"{"path": "src/main.rs"}"#, true),
            "Reading `src/main.rs`…"
        );
        assert_eq!(
            action_label("read_file", r#"{"path": "src/main.rs"}"#, false),
            "Read `src/main.rs`"
        );
        assert_eq!(
            action_label("edit_file", r#"{"path": "a.rs"}"#, false),
            "Edited `a.rs`"
        );
    }

    #[test]
    fn bash_labels_show_the_command_not_the_wiring() {
        let label = action_label("bash", r#"{"command": "cargo test\n--all"}"#, true);
        assert_eq!(label, "Running `cargo test`…");
    }

    #[test]
    fn agent_tools_read_as_agents() {
        assert_eq!(
            action_label("agent_design", r#"{"brief": "Mode: critique."}"#, false),
            "Critiqued the design"
        );
        assert_eq!(
            action_label("agent_explore", r#"{"brief_path": "b.md"}"#, true),
            "Running the explore agent…"
        );
    }

    #[test]
    fn unknown_and_mcp_tools_get_words() {
        assert_eq!(
            action_label("frobnicate_widgets", "{}", false),
            "Ran frobnicate widgets"
        );
        assert_eq!(
            action_label("mcp_github_create_issue", "{}", true),
            "Running the github create issue MCP tool…"
        );
    }

    #[test]
    fn missing_arguments_degrade_to_the_generic_verb() {
        // Arguments that haven't arrived (or don't parse) leave an empty
        // slot; the card should read as a plain verb, not a hole.
        assert_eq!(action_label("read_file", "", true), "Running read file…");
        // The work log reads a command as what it does (#141).
        assert_eq!(
            step_words(
                "bash",
                r#"{"command": "cd /p && sed -n 1,9p src/a.rs"}"#,
                false
            ),
            "Read lines 1\u{2013}9 of a.rs"
        );
        assert_eq!(
            step_words(
                "bash",
                r#"{"command": "rm -rf x", "description": "tidy the scratch folder."}"#,
                true
            ),
            "Tidy the scratch folder…"
        );
        assert_eq!(
            step_words("bash", r#"{"command": "cd /p"}"#, false),
            "Ran `cd /p`"
        );
        assert_eq!(
            action_label(
                "bash",
                r#"{"command": "rm -rf x", "description": "tidy"}"#,
                true
            ),
            "Running `rm -rf x`…"
        );
        assert_eq!(action_label("bash", "not json", false), "Ran bash");
        assert_eq!(
            action_label("show", r#"{"path": "site/index.html"}"#, false),
            "Showed `site/index.html`"
        );
        assert_eq!(action_label("web_fetch", "{}", false), "Ran web fetch");
        // #108: nostr in words, by what the call does.
        assert_eq!(
            action_label(
                "nostr_read",
                r#"{"action":"search","query":"gertie"}"#,
                false
            ),
            "Searched nostr for \u{201c}gertie\u{201d}"
        );
        assert_eq!(
            action_label("nostr_read", r#"{"action":"feed"}"#, true),
            "Reading your nostr feed…"
        );
        assert_eq!(
            action_label("nostr_post", r#"{"action":"reply"}"#, false),
            "Replied on nostr"
        );
        assert_eq!(
            action_label("nostr_post", r#"{"action":"note"}"#, true),
            "Posting to nostr…"
        );
        assert_eq!(
            action_label("screenshot", r#"{"url":"http://localhost:5173"}"#, true),
            "Taking a screenshot of http://localhost:5173…"
        );
        assert_eq!(
            action_label("screenshot", r#"{"window":"gertie"}"#, false),
            "Took a screenshot of the gertie window"
        );
        assert_eq!(
            action_label("screenshot", r#"{"screen":true}"#, false),
            "Took a screenshot of the screen"
        );
        assert_eq!(
            action_label("web_search", r#"{"query": ""}"#, true),
            "Running web search…"
        );
    }

    #[test]
    fn the_ask_label_carries_the_question() {
        let args = r#"{"question": "Which database?", "options": ["postgres", "sqlite"]}"#;
        assert_eq!(
            action_label("ask_user", args, true),
            "Asking you \u{201c}Which database?\u{201d}\u{2026}"
        );
        assert_eq!(
            action_label("ask_user", args, false),
            "Asked you \u{201c}Which database?\u{201d}"
        );
        // A long question whittles to one line like a command does.
        let long =
            r#"{"question": "pick one: aa bb cc dd ee ff gg hh ii jj kk ll mm nn oo pp qq rr ss"}"#;
        let label = action_label("ask_user", long, true);
        assert!(label.starts_with("Asking you \u{201c}pick one:"));
        assert!(label.chars().count() < 90, "{label}");
    }

    #[test]
    fn result_summaries_count_what_mattered() {
        assert_eq!(result_summary("read_file", "1  a\n2  b\n3  c"), "3 lines");
        assert_eq!(result_summary("grep", "a:1: x"), "1 match");
        assert_eq!(result_summary("grep", "(no matches)"), "no matches");
        assert_eq!(result_summary("glob", "one.rs\ntwo.rs"), "2 files");
        let critique = "[gertie asked for a design critique before ending the turn: 9 tokens \
                        in, 1 out, 2s]\nP1 a.css:1 | x";
        assert_eq!(
            result_summary("agent_design", critique),
            "1 blocking, 0 smaller · 9 tokens in, 1 out, 2s"
        );
        assert!(!result_summary("web_fetch", critique).contains("blocking,"));
        assert_eq!(result_summary("bash", "(no output)"), "done, no output");
        assert_eq!(
            result_summary("job", "job 3: FAILED, exit 2 after 1m04s: `make`\nboom"),
            "FAILED, exit 2 after 1m04s"
        );
    }

    #[test]
    fn failures_surface_the_reason() {
        let summary = result_summary("bash", "exit exit code: 3:\nboom");
        assert_eq!(summary, "exit 3");
        assert_eq!(
            result_summary("bash", "exit exit status: 2:\nno rule"),
            "exit 2"
        );
        assert_eq!(
            result_summary("edit_file", "error: denied by user"),
            "error: denied by user"
        );
    }

    #[test]
    fn run_summaries_count_honestly() {
        // A run of one tool speaks its name; a mix stays generic;
        // failures are counted on the line, never rounded away into
        // an unqualified "ran".
        assert_eq!(tool_run_summary(&["read_file"; 3], 0), "Ran 3× read_file");
        assert_eq!(
            tool_run_summary(&["read_file", "bash", "edit_file", "bash"], 0),
            "Ran 4 tool calls"
        );
        assert_eq!(
            tool_run_summary(&["bash", "bash"], 1),
            "Ran 2× bash, 1 failed"
        );
        assert_eq!(tool_run_summary(&[], 0), "Ran 0 tool calls");
    }

    #[test]
    fn agent_summaries_read_the_status_line() {
        let report = "STATUS: done\nEVIDENCE: ran tests\nSUMMARY: green";
        assert_eq!(
            result_summary("agent_test", report),
            "test agent finished (done)"
        );
    }
}
