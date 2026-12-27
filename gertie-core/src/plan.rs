//! The plan (#69): what the model intends to do, as steps the person
//! can see and change while it works. The model writes it through the
//! `plan` tool, the person edits it in the window, and both meet here:
//! a rewrite by the model never undoes an edit.

use serde::{Deserialize, Serialize};

/// The tool's name. The loop answers it, like `ask_user`.
pub const PLAN_TOOL: &str = "plan";
const MAX_STEPS: usize = 40;
const MAX_TEXT: usize = 240;
/// How the answer to a plan opens while the person has not said go.
pub(crate) const NOT_STARTED: &str = "not started";
/// How an edit's message opens: a note from Gertie, not the person's
/// request, so compaction never takes it for what the turn is about.
const EDIT_OPEN: &str = "[gertie: the user edited the plan] ";
const EDIT_THEN: &str = "\n\nThe plan as it stands, with the edit in it:\n";
const EDIT_CLOSE: &str = "\n[end of plan]";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    #[default]
    #[serde(alias = "pending", alias = "to do", alias = "to_do")]
    Todo,
    #[serde(alias = "in_progress")]
    Doing,
    #[serde(alias = "completed")]
    Done,
    Blocked,
}

impl StepState {
    pub fn words(self) -> &'static str {
        match self {
            StepState::Todo => "to do",
            StepState::Doing => "doing",
            StepState::Done => "done",
            StepState::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// Its name across rewrites and moves; positions change.
    pub id: u32,
    pub text: String,
    #[serde(default)]
    pub state: StepState,
    #[serde(default)]
    pub note: Option<String>,
    /// The person added it.
    #[serde(default)]
    pub yours: bool,
    /// The person crossed it out.
    #[serde(default)]
    pub crossed: bool,
    /// The model's wording, before the person changed it.
    #[serde(default)]
    pub was: Option<String>,
    /// The tool calls made while it was the step being worked on.
    #[serde(default)]
    pub calls: Vec<String>,
}

impl Step {
    fn goes_by(&self, text: &str) -> bool {
        same(&self.text, text) || self.was.as_deref().is_some_and(|was| same(was, text))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub headline: String,
    pub steps: Vec<Step>,
    /// Work on it may begin: the person said so, or the mode never asks.
    #[serde(default)]
    pub started: bool,
    #[serde(default)]
    next_id: u32,
    /// Edits the model has not been told about yet, oldest first.
    #[serde(default)]
    unseen: Vec<String>,
}

/// The tool's arguments: the whole plan, every time.
#[derive(Deserialize)]
struct Written {
    #[serde(default)]
    headline: String,
    #[serde(default)]
    steps: Vec<WrittenStep>,
}

#[derive(Deserialize)]
struct WrittenStep {
    #[serde(default)]
    id: Option<u32>,
    text: String,
    #[serde(default)]
    state: StepState,
    #[serde(default)]
    note: Option<String>,
}

/// One change the person made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Add(String),
    Reword {
        id: u32,
        text: String,
    },
    /// Crosses a step out, or puts it back.
    Cross {
        id: u32,
        out: bool,
    },
    /// Moves a step to where `before` is, or to the end.
    Move {
        id: u32,
        before: Option<u32>,
    },
}

fn same(a: &str, b: &str) -> bool {
    let plain = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches('.')
            .to_lowercase()
    };
    plain(a) == plain(b)
}

/// One line, no invisible characters, no longer than a step should be.
fn tidy(text: &str) -> String {
    let line = crate::strip_invisible(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    crate::text::ellipsize(&line, MAX_TEXT)
}

fn parse(arguments: &str) -> Result<Written, String> {
    let mut written: Written = serde_json::from_str(arguments).map_err(|error| {
        format!("plan: bad arguments ({error}); a state is todo, doing, done or blocked")
    })?;
    written.headline = tidy(&written.headline);
    for step in &mut written.steps {
        step.text = tidy(&step.text);
        step.note = step
            .note
            .as_deref()
            .map(tidy)
            .filter(|note| !note.is_empty());
    }
    written.steps.retain(|step| !step.text.is_empty());
    if written.steps.is_empty() {
        return Err("plan: give at least one step".into());
    }
    if written.steps.len() > MAX_STEPS {
        return Err(format!(
            "plan: {} steps is too many to follow; use {MAX_STEPS} or fewer",
            written.steps.len()
        ));
    }
    Ok(written)
}

impl Plan {
    pub fn step(&self, id: u32) -> Option<&Step> {
        self.steps.iter().find(|step| step.id == id)
    }

    /// The step being worked on.
    pub fn doing(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|step| step.state == StepState::Doing && !step.crossed)
    }

    /// `(done, all)`, crossed-out steps left out.
    pub fn count(&self) -> (usize, usize) {
        let live = || self.steps.iter().filter(|step| !step.crossed);
        (
            live().filter(|step| step.state == StepState::Done).count(),
            live().count(),
        )
    }

    pub fn finished(&self) -> bool {
        let (done, all) = self.count();
        done == all
    }

    /// The plan a transcript leaves, from its calls as `(name, id,
    /// arguments, result)`: for a fork or a rewind, whose saved plan
    /// belongs to the conversation it left. What the person did to the
    /// steps of `kept`, that saved plan, stays done.
    pub fn replay<'a>(
        kept: Option<&Plan>,
        calls: impl IntoIterator<Item = (&'a str, &'a str, &'a str, &'a str)>,
    ) -> Option<Plan> {
        let plan = PlanHandle::default();
        let mut theirs = kept.cloned().unwrap_or_default();
        theirs.started = false;
        // Still to be told, but not what these calls were written behind.
        let unseen = std::mem::take(&mut theirs.unseen);
        theirs.steps.retain_mut(|step| {
            step.state = StepState::Todo;
            step.calls.clear();
            step.yours || step.crossed || step.was.is_some()
        });
        for (name, id, arguments, result) in calls {
            if name != PLAN_TOOL {
                plan.note_call(id);
                continue;
            }
            if plan.get().is_none() && !theirs.steps.is_empty() {
                plan.set(Some(std::mem::take(&mut theirs)));
            }
            if plan.write(arguments).is_ok() && !result.starts_with(NOT_STARTED) {
                plan.start();
            }
        }
        let mut plan = plan.get()?;
        plan.unseen = unseen;
        Some(plan)
    }

    /// The plan in words, for the model and for `gertie run`.
    pub fn describe(&self) -> String {
        let mut out = if self.headline.is_empty() {
            String::new()
        } else {
            format!("{}\n", self.headline)
        };
        for step in &self.steps {
            let state = if step.crossed {
                "crossed out by the user, don't do it"
            } else {
                step.state.words()
            };
            out.push_str(&format!("#{} [{state}] {}", step.id, step.text));
            if let Some(note) = &step.note {
                out.push_str(&format!(" ({note})"));
            }
            if step.yours {
                out.push_str(" (added by the user)");
            }
            out.push('\n');
        }
        out.trim_end().to_string()
    }

    fn fresh_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    /// The model's plan laid over this one. Steps are matched by id,
    /// then by words; what the person did to a step stays, and a step
    /// they added or crossed out is never dropped by leaving it out.
    fn rewrite(&mut self, written: Written) {
        // Written before the model heard of an edit: take its progress,
        // keep the order the person sees.
        let behind = !self.unseen.is_empty();
        let old = std::mem::take(&mut self.steps);
        let mut taken: Vec<u32> = Vec::new();
        let mut steps: Vec<Step> = Vec::new();
        for new in written.steps {
            let known = old
                .iter()
                .find(|step| step.goes_by(&new.text) && !taken.contains(&step.id))
                .or_else(|| {
                    old.iter()
                        .find(|step| Some(step.id) == new.id && !taken.contains(&step.id))
                });
            let step = match known {
                Some(known) => {
                    let mut step = known.clone();
                    if !step.goes_by(&new.text) {
                        step.text = new.text;
                        step.was = None;
                    }
                    step.state = new.state;
                    step.note = new.note;
                    step
                }
                None => Step {
                    id: self.fresh_id(),
                    text: new.text,
                    state: new.state,
                    note: new.note,
                    ..Step::default()
                },
            };
            taken.push(step.id);
            steps.push(step);
        }
        if behind {
            let mut kept: Vec<Step> = old
                .iter()
                .map(|step| {
                    steps
                        .iter()
                        .find(|new| new.id == step.id)
                        .unwrap_or(step)
                        .clone()
                })
                .collect();
            kept.extend(
                steps
                    .into_iter()
                    .filter(|step| old.iter().all(|known| known.id != step.id)),
            );
            steps = kept;
        } else {
            // Each step of theirs that was left out goes back after the
            // step it followed.
            for (at, step) in old.iter().enumerate() {
                if taken.contains(&step.id) || !(step.yours || step.crossed) {
                    continue;
                }
                let after = old[..at]
                    .iter()
                    .rev()
                    .find_map(|before| steps.iter().position(|new| new.id == before.id))
                    .map_or(0, |found| found + 1);
                steps.insert(after, step.clone());
            }
        }
        if !written.headline.is_empty() {
            self.headline = written.headline;
        }
        self.steps = steps;
    }

    /// Whether what the model wrote is another plan, not this one moved
    /// along.
    fn replaced_by(&self, written: &Written) -> bool {
        if self.finished() && !same(&self.headline, &written.headline) {
            return true;
        }
        let shares = written
            .steps
            .iter()
            .any(|new| self.steps.iter().any(|step| step.goes_by(&new.text)));
        let theirs = self
            .steps
            .iter()
            .any(|step| (step.yours || step.crossed) && step.state != StepState::Done);
        !shares && !theirs
    }

    /// Makes the change and says it in words, or None when there was
    /// nothing to change.
    fn apply(&mut self, edit: Edit) -> Option<String> {
        match edit {
            Edit::Add(text) => {
                let text = tidy(&text);
                if text.is_empty() || self.steps.len() >= MAX_STEPS {
                    return None;
                }
                let id = self.fresh_id();
                self.steps.push(Step {
                    id,
                    text: text.clone(),
                    yours: true,
                    ..Step::default()
                });
                Some(format!("Added \"{text}\"."))
            }
            Edit::Reword { id, text } => {
                let text = tidy(&text);
                let step = self.steps.iter_mut().find(|step| step.id == id)?;
                if text.is_empty() || text == step.text {
                    return None;
                }
                let before = std::mem::replace(&mut step.text, text.clone());
                let words = format!("Changed \"{before}\" to \"{text}\".");
                step.was.get_or_insert(before);
                Some(words)
            }
            Edit::Cross { id, out } => {
                let step = self.steps.iter_mut().find(|step| step.id == id)?;
                if step.crossed == out {
                    return None;
                }
                step.crossed = out;
                Some(if out {
                    format!("Crossed out \"{}\".", step.text)
                } else {
                    format!("Put back \"{}\".", step.text)
                })
            }
            Edit::Move { id, before } => {
                if before == Some(id) {
                    return None;
                }
                let from = self.steps.iter().position(|step| step.id == id)?;
                let step = self.steps.remove(from);
                let to = before
                    .and_then(|before| self.steps.iter().position(|step| step.id == before))
                    .unwrap_or(self.steps.len());
                let words = match self.steps.get(to) {
                    Some(next) => format!("Moved \"{}\" before \"{}\".", step.text, next.text),
                    None => format!("Moved \"{}\" to the end.", step.text),
                };
                self.steps.insert(to, step);
                (from != to).then_some(words)
            }
        }
    }
}

/// The words of an edit, from the message it reached the model as. None
/// for any other message.
pub fn edit_words(message: &str) -> Option<&str> {
    let body = message.strip_prefix(EDIT_OPEN)?.strip_suffix(EDIT_CLOSE)?;
    Some(body.split_once(EDIT_THEN)?.0)
}

fn edit_message(words: &str, plan: &Plan) -> String {
    format!(
        "{EDIT_OPEN}{words}{EDIT_THEN}{}{EDIT_CLOSE}",
        plan.describe()
    )
}

/// A chat's plan, shared by its running turn and its window.
#[derive(Clone, Default)]
pub struct PlanHandle(std::sync::Arc<std::sync::Mutex<Option<Plan>>>);

impl PlanHandle {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Plan>> {
        self.0.lock().unwrap_or_else(|held| held.into_inner())
    }

    pub fn get(&self) -> Option<Plan> {
        self.lock().clone()
    }

    pub fn exists(&self) -> bool {
        self.lock().is_some()
    }

    /// The step a call belongs to: its place in the list, and its id.
    pub fn step_of(&self, call_id: &str) -> Option<(usize, u32)> {
        self.lock()
            .as_ref()?
            .steps
            .iter()
            .enumerate()
            .find(|(_, step)| step.calls.iter().any(|call| call == call_id))
            .map(|(at, step)| (at, step.id))
    }

    pub fn set(&self, plan: Option<Plan>) {
        *self.lock() = plan;
    }

    /// Takes the model's `plan` call. Returns what to tell it: the whole
    /// plan when it differs from what was written (new ids, the
    /// person's steps), else a line.
    pub fn write(&self, arguments: &str) -> Result<String, String> {
        let written = parse(arguments)?;
        let sent: Vec<(Option<u32>, String)> = written
            .steps
            .iter()
            .map(|step| (step.id, step.text.clone()))
            .collect();
        let mut held = self.lock();
        let mut plan = held
            .take()
            .filter(|plan| !plan.replaced_by(&written))
            .unwrap_or_default();
        plan.rewrite(written);
        let as_sent = plan.steps.len() == sent.len()
            && plan
                .steps
                .iter()
                .zip(&sent)
                .all(|(step, (id, text))| *id == Some(step.id) && step.text == *text);
        let (done, all) = plan.count();
        let answer = if as_sent {
            format!("plan updated: {done} of {all} done")
        } else {
            format!("plan noted:\n{}", plan.describe())
        };
        *held = Some(plan);
        Ok(answer)
    }

    pub fn started(&self) -> bool {
        self.lock().as_ref().is_some_and(|plan| plan.started)
    }

    pub fn start(&self) {
        if let Some(plan) = self.lock().as_mut() {
            plan.started = true;
        }
    }

    /// Links a call to the step being worked on.
    pub fn note_call(&self, call_id: &str) {
        if let Some(plan) = self.lock().as_mut()
            && let Some(step) = plan
                .steps
                .iter_mut()
                .find(|step| step.state == StepState::Doing && !step.crossed)
            && !step.calls.iter().any(|known| known == call_id)
        {
            step.calls.push(call_id.to_string());
        }
    }

    /// The person's edit: made at once, and returned as the message that
    /// tells the model. It counts as unseen until [`Self::delivered`].
    pub fn edit(&self, edit: Edit) -> Option<String> {
        let mut held = self.lock();
        let plan = held.as_mut()?;
        let words = plan.apply(edit)?;
        let message = edit_message(&words, plan);
        plan.unseen.push(words);
        Some(message)
    }

    /// A message reached the model: if it was an edit, it is seen.
    pub fn delivered(&self, message: &str) {
        if let Some(words) = edit_words(message)
            && let Some(plan) = self.lock().as_mut()
            && let Some(at) = plan.unseen.iter().position(|unseen| unseen == words)
        {
            plan.unseen.remove(at);
        }
    }

    /// The edits made between turns, for the message that opens the next
    /// one. `opening` already tells of them when it was itself an edit.
    pub fn take_unseen(&self, opening: &str) -> Option<String> {
        let mut held = self.lock();
        let plan = held.as_mut()?;
        let unseen = std::mem::take(&mut plan.unseen);
        if unseen.is_empty() || opening.contains(EDIT_OPEN) {
            return None;
        }
        Some(format!("\n\n{}", edit_message(&unseen.join(" "), plan)))
    }

    /// The plan as it rides a compacted history, whose own `plan` calls
    /// may be gone. None once there is nothing left to do.
    pub fn kept(&self) -> Option<String> {
        let held = self.lock();
        let plan = held.as_ref().filter(|plan| !plan.finished())?;
        Some(format!(
            "\n\n[the plan as it stands]\n{}\n[end of plan]",
            plan.describe()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(steps: &[(&str, &str)]) -> String {
        let steps: Vec<_> = steps
            .iter()
            .map(|(text, state)| serde_json::json!({"text": text, "state": state}))
            .collect();
        serde_json::json!({"headline": "Ship it", "steps": steps}).to_string()
    }

    fn texts(plan: &PlanHandle) -> Vec<String> {
        plan.get()
            .unwrap()
            .steps
            .into_iter()
            .map(|step| step.text)
            .collect()
    }

    fn three() -> PlanHandle {
        let plan = PlanHandle::default();
        plan.write(&written(&[
            ("Read", "doing"),
            ("Build", "todo"),
            ("Test", "todo"),
        ]))
        .unwrap();
        plan
    }

    #[test]
    fn a_rewrite_moves_the_plan_along_and_keeps_its_ids_and_calls() {
        let plan = three();
        plan.note_call("call-1");
        plan.write(&written(&[
            ("Read", "done"),
            ("Build", "in_progress"),
            ("Test", "todo"),
        ]))
        .unwrap();
        plan.note_call("call-2");
        let now = plan.get().unwrap();
        assert_eq!(now.count(), (1, 3));
        assert_eq!(now.steps[0].id, 1);
        assert_eq!(now.steps[0].calls, ["call-1"]);
        assert_eq!(now.steps[1].calls, ["call-2"]);
    }

    #[test]
    fn a_rewrite_never_undoes_an_edit() {
        let plan = three();
        for edit in [
            Edit::Cross { id: 2, out: true },
            Edit::Add("Docs".into()),
            Edit::Reword {
                id: 3,
                text: "Test on both wires".into(),
            },
        ] {
            let message = plan.edit(edit).unwrap();
            plan.delivered(&message);
        }
        // The model leaves out both of theirs and uses its old wording.
        let answer = plan
            .write(&written(&[("Read", "done"), ("Test", "doing")]))
            .unwrap();
        assert_eq!(
            texts(&plan),
            ["Read", "Build", "Test on both wires", "Docs"]
        );
        let now = plan.get().unwrap();
        assert!(now.steps[1].crossed && now.steps[3].yours);
        assert_eq!(now.steps[2].state, StepState::Doing);
        assert!(answer.contains("crossed out by the user"), "{answer}");
    }

    #[test]
    fn a_plan_written_before_an_edit_landed_keeps_the_order_you_see() {
        let plan = three();
        let message = plan
            .edit(Edit::Move {
                id: 3,
                before: Some(2),
            })
            .unwrap();
        let stale = written(&[("Read", "done"), ("Build", "doing"), ("Test", "todo")]);
        plan.write(&stale).unwrap();
        assert_eq!(texts(&plan), ["Read", "Test", "Build"]);
        assert_eq!(plan.get().unwrap().count(), (1, 3));
        plan.delivered(&message);
        plan.write(&stale).unwrap();
        assert_eq!(texts(&plan), ["Read", "Build", "Test"], "now it chose to");
    }

    #[test]
    fn another_plan_replaces_a_finished_one() {
        let plan = three();
        plan.start();
        plan.write(&written(&[
            ("Read", "done"),
            ("Build", "done"),
            ("Test", "done"),
        ]))
        .unwrap();
        assert!(plan.started() && plan.get().unwrap().finished());
        plan.write(r#"{"headline": "Next thing", "steps": [{"text": "Test"}]}"#)
            .unwrap();
        assert_eq!(texts(&plan), ["Test"]);
        assert!(!plan.started(), "a new plan waits for its own go");
    }

    #[test]
    fn an_edit_is_one_message_with_the_plan_after_it() {
        let plan = three();
        let message = plan.edit(Edit::Cross { id: 2, out: true }).unwrap();
        assert_eq!(edit_words(&message), Some("Crossed out \"Build\"."));
        assert!(message.contains("#2 [crossed out by the user, don't do it] Build"));
        assert_eq!(edit_words("I edited the plan"), None);
        assert_eq!(edit_words(&format!("{message}\n\nand more")), None);
        // Nothing changed, nothing to say.
        assert_eq!(plan.edit(Edit::Cross { id: 2, out: true }), None);
        assert_eq!(plan.edit(Edit::Add("  ".into())), None);
        assert_eq!(
            plan.edit(Edit::Move {
                id: 1,
                before: Some(2)
            }),
            None
        );
    }

    #[test]
    fn edits_between_turns_ride_the_next_message_once() {
        let plan = three();
        plan.edit(Edit::Add("Docs".into())).unwrap();
        plan.edit(Edit::Cross { id: 1, out: true }).unwrap();
        let block = plan.take_unseen("go on").unwrap();
        assert!(
            block.contains("Added \"Docs\". Crossed out \"Read\"."),
            "{block}"
        );
        assert_eq!(plan.take_unseen("go on"), None);
        // A steer the last turn never read opens the next turn itself.
        let message = plan.edit(Edit::Add("Changelog".into())).unwrap();
        assert_eq!(plan.take_unseen(&message), None);
    }

    #[test]
    fn a_replayed_transcript_keeps_what_you_did_to_the_plan() {
        let plan = three();
        plan.edit(Edit::Cross { id: 2, out: true }).unwrap();
        plan.write(&written(&[("Read", "done"), ("Test", "done")]))
            .unwrap();
        let first = written(&[("Read", "doing"), ("Build", "todo"), ("Test", "todo")]);
        let calls = [
            ("plan", "p1", first.as_str(), "plan noted"),
            ("bash", "c1", "{}", "ok"),
        ];
        let now = Plan::replay(plan.get().as_ref(), calls).unwrap();
        assert_eq!(now.count(), (0, 2), "back to where the calls leave it");
        assert!(now.started && now.steps[1].crossed);
        assert_eq!(now.steps[0].calls, ["c1"]);
        // A plan nobody said go to is still waiting, and no calls, no plan.
        let waiting = [("plan", "p1", first.as_str(), "not started: the user")];
        assert!(!Plan::replay(None, waiting).unwrap().started);
        assert_eq!(Plan::replay(plan.get().as_ref(), []), None);
    }

    #[test]
    fn a_bad_plan_says_what_is_wrong() {
        let plan = PlanHandle::default();
        assert!(
            plan.write(r#"{"steps": []}"#)
                .unwrap_err()
                .contains("one step")
        );
        assert!(
            plan.write(r#"{"steps": [{"text": "a", "state": "maybe"}]}"#)
                .unwrap_err()
                .contains("todo, doing, done or blocked")
        );
        assert_eq!(plan.get(), None);
        plan.write("{\"steps\": [{\"text\": \"a\\nb\\u202e\"}]}")
            .unwrap();
        assert_eq!(texts(&plan), ["a b"]);
    }
}
