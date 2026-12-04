//! The timing log (#91, #135): one line per event worth explaining
//! later, written by the provider layer (each reply's timing, stalls,
//! retries) and by the loop (slow tools, waits on the user, turn
//! bounds), so one file shows where a slow turn's time went. Off until
//! the app names a file; never holds a key, a prompt or a reply.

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

/// The file in force, once named.
pub fn path() -> Option<&'static PathBuf> {
    PATH.get()
}

/// Appends one line: time, who, what happened.
pub fn record(subject: &str, what: &str) {
    let Some(path) = PATH.get() else {
        return;
    };
    let _held = WRITE.lock();
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = std::fs::remove_file(path);
    }
    let what = what.replace('\n', " ");
    let line = format!(
        "{} {subject} {}\n",
        timestamp(),
        crate::text::prefix_chars(&what, 400)
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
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

    #[test]
    fn dates_come_out_right() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_422), (2025, 11, 30));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }
}
