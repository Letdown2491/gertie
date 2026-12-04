//! The provider log (#91): stalls, retries and failures, and each
//! reply's timing, one line each, so a turn that went quiet or slow
//! can be explained afterwards. Off until the app names a file; never
//! holds a key, a prompt or a reply.

use crate::Endpoint;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// The log's size cap: past it, the file starts over.
const MAX_BYTES: u64 = 256 * 1024;

static PATH: OnceLock<PathBuf> = OnceLock::new();
static WRITE: Mutex<()> = Mutex::new(());

/// Names the log file. The first call wins.
pub fn set_path(path: PathBuf) {
    let _ = PATH.set(path);
}

/// Appends one line: time, endpoint, model, what happened.
pub(crate) fn record(endpoint: &Endpoint, what: &str) {
    let Some(path) = PATH.get() else {
        return;
    };
    let _held = WRITE.lock();
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = std::fs::remove_file(path);
    }
    let what = what.replace('\n', " ");
    let line = format!(
        "{} {} {} {}\n",
        timestamp(),
        endpoint.name,
        endpoint.model,
        gertie_core::text::prefix_chars(&what, 400)
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Where a reply's time went, as the log line says it: how long until
/// the endpoint first said anything, how long it spent reasoning, when
/// the answer (text or a tool call) began, and when it ended. A slow
/// turn reads as the endpoint queueing, the model thinking, or a long
/// answer, each with its number.
pub(crate) struct Timing {
    started: std::time::Instant,
    first_heard: Option<std::time::Duration>,
    reasoning: Option<(std::time::Duration, std::time::Duration)>,
    answer: Option<std::time::Duration>,
    usage: Option<(u64, u64, u64)>,
}

impl Timing {
    pub(crate) fn start() -> Self {
        Timing {
            started: std::time::Instant::now(),
            first_heard: None,
            reasoning: None,
            answer: None,
            usage: None,
        }
    }

    pub(crate) fn saw(&mut self, event: &gertie_core::Event) {
        use gertie_core::Event;
        let now = self.started.elapsed();
        match event {
            Event::Started => return,
            Event::Reasoning { .. } if self.answer.is_none() => {
                let (from, _) = self.reasoning.unwrap_or((now, now));
                self.reasoning = Some((from, now));
            }
            Event::Token { .. } | Event::ToolCall { .. } | Event::CallWriting { .. } => {
                self.answer.get_or_insert(now);
            }
            Event::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
            } => self.usage = Some((*input_tokens, *cached_input_tokens, *output_tokens)),
            _ => {}
        }
        self.first_heard.get_or_insert(now);
    }

    pub(crate) fn line(&self) -> String {
        let secs = |at: std::time::Duration| format!("{:.1}s", at.as_secs_f64());
        let mut parts = vec![format!(
            "first byte {}",
            self.first_heard.map_or("never".into(), secs)
        )];
        if let Some((from, to)) = self.reasoning {
            parts.push(format!("reasoning {}", secs(to.saturating_sub(from))));
        }
        if let Some(answer) = self.answer {
            parts.push(format!("answer began {}", secs(answer)));
        }
        parts.push(format!("done {}", secs(self.started.elapsed())));
        if let Some((input, cached, output)) = self.usage {
            parts.push(format!("{input} in ({cached} cached), {output} out"));
        }
        format!("reply: {}", parts.join(", "))
    }
}

/// The last `count` lines of the log at `path`, oldest first.
pub fn tail(path: &std::path::Path, count: usize) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// UTC, to the second.
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to a calendar date (Howard Hinnant's method).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line per record, no newlines inside, and tail reads the
    /// last few back. The only test that names the log file: the path
    /// is set once per process.
    #[test]
    fn records_append_and_tail_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("providers.log");
        set_path(path.clone());
        if PATH.get() != Some(&path) {
            return; // another test in this process set it first
        }
        let endpoint = Endpoint {
            name: "ppq".into(),
            base_url: "https://x".into(),
            model: "glm".into(),
            api_key: Some("secret".into()),
            context_window: None,
            vision: true,
            wire: crate::Wire::OpenAI,
            stall_timeout: None,
            reasoning_effort: None,
        };
        record(&endpoint, "stalled: no reply\nfrom ppq");
        record(&endpoint, "attempt 2 of 3: 502");
        let lines = tail(&path, 5);
        assert!(lines.len() >= 2, "{lines:?}");
        let last_two = &lines[lines.len() - 2..];
        assert!(
            last_two[0].ends_with("ppq glm stalled: no reply from ppq"),
            "{last_two:?}"
        );
        assert!(last_two[1].ends_with("ppq glm attempt 2 of 3: 502"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret"));
    }

    #[test]
    fn dates_come_out_right() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_422), (2025, 11, 30));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    /// A reply's line names each phase it had, and only those.
    #[test]
    fn a_reply_says_where_its_time_went() {
        use gertie_core::Event;
        let mut timing = Timing::start();
        timing.saw(&Event::Started);
        assert!(timing.line().contains("first byte never"));
        timing.saw(&Event::Heard);
        timing.saw(&Event::Reasoning { delta: "hm".into() });
        timing.saw(&Event::Token { delta: "ok".into() });
        timing.saw(&Event::Reasoning {
            delta: "late".into(),
        });
        timing.saw(&Event::Usage {
            input_tokens: 57_015,
            output_tokens: 12,
            cached_input_tokens: 51_776,
        });
        let line = timing.line();
        for part in [
            "reply: first byte ",
            "reasoning ",
            "answer began ",
            "done ",
            "57015 in (51776 cached), 12 out",
        ] {
            assert!(line.contains(part), "{part} missing: {line}");
        }
        let mut plain = Timing::start();
        plain.saw(&Event::Token { delta: "ok".into() });
        assert!(!plain.line().contains("reasoning"), "{}", plain.line());
    }
}
