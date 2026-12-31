//! The permission broker: one shared registry of pending approval
//! requests, so prompts from *any* loop, the leader's or a worker's,
//! reach the same UI.
//!
//! Why this exists: the leader's loop communicates prompts by yielding
//! `ToolCallRequested`, which works because the UI drains that stream.
//! A subagent's loop runs *inside a tool*, nobody drains its stream.
//! Both loops register asks here; the UI subscribes once and answers by
//! request id. The loop still holds a plain oneshot receiver and awaits
//! it exactly as before, the broker is the queue in front.
//!
//! A dropped request (no answer ever) resolves as a deny in the loop:
//! when the UI goes away, doing nothing is the safe move.

use crate::PermissionDecision;
use crate::request::ToolCall;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// Identifies the turn a worker ask belongs to. The UI's live turns
/// each hold one (minted at turn start, carried on the `TurnSpec`);
/// the broker routes a worker ask to the subscriber whose token
/// matches. An ask with no token (a path that predates the field, or
/// a caller that never learned of it) is unscoped and fans out to
/// every subscriber, the behavior before this field existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnToken(pub u64);

/// Who asked. The UI renders leader asks from the leader's event stream
/// and worker asks from the broker subscription; the tag keeps them
/// distinguishable for labeling (and for tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptSource {
    Leader,
    Worker,
}

/// A pending ask the UI can see: id for answering, the call for display.
#[derive(Clone, Debug)]
pub struct PendingAsk {
    pub id: u64,
    pub call: ToolCall,
    pub source: PromptSource,
    /// The turn the ask belongs to, when the asker knew it. A Some
    /// token routes the ask to that turn's surface alone; None falls
    /// back to every subscriber.
    pub turn: Option<TurnToken>,
}

/// A subscription's filter, minted by [`PermissionBroker::subscribe`].
/// A scoped subscriber receives only the asks carrying its token (plus
/// unscoped ones, the token-absent fallback); an unscoped one sees
/// every worker ask, exactly as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskFilter {
    /// Every surface that predates turn scoping: the headless pump,
    /// tests, a monitor that wants the whole firehose.
    EveryWorkerAsk,
    /// One chat's live turn: this surface spawned the worker, the ask
    /// is nobody else's business.
    Turn(TurnToken),
}

pub struct PermissionBroker {
    state: Arc<Mutex<BrokerState>>,
    /// Worker asks fan out to their surfaces, one subscription per
    /// surface (multiple tabs, a panel, a headless monitor), each with
    /// its filter.
    subscribers: Mutex<Vec<(AskFilter, tokio::sync::mpsc::UnboundedSender<PendingAsk>)>>,
    /// Every resolved broker ask id and the decision that settled it,
    /// whatever surface answered it (a card, another tab, a remote
    /// page). Surfaces use it to settle cards they did not click.
    resolved_tx: tokio::sync::broadcast::Sender<(u64, PermissionDecision)>,
    /// Bounded record of recently resolved asks so a surface that missed
    /// the broadcast (or is reconciling) can read the real decision.
    recent_resolutions: Mutex<std::collections::VecDeque<(u64, String, PermissionDecision)>>,
}

struct PendingEntry {
    ask: PendingAsk,
    sender: oneshot::Sender<PermissionDecision>,
}

struct BrokerState {
    next_id: u64,
    pending: Vec<PendingEntry>,
}

impl Default for PermissionBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionBroker {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(BrokerState {
                next_id: 1,
                pending: Vec::new(),
            })),
            subscribers: Mutex::new(Vec::new()),
            resolved_tx: tokio::sync::broadcast::channel(256).0,
            recent_resolutions: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// Registers an ask and returns its id plus the receiver the loop
    /// awaits. Worker asks are also published to the subscription: to
    /// the turn's surface when the ask carries a turn token, to every
    /// surface when it does not (the token-absent fallback).
    pub fn request(
        &self,
        call: ToolCall,
        source: PromptSource,
        turn: Option<TurnToken>,
    ) -> (u64, oneshot::Receiver<PermissionDecision>) {
        let (respond, answer) = oneshot::channel();
        let ask = PendingAsk {
            id: 0,
            call: call.clone(),
            source,
            turn,
        };
        let mut ask = ask;
        let id = {
            let mut state = self.state.lock().unwrap();
            // Asks whose asker is gone (a stopped turn, a closed view)
            // can never be answered: their entries would only pile up.
            state.pending.retain(|entry| !entry.sender.is_closed());
            let id = state.next_id;
            state.next_id += 1;
            ask.id = id;
            state.pending.push(PendingEntry {
                ask: ask.clone(),
                sender: respond,
            });
            id
        };
        if source == PromptSource::Worker {
            let mut subscribers = self.subscribers.lock().unwrap();
            // Retain only live subscribers; a surface that went away
            // takes its ask cards with it.
            subscribers.retain(|(filter, subscriber)| {
                let routed = match (turn, filter) {
                    // The firehose catches only what no address can
                    // name: an ask that predates scoping cannot name
                    // its turn, so it stays everyone's, never silently
                    // swallowed. A stamped ask is addressed; a firehose
                    // subscriber (headless, tests) does not receive
                    // other turns' workers (issue #15).
                    (None, AskFilter::EveryWorkerAsk) => true,
                    (None, _) => true,
                    (Some(token), AskFilter::Turn(own)) => token == *own,
                    (Some(_), AskFilter::EveryWorkerAsk) => false,
                };
                routed && subscriber.send(ask.clone()).is_ok()
            });
        }
        (id, answer)
    }

    /// Resolves a pending broker ask. Returns `true` iff this call
    /// removed a live ask from `pending_asks()` (won the race to answer
    /// it), `false` if the id is unknown or already resolved. A dropped
    /// receiver (cancelled loop) still counts as resolved because the
    /// entry is gone, and every resolution emits `(id, decision)` on
    /// [`Self::subscribe_resolved`] so other surfaces settle their cards.
    pub fn respond(&self, id: u64, decision: PermissionDecision) -> bool {
        let (sender, call_id) = {
            let mut state = self.state.lock().unwrap();
            let index = state.pending.iter().position(|entry| entry.ask.id == id);
            match index {
                Some(index) => {
                    let entry = state.pending.remove(index);
                    (entry.sender, entry.ask.call.id)
                }
                None => return false,
            }
        };
        let _ = sender.send(decision.clone());
        self.record_resolution(id, &call_id, &decision);
        let _ = self.resolved_tx.send((id, decision));
        true
    }

    fn record_resolution(&self, id: u64, call_id: &str, decision: &PermissionDecision) {
        let mut recent = self
            .recent_resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        recent.retain(|(seen, _, _)| *seen != id);
        recent.push_back((id, call_id.to_string(), decision.clone()));
        while recent.len() > 256 {
            recent.pop_front();
        }
    }

    /// Every `call_id` this broker resolved with a denial that carried
    /// the user's typed reply. Out-of-band provenance for extraction:
    /// a tool's own `Err` text can imitate the denial prefix in a tool
    /// row, but it can never create an entry here.
    pub fn denied_feedback_call_ids(&self) -> std::collections::HashSet<String> {
        self.recent_resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, _, decision)| {
                matches!(
                    decision,
                    PermissionDecision::Deny { feedback: Some(text) } if !text.trim().is_empty()
                )
            })
            .map(|(_, call_id, _)| call_id.clone())
            .collect()
    }

    /// The decision that resolved `id`, when this broker saw it recently.
    pub fn recent_resolution(&self, id: u64) -> Option<PermissionDecision> {
        self.recent_resolutions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(seen, _, _)| *seen == id)
            .map(|(_, _, decision)| decision.clone())
    }

    /// Every broker ask still waiting on an answer, in registration order.
    pub fn pending_asks(&self) -> Vec<PendingAsk> {
        let mut state = self.state.lock().unwrap();
        state.pending.retain(|entry| !entry.sender.is_closed());
        state
            .pending
            .iter()
            .map(|entry| entry.ask.clone())
            .collect()
    }

    /// Fires `(ask_id, decision)` whenever any ask is resolved (by
    /// `respond` or `cancel_turn`), whoever answered it. Lagged
    /// receivers can reconcile against [`Self::pending_asks`].
    pub fn subscribe_resolved(
        &self,
    ) -> tokio::sync::broadcast::Receiver<(u64, PermissionDecision)> {
        self.resolved_tx.subscribe()
    }

    /// Denies and removes every still-pending ask stamped with `turn`
    /// (both leader and worker asks of that turn; an ended or stopped
    /// turn can never answer them). Emits each resolution so cards
    /// listening on `subscribe_resolved` close too.
    pub fn cancel_turn(&self, turn: TurnToken) {
        let removed: Vec<PendingEntry> = {
            let mut state = self.state.lock().unwrap();
            let mut removed = Vec::new();
            let mut kept = Vec::with_capacity(state.pending.len());
            for entry in std::mem::take(&mut state.pending) {
                if entry.ask.turn == Some(turn) {
                    removed.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            state.pending = kept;
            removed
        };
        for entry in removed {
            let decision = PermissionDecision::Deny { feedback: None };
            let _ = entry.sender.send(decision.clone());
            self.record_resolution(entry.ask.id, &entry.ask.call.id, &decision);
            let _ = self.resolved_tx.send((entry.ask.id, decision));
        }
    }

    /// A stream of worker asks. Any number of surfaces subscribe; a
    /// scoped one sees only its turn's asks (plus unscoped ones, the
    /// token-absent fallback), an unscoped one sees every worker ask.
    /// No backlog by design: the registry holds the pending ones, and
    /// a surface answers the cards it has.
    pub fn subscribe(&self, filter: AskFilter) -> tokio::sync::mpsc::UnboundedReceiver<PendingAsk> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.subscribers.lock().unwrap().push((filter, tx));
        rx
    }

    /// Mint a turn token. Called once per turn at turn start; the
    /// same u64 rides the `TurnSpec` and this surface's filter.
    pub fn next_turn_token(&self) -> TurnToken {
        let mut state = self.state.lock().unwrap();
        let token = TurnToken(state.next_id);
        state.next_id += 1;
        token
    }
}

/// How a turn's mutating-tool asks resolve. A property of the turn,
/// carried on the `TurnSpec`, fixed for its whole life: flipping the
/// mode mid-turn would change the rules under a running agent, so a
/// flip applies to the next turn instead.
///
/// The hard base layer sits below every mode: the tools' own policy
/// vet (destructive commands) blocks before any ask could happen, and
/// a mode never re-approves what the vet refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Every mutating tool asks. The default: the prompt gate is the
    /// base layer.
    #[default]
    Supervised,
    /// Edit-class work runs unasked, exactly what the checkpoint hook
    /// snapshots, so every auto-approved change is reversible. Bash
    /// still asks: it touches the world outside any single file.
    AcceptEdits,
    /// Edits as in AcceptEdits, plus bash that runs inside the Landlock
    /// sandbox, contained, so contained work needs no chaperone. With
    /// the sandbox off, this mode asks like AcceptEdits; it never
    /// pretends a kernel that isn't enforcing is enforcing. A tool's
    /// own contained calls (`Tool::contained`: a screenshot of a
    /// workspace page or a local dev server) run unasked here too.
    Auto,
    /// Nothing asks. The vet stays; the human is the only thing
    /// removed from the path.
    FullAccess,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            PermissionMode::Supervised => "supervised",
            PermissionMode::AcceptEdits => "accept_edits",
            PermissionMode::Auto => "auto",
            PermissionMode::FullAccess => "full_access",
        }
    }

    /// Whether this mode settles a mutating-tool ask without the
    /// broker. `checkpointed`, the checkpoint hook will snapshot
    /// what the call touches, so the change is reversible;
    /// `contained`, this exact call is bash running inside the
    /// Landlock sandbox (a per-call fact: the sandbox contains bash,
    /// not whatever else the turn does); `third_party`, an MCP tool,
    /// whose side effects gertie cannot vouch for. The reversibility
    /// and containment arguments only cover gertie's own tools: a
    /// third-party tool's notion of a "path" is its own, so neither
    /// ever pre-approves one, every mode short of full_access asks.
    pub fn auto_allows(&self, checkpointed: bool, contained: bool, third_party: bool) -> bool {
        match self {
            PermissionMode::Supervised => false,
            PermissionMode::AcceptEdits => checkpointed && !third_party,
            PermissionMode::Auto => (checkpointed || contained) && !third_party,
            PermissionMode::FullAccess => true,
        }
    }
}

/// What the model is told about how its tool calls are approved right
/// now. Built from the same live `PermissionMode` and `sandbox_bash`
/// flags `agent_loop` gates on, so a FullAccess chat never reads "shows
/// the user a card and waits" while running unasked (and the reverse).
pub fn permission_mode_prompt(mode: PermissionMode, sandbox_bash: bool) -> String {
    match mode {
        PermissionMode::Supervised => {
            "Permission mode (supervised): read-only tools run without asking; anything that changes the world shows the user an approval card and the turn waits for their answer. Never treat prose permission (\"go ahead\") as approval: the loop only proceeds when the tool's card is answered, so call the tool instead of asking \"shall I?\" in text."
                .to_string()
        }
        PermissionMode::AcceptEdits => {
            "Permission mode (accept_edits): file edits inside the workspace run without asking (and are snapshotted so they can be rolled back). Bash and other mutating or third-party calls show the user an approval card and wait for their answer unless pre-approved; call the tool directly rather than asking \"shall I?\" in prose."
                .to_string()
        }
        PermissionMode::Auto => {
            let bash = if sandbox_bash {
                "bash inside the sandbox"
            } else {
                "contained local calls (bash asks because the sandbox is off)"
            };
            format!(
                "Permission mode (auto): file edits inside the workspace, {bash}, and contained read-style calls run without asking. Anything outside that (writes to config that runs later, third-party MCP tools, actions outside the sandbox) still shows the user an approval card and waits for their answer; call the tool directly rather than asking \"shall I?\" in prose."
            )
        }
        PermissionMode::FullAccess => {
            let sandbox_note = if sandbox_bash {
                " Bash runs inside the Landlock sandbox where configured."
            } else {
                ""
            };
            format!(
                "Permission mode (full access): file edits and bash run immediately with no approval card shown and no wait on the user. Do not stop to ask \"shall I proceed?\" in prose or announce that you are waiting on a card for routine work you were asked to do: make the tool call. Still required by policy regardless of mode: `nostr_post` always asks the user before posting in their name, `start_cards` always asks, writes to files that run later (like `.git/` hooks, `.gertie/` config, `AGENTS.md`, `.envrc`, `.cargo/`) still prompt unless the loop pre-approved them, and any explicit rule in the user's instructions or AGENTS.md (such as discuss-first or confirm-before-posting) still binds you.{sandbox_note}"
            )
        }
    }
}

/// Whether `path` (a write's resolved target) is one whose content runs
/// later, outside any sandbox (#146, from #4 by mptfire): `.git/`
/// (hooks and config fire on the next git command), `.gertie/` (the
/// next session's overlay and memory), `AGENTS.md` (the next session's
/// instructions), `.envrc` (the next `cd`), and the config other
/// programs execute for you (`.cargo/` build wrappers, `.vscode/`
/// tasks, `.githooks/`, `.husky/`, `.devcontainer/`). No mode short of
/// full access pre-approves a write there: an unasked edit is how
/// injected text becomes code. Judged on the workspace-relative part
/// only, so a worktree chat rooted under `.gertie/worktrees/` writes
/// its own files normally.
pub fn runs_later(root: &std::path::Path, path: &std::path::Path) -> bool {
    const NAMES: [&str; 9] = [
        ".git",
        ".gertie",
        "AGENTS.md",
        ".envrc",
        ".cargo",
        ".vscode",
        ".githooks",
        ".husky",
        ".devcontainer",
    ];
    let canonical = root.canonicalize().ok();
    let relative = path.strip_prefix(root).ok().or_else(|| {
        canonical
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
    });
    // Outside the workspace is not pre-approvable anyway; say yes so a
    // caller that forgot that still asks.
    let Some(relative) = relative else {
        return true;
    };
    relative.components().any(|component| {
        matches!(component, std::path::Component::Normal(name)
            if NAMES.iter().any(|known| name == std::ffi::OsStr::new(known)))
    })
}

impl std::str::FromStr for PermissionMode {
    type Err = ();

    /// The mode a stored row or config key names. Unknown values (a
    /// hand-edited database) read as Err; callers fall back to the
    /// default.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "supervised" => Ok(PermissionMode::Supervised),
            "accept_edits" => Ok(PermissionMode::AcceptEdits),
            "auto" => Ok(PermissionMode::Auto),
            "full_access" => Ok(PermissionMode::FullAccess),
            _ => Err(()),
        }
    }
}

/// The front's active permission mode, shared so worker dispatch can
/// inherit the leader's turn mode (a worker's `TurnSpec` is built
/// inside the agent tool, which sees no turn of its own). Set once at
/// turn start, read at dispatch, never mutated mid-turn.
#[derive(Clone, Default)]
pub struct ModeScope(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl ModeScope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, mode: PermissionMode) {
        self.0.store(
            match mode {
                PermissionMode::Supervised => 0,
                PermissionMode::AcceptEdits => 1,
                PermissionMode::Auto => 2,
                PermissionMode::FullAccess => 3,
            },
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn get(&self) -> PermissionMode {
        match self.0.load(std::sync::atomic::Ordering::Relaxed) {
            1 => PermissionMode::AcceptEdits,
            2 => PermissionMode::Auto,
            3 => PermissionMode::FullAccess,
            _ => PermissionMode::Supervised,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Auto's containment argument is per-call: true means this exact
    /// call is bash inside the Landlock sandbox. Containment never
    /// extends the auto-approval to third-party code, whose side
    /// effects and path notions gertie cannot vouch for: a
    /// sandbox-looking turn must not wave an MCP tool through.
    #[test]
    fn auto_never_pre_approves_third_party_even_contained() {
        let auto = PermissionMode::Auto;
        assert!(
            !auto.auto_allows(false, true, true),
            "the QA finding: a turn-wide sandbox flag waved MCP tools through"
        );
        assert!(!auto.auto_allows(true, true, true));
        // Contained bash and checkpointed own tools still pre-approve.
        assert!(auto.auto_allows(false, true, false));
        assert!(auto.auto_allows(true, false, false));
        // Accept-edits: checkpointed own tools only, containment adds
        // nothing there.
        assert!(!PermissionMode::AcceptEdits.auto_allows(false, true, false));
        assert!(PermissionMode::AcceptEdits.auto_allows(true, false, false));
        // Supervised never pre-approves anything.
        assert!(!PermissionMode::Supervised.auto_allows(true, true, false));
        assert!(!PermissionMode::Supervised.auto_allows(false, true, true));
    }

    /// A stopped turn drops its receiver mid-ask: the next request
    /// prunes the dead entry, and answering it is a harmless no-op.
    #[test]
    fn abandoned_asks_do_not_pile_up() {
        let broker = PermissionBroker::new();
        let (stale, receiver) = broker.request(call(), PromptSource::Leader, None);
        drop(receiver);
        let (live, _receiver) = broker.request(call(), PromptSource::Leader, None);
        assert_eq!(broker.state.lock().unwrap().pending.len(), 1);
        assert!(!broker.respond(stale, PermissionDecision::Approve));
        assert!(broker.respond(live, PermissionDecision::Approve));
    }

    fn call() -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }
    }

    #[test]
    fn asks_round_trip_through_ids() {
        let broker = PermissionBroker::new();
        let (id, answer) = broker.request(call(), PromptSource::Leader, None);

        assert!(broker.respond(id, PermissionDecision::Approve));
        assert_eq!(answer.blocking_recv(), Ok(PermissionDecision::Approve));
        // Second answer for the same id: unknown, reports false.
        assert!(!broker.respond(id, PermissionDecision::Deny { feedback: None }));
    }

    #[test]
    fn worker_asks_publish_to_the_subscription() {
        let broker = PermissionBroker::new();
        let mut rx = broker.subscribe(AskFilter::EveryWorkerAsk);
        let (id, _answer) = broker.request(call(), PromptSource::Worker, None);

        let ask = rx.blocking_recv().expect("published");
        assert_eq!(ask.id, id);
        assert_eq!(ask.source, PromptSource::Worker);
    }

    #[test]
    fn a_turn_scoped_ask_reaches_its_own_surface_and_no_other() {
        let broker = PermissionBroker::new();
        let token = broker.next_turn_token();
        let other = broker.next_turn_token();
        let mut ours = broker.subscribe(AskFilter::Turn(token));
        let mut theirs = broker.subscribe(AskFilter::Turn(other));
        let mut firehose = broker.subscribe(AskFilter::EveryWorkerAsk);
        let (id, _answer) = broker.request(call(), PromptSource::Worker, Some(token));

        // The owning surface gets it, the other turn's surface does
        // not, and the firehose does not either: a stamped ask is
        // addressed (issue #15). The firehose catches only unstamped
        // asks, the resume fallback.
        let ask = ours.blocking_recv().expect("published to the owner");
        assert_eq!(ask.id, id);
        assert_eq!(ask.turn, Some(token));
        assert!(
            theirs.try_recv().is_err(),
            "a foreign turn never sees the ask"
        );
        assert!(
            firehose.try_recv().is_err(),
            "a stamped ask is addressed, not broadcast"
        );
    }

    #[test]
    fn an_unscoped_ask_falls_back_to_every_turn_scoped_subscriber() {
        let broker = PermissionBroker::new();
        let token = broker.next_turn_token();
        let mut first = broker.subscribe(AskFilter::Turn(token));
        let mut second = broker.subscribe(AskFilter::Turn(broker.next_turn_token()));
        let (id, _answer) = broker.request(call(), PromptSource::Worker, None);

        // The token-absent fallback: the ask predates scoping (or the
        // path never set one), it is everyone's, never swallowed.
        assert_eq!(first.blocking_recv().unwrap().id, id);
        assert_eq!(second.blocking_recv().unwrap().id, id);
    }

    #[test]
    fn every_surface_subscribes_and_sees_every_ask() {
        let broker = PermissionBroker::new();
        let mut first = broker.subscribe(AskFilter::EveryWorkerAsk);
        let mut second = broker.subscribe(AskFilter::EveryWorkerAsk);
        let (id, _answer) = broker.request(call(), PromptSource::Worker, None);

        assert_eq!(first.blocking_recv().unwrap().id, id);
        assert_eq!(second.blocking_recv().unwrap().id, id);
        // Dropping a surface doesn't break the others: the broker
        // prunes dead subscribers on publish.
        drop(first);
        let (id2, _answer2) = broker.request(call(), PromptSource::Worker, None);
        assert_eq!(second.blocking_recv().unwrap().id, id2);
    }

    #[test]
    fn leader_asks_stay_off_the_subscription() {
        let broker = PermissionBroker::new();
        let mut rx = broker.subscribe(AskFilter::EveryWorkerAsk);
        let (id, answer) = broker.request(call(), PromptSource::Leader, None);
        broker.respond(id, PermissionDecision::Deny { feedback: None });
        // The loop-side receiver still resolves.
        assert_eq!(
            answer.blocking_recv(),
            Ok(PermissionDecision::Deny { feedback: None })
        );
        // Nothing was published: the UI saw the ask via the event.
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn full_access_prompt_says_no_cards_wait_and_keeps_real_exceptions() {
        for sandbox in [false, true] {
            let text = permission_mode_prompt(PermissionMode::FullAccess, sandbox);
            assert!(text.contains("no approval card shown"));
            assert!(!text.contains("shows the user a card and waits"));
            assert!(text.contains("nostr_post"));
        }
        let off = permission_mode_prompt(PermissionMode::Auto, false);
        assert!(off.contains("sandbox is off"));
        let on = permission_mode_prompt(PermissionMode::Auto, true);
        assert!(on.contains("bash inside the sandbox"));
        assert_ne!(off, on);
        let supervised = permission_mode_prompt(PermissionMode::Supervised, true);
        assert!(supervised.contains("approval card and the turn waits"));
    }
    #[test]
    fn denied_feedback_call_ids_tracks_only_real_denials_with_feedback() {
        let broker = PermissionBroker::new();
        let call = |id: &str| crate::ToolCall {
            id: id.to_string(),
            name: "bash".into(),
            arguments: "{}".into(),
        };
        let (id_a, _rx_a) = broker.request(call("call_real"), PromptSource::Leader, None);
        let (id_b, _rx_b) = broker.request(call("call_bare"), PromptSource::Leader, None);
        let (id_c, _rx_c) = broker.request(call("call_ok"), PromptSource::Leader, None);
        assert!(broker.respond(
            id_a,
            PermissionDecision::Deny {
                feedback: Some("use tabs here".into())
            }
        ));
        assert!(broker.respond(id_b, PermissionDecision::Deny { feedback: None }));
        assert!(broker.respond(id_c, PermissionDecision::Approve));
        let ids = broker.denied_feedback_call_ids();
        assert_eq!(ids.len(), 1);
        assert!(ids.contains("call_real"));
    }
}
