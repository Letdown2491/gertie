//! Whether a long turn is getting anywhere (#179). A turn with no round
//! limit of its own is looked at every [`STRETCH`] rounds: if enough of
//! them did something new, it goes on and nobody hears about it. If not,
//! the model is asked to change approach, and a second, shorter stretch
//! with nothing new pauses the turn, resumable.
//!
//! "New" is a call that worked and hadn't been made with the same
//! arguments this turn: an edit, another command, another part of a
//! file. A model can be busy without achieving much, which no count of
//! calls can see; the token limit is for that.

use crate::request::ToolCall;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Rounds between looks.
pub const STRETCH: usize = 60;
/// The stretch after the model was asked to change approach.
pub const SECOND_STRETCH: usize = 20;
/// One round in this many has to do something new. In months of real
/// turns the slowest 60 rounds managed three in four.
const NEW_IN: usize = 4;
/// A round that only waited (a job's poll, a sleep) counts as a quarter:
/// a slow build isn't a loop, and a dead one isn't watched forever.
const ROUND: usize = 4;
const WAIT: usize = 1;
/// A compacted history has lost what was read, so reading it again is
/// work, this many times at most.
const FRESH_AT_MOST: u8 = 3;

pub(crate) const ASK: &str = "[gertie: most of your recent tool calls repeated ones you had \
     already made this turn, so the work looks stuck. Say in one line what is blocking you, then \
     take a different approach and carry on with the task. If only the user can unblock it, ask \
     them.]";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Go,
    Ask,
    Pause,
}

#[derive(Default)]
pub(crate) struct Progress {
    /// Each call made: the compaction it last counted in, and how often
    /// it counted.
    calls: HashMap<u64, (u32, u8)>,
    compactions: u32,
    /// The stretch so far, in quarters of a round.
    quarters: usize,
    new_rounds: usize,
    asked: bool,
    round_new: bool,
    round_worked: bool,
}

/// Whether a call only waited: a look at a background job, or a command
/// that sleeps.
pub(crate) fn waits(call: &ToolCall) -> bool {
    call.name == "job"
        || (call.name == "bash"
            && crate::failures::call_key(call)
                .split(|c: char| c.is_whitespace() || c == ';' || c == '(')
                .any(|word| word == "sleep"))
}

pub(crate) fn fingerprint(parts: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

impl Progress {
    pub fn record(&mut self, call: &ToolCall, worked: bool) {
        let waits = waits(call);
        self.round_worked |= !waits;
        if !worked || waits {
            return;
        }
        let now = self.compactions;
        let entry = self
            .calls
            .entry(fingerprint(&[&call.name, &call.arguments]));
        let new = match entry {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((now, 1));
                true
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let (counted_in, times) = slot.get_mut();
                let again = *counted_in < now && *times < FRESH_AT_MOST;
                if again {
                    *counted_in = now;
                    *times += 1;
                }
                again
            }
        };
        self.round_new |= new;
    }

    pub fn compacted(&mut self) {
        self.compactions += 1;
    }

    /// The user said something: whatever came before, this is new.
    pub fn steered(&mut self) {
        self.asked = false;
        self.quarters = 0;
        self.new_rounds = 0;
    }

    /// The rounds of the stretch now being counted.
    pub fn stretch(&self) -> usize {
        if self.asked { SECOND_STRETCH } else { STRETCH }
    }

    pub fn end_round(&mut self) -> Verdict {
        let new = std::mem::take(&mut self.round_new);
        let worked = std::mem::take(&mut self.round_worked);
        self.new_rounds += usize::from(new);
        self.quarters += if worked { ROUND } else { WAIT };
        let stretch = self.stretch();
        if self.quarters < stretch * ROUND {
            return Verdict::Go;
        }
        let moving = self.new_rounds * NEW_IN >= stretch;
        self.quarters = 0;
        self.new_rounds = 0;
        let asked = std::mem::replace(&mut self.asked, !moving);
        match (moving, asked) {
            (true, _) => Verdict::Go,
            (false, false) => Verdict::Ask,
            (false, true) => Verdict::Pause,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: arguments.to_string(),
        }
    }

    fn read(offset: usize) -> ToolCall {
        call(
            "read_file",
            serde_json::json!({"path": "a", "offset": offset}),
        )
    }

    /// Rounds until something other than Go, up to `limit`.
    fn run(
        progress: &mut Progress,
        limit: usize,
        at: impl Fn(usize) -> ToolCall,
    ) -> (usize, Verdict) {
        for round in 1..=limit {
            progress.record(&at(round), true);
            match progress.end_round() {
                Verdict::Go => {}
                other => return (round, other),
            }
        }
        (limit, Verdict::Go)
    }

    #[test]
    fn new_work_never_stops_and_circles_do() {
        let mut progress = Progress::default();
        assert_eq!(run(&mut progress, 1_000, read), (1_000, Verdict::Go));

        // The same five files, over and over.
        let mut progress = Progress::default();
        assert_eq!(
            run(&mut progress, 1_000, |n| read(n % 5)),
            (60, Verdict::Ask)
        );
        assert_eq!(
            run(&mut progress, 1_000, |n| read(n % 5)),
            (20, Verdict::Pause)
        );

        // Asked, then moving again: back to the long stretch.
        let mut progress = Progress::default();
        run(&mut progress, 60, |n| read(n % 5));
        assert_eq!(run(&mut progress, 20, |n| read(n + 100)).1, Verdict::Go);
        assert_eq!(
            run(&mut progress, 1_000, |n| read(n % 5)),
            (60, Verdict::Ask)
        );

        // One edit to every three checks is enough.
        let mut progress = Progress::default();
        let mixed = |n: usize| {
            if n.is_multiple_of(4) {
                read(n)
            } else {
                read(0)
            }
        };
        assert_eq!(run(&mut progress, 1_000, mixed).1, Verdict::Go);
    }

    #[test]
    fn failures_are_not_progress_and_waiting_is_patient() {
        let mut progress = Progress::default();
        for round in 1..60 {
            progress.record(&read(round), false);
            assert_eq!(progress.end_round(), Verdict::Go);
        }
        progress.record(&read(60), false);
        assert_eq!(progress.end_round(), Verdict::Ask);

        let mut progress = Progress::default();
        let poll = |_| call("job", serde_json::json!({"id": 1, "wait": 300}));
        assert_eq!(run(&mut progress, 1_000, poll), (240, Verdict::Ask));
        assert!(waits(&call(
            "bash",
            serde_json::json!({"command": "sleep 30; gh run view"})
        )));
        assert!(!waits(&call(
            "bash",
            serde_json::json!({"command": "grep sleepy a"})
        )));
    }

    /// Reading a file again after a compaction is work, but not for ever.
    #[test]
    fn a_compaction_forgives_rereading_a_few_times() {
        let mut progress = Progress::default();
        let mut asked_at = None;
        for round in 0..600 {
            if round % 30 == 0 {
                progress.compacted();
            }
            progress.record(&read(round % 10), true);
            if progress.end_round() != Verdict::Go {
                asked_at = Some(round + 1);
                break;
            }
        }
        assert_eq!(asked_at, Some(120));
    }
}
