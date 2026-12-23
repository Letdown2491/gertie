fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    // Stalls, retries and failures go to a small log (#91), so a turn
    // that went quiet can be explained afterwards.
    if let Some(dir) = gertie::config::Config::data_dir() {
        gertie_providers::log::set_path(dir.join("providers.log"));
    }
    match gertie::cli::parse(&arguments) {
        Ok(gertie::cli::Command::Help) => println!("{}", gertie::cli::usage()),
        Ok(gertie::cli::Command::Version) => println!("gertie {}", gertie::cli::VERSION),
        Ok(gertie::cli::Command::Gui { config }) => gertie::app::run_with(config),
        Ok(gertie::cli::Command::Run {
            prompt,
            yes,
            allow_dirty,
            config,
            ephemeral,
        }) => quit(gertie::headless::run(
            prompt,
            yes,
            allow_dirty,
            config,
            ephemeral,
        )),
        Ok(gertie::cli::Command::Doctor {
            config,
            clean_worktrees,
            check_updates,
        }) => quit(gertie::doctor::run(config, clean_worktrees, check_updates)),
        Ok(gertie::cli::Command::EvalNav { config, endpoints }) => {
            quit(gertie::eval_nav::run(config, endpoints))
        }
        Ok(gertie::cli::Command::EvalAgents { config, endpoints }) => {
            quit(gertie::eval_agents::run(config, endpoints))
        }
        Ok(gertie::cli::Command::EvalState { config, endpoints }) => {
            quit(gertie::eval_state::run(config, endpoints))
        }
        Ok(gertie::cli::Command::EvalDesign { config, endpoints }) => {
            quit(gertie::eval_design::run(config, endpoints))
        }
        Ok(gertie::cli::Command::EvalNostr { config, endpoints }) => {
            quit(gertie::eval_nostr::run(config, endpoints))
        }
        Ok(gertie::cli::Command::EvalHandoff { config, endpoints }) => {
            quit(gertie::eval_handoff::run(config, endpoints))
        }
        Ok(gertie::cli::Command::Eval {
            config,
            baselines,
            runs,
            endpoints,
            settings,
        }) => quit(gertie::eval::run(
            config, endpoints, settings, baselines, runs,
        )),
        Err(error) => {
            eprintln!("error: {}\n\n{}", error.0, gertie::cli::usage());
            std::process::exit(2);
        }
    }
}

/// Leaves with `code`, ending the background jobs (#177) the run started:
/// nothing is left to report on them.
fn quit(code: i32) -> ! {
    gertie_tools::jobs::stop_all();
    std::process::exit(code)
}
