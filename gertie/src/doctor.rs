//! `gertie doctor`, the first-run diagnostic. Prints what gertie
//! sees: where the config is, which endpoint and key resolved (and
//! from where), MCP servers, the session ledger. Exit 0 means ready.
//! With `--check-updates`, one opt-in call to GitHub's releases API
//! names the newest tag; that is the only network traffic gertie
//! makes outside the endpoints you configured, and only because you
//! asked.

use std::path::{Path, PathBuf};

/// The newest release tag on GitHub, or the reason there is no
/// answer. Opt-in by construction: only `doctor --check-updates`
/// calls this. A short timeout (three seconds: a check that hangs is
/// worse than no check) and every failure degrades to the reason
/// string, because an update check must never become a doctor
/// failure; the rest of the report stands on its own.
fn latest_release() -> Result<String, String> {
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|error| error.to_string())?
        .get("https://api.github.com/repos/Letdown2491/gertie/releases/latest")
        .header("User-Agent", "gertie-doctor")
        .send()
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let value: serde_json::Value = response.json().map_err(|error| error.to_string())?;
    value["tag_name"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "no tag_name in the response".into())
}

/// Semver-aware comparison for tags shaped `v1.2.3` (or bare
/// `1.2.3`): newer than `current`? Non-numeric components compare as
/// equal (pre-release tags like `v1.0.0-rc1` read as not-newer, the
/// conservative answer for a doctor line).
fn is_newer(tag: &str, current: &str) -> bool {
    fn strip(t: &str) -> &str {
        t.trim_start_matches('v')
    }
    let (tag, current) = (strip(tag), strip(current));
    let parse = |t: &str| -> Vec<u64> {
        t.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (tag, current) = (parse(tag), parse(current));
    for index in 0..3 {
        let a = tag.get(index).copied().unwrap_or(0);
        let b = current.get(index).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

pub fn run(config_override: Option<PathBuf>, clean_worktrees: bool, check_updates: bool) -> i32 {
    println!("gertie {}", crate::cli::VERSION);
    println!();

    let mut ready = true;

    // Config file.
    let config = match config_override {
        Some(ref path) => {
            println!("config      {} (from --config)", path.display());
            read_config(path)
        }
        None => match crate::config::Config::path() {
            Some(ref path) => {
                let created = crate::config::Config::ensure_skeleton(path);
                if let Some(message) = &created {
                    println!("config      {message}");
                } else {
                    println!("config      {}", path.display());
                }
                read_config(path)
            }
            None => {
                println!("config      (no config dir found)");
                Ok(crate::config::Config::default())
            }
        },
    };
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            println!("            ✗ {error}");
            println!();
            println!("✗ not ready, fix the config file above");
            return 1;
        }
    };

    // Endpoints and the key.
    let endpoints = config.chat_chain();
    if endpoints.is_empty() {
        println!("endpoint    ✗ none configured");
        ready = false;
    } else {
        let selected = endpoints.first().expect("non-empty");
        let wire = match selected.wire {
            gertie_providers::Wire::OpenAI => "openai",
            gertie_providers::Wire::Anthropic => "anthropic",
            gertie_providers::Wire::Replay => "replay (scripted)",
        };
        println!(
            "endpoint    {} · {} ({wire}) · {}",
            selected.name, selected.model, selected.base_url
        );
        match config
            .selected_endpoint_config()
            .and_then(|endpoint| endpoint.key_source())
        {
            Some(("env", variable)) => println!("api key     ✓ resolved from env {variable}"),
            Some(_source) => {
                println!("api key     ✓ resolved from config.toml (inline, prefer an env var)")
            }
            None => {
                let variable = config
                    .selected_endpoint_config()
                    .and_then(|endpoint| endpoint.api_key_env.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "GERTIE_{}_API_KEY",
                            config
                                .selected_endpoint_config()
                                .map(|endpoint| endpoint.env_name())
                                .unwrap_or_default()
                        )
                    });
                println!("api key     ✗ missing, export {variable}=<your key> and restart");
                ready = false;
            }
        }
        let fallbacks: Vec<String> = endpoints
            .iter()
            .skip(1)
            .map(|endpoint| endpoint.name.clone())
            .collect();
        if !fallbacks.is_empty() {
            println!("fallbacks   {}", fallbacks.join(", "));
        }
        let on_purpose: Vec<String> = config
            .resolved_endpoints()
            .into_iter()
            .map(|endpoint| endpoint.name)
            .filter(|name| !endpoints.iter().any(|endpoint| &endpoint.name == name))
            .collect();
        if !on_purpose.is_empty() {
            println!("never used as a fallback: {}", on_purpose.join(", "));
        }
    }

    // Image models sit outside the chat chain: generate_image is their
    // only caller. A missing key is not "not ready" (chat still works),
    // but the tool would fail, so name the fix. Printed even when no
    // chat endpoint is configured, since an image model is its own
    // thing and can be the only one set up.
    for line in image_lines(config.endpoints.iter()) {
        println!("{line}");
    }

    // MCP servers.
    if config.mcp_servers.is_empty() {
        println!("mcp         none configured");
    } else {
        for server in &config.mcp_servers {
            match (&server.url, &server.command) {
                (Some(url), _) => println!("mcp         {} (http: {url})", server.name),
                (None, Some(command)) => println!("mcp         {} (stdio: {command})", server.name),
                (None, None) => {
                    println!("mcp         {} ✗ needs a url or a command", server.name);
                    ready = false;
                }
            }
        }
    }

    // Agent types, custom `[[agents]]` entries, pins called out. A
    // seat on a missing endpoint is skipped at bootstrap; doctor is
    // where that's spelled out, not at dispatch time.
    if config.agents.is_empty() {
        println!(
            "agents      {} built-ins (no custom types)",
            gertie_core::builtin_agent_types().len()
        );
    } else {
        for agent in &config.agents {
            match (&agent.endpoint, &agent.model) {
                (Some(endpoint), Some(model)) => {
                    println!("agent       {} → {endpoint} · {model}", agent.name)
                }
                (Some(endpoint), None) => println!("agent       {} → {endpoint}", agent.name),
                (None, Some(model)) => println!("agent       {} · {model}", agent.name),
                (None, None) => println!("agent       {}", agent.name),
            }
            if let Some(name) = &agent.endpoint
                && !config
                    .endpoints
                    .iter()
                    .any(|endpoint| &endpoint.name == name)
            {
                println!(
                    "            ✗ endpoint {name:?} is not configured, this agent is skipped"
                );
                ready = false;
            }
        }
    }

    // Search, sandbox, sessions. The sandbox resolves through the
    // chain, your config, else the repo's overlay, else off, and
    // the doctor says which tier decided.
    match &config.search {
        Some(search) => println!("search      {}", search.backend),
        None => println!("search      none (web_search explains how to set one up)"),
    }
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let (overlay, overlay_error) = crate::config::Config::load_project_overlay(&workspace_root);
    if let Some(error) = &overlay_error {
        println!("overlay     ✗ {error}");
        ready = false;
    } else if overlay.is_some() {
        println!(
            "overlay     {}",
            workspace_root.join(".gertie").join("config.toml").display()
        );
    }
    let sandbox = config.resolve_sandbox_bash(overlay.as_ref());
    println!(
        "sandbox     {} ({})",
        if sandbox.value {
            "Landlock, opt-in, on"
        } else {
            "off (the permission gate still prompts for writes)"
        },
        sandbox.origin.as_str()
    );

    // The permission mode's honest reach: what the default mode can
    // and cannot enforce. gertie owns every tool, so enforcement is
    // uniform, the caveats are the mode's real edges, not per-provider
    // fallbacks; a mode is never silently downgraded.
    let mode = config.resolve_default_mode(overlay.as_ref()).value;
    let (promise, caveat) = match mode {
        gertie_core::PermissionMode::Supervised => {
            ("every write, bash, and MCP call asks; reads run free", None)
        }
        gertie_core::PermissionMode::AcceptEdits => (
            "checkpointed file edits run unasked (the ledger holds their before-state)",
            Some("bash and MCP calls still ask"),
        ),
        gertie_core::PermissionMode::Auto => {
            if sandbox.value {
                (
                    "file edits and Landlock-sandboxed bash run unasked",
                    Some("MCP calls still ask"),
                )
            } else {
                (
                    "file edits run unasked; bash still asks, the sandbox is off",
                    Some("auto without the kernel is accept-edits, and says so"),
                )
            }
        }
        gertie_core::PermissionMode::FullAccess => (
            "nothing asks, every tool runs to completion",
            Some("the destructive-command vet still fires beneath it"),
        ),
    };
    println!("mode        default {}: {promise}", mode.as_str());
    if let Some(caveat) = caveat {
        println!("            {caveat}");
    }

    if let Some(data_dir) = crate::config::Config::data_dir() {
        let store = data_dir.join("sessions.db");
        if store.exists()
            && let Ok(store) = gertie_core::SessionStore::open(&store)
        {
            let sessions = store.list_sessions().map(|list| list.len()).unwrap_or(0);
            let (input, output, cached) = store.total_usage();
            if cached > 0 {
                println!(
                    "sessions    {sessions} saved · {input} tokens in / {output} out, {cached} cached (all time)"
                );
            } else {
                println!(
                    "sessions    {sessions} saved · {input} tokens in / {output} out (all time)"
                );
            }
        } else {
            println!("sessions    none yet");
        }
        // Memory review verdicts per proposer (#49).
        let reviews = crate::eval::recorded_reviews();
        for stats in &reviews {
            let edited = if stats.edited > 0 {
                format!(", {} only after editing", stats.edited)
            } else {
                String::new()
            };
            println!(
                "reviews     {}: {} of the last {} memory proposals approved ({}%){edited}",
                stats.proposer,
                stats.approved,
                stats.reviewed,
                stats.percent()
            );
        }
        for line in crate::eval::review_advice(&reviews) {
            println!("            {line}");
        }
        // What the providers and turns last went through (#91, #135).
        let log = data_dir.join("providers.log");
        let recent = gertie_providers::log::tail(&log, 5);
        if !recent.is_empty() {
            println!("timing      last {} from {}:", recent.len(), log.display());
            for line in recent {
                println!("  {line}");
            }
        }
        println!("data dir    {}", data_dir.display());
    } else {
        println!("sessions    (no data dir found)");
    }

    // The memory lint (#38): shapes that hide a fact from the store or
    // break its structure, whoever wrote them (a model, the human, an
    // outside agent). Report-only, never a readiness failure.
    let tiers = [
        (
            "project",
            workspace_root.join(".gertie/memory"),
            gertie_core::Tier::Project,
        ),
        (
            "global",
            crate::config::Config::data_dir()
                .map(|dir| dir.join("memory"))
                .unwrap_or_default(),
            gertie_core::Tier::Global,
        ),
    ];
    for (name, root, tier) in tiers {
        if !root.is_dir() {
            continue;
        }
        let findings = gertie_core::memory::lint_tier(&root, tier, Some(workspace_root.as_path()));
        if findings.is_empty() {
            println!("memory      ✓ {name} tier clean ({})", root.display());
        } else {
            println!(
                "memory      {} finding{} in the {name} tier ({}), not blocking",
                findings.len(),
                if findings.len() == 1 { "" } else { "s" },
                root.display()
            );
            for finding in findings.iter().take(20) {
                println!("  {}:{} {}", finding.file, finding.line, finding.message);
            }
            if findings.len() > 20 {
                println!("  ... and {} more", findings.len() - 20);
            }
        }
    }

    // Memory health (#127): what the store holds and how it's used,
    // from local data alone.
    if let Some(data_dir) = crate::config::Config::data_dir()
        && let Ok(sessions) = gertie_core::SessionStore::open(&data_dir.join("sessions.db"))
    {
        let memory = gertie_core::MemoryStore::open(
            workspace_root.join(".gertie/memory"),
            data_dir.join("memory"),
            std::sync::Arc::new(sessions),
        );
        if let Ok(health) = memory.health() {
            let retiring = memory
                .retirement_candidates(RETIREMENT_SESSIONS)
                .map(|candidates| candidates.len())
                .unwrap_or(0);
            for line in health_lines(&health, retiring) {
                println!("{line}");
            }
        }
        // Dreaming (#158): when it last ran, when it runs next, and
        // what it would judge, so "found nothing" can be checked.
        let days = config.memory_dream_days();
        println!("{}", dream_line(memory.days_since_dream(), days));
        if days > 0 {
            println!(
                "            {}",
                gertie_core::memory_dream::Outlook::of(&memory).line()
            );
        }
        // Automatic writes (#124): what landed unreviewed, what was
        // undone, and whether the record argues for more.
        let changes = memory.auto_changes(1000).unwrap_or_default();
        if !changes.is_empty() {
            let undone = changes.iter().filter(|change| change.undone).count();
            println!(
                "            {} applied automatically, {undone} undone (tier: {})",
                changes.len(),
                crate::config::Config::load()
                    .map(|config| config.memory_auto_tier())
                    .unwrap_or_default()
                    .as_str()
            );
        }
        // The trial's numbers (#164): how the auto-applied adds fared
        // in use, undo and replacement, next to the line above.
        if let Ok(outcomes) = memory.auto_add_outcomes()
            && let Some(line) = auto_add_line(&outcomes)
        {
            println!("{line}");
        }
        if let Ok((reviewed, approved, applied, replaced)) = memory.promotion_inputs() {
            if let Some(case) =
                gertie_core::memory_turn::promotion_case(reviewed, approved, applied, replaced)
            {
                println!("            {case}");
            } else if reviewed > 0 || applied > 0 {
                for line in gertie_core::memory_turn::promotion_progress(
                    reviewed, approved, applied, replaced,
                ) {
                    println!("            {line}");
                }
            }
        }
    }

    // What a new worktree starts with (#22), and whose word each is.
    let start = config.new_worktree(&workspace_root);
    for (what, paths) in [("copies", &start.copy), ("shares", &start.link)] {
        if !paths.is_empty() {
            println!("worktrees   each new one {what} {}", paths.join(", "));
        }
    }
    if let Some(command) = &start.setup {
        println!("worktrees   each new one runs {command:?} (your config)");
    }

    // The worktree ledger: every gertie-made worktree of this repo,
    // removed or kept and why. Report-only until --clean-worktrees,
    // a diagnostic never deletes; the flag is a deliberate choice.
    let policy = crate::worktree::CleanupPolicy {
        idle_days: config.worktree.as_ref().and_then(|w| w.cleanup_idle_days),
    };
    match crate::worktree::sweep(&workspace_root, &policy, clean_worktrees) {
        Ok(report) if report.entries.is_empty() => {
            println!(
                "worktrees   none under {}/.gertie/worktrees",
                workspace_root.display()
            );
        }
        Ok(report) => {
            println!(
                "worktrees   {} under {}/.gertie/worktrees{}",
                report.entries.len(),
                workspace_root.display(),
                if clean_worktrees {
                    format!(", {} removed", report.removed())
                } else {
                    String::new()
                }
            );
            for entry in &report.entries {
                let verdict = match &entry.verdict {
                    crate::worktree::Verdict::Removed(why) => format!("removed ({why})"),
                    crate::worktree::Verdict::Removable(why) => {
                        format!("removable, rerun with --clean-worktrees ({why})")
                    }
                    crate::worktree::Verdict::Kept(why) => format!("kept: {why}"),
                };
                println!("  {} [{}] {}", entry.path.display(), entry.branch, verdict);
            }
            if clean_worktrees {
                println!(
                    "            a session streaming in a removed worktree fails its next tool call"
                );
            }
        }
        Err(error) => {
            println!("worktrees   (not evaluated: {error})");
        }
    }

    // The update check: opt-in (`--check-updates`), the only network
    // call gertie makes outside your endpoints. Failure is a line,
    // never a doctor failure: the rest of the report stands alone.
    if check_updates {
        match latest_release() {
            Ok(tag) if is_newer(&tag, crate::cli::VERSION) => {
                println!(
                    "update      ✗ {} is newer than the installed {} (rebuild or reinstall)",
                    tag,
                    crate::cli::VERSION
                );
            }
            Ok(tag) => println!("update      ✓ {tag} is the latest, this build is current"),
            Err(reason) => println!("update      (no answer: {reason})"),
        }
        println!();
    }

    println!();
    if ready {
        println!("✓ ready, `gertie` for the desktop app, `gertie run \"prompt\"` headlessly");
        0
    } else {
        println!("✗ not ready, fix the ✗ items above");
        1
    }
}

fn read_config(path: &Path) -> Result<crate::config::Config, String> {
    crate::config::Config::load_from(path)
}

/// Sessions an unused entry must have sat through before doctor counts
/// it as a retirement candidate (#127).
const RETIREMENT_SESSIONS: usize = 5;

/// The dreaming line (#158): when the project last dreamed and when it
/// is next due. A dream runs in a chat's quiet time once it is due.
fn dream_line(days_since: Option<u64>, cadence: u64) -> String {
    if cadence == 0 {
        return "dreaming    off ([memory] dream_days = 0)".to_string();
    }
    match days_since {
        None => "dreaming    never in this project; due at the next quiet moment in a chat here"
            .to_string(),
        Some(days) if days >= cadence => format!(
            "dreaming    last {days} day{} ago; due at the next quiet moment in a chat here",
            if days == 1 { "" } else { "s" }
        ),
        Some(days) => {
            let last = match days {
                0 => "today".to_string(),
                1 => "1 day ago".to_string(),
                days => format!("{days} days ago"),
            };
            let next = cadence - days;
            format!(
                "dreaming    last {last}; next in {next} day{}",
                if next == 1 { "" } else { "s" }
            )
        }
    }
}

/// The image-model lines doctor prints: one per image-output endpoint,
/// or a single "none" line. An image model never answers a turn, so
/// chat still works without one; the only failure is a missing key,
/// which the line names.
fn image_lines<'a>(
    endpoints: impl Iterator<Item = &'a crate::config::EndpointConfig>,
) -> Vec<String> {
    let images: Vec<&crate::config::EndpointConfig> = endpoints
        .filter(|endpoint| endpoint.is_image_output())
        .collect();
    if images.is_empty() {
        return vec!["images      none configured, generate_image is off".to_string()];
    }
    images
        .into_iter()
        .map(|endpoint| {
            let key = if endpoint.resolve().api_key.is_some() {
                "key ok"
            } else {
                "✗ no key, export it or generate_image fails"
            };
            format!("images      {} · {} ({key})", endpoint.name, endpoint.model)
        })
        .collect()
}

/// The tier-1 trial's numbers (#164): what became of the adds applied
/// without review, judged by use rather than approval. None until one
/// has landed, so the report stays quiet until there is something to
/// judge.
fn auto_add_line(outcomes: &gertie_core::AutoAddOutcomes) -> Option<String> {
    (outcomes.applied > 0).then(|| {
        format!(
            "            {} auto-applied add{}: {} used by a later session, {} undone, \
             {} replaced within a week",
            outcomes.applied,
            if outcomes.applied == 1 { "" } else { "s" },
            outcomes.used,
            outcomes.undone,
            outcomes.replaced_within_week
        )
    })
}

/// The memory health summary as doctor prints it (#127).
fn health_lines(health: &gertie_core::Health, retiring: usize) -> Vec<String> {
    if health.current + health.replaced + health.retired == 0 {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "health      {} current, {} replaced, {} retired",
        health.current, health.replaced, health.retired
    )];
    let mut flags = Vec::new();
    if health.evidence_changed > 0 {
        flags.push(if health.evidence_settles > 0 {
            format!(
                "{} with changed evidence ({} settle at the next quiet moment: the change \
                 missed what they say)",
                health.evidence_changed, health.evidence_settles
            )
        } else {
            format!("{} with changed evidence", health.evidence_changed)
        });
    }
    if health.recheck > 0 {
        flags.push(format!("{} to recheck", health.recheck));
    }
    if !flags.is_empty() {
        lines.push(format!("            flagged: {}", flags.join(", ")));
    }
    lines.push(format!(
        "            {} current never used by a session (recall, search or read){}",
        health.never_used,
        if retiring > 0 {
            format!(
                ", {retiring} of them passed over in {RETIREMENT_SESSIONS}+ sessions \
                 (dreaming reviews them for archiving)"
            )
        } else {
            String::new()
        }
    ));
    if health.with_subjects > 0 {
        lines.push(format!(
            "            subjects: {} of {} current entries are about a cited file or a named symbol",
            health.with_subjects, health.current
        ));
    }
    if health.replaced_within_week > 0 {
        lines.push(format!(
            "            {} replaced within a week of being written",
            health.replaced_within_week
        ));
    }
    for acceptance in health.acceptance.iter().take(6) {
        lines.push(format!(
            "            {} proposals ({}): {} of {} accepted",
            acceptance.op, acceptance.origin, acceptance.accepted, acceptance.reviewed
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #158: the dreaming line says when it last ran and when it runs.
    #[test]
    fn the_dreaming_line_says_when() {
        assert_eq!(
            dream_line(None, 0),
            "dreaming    off ([memory] dream_days = 0)"
        );
        assert!(dream_line(None, 7).contains("never in this project"));
        assert_eq!(
            dream_line(Some(0), 7),
            "dreaming    last today; next in 7 days"
        );
        assert_eq!(
            dream_line(Some(6), 7),
            "dreaming    last 6 days ago; next in 1 day"
        );
        assert!(dream_line(Some(9), 7).starts_with("dreaming    last 9 days ago; due"));
    }

    /// #127: the summary says each count once, and skips what's zero.
    #[test]
    fn the_health_summary_reads_plainly() {
        assert!(health_lines(&gertie_core::Health::default(), 0).is_empty());
        let health = gertie_core::Health {
            current: 40,
            replaced: 6,
            retired: 2,
            evidence_changed: 3,
            evidence_settles: 0,
            recheck: 0,
            replaced_within_week: 2,
            never_used: 25,
            with_subjects: 33,
            acceptance: vec![gertie_core::memory::Acceptance {
                op: "add".into(),
                origin: "extracted".into(),
                accepted: 9,
                reviewed: 12,
            }],
        };
        assert_eq!(
            health_lines(&health, 4),
            vec![
                "health      40 current, 6 replaced, 2 retired",
                "            flagged: 3 with changed evidence",
                "            25 current never used by a session (recall, search or read), 4 of them passed over in 5+ sessions (dreaming reviews them for archiving)",
                "            subjects: 33 of 40 current entries are about a cited file or a named symbol",
                "            2 replaced within a week of being written",
                "            add proposals (extracted): 9 of 12 accepted",
            ]
        );
    }

    /// #164: the trial's line names use, undo and replacement, and stays
    /// quiet until an add has landed.
    #[test]
    fn the_auto_applied_adds_line_reads_plainly() {
        assert_eq!(
            auto_add_line(&gertie_core::AutoAddOutcomes::default()),
            None,
            "nothing applied automatically yet"
        );
        let outcomes = gertie_core::AutoAddOutcomes {
            applied: 12,
            used: 5,
            undone: 1,
            replaced_within_week: 2,
        };
        assert_eq!(
            auto_add_line(&outcomes).unwrap(),
            "            12 auto-applied adds: 5 used by a later session, 1 undone, \
             2 replaced within a week"
        );
        let one = gertie_core::AutoAddOutcomes {
            applied: 1,
            ..Default::default()
        };
        assert!(
            auto_add_line(&one).unwrap().contains("1 auto-applied add:"),
            "one add is singular"
        );
    }

    /// An image endpoint is reported apart from chat, keyed or not.
    #[test]
    fn the_image_line_names_the_model_and_the_key() {
        use crate::config::EndpointConfig;
        let endpoint =
            |name: &str, model: &str, output: Option<&str>, key: Option<&str>| EndpointConfig {
                name: name.into(),
                base_url: "https://example.test/v1".into(),
                model: model.into(),
                wire: None,
                api_key: key.map(str::to_string),
                api_key_env: None,
                context_window: None,
                reasoning_effort: None,
                memory_writes: None,
                tool_guidance: None,
                vision: None,
                workspace_state: None,
                stall_timeout_secs: None,
                fallback: None,
                output: output.map(str::to_string),
            };
        let chat = endpoint("ppq", "glm-5.3", None, Some("k"));
        let image = endpoint("images", "flux-1", Some("image"), Some("k"));
        let keyless = endpoint("images2", "flux-2", Some("IMAGE"), None);

        // No image endpoint: one honest "off" line.
        assert_eq!(
            image_lines(std::iter::once(&chat)),
            vec!["images      none configured, generate_image is off"]
        );
        // A chat endpoint never shows up as an image line.
        let lines = image_lines([&chat, &image].into_iter());
        assert_eq!(lines, vec!["images      images · flux-1 (key ok)"]);
        // Case-insensitive, and a missing key says so.
        let lines = image_lines([&image, &keyless].into_iter());
        assert_eq!(
            lines,
            vec![
                "images      images · flux-1 (key ok)",
                "images      images2 · flux-2 (✗ no key, export it or generate_image fails)",
            ]
        );
    }
}
