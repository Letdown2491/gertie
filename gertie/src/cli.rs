//! Argument parsing, hand-rolled: the surface is four flags and one
//! subcommand; a dependency would out-weigh the grammar.

use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
gertie: a fast, native coding-agent harness

USAGE:
    gertie [OPTIONS]                 launch the desktop app
    gertie run [OPTIONS] [PROMPT]    run one turn headlessly; the answer
                                     goes to stdout, activity to stderr,
                                     and the session is saved
    gertie run --ephemeral [PROMPT]  like run, but nothing persists: no
                                     session, no memory writes
    gertie doctor                    check the setup: config, endpoint,
                                     key resolution, MCP, sessions
    gertie doctor --check-updates    also ask GitHub for the newest release
                                     (the one opt-in network call)
    gertie eval memory               score each configured model on using
                                     memory (live calls, throwaway repos);
                                     --endpoint NAME limits it, repeatable;
                                     --set KEY=VALUE tries a profile
                                     (memory_writes, tool_guidance, repo_map,
                                     workspace_state); --baselines also runs
                                     each model with no memory and with the
                                     files only (three times the calls);
                                     --runs N repeats each scenario N times
                                     and reports pass rates and token means
    gertie eval nav                  score each model on finding code, with
                                     the repo map and without (live calls);
                                     --endpoint NAME limits it, repeatable
    gertie eval state                score each model on workspace questions,
                                     with the workspace state and without
                                     (live calls); --endpoint NAME as above
    gertie eval agents               check each built-in agent's report keeps
                                     its output contract, with the contracts
                                     and without (live calls); --endpoint
                                     NAME as above
    gertie eval nostr                check each model posts to nostr only when
                                     asked, in plain text, and short, with
                                     stand-in tools that post nothing (live
                                     calls); --endpoint NAME as above
    gertie eval design               score each model on building a page that
                                     covers its states: without the design
                                     lens, with it, and with the critique,
                                     with tokens and time (live calls);
                                     --endpoint NAME as above
    gertie eval handoff              run one long task three ways per model:
                                     as is, with early compaction, and handed
                                     to a fresh session with a brief (live
                                     calls); --endpoint NAME as above

OPTIONS:
    --config <PATH>    config file (default: the standard config dir)
    -y, --yes          run: auto-approve every mutating tool call
    --allow-dirty      run: let --yes run over a git workspace with
                       uncommitted changes (the net is off)
    -h, --help         print this help
    -V, --version      print version

run approval: mutating calls print the tool and arguments on stderr and
wait. Enter/y approves, anything else denies. Without a terminal, runs
deny mutations unless --yes is given, and --yes refuses a dirty git
workspace unless --allow-dirty is also given. Reads are always
auto-approved.";

/// What the command line asked for.
#[derive(Debug, PartialEq)]
pub enum Command {
    /// Launch the desktop app, optionally with a config override.
    Gui { config: Option<PathBuf> },
    /// One headless turn. `prompt` None means: read it from stdin.
    /// `ephemeral`: nothing persists (no session, no messages, no
    /// memory writes); scripted and batch runs stay out of the sidebar.
    Run {
        prompt: Option<String>,
        yes: bool,
        /// Let `--yes` run over a git workspace with uncommitted
        /// changes: the net is knowingly off.
        allow_dirty: bool,
        config: Option<PathBuf>,
        ephemeral: bool,
    },
    /// The setup diagnostic. `clean_worktrees` applies the worktree
    /// cleanup policy (otherwise the same sweep is report-only).
    /// `check_updates` asks GitHub's releases API for the newest tag
    /// (opt-in: the only network call gertie makes outside your
    /// endpoints, and only when you ask for it).
    Doctor {
        config: Option<PathBuf>,
        clean_worktrees: bool,
        check_updates: bool,
    },
    /// `gertie eval memory`: the per-model memory conformance eval.
    /// `endpoints` empty means every configured endpoint.
    Eval {
        config: Option<PathBuf>,
        /// Also run the no-memory and files-only arms (#46).
        baselines: bool,
        /// `--runs N` (#129): each scenario N times, rates and means.
        runs: usize,
        endpoints: Vec<String>,
        /// `--set key=value`: a profile to try, not saved.
        settings: Vec<String>,
    },
    /// `gertie eval nav` (#41): finding code with the repo map and
    /// without, per model.
    EvalNav {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// `gertie eval agents` (#53): each built-in agent's report shape,
    /// with output contracts and before them, per model.
    EvalAgents {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// `gertie eval state` (#55): answering workspace questions with the
    /// workspace state at turn start and without, per model.
    EvalState {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// `gertie eval nostr` (#108): posting only when asked, and posting
    /// well, per model.
    EvalNostr {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// `gertie eval design` (#51, #172): a page over async data with the
    /// design lens, without it, and with the critique, per model.
    EvalDesign {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// `gertie eval handoff` (#61): a long task with no intervention,
    /// with compaction and handed to a fresh session, per model.
    EvalHandoff {
        config: Option<PathBuf>,
        endpoints: Vec<String>,
    },
    /// Print usage and exit 0.
    Help,
    /// Print version and exit 0.
    Version,
}

/// A grammar error: message plus the usage text.
#[derive(Debug)]
pub struct UsageError(pub String);

pub fn parse(arguments: &[String]) -> Result<Command, UsageError> {
    let mut config: Option<PathBuf> = None;
    let mut yes = false;
    let mut allow_dirty = false;
    let mut ephemeral = false;
    let mut positional: Vec<String> = Vec::new();
    let mut run = false;
    let mut doctor = false;
    let mut clean_worktrees = false;
    let mut check_updates = false;
    let mut eval = false;
    let mut endpoints: Vec<String> = Vec::new();
    let mut settings: Vec<String> = Vec::new();
    let mut baselines = false;
    let mut runs: Option<usize> = None;

    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        match argument {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "-y" | "--yes" => yes = true,
            "--allow-dirty" if run => allow_dirty = true,
            "--ephemeral" if run => ephemeral = true,
            "--clean-worktrees" if !run => clean_worktrees = true,
            "--check-updates" if !run => check_updates = true,
            "doctor" if positional.is_empty() && !run && !doctor && !eval => doctor = true,
            "eval" if positional.is_empty() && !run && !doctor && !eval => eval = true,
            "--endpoint" if eval => {
                index += 1;
                let Some(value) = arguments.get(index) else {
                    return Err(UsageError("--endpoint needs a name".into()));
                };
                endpoints.push(value.clone());
            }
            "--baselines" if eval => baselines = true,
            "--runs" if eval => {
                index += 1;
                runs = Some(
                    arguments
                        .get(index)
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|runs| (1..=20).contains(runs))
                        .ok_or_else(|| UsageError("--runs needs a number from 1 to 20".into()))?,
                );
            }
            "--set" if eval => {
                index += 1;
                let Some(value) = arguments.get(index) else {
                    return Err(UsageError("--set needs key=value".into()));
                };
                settings.push(value.clone());
            }
            "--config" => {
                index += 1;
                let Some(value) = arguments.get(index) else {
                    return Err(UsageError("--config needs a path".into()));
                };
                config = Some(PathBuf::from(value));
            }
            _ if argument.starts_with("--config=") => {
                let value = argument.strip_prefix("--config=").unwrap();
                if value.is_empty() {
                    return Err(UsageError("--config needs a path".into()));
                }
                config = Some(PathBuf::from(value));
            }
            "run" if positional.is_empty() && !run => run = true,
            _ if argument.starts_with('-') && !argument.is_empty() => {
                return Err(UsageError(format!("unknown option: {argument}")));
            }
            _ => positional.push(argument.to_string()),
        }
        index += 1;
    }

    if eval {
        if clean_worktrees || check_updates {
            return Err(UsageError("those flags belong to doctor".into()));
        }
        return match positional.as_slice() {
            [suite] if suite == "memory" => Ok(Command::Eval {
                config,
                baselines,
                runs: runs.unwrap_or(1),
                endpoints,
                settings,
            }),
            _ if runs.is_some() => Err(UsageError("--runs belongs to eval memory".into())),
            [suite] if suite == "nav" => {
                if baselines {
                    return Err(UsageError(
                        "--baselines belongs to eval memory (eval nav compares with and \
                         without the repo map already)"
                            .into(),
                    ));
                }
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval nav varies the repo map itself; --set belongs to eval memory".into(),
                    ));
                }
                Ok(Command::EvalNav { config, endpoints })
            }
            [suite] if suite == "agents" => {
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval agents varies the contracts itself; --set belongs to eval memory"
                            .into(),
                    ));
                }
                Ok(Command::EvalAgents { config, endpoints })
            }
            [suite] if suite == "state" => {
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval state varies the workspace state itself; --set belongs to eval \
                         memory"
                            .into(),
                    ));
                }
                Ok(Command::EvalState { config, endpoints })
            }
            [suite] if suite == "nostr" => {
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval nostr has no profile to vary; --set belongs to eval memory".into(),
                    ));
                }
                Ok(Command::EvalNostr { config, endpoints })
            }
            [suite] if suite == "design" => {
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval design varies the lens and the critique itself; --set belongs to \
                         eval memory"
                            .into(),
                    ));
                }
                Ok(Command::EvalDesign { config, endpoints })
            }
            [suite] if suite == "handoff" => {
                if !settings.is_empty() {
                    return Err(UsageError(
                        "eval handoff varies the turn budgets itself; --set belongs to eval \
                         memory"
                            .into(),
                    ));
                }
                Ok(Command::EvalHandoff { config, endpoints })
            }
            [] => Err(UsageError(
                "eval needs a suite: `gertie eval memory`, `gertie eval nav`, `gertie eval \
                 state`, `gertie eval agents`, `gertie eval nostr`, `gertie eval design` or \
                 `gertie eval handoff`"
                    .into(),
            )),
            [other, ..] => Err(UsageError(format!(
                "unknown eval suite: {other} (the suites are `memory`, `nav`, `state`, \
                 `agents`, `nostr`, `design` and `handoff`)"
            ))),
        };
    }

    if doctor {
        if !positional.is_empty() {
            return Err(UsageError(format!(
                "unexpected argument: {} (doctor takes no prompt)",
                positional[0]
            )));
        }
        return Ok(Command::Doctor {
            config,
            clean_worktrees,
            check_updates,
        });
    }

    if clean_worktrees {
        return Err(UsageError(
            "--clean-worktrees belongs to doctor (the only command that cleans)".into(),
        ));
    }

    if !run {
        // Positional words without `run` are a mistake: the GUI takes
        // no prompt. Say so rather than silently ignoring them.
        if !positional.is_empty() {
            return Err(UsageError(format!(
                "unexpected argument: {} (did you mean `gertie run`?)",
                positional[0]
            )));
        }
        return Ok(Command::Gui { config });
    }

    let prompt = if positional.is_empty() {
        None
    } else {
        Some(positional.join(" "))
    };
    Ok(Command::Run {
        prompt,
        yes,
        allow_dirty,
        config,
        ephemeral,
    })
}

/// Usage text (also the `--help` body).
pub fn usage() -> &'static str {
    USAGE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_arguments(arguments: &[&str]) -> Result<Command, UsageError> {
        parse(&arguments.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn bare_arguments_launch_the_gui() {
        assert_eq!(parse_arguments(&[]).unwrap(), Command::Gui { config: None });
    }

    #[test]
    fn run_takes_a_prompt_and_flags_in_any_order() {
        let command = parse_arguments(&["run", "--yes", "fix", "the", "tests"]).unwrap();
        assert_eq!(
            command,
            Command::Run {
                prompt: Some("fix the tests".into()),
                yes: true,
                allow_dirty: false,
                config: None,
                ephemeral: false,
            }
        );
    }

    /// The dirty-git escape hatch is run-only and parses anywhere in
    /// the run invocation.
    #[test]
    fn allow_dirty_parses_on_run_and_nowhere_else() {
        let command = parse_arguments(&["run", "--yes", "--allow-dirty", "hi"]).unwrap();
        assert!(matches!(
            command,
            Command::Run {
                yes: true,
                allow_dirty: true,
                ..
            }
        ));
        let refused = parse_arguments(&["--allow-dirty"]);
        assert!(
            refused.is_err(),
            "--allow-dirty without run is a usage error"
        );
    }

    #[test]
    fn run_without_a_prompt_reads_stdin() {
        let command = parse_arguments(&["run", "-y"]).unwrap();
        assert!(matches!(
            command,
            Command::Run {
                prompt: None,
                yes: true,
                ..
            }
        ));
    }

    #[test]
    fn ephemeral_parses_everywhere_and_is_run_only() {
        let command = parse_arguments(&["run", "--ephemeral", "-y", "hi"]).unwrap();
        assert!(matches!(
            command,
            Command::Run {
                ephemeral: true,
                ..
            }
        ));
        // Everywhere else it's a usage error, the flag belongs to run.
        assert!(parse_arguments(&["--ephemeral"]).is_err());
        assert!(parse_arguments(&["doctor", "--ephemeral"]).is_err());
    }

    #[test]
    fn config_flag_both_spellings() {
        for spelling in [
            vec!["--config", "/tmp/x.toml"],
            vec!["--config=/tmp/x.toml"],
        ] {
            let command = parse_arguments(&spelling).unwrap();
            assert_eq!(
                command,
                Command::Gui {
                    config: Some("/tmp/x.toml".into())
                }
            );
        }
    }

    #[test]
    fn help_and_version_win_over_everything() {
        assert_eq!(parse_arguments(&["run", "--help"]).unwrap(), Command::Help);
        assert_eq!(parse_arguments(&["-V"]).unwrap(), Command::Version);
    }

    #[test]
    fn unknown_options_are_usage_errors() {
        assert!(parse_arguments(&["--wat"]).is_err());
        assert!(parse_arguments(&["--config"]).is_err());
        assert!(parse_arguments(&["--config="]).is_err());
    }

    #[test]
    fn doctor_takes_config_overrides() {
        let command = parse_arguments(&["doctor"]).unwrap();
        assert_eq!(
            command,
            Command::Doctor {
                config: None,
                clean_worktrees: false,
                check_updates: false
            }
        );
        let command = parse_arguments(&["doctor", "--config", "/tmp/x.toml"]).unwrap();
        assert_eq!(
            command,
            Command::Doctor {
                config: Some("/tmp/x.toml".into()),
                clean_worktrees: false,
                check_updates: false
            }
        );
        let command = parse_arguments(&["doctor", "--clean-worktrees"]).unwrap();
        assert_eq!(
            command,
            Command::Doctor {
                config: None,
                clean_worktrees: true,
                check_updates: false
            }
        );
    }

    #[test]
    fn eval_takes_a_suite_and_repeatable_endpoints() {
        assert_eq!(
            parse_arguments(&["eval", "memory"]).unwrap(),
            Command::Eval {
                config: None,
                baselines: false,
                runs: 1,
                endpoints: Vec::new(),
                settings: Vec::new()
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "memory", "--endpoint", "a", "--endpoint", "b"]).unwrap(),
            Command::Eval {
                config: None,
                baselines: false,
                runs: 1,
                endpoints: vec!["a".into(), "b".into()],
                settings: Vec::new()
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "memory", "--set", "tool_guidance=terse"]).unwrap(),
            Command::Eval {
                config: None,
                baselines: false,
                runs: 1,
                endpoints: Vec::new(),
                settings: vec!["tool_guidance=terse".into()]
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "nav", "--endpoint", "a"]).unwrap(),
            Command::EvalNav {
                config: None,
                endpoints: vec!["a".into()]
            }
        );
        assert!(parse_arguments(&["eval", "nav", "--set", "repo_map=false"]).is_err());
        assert_eq!(
            parse_arguments(&["eval", "agents", "--endpoint", "a"]).unwrap(),
            Command::EvalAgents {
                config: None,
                endpoints: vec!["a".into()]
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "state"]).unwrap(),
            Command::EvalState {
                config: None,
                endpoints: Vec::new()
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "nostr"]).unwrap(),
            Command::EvalNostr {
                config: None,
                endpoints: Vec::new()
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "handoff", "--endpoint", "a"]).unwrap(),
            Command::EvalHandoff {
                config: None,
                endpoints: vec!["a".into()]
            }
        );
        assert!(parse_arguments(&["eval", "handoff", "--set", "repo_map=false"]).is_err());
        assert_eq!(
            parse_arguments(&["eval", "design", "--endpoint", "a"]).unwrap(),
            Command::EvalDesign {
                config: None,
                endpoints: vec!["a".into()],
            }
        );
        assert!(parse_arguments(&["eval", "design", "--set", "repo_map=false"]).is_err());
        assert_eq!(
            parse_arguments(&["eval", "memory", "--baselines"]).unwrap(),
            Command::Eval {
                config: None,
                baselines: true,
                runs: 1,
                endpoints: Vec::new(),
                settings: Vec::new()
            }
        );
        assert_eq!(
            parse_arguments(&["eval", "memory", "--baselines", "--runs", "3"]).unwrap(),
            Command::Eval {
                config: None,
                baselines: true,
                runs: 3,
                endpoints: Vec::new(),
                settings: Vec::new()
            }
        );
        assert!(parse_arguments(&["eval", "memory", "--runs", "0"]).is_err());
        assert!(parse_arguments(&["eval", "memory", "--runs"]).is_err());
        assert!(parse_arguments(&["eval", "nav", "--runs", "2"]).is_err());
        assert!(parse_arguments(&["eval", "nav", "--baselines"]).is_err());
        assert!(parse_arguments(&["eval"]).is_err());
        assert!(parse_arguments(&["eval", "speed"]).is_err());
        assert!(parse_arguments(&["run", "--endpoint", "a", "hi"]).is_err());
    }

    #[test]
    fn positionals_need_the_run_subcommand() {
        let error = parse_arguments(&["hello"]).unwrap_err();
        assert!(error.0.contains("did you mean"), "{}", error.0);
    }
}
