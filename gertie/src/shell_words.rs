//! Shell commands in words, for the work log (#141): "Read chat.rs,
//! lines 10–40" instead of `cd ~/project && sed -n 10,40p
//! gertie/src/chat.rs`. Pure and best-effort. A command it can't
//! parse gives `None`, and a program it doesn't know reads "Ran
//! <program>". The words are a label only: the card behind the line
//! always shows the real command, and an approval never uses them.

/// What a command does, in words. `None` when there is nothing to say
/// (an empty command, or one that only changes directory or echoes).
pub fn describe(command: &str, running: bool) -> Option<String> {
    let acts: Vec<Act> = segments(&without_heredocs(command))
        .into_iter()
        .filter(|segment| !segment.piped)
        .map(|segment| act(&segment.words, &segment.writes))
        .filter(|act| *act != Act::Skip)
        .collect();
    let phrases: Vec<String> = merge(acts).iter().map(|act| act.phrase(running)).collect();
    let (first, rest) = phrases.split_first()?;
    let lower = |phrase: &String| {
        let mut chars = phrase.chars();
        chars
            .next()
            .map(|c| c.to_lowercase().chain(chars).collect::<String>())
            .unwrap_or_default()
    };
    let rest: Vec<String> = rest.iter().map(lower).collect();
    Some(match rest.as_slice() {
        [] => first.clone(),
        [second] => format!("{first} and {second}"),
        [second, third] => format!("{first}, {second} and {third}"),
        [second, third, more @ ..] => format!(
            "{first}, {second}, {third} and {} more {}",
            more.len(),
            if more.len() == 1 { "step" } else { "steps" }
        ),
    })
}

/// One thing a command does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Act {
    /// Reading files, with a line range when there is one.
    Read {
        files: Vec<String>,
        lines: Option<String>,
    },
    /// Searching for patterns, in files when they're named.
    Search {
        patterns: Vec<String>,
        files: Vec<String>,
    },
    /// Anything else: the verb in both tenses, then what it acts on.
    Did(&'static str, &'static str, String),
    /// Nothing worth saying (`cd`, `echo`, `sleep`).
    Skip,
}

impl Act {
    fn phrase(&self, running: bool) -> String {
        let tense = |doing: &str, done: &str| if running { doing } else { done }.to_string();
        match self {
            Act::Read { files, lines } => {
                let verb = tense("Reading", "Read");
                match lines {
                    Some(lines) => format!("{verb} lines {lines} of {}", listed(files)),
                    None => format!("{verb} {}", listed(files)),
                }
            }
            Act::Search { patterns, files } => {
                let verb = tense("Searching", "Searched");
                // One pattern in full; a second and third are usually
                // the same search narrowed, so they're counted.
                let first = patterns.first().cloned().unwrap_or_default();
                let what = match patterns.len() {
                    0 | 1 if first == "a pattern" => first,
                    0 | 1 => format!("\u{201c}{first}\u{201d}"),
                    more if first == "a pattern" => format!("{first} and {} more", more - 1),
                    more => format!("\u{201c}{first}\u{201d} and {} more", more - 1),
                };
                if files.is_empty() {
                    format!("{verb} for {what}")
                } else {
                    format!("{verb} {} for {what}", listed(files))
                }
            }
            Act::Did(doing, done, rest) if rest.is_empty() => tense(doing, done),
            Act::Did(doing, done, rest) => format!("{} {rest}", tense(doing, done)),
            Act::Skip => String::new(),
        }
    }
}

/// Neighbouring reads become one, and so do neighbouring searches;
/// a repeated step says itself once.
fn merge(acts: Vec<Act>) -> Vec<Act> {
    let mut out: Vec<Act> = Vec::new();
    for act in acts {
        match (out.last_mut(), act) {
            (
                Some(Act::Read { files, lines }),
                Act::Read {
                    files: more,
                    lines: more_lines,
                },
            ) => {
                let same = *files == more && *lines == more_lines;
                for file in more {
                    if !files.contains(&file) {
                        files.push(file);
                    }
                }
                if !same {
                    *lines = None;
                }
            }
            (
                Some(Act::Search { patterns, files }),
                Act::Search {
                    patterns: more,
                    files: more_files,
                },
            ) => {
                for pattern in more {
                    if !patterns.contains(&pattern) {
                        patterns.push(pattern);
                    }
                }
                for file in more_files {
                    if !files.contains(&file) {
                        files.push(file);
                    }
                }
            }
            (Some(last), act) if *last == act => {}
            (_, act) => out.push(act),
        }
    }
    out
}

/// The first few names, then how many more.
fn listed(files: &[String]) -> String {
    let mut unique: Vec<String> = Vec::new();
    for file in files {
        if !unique.contains(file) {
            unique.push(file.clone());
        }
    }
    match unique.as_slice() {
        [] => "a file".into(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [one, two, three] => format!("{one}, {two} and {three}"),
        [one, two, rest @ ..] => format!("{one}, {two} and {} more", rest.len()),
    }
}

/// A path's last part, which is what a person scanning the log knows
/// a file by; the card has the rest.
fn base(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    // A glob names its folder: `src/*/` reads "src".
    let name = trimmed
        .rsplit('/')
        .find(|part| !part.chars().all(|c| c == '*'))
        .unwrap_or(trimmed);
    if name.is_empty() || name == "." {
        "the folder".into()
    } else if name == "~" {
        "the home folder".into()
    } else {
        name.to_string()
    }
}

/// A pattern as a person would say it: `a\|b` reads "a or b", and a
/// long one is cut.
fn pattern(raw: &str) -> String {
    let text = raw
        .replace("\\|", " or ")
        .replace("\\b", "")
        .replace("\\s*", " ")
        .replace("\\s+", " ")
        .replace("\\.", ".")
        .replace("\\(", "(")
        .replace("\\)", ")");
    let text = text
        .trim()
        .trim_start_matches('^')
        .trim_end_matches('$')
        .trim();
    // A regex past a few operators reads as noise, not words.
    let operators = text
        .chars()
        .filter(|c| matches!(c, '[' | ']' | '*' | '+' | '?' | '{' | '}' | '|' | '\\'))
        .count();
    if operators >= 4 {
        return "a pattern".into();
    }
    if text.chars().count() > 40 {
        let cut: String = text.chars().take(40).collect();
        format!("{}…", cut.trim_end())
    } else {
        text.to_string()
    }
}

/// The command without heredoc bodies: their lines are a script's
/// input, not commands.
fn without_heredocs(command: &str) -> String {
    let mut out = Vec::new();
    let mut until: Option<String> = None;
    for line in command.lines() {
        if let Some(tag) = &until {
            if line.trim() == tag {
                until = None;
            }
            continue;
        }
        out.push(line);
        if let Some(at) = line.find("<<") {
            let tag: String = line[at + 2..]
                .trim_start_matches('-')
                .trim_start()
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ';' && *c != ')')
                .filter(|c| *c != '\'' && *c != '"')
                .collect();
            if !tag.is_empty() {
                until = Some(tag);
            }
        }
    }
    out.join("\n")
}

/// One simple command: its words, and whether it reads another's
/// output through a pipe (a filter like `head` says nothing new).
struct Segment {
    words: Vec<String>,
    piped: bool,
    /// Files its output is redirected into (`> notes.md`).
    writes: Vec<String>,
}

/// Where the next word goes after a redirection.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    /// An ordinary word.
    Word,
    /// An output file (`>`, `>>`).
    Output,
    /// An input file (`<`), dropped.
    Input,
}

/// Reads a `$(...)` after its `$`, into `word`.
fn substitution(chars: &mut std::iter::Peekable<std::str::Chars>, word: &mut String) {
    word.push('$');
    let mut depth = 0;
    for inner in chars.by_ref() {
        word.push(inner);
        match inner {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// Splits a command line into simple commands, honouring quotes and
/// escapes, and drops redirections.
fn segments(command: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut piped = false;
    let mut target = Target::Word;
    let mut writes: Vec<String> = Vec::new();
    let mut chars = command.chars().peekable();

    let end_word = |words: &mut Vec<String>,
                    writes: &mut Vec<String>,
                    word: &mut String,
                    in_word: &mut bool,
                    target: &mut Target| {
        if *in_word {
            match *target {
                Target::Word => words.push(std::mem::take(word)),
                Target::Output if word != "/dev/null" => writes.push(std::mem::take(word)),
                _ => {}
            }
            *target = Target::Word;
        }
        word.clear();
        *in_word = false;
    };

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    word.push(inner);
                }
            }
            '"' => {
                in_word = true;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => break,
                        '$' if chars.peek() == Some(&'(') => substitution(&mut chars, &mut word),
                        '\\' => match chars.next() {
                            Some(next @ ('$' | '`' | '"' | '\\')) => word.push(next),
                            Some('\n') => {}
                            Some(next) => {
                                word.push('\\');
                                word.push(next);
                            }
                            None => {}
                        },
                        _ => word.push(inner),
                    }
                }
            }
            '\\' => {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    in_word = true;
                    word.push(next);
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                // A command substitution stays inside its word.
                in_word = true;
                substitution(&mut chars, &mut word);
            }
            ' ' | '\t' => end_word(
                &mut words,
                &mut writes,
                &mut word,
                &mut in_word,
                &mut target,
            ),
            '>' | '<' => {
                // A redirection: a file descriptor before it goes, and
                // so does its target.
                if in_word && word.chars().all(|c| c.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    end_word(
                        &mut words,
                        &mut writes,
                        &mut word,
                        &mut in_word,
                        &mut target,
                    );
                }
                while matches!(chars.peek(), Some('>' | '<')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    while chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        chars.next();
                    }
                } else {
                    target = if c == '>' {
                        Target::Output
                    } else {
                        Target::Input
                    };
                }
            }
            ';' | '\n' | '&' | '|' | '(' | ')' | '{' | '}' => {
                end_word(
                    &mut words,
                    &mut writes,
                    &mut word,
                    &mut in_word,
                    &mut target,
                );
                target = Target::Word;
                let pipe = c == '|' && chars.peek() != Some(&'|');
                if matches!(c, '&' | '|') && matches!(chars.peek(), Some('&' | '|')) {
                    chars.next();
                }
                if !words.is_empty() {
                    out.push(Segment {
                        words: std::mem::take(&mut words),
                        piped,
                        writes: std::mem::take(&mut writes),
                    });
                }
                writes.clear();
                piped = pipe;
            }
            _ => {
                in_word = true;
                word.push(c);
            }
        }
    }
    end_word(
        &mut words,
        &mut writes,
        &mut word,
        &mut in_word,
        &mut target,
    );
    if !words.is_empty() {
        out.push(Segment {
            words,
            piped,
            writes,
        });
    }
    out
}

/// The positional arguments, skipping flags and the values of the
/// flags in `with_value`.
fn positionals<'a>(args: &'a [String], with_value: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if with_value.contains(&arg.as_str()) {
            iter.next();
        } else if arg == "--" {
            out.extend(iter.by_ref().map(String::as_str));
        } else if !arg.starts_with('-') || arg == "-" {
            out.push(arg.as_str());
        }
    }
    out
}

fn files(args: &[&str]) -> Vec<String> {
    args.iter()
        .filter(|arg| **arg != "-")
        .map(|arg| base(arg))
        .collect()
}

/// What one simple command does.
fn act(words: &[String], writes: &[String]) -> Act {
    // Wrappers and assignments say nothing about what runs.
    let mut words = words;
    loop {
        match words.first().map(String::as_str) {
            Some(word) if word.contains('=') && !word.starts_with('-') => words = &words[1..],
            Some("sudo" | "env" | "nice" | "time" | "command" | "exec" | "nohup" | "!") => {
                words = &words[1..]
            }
            Some("do" | "then" | "else") => words = &words[1..],
            Some("timeout") => words = words.get(2..).unwrap_or_default(),
            _ => break,
        }
    }
    let Some((program, args)) = words.split_first() else {
        return Act::Skip;
    };
    let name = program.rsplit('/').next().unwrap_or(program);
    let did = |doing, done, rest: String| Act::Did(doing, done, rest);
    // Text sent into a file is a write, whatever printed it.
    if matches!(name, "cat" | "echo" | "printf" | "tee") {
        let mut written: Vec<String> = writes.iter().map(|file| base(file)).collect();
        if name == "tee" {
            written.extend(files(&positionals(args, &[])));
        }
        if !written.is_empty() {
            return did("Writing", "Wrote", listed(&written));
        }
    }
    match name {
        "cd" | "pushd" | "popd" | "echo" | "printf" | "true" | "false" | "sleep" | "set"
        | "export" | "exit" | "wait" | ":" | "for" | "while" | "if" | "fi" | "done" | "esac"
        | "case" | "source" | "." | "trap" | "unset" | "local" | "read" => Act::Skip,
        "sed" => sed(args),
        "cat" | "head" | "tail" | "nl" | "less" | "more" | "bat" => {
            let named = files(&positionals(args, &["-n", "-c", "--lines", "--bytes"]));
            if named.is_empty() {
                Act::Skip
            } else {
                Act::Read {
                    files: named,
                    lines: None,
                }
            }
        }
        "grep" | "egrep" | "rg" | "ag" | "ack" => grep(args),
        "ls" | "tree" | "exa" | "eza" => {
            let named = files(&positionals(args, &["-I", "-L"]));
            did("Listing", "Listed", listed_or(&named, "the folder"))
        }
        "find" | "fd" | "locate" => did("Looking for files", "Looked for files", String::new()),
        "wc" => did(
            "Counting lines in",
            "Counted lines in",
            listed(&files(&positionals(args, &[]))),
        ),
        "stat" | "file" | "du" | "df" | "realpath" | "readlink" | "which" | "type" => did(
            "Checking",
            "Checked",
            listed_or(&files(&positionals(args, &["-c", "--format"])), name),
        ),
        "diff" | "cmp" => did(
            "Comparing",
            "Compared",
            listed(&files(&positionals(args, &[]))),
        ),
        "jq" | "yq" => {
            let named = files(
                positionals(args, &["--arg", "--argjson"])
                    .get(1..)
                    .unwrap_or_default(),
            );
            did("Reading", "Read", listed_or(&named, "JSON"))
        }
        "git" => git(args),
        "gh" => gh(args),
        "python" | "python3" | "node" | "deno" | "bun" | "ruby" | "perl" | "bash" | "sh"
        | "zsh" | "fish" => script(name, args),
        "sqlite3" => did(
            "Querying",
            "Queried",
            listed_or(
                &files(&first_of(&positionals(args, &["-separator", "-cmd"]))),
                "a database",
            ),
        ),
        "cargo" => build_step(
            args.first().map(String::as_str).unwrap_or_default(),
            "cargo",
        ),
        _ if name.ends_with("build.sh") => {
            build_step(args.first().map(String::as_str).unwrap_or("build"), name)
        }
        "npm" | "pnpm" | "yarn" => {
            let task = match args.first().map(String::as_str) {
                Some("run") => args.get(1).map(String::as_str).unwrap_or_default(),
                Some(task) => task,
                None => "",
            };
            build_step(task, name)
        }
        "make" | "just" => match args.first().map(String::as_str) {
            Some(target) if !target.starts_with('-') => build_step(target, name),
            _ => did("Running", "Ran", name.to_string()),
        },
        "pytest" | "jest" | "vitest" => did("Running the tests", "Ran the tests", String::new()),
        "curl" | "wget" => {
            let host = positionals(
                args,
                &[
                    "-o", "-H", "-d", "-X", "-u", "-A", "--data", "--header", "-O",
                ],
            )
            .into_iter()
            .find(|arg| arg.contains("://") || arg.contains('.'))
            .map(|url| {
                url.split("://")
                    .nth(1)
                    .unwrap_or(url)
                    .split('/')
                    .next()
                    .unwrap_or(url)
                    .to_string()
            })
            .unwrap_or_else(|| "a URL".into());
            did("Fetching from", "Fetched from", host)
        }
        "mkdir" => did(
            "Making",
            "Made",
            listed(&files(&positionals(args, &["-m"]))),
        ),
        "rm" | "rmdir" | "trash" => did(
            "Removing",
            "Removed",
            listed(&files(&positionals(args, &[]))),
        ),
        "cp" | "rsync" => did(
            "Copying",
            "Copied",
            listed(&files(&first_of(&positionals(args, &["-t"])))),
        ),
        "mv" => did(
            "Moving",
            "Moved",
            listed(&files(&first_of(&positionals(args, &["-t"])))),
        ),
        "touch" => did(
            "Creating",
            "Created",
            listed(&files(&positionals(args, &[]))),
        ),
        "chmod" | "chown" => did(
            "Changing permissions on",
            "Changed permissions on",
            listed(&files(positionals(args, &[]).get(1..).unwrap_or_default())),
        ),
        "ln" => did(
            "Linking",
            "Linked",
            listed(&files(&first_of(&positionals(args, &[])))),
        ),
        "ps" | "pgrep" | "top" | "htop" => did(
            "Checking running processes",
            "Checked running processes",
            String::new(),
        ),
        "kill" | "pkill" | "killall" => {
            did("Stopping a process", "Stopped a process", String::new())
        }
        "podman" | "docker" => match args.first().map(String::as_str) {
            Some("run") => did("Running a container", "Ran a container", String::new()),
            Some("build") => did("Building an image", "Built an image", String::new()),
            Some(sub) => did("Running", "Ran", format!("{name} {sub}")),
            None => did("Running", "Ran", name.to_string()),
        },
        "date" => did("Checking the date", "Checked the date", String::new()),
        _ => did("Running", "Ran", name.to_string()),
    }
}

fn first_of<'a>(args: &[&'a str]) -> Vec<&'a str> {
    args.first().copied().into_iter().collect()
}

fn listed_or(files: &[String], otherwise: &str) -> String {
    if files.is_empty() {
        otherwise.to_string()
    } else {
        listed(files)
    }
}

/// `sed -n 10,40p file` reads lines; `sed -i` edits.
fn sed(args: &[String]) -> Act {
    let mut script: Option<&str> = None;
    let mut rest = Vec::new();
    let mut editing = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg.starts_with("-i") || arg == "--in-place" {
            editing = true;
        } else if arg == "-e" || arg == "--expression" {
            script = script.or(iter.next().map(String::as_str));
        } else if arg.starts_with('-') {
        } else if script.is_none() {
            script = Some(arg);
        } else {
            rest.push(arg.as_str());
        }
    }
    let named = files(&rest);
    if editing {
        return Act::Did("Editing", "Edited", listed(&named));
    }
    if named.is_empty() {
        return Act::Skip;
    }
    let lines = script.and_then(|script| {
        let range = script.strip_suffix('p')?;
        let (from, to) = range.split_once(',').unwrap_or((range, range));
        let number = |text: &str| text.chars().all(|c| c.is_ascii_digit()) && !text.is_empty();
        (number(from) && (number(to) || to == "$")).then(|| {
            if from == to {
                from.to_string()
            } else if to == "$" {
                format!("{from} on")
            } else {
                format!("{from}\u{2013}{to}")
            }
        })
    });
    Act::Read {
        files: named,
        lines,
    }
}

fn grep(args: &[String]) -> Act {
    let with_value = [
        "-A",
        "-B",
        "-C",
        "-m",
        "-f",
        "-g",
        "-t",
        "-T",
        "--max-count",
        "--include",
        "--exclude",
        "--glob",
        "--type",
    ];
    let mut explicit = Vec::new();
    let mut iter = args.iter();
    let mut rest = Vec::new();
    while let Some(arg) = iter.next() {
        if arg == "-e" || arg == "--regexp" {
            if let Some(value) = iter.next() {
                explicit.push(value.as_str());
            }
        } else if with_value.contains(&arg.as_str()) {
            iter.next();
        } else if !arg.starts_with('-') {
            rest.push(arg.as_str());
        }
    }
    let (patterns, places): (Vec<&str>, &[&str]) = if explicit.is_empty() {
        match rest.split_first() {
            Some((first, places)) => (vec![*first], places),
            None => return Act::Did("Searching", "Searched", String::new()),
        }
    } else {
        (explicit, &rest)
    };
    Act::Search {
        patterns: patterns.into_iter().map(pattern).collect(),
        files: files(places),
    }
}

fn git(args: &[String]) -> Act {
    // Global options before the subcommand.
    let mut args = args;
    while let Some(first) = args.first() {
        match first.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" => args = args.get(2..).unwrap_or_default(),
            flag if flag.starts_with('-') => args = &args[1..],
            _ => break,
        }
    }
    let sub = args.first().map(String::as_str).unwrap_or_default();
    let rest = args.get(1..).unwrap_or_default();
    let did = |doing, done| Act::Did(doing, done, String::new());
    match sub {
        "status" => did("Checking git status", "Checked git status"),
        "log" | "shortlog" | "reflog" => did("Reading the git history", "Read the git history"),
        "show" => {
            let what = positionals(rest, &["--format", "--pretty"])
                .into_iter()
                .next()
                .map(|thing| match thing.split_once(':') {
                    Some((_, path)) if !path.is_empty() => base(path),
                    _ if thing.starts_with('$') => "a commit".into(),
                    _ => format!("commit {thing}"),
                })
                .unwrap_or_else(|| "the last commit".into());
            Act::Did("Looking at", "Looked at", what)
        }
        "diff" => did("Looking at the changes", "Looked at the changes"),
        "blame" => Act::Did(
            "Reading the history of",
            "Read the history of",
            listed(&files(&positionals(rest, &["-L"]))),
        ),
        "branch" if rest.iter().any(|arg| arg == "-D" || arg == "-d") => {
            did("Deleting a branch", "Deleted a branch")
        }
        "branch" => did("Checking branches", "Checked branches"),
        "fetch" => did("Fetching from the remote", "Fetched from the remote"),
        "pull" => did("Pulling", "Pulled"),
        "push" => did("Pushing", "Pushed"),
        "commit" => did("Committing", "Committed"),
        "add" => did("Staging changes", "Staged changes"),
        "checkout" | "switch" => did("Switching branch", "Switched branch"),
        "stash" => did("Stashing changes", "Stashed changes"),
        "rebase" => did("Rebasing", "Rebased"),
        "merge" => did("Merging", "Merged"),
        "cherry-pick" => did("Cherry-picking", "Cherry-picked"),
        "reset" | "restore" => did("Resetting files", "Reset files"),
        "tag" => did("Tagging", "Tagged"),
        "grep" => grep(rest),
        "ls-files" | "ls-tree" => did("Listing tracked files", "Listed tracked files"),
        "rev-parse" | "describe" | "merge-base" | "cat-file" | "config" | "remote" => {
            did("Checking the repo", "Checked the repo")
        }
        "worktree" => did("Managing worktrees", "Managed worktrees"),
        "" => did("Running git", "Ran git"),
        other => Act::Did("Running", "Ran", format!("git {other}")),
    }
}

fn gh(args: &[String]) -> Act {
    let area = args.first().map(String::as_str).unwrap_or_default();
    let action = args.get(1).map(String::as_str).unwrap_or_default();
    let number = args
        .get(2..)
        .unwrap_or_default()
        .iter()
        .find(|arg| arg.chars().all(|c| c.is_ascii_digit()) && !arg.is_empty())
        .map(|number| format!(" #{number}"))
        .unwrap_or_default();
    let thing = match area {
        "pr" => "PR",
        "issue" => "issue",
        "release" => "release",
        "run" => "CI run",
        "repo" => "repo",
        _ => "",
    };
    let plural = format!("{thing}s");
    let with = |text: &str| format!("{text}{number}");
    let the = if number.is_empty() {
        format!("the {thing}")
    } else {
        format!("{thing}{number}")
    };
    match (area, action) {
        ("api", _) => Act::Did("Asking GitHub", "Asked GitHub", String::new()),
        (_, "view" | "diff" | "checks" | "status") if !thing.is_empty() => {
            Act::Did("Looking at", "Looked at", the)
        }
        (_, "list") if !thing.is_empty() => Act::Did("Listing", "Listed", plural),
        (_, "create") if !thing.is_empty() => {
            let article = if thing == "issue" { "an" } else { "a" };
            Act::Did("Opening", "Opened", format!("{article} {thing}"))
        }
        (_, "edit") if !thing.is_empty() => Act::Did("Editing", "Edited", with(thing)),
        (_, "comment") if !thing.is_empty() => {
            Act::Did("Commenting on", "Commented on", with(thing))
        }
        (_, "merge") if !thing.is_empty() => Act::Did("Merging", "Merged", with(thing)),
        (_, "close") if !thing.is_empty() => Act::Did("Closing", "Closed", with(thing)),
        (_, "watch") if !thing.is_empty() => Act::Did("Watching", "Watched", with(thing)),
        _ => Act::Did(
            "Running",
            "Ran",
            format!("gh {area} {action}").trim().to_string(),
        ),
    }
}

/// An interpreter: the script it runs, or "a Python script" for one
/// given inline.
fn script(name: &str, args: &[String]) -> Act {
    let language = match name {
        "python" | "python3" => "Python",
        "node" | "deno" | "bun" => "JavaScript",
        "ruby" => "Ruby",
        "perl" => "Perl",
        _ => "shell",
    };
    let inline = args
        .iter()
        .any(|arg| arg == "-c" || arg == "-e" || arg == "-");
    let file = positionals(args, &["-m", "-W", "-X"])
        .into_iter()
        .find(|arg| *arg != "-");
    match file {
        Some(file) if !inline => Act::Did("Running", "Ran", base(file)),
        _ => Act::Did("Running", "Ran", format!("a {language} script")),
    }
}

/// Builds, tests and checks by their usual task names.
fn build_step(task: &str, tool: &str) -> Act {
    let did = |doing, done| Act::Did(doing, done, String::new());
    match task {
        "test" | "tests" | "nextest" => did("Running the tests", "Ran the tests"),
        "check" => did("Checking the build", "Checked the build"),
        "clippy" | "lint" => did("Running the linter", "Ran the linter"),
        "fmt" | "format" => did("Formatting the code", "Formatted the code"),
        "build" | "install" => did("Building", "Built"),
        "run" | "start" | "dev" => did("Starting the app", "Started the app"),
        "" => Act::Did("Running", "Ran", tool.to_string()),
        other => Act::Did("Running", "Ran", format!("{tool} {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::describe;

    fn done(command: &str) -> String {
        describe(command, false).unwrap_or_else(|| "(none)".into())
    }

    #[test]
    fn real_commands_read_as_words() {
        let cases = [
            (
                "cd /var/home/me/gertie && sed -n 5036,5140p gertie/src/chat.rs; grep -n \"fn maybe_extract_memory\\|fn settle\" gertie/src/chat.rs",
                "Read lines 5036\u{2013}5140 of chat.rs and searched chat.rs for \u{201c}fn maybe_extract_memory or fn settle\u{201d}",
            ),
            (
                "cd /var/home/me/gertie && git fetch -q; git branch --show-current; git status --short; git log --oneline -5 origin/main",
                "Fetched from the remote, checked branches, checked git status and 1 more step",
            ),
            (
                "cd /var/home/me/gertie && gh pr view 133 --json headRefName,baseRefName -q '\"\\(.headRefName)\"'",
                "Looked at PR #133",
            ),
            (
                "python3 -c \"\nimport sqlite3\nc=sqlite3.connect('x.db')\nprint(1)\"",
                "Ran a Python script",
            ),
            (
                "cd /x && python3 - <<'EOF'\np='a.rs'; s=open(p).read()\nEOF",
                "Ran a Python script",
            ),
            (
                "./scripts/build.sh test 2>&1 | grep -E \"^test result\" | sort",
                "Ran the tests",
            ),
            ("cat Cargo.toml", "Read Cargo.toml"),
            (
                "sed -n 1,40p a.rs; sed -n 80,90p b.rs",
                "Read a.rs and b.rs",
            ),
            ("ls -la gertie/src/", "Listed src"),
            (
                "rg -n 'TODO' -g '*.rs'",
                "Searched for \u{201c}TODO\u{201d}",
            ),
            (
                "grep -nE '| D[0-9]* | \\*\\*[^.]*' DESIGN.md",
                "Searched DESIGN.md for a pattern",
            ),
            (
                "grep -n x a/memory.rs b/memory.rs",
                "Searched memory.rs for \u{201c}x\u{201d}",
            ),
            ("frobnicate --all", "Ran frobnicate"),
            ("gh issue list --milestone 2.2", "Listed issues"),
            ("git show 42a51b0 --stat", "Looked at commit 42a51b0"),
            (
                "cd /x && cat > notes/brief.md <<'EOF'\nTask: things > stuff\nEOF",
                "Wrote brief.md",
            ),
            (
                "sed -n \"$(grep -n 'fn a' src/x.rs | cut -d: -f1),+12p\" src/x.rs",
                "Read x.rs",
            ),
            (
                "git add -A && git commit -q -m 'x' && git push -q",
                "Staged changes, committed and pushed",
            ),
            ("gh issue create --title t", "Opened an issue"),
            ("ls ~/.cargo/registry/src/*/", "Listed src"),
            (
                "./build.sh test > /tmp/t.log 2>&1; grep -E '^test result' /tmp/t.log",
                "Ran the tests and searched t.log for \u{201c}test result\u{201d}",
            ),
        ];
        for (command, expected) in cases {
            assert_eq!(done(command), expected, "{command}");
        }
    }

    #[test]
    fn running_steps_are_in_the_present() {
        assert_eq!(
            describe("sed -n 3,4p src/lib.rs", true).as_deref(),
            Some("Reading lines 3\u{2013}4 of lib.rs")
        );
    }

    #[test]
    fn nothing_to_say_is_none() {
        assert_eq!(describe("cd /tmp", false), None);
        assert_eq!(describe("", false), None);
        assert_eq!(describe("echo hi", false), None);
    }
}
