//! Background jobs (#177): a long command the bash tool starts and the
//! `job` tool reports on.
//!
//! A foreground bash call stops at its timeout (300s at most), which a
//! cold build or a full test suite outruns. Before jobs the model
//! backgrounded with `nohup … &` and polled with `pgrep -f`, which
//! matches the polling shell itself and so always says "still running".
//! Here the tool owns the process: it knows when it ended and how.
//!
//! Jobs live for the app, not the call: they are kept in one registry
//! for the process (a settings save rebuilds every chat's tools, and a
//! running build must not die with them), scoped by workspace root, and
//! stopped together when the app quits ([`stop_all`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use gertie_core::{Tool, ToolResult};
use serde::Deserialize;

use crate::{Drain, blocking_cancellable, kill_group, parse, spawn_shell};

/// The longest one `job` call waits for a job to end before it answers
/// "still running". The model can call again.
const MAX_WAIT_SECS: u64 = 300;

/// Lines of output a report shows, from the end: a build's verdict is
/// at its end.
const TAIL_LINES: usize = 60;

/// Finished jobs kept for reports. Running jobs are never dropped.
const KEEP_FINISHED: usize = 20;

/// Jobs that may run at once, across the app: a model that keeps
/// starting builds is told to wait for one instead.
const MAX_RUNNING: usize = 16;

/// How a started job's result opens: the chat reads it to say the
/// command is running, not that it passed.
pub const STARTED: &str = "Started job ";

struct Job {
    root: PathBuf,
    command: String,
    started: Instant,
    child: Mutex<std::process::Child>,
    /// Exit status and when it was seen, once the job has ended.
    ended: Mutex<Option<(std::process::ExitStatus, Instant)>>,
    stopped: std::sync::atomic::AtomicBool,
    output: Drain,
}

impl Job {
    /// The exit status, if it has ended. Looks without reaping: the
    /// ended shell keeps its process group's number from being given to
    /// anyone else, so a later stop can only reach this job's own.
    fn poll(&self) -> Option<std::process::ExitStatus> {
        let mut ended = self.ended.lock().unwrap();
        if ended.is_none()
            && let Some(status) = peek(&mut self.child.lock().unwrap())
        {
            *ended = Some((status, Instant::now()));
        }
        ended.map(|(status, _)| status)
    }

    /// Whether the command ended but something it started lives on (a
    /// server it left running with `&`).
    fn left_running(&self) -> bool {
        self.poll().is_some() && group_lives(self.child.lock().unwrap().id())
    }

    /// Ends the job and whatever it left running.
    fn stop(&self) {
        if self.poll().is_some() {
            if self.left_running() {
                kill_group(&mut self.child.lock().unwrap());
            }
            return;
        }
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // The child's lock goes before `ended`'s is taken: `poll` takes
        // them the other way round.
        let status = {
            let mut child = self.child.lock().unwrap();
            kill_group(&mut child);
            child.try_wait()
        };
        if let Ok(Some(status)) = status {
            self.ended
                .lock()
                .unwrap()
                .get_or_insert((status, Instant::now()));
        }
    }

    fn report(&self, id: u32) -> String {
        let command = short(&self.command, 120);
        let head = match *self.ended.lock().unwrap() {
            None => format!(
                "job {id}: still running after {}: `{command}`",
                elapsed(self.started.elapsed())
            ),
            Some((status, at)) => {
                let how = if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    "stopped".to_string()
                } else {
                    match status.code() {
                        Some(0) => "finished, exit 0".to_string(),
                        Some(code) => format!("FAILED, exit {code}"),
                        None => format!("ended by a signal ({status})"),
                    }
                };
                format!(
                    "job {id}: {how} after {}: `{command}`",
                    elapsed(at.duration_since(self.started))
                )
            }
        };
        let head = if self.left_running() {
            format!("{head}\n(something it started is still running; `stop: true` ends it)")
        } else {
            head
        };
        let output = self.output.text();
        let lines: Vec<&str> = output.trim_end().lines().collect();
        if lines.is_empty() {
            return format!("{head}\n(no output yet)");
        }
        let skipped = lines.len().saturating_sub(TAIL_LINES);
        let tail = lines[skipped..].join("\n");
        let mut text = head;
        if skipped > 0 {
            text.push_str(&format!("\n… [{skipped} earlier lines not shown]"));
        }
        text.push('\n');
        text.push_str(&tail);
        crate::limit(text)
    }
}

/// How the child ended, left unreaped; None while it runs.
fn peek(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    // SAFETY: waitid fills the zeroed struct for our own child; WNOWAIT
    // leaves it waitable, so `Child` still reaps it later.
    let info = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if libc::waitid(libc::P_PID, child.id(), &mut info, flags) != 0 {
            // Already reaped (a stop did): `Child` kept the status.
            return child.try_wait().ok().flatten();
        }
        info
    };
    // SAFETY: waitid wrote a child-status record, or left zeroes.
    let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
    if pid == 0 {
        return None;
    }
    Some(std::process::ExitStatus::from_raw(
        if info.si_code == libc::CLD_EXITED {
            (status & 0xff) << 8
        } else {
            status & 0x7f
        },
    ))
}

/// Whether the process group has a live member (zombies don't count).
fn group_lives(group: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        // "pid (name) state ppid pgrp …": the name may hold anything,
        // so read past its last parenthesis.
        std::fs::read_to_string(entry.path().join("stat")).is_ok_and(|stat| {
            let rest = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
            let mut fields = rest.split_whitespace();
            let state = fields.next();
            let pgrp = fields.nth(1).and_then(|field| field.parse::<u32>().ok());
            pgrp == Some(group) && !matches!(state, Some("Z" | "X"))
        })
    })
}

static JOBS: LazyLock<Mutex<BTreeMap<u32, Arc<Job>>>> = LazyLock::new(Default::default);
static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Starts `command` as a job in `root` and says how to follow it. Its
/// stderr joins its stdout, so the report reads in the order it came.
pub(crate) fn start(
    root: &Path,
    sandbox: Option<&crate::sandbox::Sandbox>,
    command: &str,
) -> ToolResult {
    let running = JOBS
        .lock()
        .unwrap()
        .values()
        .filter(|job| job.poll().is_none())
        .count();
    if running >= MAX_RUNNING {
        return Err(format!(
            "bash: {running} background jobs are already running, the most at once. Wait \
             for one or stop it with the job tool."
        ));
    }
    let script = format!("exec 2>&1\n{command}");
    let mut child = spawn_shell(root, sandbox, &script, false)?;
    let output = Drain::start(child.stdout.take());
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let job = Arc::new(Job {
        root: root.to_path_buf(),
        command: command.to_string(),
        started: Instant::now(),
        child: Mutex::new(child),
        ended: Mutex::new(None),
        stopped: std::sync::atomic::AtomicBool::new(false),
        output,
    });
    let mut jobs = JOBS.lock().unwrap();
    jobs.insert(id, job);
    prune(&mut jobs);
    Ok(format!(
        "{STARTED}{id} in the background. Call the job tool with id {id} and a \
         wait (seconds) to wait for it and see its output; it has no timeout, and \
         `stop: true` ends it."
    ))
}

/// Drops the oldest finished jobs past [`KEEP_FINISHED`], but never one
/// that left something running: quitting must still end that.
fn prune(jobs: &mut BTreeMap<u32, Arc<Job>>) {
    let finished: Vec<u32> = jobs
        .iter()
        .filter(|(_, job)| job.poll().is_some())
        .map(|(id, _)| *id)
        .collect();
    if finished.len() <= KEEP_FINISHED {
        return;
    }
    let finished: Vec<u32> = finished
        .into_iter()
        .filter(|id| !jobs[id].left_running())
        .collect();
    for id in finished
        .iter()
        .take(finished.len().saturating_sub(KEEP_FINISHED))
    {
        if let Some(job) = jobs.remove(id) {
            // Ended already, so this only clears its zombie.
            let _ = job.child.lock().unwrap().try_wait();
        }
    }
}

/// Stops every job and what it left running: the app is quitting, and a job must not
/// outlive the app that can report on it.
pub fn stop_all() {
    let jobs: Vec<Arc<Job>> = JOBS.lock().unwrap().values().cloned().collect();
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|job| std::thread::spawn(move || job.stop()))
        .collect();
    for handle in handles {
        let _ = handle.join();
    }
}

fn find(root: &Path, id: u32) -> Result<Arc<Job>, String> {
    JOBS.lock()
        .unwrap()
        .get(&id)
        .filter(|job| job.root == root)
        .cloned()
        .ok_or_else(|| format!("job: no job {id} in this workspace"))
}

fn list(root: &Path) -> String {
    let jobs: Vec<(u32, Arc<Job>)> = JOBS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, job)| job.root == root)
        .map(|(id, job)| (*id, job.clone()))
        .collect();
    if jobs.is_empty() {
        return "No jobs in this workspace.".into();
    }
    jobs.iter()
        .map(|(id, job)| {
            job.poll();
            job.report(*id)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn short(text: &str, cap: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() <= cap && !text.contains('\n') {
        return line.to_string();
    }
    let cut: String = line.chars().take(cap).collect();
    format!("{cut}…")
}

/// The `job` tool: report on, wait for, or stop a background job.
pub struct JobTool {
    root: PathBuf,
}

impl JobTool {
    pub fn new(root: &Path) -> Self {
        Self { root: root.into() }
    }
}

#[derive(Deserialize)]
struct JobArgs {
    #[serde(default)]
    id: Option<u32>,
    #[serde(default)]
    wait: Option<u64>,
    #[serde(default)]
    stop: bool,
}

impl Tool for JobTool {
    fn name(&self) -> &'static str {
        "job"
    }

    /// It only reads the registry, or stops a job you approved.
    fn alongside(&self) -> bool {
        true
    }

    fn terse_description(&self) -> String {
        "Report on, wait for, or stop a background bash job.".into()
    }

    fn description(&self) -> String {
        "Report on a background job started by bash with `background: true`: \
         whether it is still running, its exit status once it ends, and the \
         end of its output. Give `wait` (seconds, up to 300) to wait for it \
         to finish instead of sleeping and polling; the call returns as soon \
         as it ends. `stop: true` ends it. With no id, lists this \
         workspace's jobs."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer", "description": "the job id bash returned; leave out to list jobs"},
                "wait": {"type": "integer", "description": "seconds to wait for the job to end before answering (up to 300, default 0)"},
                "stop": {"type": "boolean", "description": "stop the job"}
            }
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking_cancellable(move |cancelled| {
            let args: JobArgs = parse(&arguments, "job")?;
            let Some(id) = args.id else {
                return Ok(list(&root));
            };
            let job = find(&root, id)?;
            if args.stop {
                job.stop();
                return Ok(job.report(id));
            }
            let wait = Duration::from_secs(args.wait.unwrap_or(0).min(MAX_WAIT_SECS));
            let deadline = Instant::now() + wait;
            while job.poll().is_none()
                && Instant::now() < deadline
                && !cancelled.load(std::sync::atomic::Ordering::SeqCst)
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            if job.poll().is_some() {
                // Let the last of the output land before reporting.
                let grace = Instant::now() + Duration::from_millis(400);
                while !job.output.done() && Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(job.report(id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(tool: &dyn Tool, arguments: serde_json::Value) -> ToolResult {
        gertie_core::testing::block_on(tool.run(&arguments.to_string()))
    }

    fn started_id(text: &str) -> u32 {
        text.split_whitespace()
            .nth(2)
            .and_then(|word| word.parse().ok())
            .unwrap_or_else(|| panic!("no job id in {text:?}"))
    }

    /// #177: a background run returns at once, and a wait reports the
    /// real end: exit status and output, stderr included, in order.
    #[test]
    fn a_job_reports_how_it_ended_and_what_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let bash = crate::Bash::new(dir.path().into());
        let jobs = JobTool::new(dir.path());
        let begun = Instant::now();
        let started = run(
            &bash,
            serde_json::json!({"command": "echo one; sleep 1; echo two >&2; exit 3", "background": true}),
        )
        .unwrap();
        assert!(begun.elapsed() < Duration::from_secs(1), "{started}");
        let id = started_id(&started);

        let report = run(&jobs, serde_json::json!({"id": id, "wait": 30})).unwrap();
        assert!(report.contains("FAILED, exit 3"), "{report}");
        assert!(report.contains("one\ntwo"), "{report}");
    }

    /// The pgrep trap this replaces: a job that has ended says so, it
    /// is never "still running" once it is done.
    #[test]
    fn a_finished_job_is_never_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let bash = crate::Bash::new(dir.path().into());
        let jobs = JobTool::new(dir.path());
        let id = started_id(
            &run(
                &bash,
                serde_json::json!({"command": "true", "background": true}),
            )
            .unwrap(),
        );
        let report = run(&jobs, serde_json::json!({"id": id, "wait": 30})).unwrap();
        assert!(report.contains("finished, exit 0"), "{report}");
        let listed = run(&jobs, serde_json::json!({})).unwrap();
        assert!(listed.contains(&format!("job {id}: finished")), "{listed}");
    }

    /// A short wait answers "still running", and a stop ends the job and
    /// what it started.
    #[test]
    fn a_job_can_be_waited_on_briefly_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let bash = crate::Bash::new(dir.path().into());
        let jobs = JobTool::new(dir.path());
        let command = format!("(sleep 2 && touch {}) & sleep 30", marker.display());
        let id = started_id(
            &run(
                &bash,
                serde_json::json!({"command": command, "background": true}),
            )
            .unwrap(),
        );
        let report = run(&jobs, serde_json::json!({"id": id, "wait": 1})).unwrap();
        assert!(report.contains("still running"), "{report}");

        let stopped = run(&jobs, serde_json::json!({"id": id, "stop": true})).unwrap();
        assert!(stopped.contains("stopped"), "{stopped}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "a job's child outlived the stop");
    }

    /// A server left behind with `&` is named in the report, and a stop
    /// ends it although the command itself is long done.
    #[test]
    fn what_a_finished_job_left_running_is_said_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let bash = crate::Bash::new(dir.path().into());
        let jobs = JobTool::new(dir.path());
        let command = format!(
            "(sleep 3 && touch {}) >/dev/null 2>&1 & exit 4",
            marker.display()
        );
        let id = started_id(
            &run(
                &bash,
                serde_json::json!({"command": command, "background": true}),
            )
            .unwrap(),
        );
        let report = run(&jobs, serde_json::json!({"id": id, "wait": 30})).unwrap();
        assert!(report.contains("FAILED, exit 4"), "{report}");
        assert!(report.contains("still running; `stop"), "{report}");

        let stopped = run(&jobs, serde_json::json!({"id": id, "stop": true})).unwrap();
        assert!(!stopped.contains("still running"), "{stopped}");
        assert!(stopped.contains("FAILED, exit 4"), "{stopped}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "it outlived the stop");
    }

    /// Jobs are per workspace: another root can't see or stop them.
    #[test]
    fn another_workspace_cannot_see_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let bash = crate::Bash::new(dir.path().into());
        let id = started_id(
            &run(
                &bash,
                serde_json::json!({"command": "sleep 5", "background": true}),
            )
            .unwrap(),
        );
        let elsewhere = JobTool::new(other.path());
        let error = run(&elsewhere, serde_json::json!({"id": id, "stop": true})).unwrap_err();
        assert!(error.contains("no job"), "{error}");
        find(dir.path(), id).unwrap().stop();
    }
}
