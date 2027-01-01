//! The M2 chat: session sidebar + transcript + the agent loop, with tool
//! cards that gate mutating calls behind approve/deny.

mod approval;
pub mod aux;
pub mod composer;
mod first_run;
pub mod home;
pub mod issues_view;
pub mod live;
pub(crate) mod media;
pub mod memory_panel;
pub mod panes;
pub mod pill;
pub mod plan_view;
pub mod remote;
pub(crate) mod remote_feed;
mod retry;
pub mod sent_view;
pub mod shape;
pub mod sidebar;
mod skill_card;
pub mod slate_view;
pub mod status;
pub mod transcript;
pub mod turn;

use transcript::resolve_tool_path;

pub use aux::{
    MentionMatch, human_tokens, memory_chain, mention_files, mention_matches,
    mention_matches_for_test, mode_menu_rows, tildify,
};

use crate::bootstrap::Reloaded;
use crate::settings_edit::{SettingsEvent, SettingsPanelView, SettingsSection};
use futures_util::StreamExt as _;
use gertie_core::{
    AfterState, LoopEvent, MessageId, PermissionBroker, PermissionDecision, PermissionMode, Role,
    SessionId, SessionStore, SharedHistory, SnapshotStore, ToolCall, ToolRegistry, TurnSpec,
    run_turn,
};
use gertie_providers::AnyProvider;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandState};
use gpui_kit::component::input::{
    Input, InputEvent, InputState, MoveDown, MoveToEnd, MoveUp, Textarea, TextareaState,
};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Action, AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter,
    Focusable, IntoElement, ListAlignment, ListState, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, TestSupportExt as _, Window, actions, div, list,
    prelude::*, px, relative,
};
use sha2::Digest;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

/// How long the chat must sit quiet after a finished turn before the
/// turn-boundary extraction runs (#124): long enough that a quick
/// follow-up cancels it instead of racing it for the provider.
const TURN_EXTRACT_IDLE: Duration = Duration::from_secs(45);
/// How long a rejected add keeps an extraction from suggesting it
/// again (#124).
const REJECTED_MEMORY_DAYS: i64 = 30;
/// How long a proposal waits unreviewed before the next session in
/// the project offers it again (#124), once.
const STALE_PROPOSAL_HOURS: i64 = 24;

/// Where the transcript is in a tool call's life: waiting on the human,
/// executing, or finished (with the result the model will also see).
#[derive(Clone)]
pub(crate) enum ToolStatus {
    /// Waiting on the human; `broker.respond(id, …)` settles it.
    Pending(u64),
    Running,
    Done(String),
}

/// A pending attachment, held until send. Two kinds, split by what the
/// endpoints actually read: images and PDFs ride the multimodal blocks
/// as data URLs; text-likes ride inline in the message text, the one
/// shape every endpoint accepts. `id` keys the chip and its remove
/// button, a content or path hash, so re-attaching the same thing
/// replaces the chip instead of stacking it.
struct Attachment {
    id: u64,
    name: String,
    kind: AttachmentKind,
}

enum AttachmentKind {
    /// Binary bytes base64-wrapped as a data URL for the wire; a send
    /// also writes them to the attachments dir so a reload re-sends.
    DataUrl(String),
    /// UTF-8 content inlined into the message text at send. No storage
    /// marker, the stored transcript carries the text itself.
    Text(String),
    /// A paste too big for the message: held whole here, written into
    /// the workspace (.gertie/pastes/) at send, and cited by path,
    /// the agent reads the file with its own tools instead of the
    /// context carrying the body.
    Paste { name: String, content: String },
}

/// A conversation's unsent composer: the words and the chips. Parked
/// when the conversation leaves the view, handed back when it returns,
/// so a draft belongs to the chat it was written in and never rides
/// into another one. The blank new chat keeps its own (keyed `None`).
#[derive(Default)]
struct Draft {
    text: String,
    attachments: Vec<Attachment>,
}

/// At this size a paste stops being a quote and starts being a
/// document; it rides as a file, not as message text (t3code's rule).
const PASTE_ATTACHMENT_BYTES: usize = 32 * 1024;

/// How many most-recent rows a transcript loads on open and on
/// "load earlier": opening a chat touches one page of the store, not
/// the whole archive. Old sessions grow without bound; the view must
/// not (performance doctrine: bounded loads).
const RECENT_WINDOW: usize = 400;

/// The cadence streaming repaints at. Deltas arrive in bursts; each
/// repaint re-parses the growing row, so a token's cost must be a
/// frame's cost, not a token-shaped pile of them. 16 ms is one frame,
/// and the turn's transitions (flush_stream) notify regardless.
const STREAM_NOTIFY_CADENCE: std::time::Duration = std::time::Duration::from_millis(16);

/// The working tick: how often the status line wakes while a turn
/// runs. Two ticks a second step the spinner and roll the elapsed
/// clock's digits; the tick dies with the turn, so nothing animates
/// at rest.
const WORKING_TICK: std::time::Duration = std::time::Duration::from_millis(500);

/// How long without a loop event before the status line says so.
/// Silence during a tool run is normal (tests take minutes); silence
/// while the model chews is the difference between "slow" and
/// "stopped", and only worth speaking when it exists.
const QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(20);
/// Silence from the model this long, with no tool running and nothing
/// waiting on the human, and the seam says "no reply" rather than
/// "thinking" (#91): a reply still arriving resets it every few
/// seconds, so only a stalled one gets there.
pub(crate) const NO_REPLY_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// The status spinner's frames, half-moons, one step per working
/// tick (2 fps). Geometric shapes on purpose: the emoji lesson
/// (the paperclip below), glyphs a bare Linux font stack actually
/// carries.
const SPINNER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// How much of its first message names a chat.
const TITLE_CHARS: usize = 48;

/// The composer's ghost text at rest.
const IDLE_PLACEHOLDER: &str = "Talk it through. / for commands, @ for files";

/// The composer's ghost text while a turn runs: the send key's two
/// meanings, stated where the keys are. Placeholders only render on
/// an empty input, so the hint vanishes with anything typed.
const STEER_PLACEHOLDER: &str = "Enter queues for after this turn · Ctrl+Enter steers it now";

/// The same with a plan beside the words (#69).
const PLAN_PLACEHOLDER: &str = "Ctrl+Enter steers it, or edit the plan";

/// A new chat's (#62).
const HOME_PLACEHOLDER: &str = "What should we work on?";

/// The same beside the Slate (#71).
const SLATE_PLACEHOLDER: &str = "Add, split or reorder cards";

/// One rendered turn in the transcript. Plain messages keep their row in
/// the session store (streaming updates land in SQLite without a row per
/// token); tool turns are rendered as cards keyed by call id.
pub(crate) enum Turn {
    Message {
        role: Role,
        text: String,
        db_id: Option<MessageId>,
    },
    Tool {
        call: ToolCall,
        status: ToolStatus,
        /// Read-only tools never prompted; the card says so instead of
        /// showing buttons the human never needed to click.
        auto_approved: bool,
        /// Subagent asks get labeled, same card, provenance visible.
        worker: bool,
        /// The persisted row for this tool's result, once it exists,
        /// how a palette hit lands on the right card.
        db_id: Option<MessageId>,
    },
    /// Synthetic pagination row at the transcript's top: the store
    /// holds rows older than the loaded window. Clicking pages in the
    /// next older batch; it is never a turn the loop sees.
    LoadEarlier,
}

/// How many of the setup command's last lines the chat shows.
const SETUP_TAIL: usize = 12;

/// Composer recall: which sent prompt the composer is sitting on
/// (counting back from the newest) and what was typed before recall
/// began, ArrowDown past the newest restores it. `set` is the exact
/// text recall last wrote: a Change carrying anything else is the
/// user typing, which ends recall.
struct Recall {
    index: usize,
    saved: String,
    set: String,
}

/// An "edit from here" waiting on its user's choice, which flavor of
/// rewind to run, if either. The confirm row renders from this; the
/// rewind itself is real on the next send (the composer carries the
/// edited text as a draft, the transcript already shows the kept
/// prefix).
#[derive(Clone)]
struct PendingRewind {
    /// Where the edited turn sits in the transcript, the cut point.
    turn_index: usize,
    /// The edited row's id, re-verified at completion: the only
    /// guarantee that the index still means the same turn.
    edit_id: MessageId,
    /// The row the next send parents to, the edited message's own
    /// parent. `None` rewinds to the session's very start.
    keep_point: Option<MessageId>,
    /// What each later turn changed, oldest first: the file-restore
    /// offer. Per path, the earliest turn's checkpoint wins, its
    /// object is the before content for everything after.
    restore_points: Vec<(gertie_core::CheckpointId, std::path::PathBuf)>,
    /// The edited message's text, restored into the composer.
    text: String,
}

actions!(
    gertie,
    [
        CloseTurnDiff,
        UndoDeleteSession,
        RecallUp,
        RecallDown,
        CycleFocus,
        CycleFocusBack,
        FindInTranscript,
        FindClose,
        CloseSettings,
        RefuseCall,
        NewChat
    ]
);

/// F6's focus areas, in cycle order: the sidebar, the transcript, the
/// composer, and the right panel when one is open. F6 walks forward
/// (wrapping), Shift+F6 backward; each area remembers the control that
/// last held focus inside it and restores it on return.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FocusArea {
    Sidebar,
    Transcript,
    Composer,
    SidePanel,
}

/// The rewind safety guard: is this workspace root busy with someone
/// else's turn? A file restore rewrites working-tree content while a
/// model may be mid-edit in another tab pointed at the same checkout
///, the restore refuses (fail-closed) rather than race it. The
/// closure is built once by the workspace, which knows every tab;
/// the second argument is the caller, so a tab never guards against
/// itself.
pub type LiveElsewhere =
    Arc<dyn Fn(&mut App, &Entity<ChatView>, &std::path::Path) -> Result<(), String> + 'static>;

/// The workspace switch, as a chat asks for it: hand the closure a
/// folder, get back everything the chat must re-root, registry,
/// prompt, templates, sandbox posture. Built once by the workspace,
/// which owns the bootstrap; the chat never sees it. The switch is a
/// human gesture only: nothing on the model's side of the glass can
/// call it.
/// What the clicked view tells the shell before the shell decides:
/// the click holds the view's lease, so the shell may neither read
/// nor update it (a re-entrant access is the gpui crash). These
/// facts are everything the routing rules need to know about the
/// view a click came from.
/// The settings a chat reads from the config, apart from its folder's
/// tools: what a settings save hands every open chat.
pub struct ChatSettings {
    pub memory_enabled: bool,
    pub max_tool_rounds: Option<usize>,
    pub grace_rounds: Option<usize>,
    pub max_turn_tokens: Option<u64>,
    pub tool_guidance: gertie_core::ToolGuidance,
    pub workspace_state: bool,
    pub compact_at: Option<u64>,
    pub repo_map_budget: Option<usize>,
    pub settle_command: Option<String>,
    pub default_mode: PermissionMode,
    pub config_path: Option<std::path::PathBuf>,
}

pub struct ClickOrigin {
    /// The clicked view's workspace root.
    pub root: std::path::PathBuf,
    /// The session the clicked view has open, if any.
    pub session: Option<SessionId>,
    /// A turn is running in the clicked view: it keeps running, so
    /// the click lands in another view.
    pub streaming: bool,
    /// The clicked view's own records: a folder it adopts is built
    /// with them.
    pub scopes: crate::bootstrap::ChatScopes,
    /// The clicked view's entity, so the router never reads or updates
    /// it while its own click lease is live (it may not be `active`).
    pub view_id: Option<gpui_kit::EntityId>,
}

/// What a chat asks of the window shell, the views it cannot make
/// itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellRequest {
    /// A new chat while this one's turn runs: a second view, so the
    /// running turn keeps going.
    NewChat,
    /// A new chat in its own git worktree of the asking chat's repo.
    NewWorktreeChat { repo: std::path::PathBuf },
    /// A new chat filed under a project, asked for when this view
    /// can't take it (a turn runs, or it is a worktree tab).
    NewChatIn { project: i64 },
    /// The status column answered another open chat's question: the
    /// owning view applies it to its own card (issue #33).
    AnswerAsk {
        session: SessionId,
        ask: u64,
        answer: String,
    },
    /// Show another open chat (a permission ask is reviewed where its
    /// diff is).
    ShowSession { session: SessionId },
    /// Start a chat with its first message (#70).
    Start(Box<StartChat>),
    /// Start a card of the Slate (#71).
    StartCard {
        repo: String,
        id: i64,
        worktree: bool,
    },
}

/// A message as it goes out: the words, the row the record keeps (with
/// its pictures' markers), and the pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstMessage {
    pub text: String,
    pub stored: String,
    pub images: Vec<String>,
}

impl From<String> for FirstMessage {
    fn from(text: String) -> Self {
        Self {
            stored: text.clone(),
            text,
            images: Vec::new(),
        }
    }
}

/// A chat that starts with its message already said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartChat {
    pub repo: std::path::PathBuf,
    pub title: String,
    pub message: FirstMessage,
    /// In a git worktree of its own.
    pub worktree: bool,
    /// None: what new chats open in.
    pub mode: Option<PermissionMode>,
    pub project: Option<i64>,
    /// The Slate's card it is for.
    pub card: Option<i64>,
    /// Bring it on screen, or let it run behind the chat that is.
    pub show: bool,
}

/// The shell hook: weak to the shell, set by tabs.rs. None in tests
/// and headless, where one view is the whole window.
pub type ShellAsk = Arc<dyn Fn(ShellRequest, &mut Window, &mut Context<ChatView>)>;

/// A sidebar row's state across every open view, set by the shell:
/// what a conversation is doing while it may not be on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMark {
    /// A turn is running (a static dot, no repaint to say busy).
    Running,
    /// The run paused on its rate limit, waiting for the human.
    Limited,
    /// A turn finished while another conversation was up.
    Unseen,
}

/// What the shell decided, phrased as work for the clicked view to do
/// on itself. Every arm that lands the session in the clicked view is
/// an instruction, not a shell-side write: the click holds that
/// view's lease, and a re-entrant read or update under a listener is
/// the crash this shape exists to prevent.
pub enum SessionRouting {
    /// Rule 1: the clicked tab's root matches the session's; the view
    /// loads the session itself.
    Here,
    /// Rule 3: the clicked tab is pristine and adopts the session's
    /// workspace, then loads the session.
    Adopt(Box<crate::bootstrap::Switched>),
    /// Rules 3 and 4: the session's workspace refused the switch; the
    /// view says so.
    Refused(String),
    /// Rules 2 and 4: the session loaded in the tab that holds its
    /// workspace, or in a new one; the clicked view has nothing to do.
    Elsewhere,
}

/// The sidebar's routing hook: the workspace shell decides which tab
/// a session's click belongs in (same root, a tab that holds it, a
/// pristine adopter, or a new tab) and answers with the clicked
/// view's share of the work, if any.
pub type SessionRouter = Arc<
    dyn Fn(
        gertie_core::SessionId,
        Option<String>,
        ClickOrigin,
        &mut Window,
        &mut Context<ChatView>,
    ) -> SessionRouting,
>;

pub type SwitchWorkspace = Arc<
    dyn Fn(
            &std::path::Path,
            &crate::bootstrap::ChatScopes,
        ) -> Result<crate::bootstrap::Switched, String>
        + 'static,
>;

/// Binds the keymap's default rules directly, the test-fixture
/// path. The app binds through `keymap::load_and_bind` (the same
/// defaults, plus the user's keymap.toml on top).
pub fn bind_chat_keys(cx: &mut App) {
    crate::keymap::bind_rules(&crate::keymap::default_rules(), cx);
}

/// One file's change in the turn-diff panel, resolved at open time,
/// the panel never re-reads the ledger while it shows.
struct TurnFileView {
    path: std::path::PathBuf,
    /// The checkpoint to restore this path's pre-turn content from.
    checkpoint: gertie_core::CheckpointId,
    diff: FileDiff,
}

/// Text files diff; binary files refuse, a lossy text rendering would
/// lie about what changed.
enum FileDiff {
    Text(crate::diff::Patch),
    Binary { before: usize, after: usize },
}

/// The open turn-diff modal: this turn's files, and a focus handle so
/// escape closes it.
struct TurnDiffPanel {
    files: Vec<TurnFileView>,
    focus: gpui_kit::FocusHandle,
}

/// One row of the panel's list, as data, `AnyElement` isn't `Clone`,
/// so (like the transcript) rows re-render from data on every paint.
enum TurnDiffRow {
    /// A file's header: path, ± summary, expand toggle.
    Header(usize),
    /// Where a run of changes sits: "@@ -12,7 +12,9 @@".
    Hunk(String),
    /// A diff line, colored by its kind.
    Diff(crate::diff::Line),
    /// A muted note: unchanged, omitted count, binary refusal.
    Note(String),
}

/// A session inside its undo window: ✕ clicked, store row still there,
/// purge task scheduled. The vec membership is the "not yet purged"
/// marker, undo removes the entry, the purge finds nothing to do.
/// The snooze delay: how far a limited turn's resume is put off. Not
/// parsed from the provider's reported reset time (Retry-After and
/// friends differ per wire), a fixed half hour is the boring middle,
/// and a fired-but-still-limited turn just ends limited again for a
/// human decision.
const SNOOZE_MINUTES: u64 = 30;

struct PendingDelete {
    session_id: SessionId,
    /// The title at delete time, the toast speaks in past tense about
    /// a row that no longer exists to ask.
    title: String,
}

/// A workspace listing for @-mentions: the root, when it was walked,
/// and the sorted paths.
type MentionListing = std::cell::RefCell<
    Option<(
        std::path::PathBuf,
        std::time::Instant,
        std::rc::Rc<Vec<String>>,
    )>,
>;

/// How long a mention listing is reused before the next walk.
const MENTION_LISTING_FRESH: std::time::Duration = std::time::Duration::from_secs(5);

/// A turn's files changed and read, with the span end and finished
/// call count they were folded at: `((end, done), (changed, read))`.
type TouchCounts = ((usize, usize), (usize, usize));

/// A run of steps' counts, with the run's end and finished call count
/// they were taken at.
type RunCounts = ((usize, usize), live::StepCounts);

pub struct ChatView {
    store: Arc<SessionStore>,
    provider: Option<Arc<AnyProvider>>,
    snapshots: Option<Arc<SnapshotStore>>,
    tools: ToolRegistry,
    endpoint_label: String,
    /// The other model a reply can be asked of again, when there is one.
    retry_endpoint: Option<gertie_providers::Endpoint>,
    /// Proposed skills (#119), and the cards read from it. None for one
    /// that is no longer on record.
    skill_changes: Option<Arc<gertie_core::SkillChangeStore>>,
    skill_cards: std::collections::HashMap<gertie_core::ChangeId, Option<skill_card::SkillCard>>,
    /// The latest request, when it was asked again of that model.
    retry: Option<retry::Retry>,
    /// Per-turn request framing (identity, policy, skill index). Not
    /// part of history: the DB stays canonical.
    system_prompt: Option<String>,
    user_config_dir: Option<std::path::PathBuf>,
    voice_cache: crate::voice::VoiceCache,
    /// Session instructions (AGENTS.md, the always-layer), framing
    /// like the prompt, threaded through on every request.
    instructions: Option<String>,
    /// The memory index, snapshotted at session start, frozen for the
    /// session. Swapped on workspace switch with the rest of the
    /// framing.
    memory_index: Option<String>,
    /// Long-term memory (M6): the flag gates extraction and dreaming,
    /// the store is the shared handle (both tiers), the extract model
    /// name picks the endpoint for the session-end call (None = this
    /// session's own endpoint). Filled from config at construction.
    memory_enabled: bool,
    memory_store: Option<Arc<gertie_core::MemoryStore>>,
    /// The footer's memory word, cached: computing it reads every
    /// topic file, and the footer renders every frame (every token of
    /// a streaming turn). Keyed by the store's fingerprint, so a write
    /// from anywhere (panel, agent, editor) shows on the next frame.

    /// The @-mention popup's last answer, keyed by the query and the
    /// root: the composer's popup asks every frame while it is open.
    mention_cache: std::cell::RefCell<Option<(String, std::path::PathBuf, Vec<MentionMatch>)>>,
    /// The workspace listing @-mentions filter, walked once per root
    /// and reused while fresh: a keystroke filters a list in memory
    /// instead of walking the tree on the UI thread.
    mention_listing: MentionListing,
    /// The extraction provider, resolved at construction (the named
    /// endpoint, else the session's own). None = extraction disabled.
    memory_extract_provider: Option<Arc<dyn gertie_core::Provider>>,
    /// Extraction debounce: last extraction trigger per session, the
    /// compaction path can fire several times an hour.
    last_memory_extract: std::collections::HashMap<u64, Instant>,
    /// The turn-boundary pass (#124): its idle wait, then its model
    /// call. Dropping it cancels both; a new turn does.
    turn_extract: Option<gpui_kit::Task<()>>,
    /// Per session, what it held at its last finished pass, so a pass
    /// runs only on new material.
    extract_marks: std::collections::HashMap<u64, gertie_core::memory_turn::Passes>,
    /// Automatic writes waiting on keep or undo (#124), by card id: the
    /// changelog rows and the proposal they came from.
    pending_memory_undo: std::collections::HashMap<
        String,
        (
            Vec<i64>,
            Arc<gertie_core::MemoryStore>,
            gertie_core::memory_extract::Proposal,
        ),
    >,
    /// Sessions already checked for stale proposals (#124).
    stale_checked: std::collections::HashSet<u64>,
    /// The memory panel's rows: a fresh scan at open and after every
    /// vote. Empty when there is no store (headless, tests) or the
    /// store is empty; the panel and the footer word both hide then.
    memory_rows: Vec<gertie_core::MemoryEntry>,
    /// Per row id, the cited files that changed since the entry was
    /// written: computed with the rows, read by the panel.
    memory_drift: std::collections::HashMap<String, Vec<String>>,
    /// The turn's round budgets, resolved from config at boot (None =
    /// the loop's built-in defaults). Every TurnSpec carries them.
    max_tool_rounds: Option<usize>,
    grace_rounds: Option<usize>,
    max_turn_tokens: Option<u64>,
    /// The running turn's requests and tokens so far, its workers'
    /// included (#179): shown beside Stop.
    turn_spend: (usize, u64),
    /// Proposals awaiting their card's answer: the call id routes the
    /// decision to the store apply (approve) or the consumed mark (deny).
    /// The memory card being answered was answered with Edit (#49):
    /// set around the decision so the review record can say so.
    proposal_edit: bool,
    /// Calls the model is still writing this round (#97).
    pub(crate) writing: Vec<turn::Writing>,
    /// The log holds its newest step, its top, while the user is there (see
    /// `follow_work_top`), and last frame's offset and extent, to
    /// tell the user's scrolling from a layout change.
    pub(crate) work_stuck: bool,
    /// Scrolled up into the conversation: the header is its slim row
    /// (#105).
    pub(crate) header_slim: bool,
    /// Steps whose card the user opened from the running list.
    pub(crate) live_open: std::collections::HashSet<usize>,
    pending_memory_apply: std::collections::HashMap<
        String,
        (
            gertie_core::memory_extract::Proposal,
            Arc<gertie_core::MemoryStore>,
            SessionId,
        ),
    >,
    /// The palette's confirm-ask id, so the answer routes to the mode
    /// change instead of a tool run. Set by `full_access_confirm`,
    /// consumed in `decide_tool`.
    pending_mode_confirm: Option<u64>,
    /// The transcript's find bar: the query (Some = open) and which
    /// match is current. Matches recompute from the turns on demand;
    /// the bar walks them with Enter/Shift+Enter, Esc closes.
    find: Option<(String, usize)>,
    /// The composer popups' selected row (slash and mentions share
    /// the grammar) with the query token it was walked under: the
    /// walk resets when the token changes (a real edit), and
    /// survives the newline insert Enter itself performs.
    popup_selection: Option<(usize, String)>,
    /// The find bar's input, a second InputState beside the composer's.
    find_input: Entity<InputState>,
    sessions: Vec<gertie_core::SessionSummary>,
    /// None until the first message, empty chats don't exist as rows, so
    /// the sidebar shows only real conversations.
    session_id: Option<SessionId>,
    turns: Vec<Turn>,
    /// Canonical conversation the loop reads and extends across turns.
    history: SharedHistory,
    /// Index of the assistant turn currently receiving deltas; None until
    /// the first delta of a round (tool rounds each get their own row).
    streaming_assistant: Option<usize>,
    /// Last persisted row, the parent for whatever is appended next.
    last_db_id: Option<MessageId>,
    /// What the agent is up to right now, for the status line, the loop
    /// goes quiet between streaming rounds, and silence reads as a hang.
    activity: String,
    /// The current work run's accumulated wall-clock time. Starts at
    /// the turn's first event, accumulates across system-imposed pauses
    /// (round budget, rate limit: the wait is part of the work), and
    /// resets when the human acts (a new send, a stop, a rewind) or the
    /// work completes. The footer's "run 12:30".
    run_elapsed: std::time::Duration,
    /// When the current accumulation segment began. None = no run is
    /// live (the clock shows nothing).
    run_started: Option<Instant>,
    /// When the current activity began. The status line's clock resets
    /// with every change, thinking, a tool, thinking again, so the
    /// number always answers "how long has THIS been going on".
    activity_at: Instant,
    /// The last event the loop delivered, any event, a reply's bytes
    /// arriving included (#91). The status line's quiet gauge hangs off
    /// it: nothing new for [`QUIET_AFTER`] while the model chews, and
    /// "slow" gets distinguished from "stopped"; past [`NO_REPLY_AFTER`]
    /// with no tool running, the seam says "no reply".
    last_event_at: Instant,
    /// Running tool cards' clocks, keyed by wire call id. A tool can
    /// outlive several silent minutes; its card's "running · 2m 05s"
    /// is its own time, not the turn's.
    tool_starts: std::collections::HashMap<String, Instant>,
    /// What spawned workers are doing right now, the same handle the
    /// turn's spec carries: the agent tools' worker loops write their
    /// steps into it, the working tick reads them into the line (the
    /// leader's stream parks inside the agent tool, so its own events
    /// say nothing while the worker runs).
    worker_progress: gertie_core::WorkerProgress,
    /// The leader call id of the agent tool currently running, if
    /// any: the tick's key into the progress map.
    active_worker_call: Option<String>,
    /// Whether the current activity label is the newest running card's
    /// own label, set by the paths that start or approve a call. The
    /// card-is-the-now rule reads it: while the label IS the card's and
    /// the user is pinned to the bottom, the row would only echo the
    /// card, so it stays quiet and the run total rides the card
    /// instead. Every other label (thinking, writing, worker steps,
    /// done labels) is news the card can't speak, and clears the flag.
    activity_echoes_card: bool,
    /// While the model reasons (#174): its thinking so far this
    /// request, in estimated tokens. The live line and the seam show
    /// it; any new activity clears it.
    thinking: Option<u64>,
    /// Snapshot of the transcript list's tail-following, taken at the
    /// top of render: the live value lives behind the list state's
    /// RefCell, which the list holds mutably borrowed while painting
    /// its items, so the row (rendered inside that paint) reads this
    /// copy instead. Scroll events dispatch before the frame's render,
    /// so the snapshot is current for every read this frame.
    tail_following: bool,
    /// A write card's before-content, keyed by wire call id: what the
    /// file held when the call arrived, captured before anything can
    /// run. The diff face diffs the arguments against it, exact at
    /// whatever moment the card renders this session.
    before_contents: std::collections::HashMap<String, String>,
    /// This chat's window, captured at construction, the composer's
    /// placeholder swaps from windowless async contexts (turn start
    /// and end both live inside the turn driver's spawn).
    window_handle: AnyWindowHandle,
    /// Session token totals from the provider's usage events, persisted
    /// per session, so a resumed chat shows what it spent before too.
    usage: (u64, u64, u64),
    /// Token totals across all sessions, for the settings panel.
    /// Refreshed when the panel opens, never per render.
    total_usage: (u64, u64, u64),
    /// The last request's context size (prompt + completion), what the
    /// next request carries, the number the compaction check watches.
    /// Shown as a live gauge under the composer.
    context_used: u64,
    /// The provider's context window, when it declares one, the gauge's
    /// denominator.
    context_window: Option<u64>,
    /// Prompt templates for `/name` expansion in the composer. The
    /// builtins /compact, /export, /new and /settings are methods,
    /// not files.
    templates: Vec<gertie_tools::templates::Template>,
    /// The folder the agent's tools run in, shown in the footer so
    /// "which project am I talking about" is always answered on screen.
    workspace_root: std::path::PathBuf,
    /// The reclaim command a manual settle runs in the settling
    /// session's recorded workspace (config: settle_command).
    settle_command: Option<String>,
    /// The project check run before an editing turn ends (#40).
    verify: Option<String>,
    /// The lens, the critique and the mockups' reach in this folder
    /// (#51, #172, #175).
    design: crate::bootstrap::RootDesign,
    /// Why the critique can't run was said in this chat: once is enough.
    critique_warned: bool,
    /// How much the tool definitions coach the model (#42).
    tool_guidance: gertie_core::ToolGuidance,
    /// Whether turns start with the workspace state (#55).
    workspace_state: bool,
    /// The last check this chat ran (#55): passed, and when.
    last_check: Option<(bool, std::time::Instant)>,
    /// The compaction ceiling in tokens (config: [turn] compact_at_tokens).
    compact_at: Option<u64>,
    /// The repo map's budget in tokens (#41), None when it is off.
    repo_map_budget: Option<usize>,
    /// Each session's map, per root it ran in: rendered on the session's
    /// first turn in this process, then frozen, so switching away and
    /// back sends the same bytes (one slot used to re-render on every
    /// switch back, missing the prompt cache once each time).
    session_maps: std::collections::HashMap<
        (SessionId, std::path::PathBuf),
        gertie_core::repo_map::SessionMap,
    >,
    /// The command palette (Ctrl+K): the kit's field + keyboard nav,
    /// pointed at the store's FTS index by the callbacks in render.
    palette: Entity<CommandState>,
    /// Its field, drawn here: the kit's own row has one height.
    palette_input: Entity<InputState>,
    /// Whether the palette is on screen.
    palette_open: bool,
    /// The hits behind the palette's rows, in search-rank order, the
    /// row index a confirm hands back indexes this vector.
    palette_hits: Vec<gertie_core::HistoryHit>,
    /// How many messages match, past the page the palette shows.
    palette_total: usize,
    /// Projects whose name or folder matches the palette query: rows
    /// above the history hits, confirming one opens its group.
    palette_projects: Vec<gertie_core::Project>,
    /// The sidebar's scroll position: a palette jump to a project
    /// scrolls its header into view.
    sidebar_scroll: gpui_kit::ScrollHandle,
    /// The `>` mode's matched commands, same row-index contract.
    palette_commands: Vec<(&'static str, &'static str, crate::palette::PaletteCommand)>,
    /// The query the palette is sitting on, the pick ledger's key and
    /// the mode switch (`>` = commands).
    palette_query: String,
    /// The turn-diff modal, when open, raised from a tool card's
    /// "turn diff" button, dismissed by escape, backdrop, or restore.
    turn_diff: Option<TurnDiffPanel>,
    /// Which file's diff is expanded in the panel, one at a time.
    turn_diff_open: Option<usize>,
    /// The panel's scroll list, reset on each open.
    turn_diff_list: ListState,
    /// What each turn sent (#59), by its user message row: turns run
    /// since the app started, plus the chat's last turn from the store.
    sent: std::collections::HashMap<MessageId, sent_view::SentSnapshot>,
    /// The turn whose snapshot the running turn fills.
    sent_latest: Option<MessageId>,
    /// The "what Gertie sent" panel, when open.
    sent_panel: Option<sent_view::SentPanel>,
    /// Shared approval registry: leader and worker asks, one answer path.
    broker: Arc<PermissionBroker>,
    next_card_ask_id: std::cell::Cell<u64>,
    /// Worker broker ask id -> turn token that owns it on this view.
    /// Unscoped asks are owned by the live turn that surfaced them.
    worker_ask_owners: std::collections::HashMap<u64, gertie_core::TurnToken>,
    /// The front's current session, read by subagent dispatch to link
    /// worker runs to the chat that dispatched them.
    session_scope: gertie_core::SessionScope,
    /// This chat's mode as it is now, its own: the running turn reads
    /// it before every call and its workers inherit it, so a switch
    /// applies at once.
    mode_scope: gertie_core::ModeScope,
    /// The pictures each turn shows (see `media`), by call or message.
    media: std::collections::HashMap<media::MediaKey, Vec<std::path::PathBuf>>,
    /// The chat's decoded pictures (see [`media::ChatImages`]).
    images: Entity<media::ChatImages>,
    /// Pictures' pixel sizes, read once from their headers.
    media_sizes:
        std::cell::RefCell<std::collections::HashMap<std::path::PathBuf, Option<(u32, u32)>>>,
    /// Which page each mockup render shows: its "Open live" target.
    media_pages: std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
    /// The mockup renders that could use the web (#175), for their
    /// caption.
    media_online: std::collections::HashSet<std::path::PathBuf>,
    /// What each screenshot pictures (its page), so versions of one
    /// page show once per reply.
    media_subjects: std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
    /// A mockup failed to render once in this chat (no Chromium, say):
    /// said once, then quiet.
    render_warned: bool,
    /// The picture the full-size viewer shows, when it is open.
    viewer: Option<std::path::PathBuf>,
    /// The viewer's keys: Escape and the arrows.
    viewer_focus: gpui_kit::FocusHandle,
    /// This chat's settings as they are now, shared with its running
    /// turn, which reads them at every round: a settings save reaches
    /// the work in flight.
    live: gertie_core::LiveSettings,
    /// The folder the running turn works in: settings for another
    /// folder (a switch waiting for the turn to end) are not published
    /// to it.
    turn_root: Option<std::path::PathBuf>,
    /// Whether bash runs inside the Landlock sandbox (config), the
    /// auto mode's bash approval keys off it.
    sandbox_bash: bool,
    /// This session's permission mode, the chip's state and the next
    /// turn's posture. Follows the open session; a fresh chat starts
    /// at the configured default.
    mode: PermissionMode,
    /// The sidebar's routing hook: set by the workspace shell (tabs.rs)
    /// so a cross-workspace click lands in the right tab. None in
    /// tests and headless, where the local switch is the whole story.
    session_router: Option<SessionRouter>,
    /// The shell's hook for views this chat cannot make itself.
    shell_ask: Option<ShellAsk>,
    /// Every open view's state per conversation, for the sidebar's
    /// markers; pushed by the shell each frame.
    session_marks: std::collections::HashMap<SessionId, SessionMark>,
    /// The mode menu's open state (the chip's click opens it; picking
    /// a row applies, full access opens the confirm card first).
    mode_menu: bool,
    /// The mode new sessions open in ([permissions] default_mode).
    default_mode: PermissionMode,
    input: Entity<TextareaState>,
    /// Session-rename flow: which sidebar row is being renamed, and the
    /// field editing its title (Enter commits; clicking away cancels).
    renaming: Option<SessionId>,
    rename_input: Entity<InputState>,
    /// Reply inputs for pending permission cards, keyed by turn index,
    /// the deny-with-feedback path: the human's text rides back to the
    /// model in the tool result. Created on first render (that's where
    /// a window handle exists), dropped when the card is answered.
    approval_replies: std::collections::HashMap<usize, Entity<InputState>>,
    /// Deleted-but-restorable sessions: off every list the moment ✕ is
    /// clicked, still in the store behind the undo toast at the
    /// sidebar's foot. The purge task drops the row when the window
    /// closes; undo pulls the entry back out first.
    pending_deletes: Vec<PendingDelete>,
    /// The snooze promise: this open session's limited turn will be
    /// resumed by itself, thirty minutes out. One shot, cleared by the
    /// fire, a manual resume, a fresh send, or a fresh limit; the
    /// pending timer no-ops whenever the field no longer agrees.
    snoozed: Option<SessionId>,
    /// Whether the sidebar's settled fold is expanded. Collapsed by
    /// default, settled work is put down, not gone; one click brings
    /// it back.
    settled_open: bool,
    /// The sidebar's groups: named folders, refreshed with the
    /// sessions (`reload_lists`).
    projects: Vec<gertie_core::Project>,
    /// Which project header is being renamed; it shares the rename
    /// field with the session rows.
    renaming_project: Option<i64>,
    /// The add button's name field is up (the same rename field).
    creating_project: bool,
    /// Whether the "Other" group is folded, persisted as a store flag.
    other_collapsed: bool,
    /// The project a blank chat started from: filed there when its
    /// first message creates the session.
    pending_project: Option<i64>,
    /// The conversation whose "move to project" list is open.
    moving: Option<SessionId>,
    /// The right column: the settings view.
    panel: Panel,
    /// The memory popover over the composer: this chat's memory.
    memory_popover: bool,
    /// The memory panel's retired section, unfolded.
    memory_show_retired: bool,
    /// When a click outside last closed the popover.
    memory_popover_closed: Option<std::time::Instant>,
    /// The model card over the composer: the model and its room.
    model_card: bool,
    /// The user rows that were steers: words sent into a running turn.
    /// They sit in the transcript as user messages but do not start a
    /// turn, so the work pane keeps the whole turn's work across them.
    steer_rows: std::collections::HashSet<MessageId>,
    /// When a click outside last closed the model card.
    model_card_closed: Option<std::time::Instant>,
    /// The composer has wrapped: the text on its own full-width row,
    /// the controls under it, until the text fits the slim row again.
    composer_stacked: bool,
    /// The words are too narrow for the slim row, whatever is typed.
    words_tight: bool,
    /// The text's width in the slim row, the measure for going back.
    composer_inline_width: gpui_kit::Pixels,
    /// A memory being edited in the popover, and its field.
    memory_edit: Option<(String, Entity<InputState>)>,
    /// The settings editor (summary + form), its Saved event bubbles
    /// to the workspace, which reloads the bootstrap and applies here.
    settings_panel: Entity<SettingsPanelView>,
    list_state: ListState,
    streaming: bool,
    /// Mid-run steering: user messages land in the running turn at the
    /// next round boundary. Set while a turn drives; cleared at its end.
    steer_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// The running turn's stop line: a send ends the turn, dropping
    /// its future (tools and workers with it). Lives as long as the
    /// turn, like the steer channel.
    stop_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Follow-ups typed while a turn runs (Enter), queued rows
    /// mirrored from the store: they go out together, as one message,
    /// when the current turn ends. A stop holds them (so does a
    /// restart), and they survive both because they were rows all along.
    queued: Vec<gertie_core::QueuedFollowup>,
    /// Steers sent to the running turn that the loop hasn't confirmed
    /// reading yet: shown above the composer until they join, and
    /// queued if the turn ends first, so a steer is never lost.
    steers_in_flight: Vec<String>,
    /// The round the running turn is in (#58), mirrored to the store so
    /// a quit or a crash leaves it to resume.
    open_round: Option<gertie_core::OpenRound>,
    /// A resumed round's calls, handed to the next `drive_turn`.
    resume_calls: Vec<ToolCall>,
    /// Resumed calls whose target file changed while the app was
    /// closed: their cards say so before anyone approves.
    stale_calls: std::collections::HashSet<String>,
    /// The prompt-recall walk (ArrowUp in an empty composer), when the
    /// composer is riding one.
    recall: Option<Recall>,
    /// An "edit from here" waiting on its user's choice, the confirm
    /// row above the queue shows it.
    pending_rewind: Option<PendingRewind>,
    /// The rewind safety guard, built by the workspace (see
    /// `LiveElsewhere`): consulted before any file restore.
    live_elsewhere: LiveElsewhere,
    /// The workspace switch, built by the workspace (see
    /// `SwitchWorkspace`): the footer's word asks it, the chat applies
    /// what it returns.
    switch: SwitchWorkspace,
    /// The worktree branch naming, when this chat works in its own
    /// worktree: the branch is renamed from the session's first
    /// message, so a tab reads `gertie/fix-the-flaky-widget` where it
    /// read `gertie/tab-3`. None for shared-workspace tabs.
    branch_naming: Option<crate::worktree::BranchNaming>,
    /// F6's area containers: the sidebar, the transcript, and the
    /// right column each track one of these; focusing one means the
    /// area (or some control inside it) holds focus.
    sidebar_focus: gpui_kit::FocusHandle,
    transcript_focus: gpui_kit::FocusHandle,
    side_focus: gpui_kit::FocusHandle,
    /// Each area's last-focused control, the cycle restores it when
    /// it comes back around.
    focus_memory: std::collections::HashMap<FocusArea, gpui_kit::FocusHandle>,
    /// Images waiting to ride with the next sent message.
    attachments: Vec<Attachment>,
    /// Unsent drafts of the conversations not in view, keyed by
    /// session (`None` is the blank new chat). In memory: the shell
    /// keeps a view holding one alive (`holds_unsaved`).
    drafts: std::collections::HashMap<Option<SessionId>, Draft>,
    /// Where sent images are filed (the DB keeps the path). `None`
    /// when the platform names no data dir: images then ride
    /// wire-only and don't survive a reload.
    attachments_dir: Option<std::path::PathBuf>,
    /// Bytes of the streaming assistant row already written to the
    /// store. Deltas persist in coarse steps (a write per token would
    /// dominate the render loop); transitions flush the rest.
    stream_persisted: usize,
    /// Tool cards with expanded output (beyond the 12-line preview),
    /// keyed by turn index; cleared on session switch.
    expanded_tools: std::collections::HashSet<usize>,
    /// Runs of finished tool calls shown expanded into their full
    /// cards, keyed by the run's first index; cleared with the rest
    /// of the index-keyed state.
    expanded_runs: std::collections::HashSet<usize>,
    /// Memoized markdown parses per transcript row (the turn index):
    /// text is append-only per row, so a length match reuses the
    /// parse. Cleared when a reload replaces the turns.
    markdown_cache: std::cell::RefCell<crate::markdown::ParseCache>,
    /// Memoized tool-card faces per turn index (see [`ToolFace`]).
    tool_face: std::cell::RefCell<std::collections::HashMap<usize, ToolFace>>,
    /// The last repaint a streaming delta asked for, deltas coalesce
    /// to [`STREAM_NOTIFY_CADENCE`].
    stream_notify: Option<std::time::Instant>,
    /// The status column's facts for the open session (issue #33),
    /// folded from its rows on open and from live events after.
    status_facts: status::StatusFacts,
    /// Bumped whenever the facts change or the tab comes back: the
    /// grounding cache's key, with the memory store's fingerprint.
    status_version: u64,
    /// DEPENDS ON, cached (the evidence check hashes files).
    status_ground: std::cell::RefCell<Option<status::GroundCache>>,
    /// Whether the column is folded to its rail, persisted per
    /// conversation as a store flag.
    status_collapsed: bool,
    /// Each call's kind for the panes (#54), memoized by call id.
    call_kinds: std::cell::RefCell<std::collections::HashMap<String, shape::Kind>>,
    /// A finished call's one-line result summary, by row: the work log
    /// redraws every frame, and a summary reads the whole result.
    done_summaries: std::cell::RefCell<std::collections::HashMap<usize, String>>,
    /// A step's words in the work log (#141), by row and state: reading
    /// a command into words parses it, and the log redraws every frame.
    step_labels: std::cell::RefCell<std::collections::HashMap<(usize, bool, bool), String>>,
    /// Each turn's files changed and read, by its first row, with the
    /// span's end and finished calls it was folded at: the fold reads
    /// every result and checks every path on disk, once per change.
    touch_counts: std::cell::RefCell<std::collections::HashMap<usize, TouchCounts>>,
    /// Each run of steps' counts for the words' line, by its first row,
    /// with the run's end and finished calls they were taken at.
    step_counts: std::cell::RefCell<std::collections::HashMap<usize, RunCounts>>,
    /// The rail's open popover: which project (None: Other) and the
    /// height it opened at.
    rail_popover: Option<(Option<i64>, f32)>,
    /// The step a words mark asked for (its call's row): the log opens
    /// its card and scrolls to it on the next render (#98).
    pub(crate) scroll_to_call: Option<usize>,
    /// The checkpoint a dot asked for (its question's row): the log
    /// scrolls to its separator on the next render (#98).
    pub(crate) scroll_to_checkpoint: Option<usize>,
    /// The chat's plan (#69), shared with its running turn.
    plan: gertie_core::PlanHandle,
    /// The headline of the plan last shown: another one takes the tab.
    plan_headline: Option<String>,
    /// The field that adds a step, and the step being reworded.
    plan_add: Option<Entity<InputState>>,
    plan_reword: Option<(u32, Entity<InputState>)>,
    work_tab: plan_view::WorkTab,
    board: slate_view::Board,
    home: home::Home,
    issues: issues_view::Issues,
    /// A new worktree's setup command is running, and the message that
    /// goes out once it is done, with the chat it is for.
    setting_up: bool,
    after_setup: Option<(SessionId, FirstMessage)>,
    /// What names the worktree's branch, when it isn't the first message.
    branch_words: Option<String>,
    /// The last turn ended because someone pressed Stop.
    stopped_by_hand: bool,
    /// What a clicked mark lit, and when.
    flash: Option<(crate::chat::panes::Flash, std::time::Instant)>,
    /// The setup the empty chat does when no endpoint exists.
    first_run: first_run::FirstRun,
    /// Whether the memory panel shows the entries that need nothing:
    /// `None` until clicked, when they fold behind any that do.
    memory_show_kept: Option<bool>,
    /// The work side, opened by hand. Folded is the resting state: the
    /// words get the room until someone asks for the log.
    work_open: bool,
    /// Whether the open work side shares the window with the words (the
    /// last frame's layout), rather than being folded or laid over them.
    pub(crate) work_split: bool,
    /// The work side last opened over the words: a new turn folds that,
    /// and leaves a side-by-side one as the reader set it.
    work_over_words: bool,
    /// The work side is showing this frame, split or laid over.
    work_shown: bool,
    /// The question whose turn the log's foot acts on, when one is
    /// picked; the latest otherwise.
    work_turn: Option<usize>,
    /// When each question was asked, for the ones this run saw.
    asked_at: std::collections::HashMap<MessageId, Instant>,
    /// How long each finished call took, for the ones this run saw.
    tool_times: std::collections::HashMap<String, std::time::Duration>,
    /// The approval in front of you, and since when: Enter answers it.
    approval_up: Option<(usize, Instant)>,
    /// Where each edit sits in its file, memoized by row (#54).
    change_spans: std::cell::RefCell<std::collections::HashMap<usize, Vec<(f32, f32)>>>,
    /// The work log, virtualized (#113): only the rows on screen are
    /// laid out. Its rows as last built, and whether the reader has
    /// scrolled it since (set by the list's scroll handler).
    pub(crate) work_list: ListState,
    pub(crate) work_rows: std::rc::Rc<live::WorkRows>,
    pub(crate) work_scrolled: std::rc::Rc<std::cell::Cell<bool>>,
    /// The project check's verdict this turn (#40's Checked event).
    turn_checked: Option<bool>,
    /// Boot profiling: the view's clock, and whether the first
    /// render has stamped itself (GERTIE_BOOT_TRACE).
    started: std::time::Instant,
    first_frame_done: bool,
    /// Whether the left sidebar is folded to its rail, persisted as
    /// one app-wide store flag (the sidebar is chrome, not session
    /// state).
    sidebar_collapsed: bool,
    /// Pending asks in the other open chats of this chat's project,
    /// pushed by the shell every frame.
    project_asks: Vec<status::ProjectAsk>,
    /// Every other open chat's pending asks (the rail popover's).
    open_asks: Vec<status::ProjectAsk>,
    /// Ask cards answered from another chat's status column, by wire
    /// call id: the card says where its answer came from.
    answered_from_column: std::collections::HashSet<String>,
}

/// Everything ChatView::new needs besides the window and its
/// context. Built once per view by the only builder (tabs.rs),
/// so the 27-argument constructor becomes one struct and a
/// change anywhere touches one shape.
#[derive(Clone)]
pub struct ChatViewConfig {
    pub store: Arc<SessionStore>,
    pub provider: Option<Arc<AnyProvider>>,
    pub snapshots: Option<Arc<SnapshotStore>>,
    pub tools: ToolRegistry,
    pub endpoint_label: String,
    pub system_prompt: Option<String>,
    pub instructions: Option<String>,
    pub config_dir: Option<std::path::PathBuf>,
    pub memory_index: Option<String>,
    pub memory_enabled: bool,
    pub memory_store: Option<Arc<gertie_core::MemoryStore>>,
    pub memory_extract_provider: Option<Arc<dyn gertie_core::Provider>>,
    pub max_tool_rounds: Option<usize>,
    pub grace_rounds: Option<usize>,
    pub max_turn_tokens: Option<u64>,
    pub templates: Vec<gertie_tools::templates::Template>,
    // The folder the agent's tools run in, shown in the footer.
    pub workspace_root: std::path::PathBuf,
    // The reclaim command a manual settle runs in the settling
    // session's recorded workspace (config: settle_command).
    pub settle_command: Option<String>,
    // The project check run before an editing turn ends (#40).
    pub verify: Option<String>,
    // What turns here do about UI work (#51, #172, #175).
    pub design: crate::bootstrap::RootDesign,
    // How much the tool definitions coach the model (#42).
    pub tool_guidance: gertie_core::ToolGuidance,
    // Whether turns start with the workspace state (#55).
    pub workspace_state: bool,
    // The compaction ceiling in tokens (config: [turn] compact_at_tokens).
    pub compact_at: Option<u64>,
    // The repo map's budget in tokens (#41), None when it is off.
    pub repo_map_budget: Option<usize>,
    pub broker: Arc<PermissionBroker>,
    pub session_scope: gertie_core::SessionScope,
    // Worker dispatch reads this turn's posture; the chat sets it
    // at every turn start.
    pub mode_scope: gertie_core::ModeScope,
    // Whether bash runs inside the Landlock sandbox (config),
    // the auto mode's bash approval keys off it.
    pub sandbox_bash: bool,
    // The mode new sessions open in ([permissions] default_mode).
    pub default_mode: gertie_core::PermissionMode,
    // The settings editor over the live config.
    pub settings_panel: Entity<SettingsPanelView>,
    // Resume the newest stored session (window open), or start
    // blank (a new tab, two views on one session would diverge).
    pub resume: bool,
    // The worktree branch naming, when this chat works in its own
    // worktree: the branch is renamed from the session's first
    // message. None = a shared-workspace tab (nothing to rename).
    pub branch_naming: Option<crate::worktree::BranchNaming>,
    // The rewind safety guard, built by the workspace: refuses a
    // file restore while another tab streams in the same checkout.
    pub live_elsewhere: LiveElsewhere,
    // The workspace switch, built by the workspace (see the type):
    // the footer's word asks it, the chat applies the answer.
    pub switch: SwitchWorkspace,
    // The sidebar's routing hook (tabs.rs): a cross-workspace
    // session click lands in the tab that owns that workspace.
    // None = local switch only (tests, headless).
    pub session_router: Option<SessionRouter>,
}

impl ChatView {
    /// The constructor is UI-wiring, not an abstraction boundary; every
    /// argument is a genuine dependency of the view.
    #[allow(clippy::too_many_arguments)]
    pub fn new(config: ChatViewConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ChatViewConfig {
            store,
            provider,
            snapshots,
            tools,
            endpoint_label,
            system_prompt,
            instructions,
            config_dir,
            memory_index,
            memory_enabled,
            memory_store,
            memory_extract_provider,
            max_tool_rounds,
            grace_rounds,
            max_turn_tokens,
            templates,
            workspace_root,
            settle_command,
            verify,
            design,
            tool_guidance,
            workspace_state,
            compact_at,
            repo_map_budget,
            broker,
            session_scope,
            mode_scope,
            sandbox_bash,
            default_mode,
            settings_panel,
            resume,
            branch_naming,
            live_elsewhere,
            switch,
            session_router,
        } = config;

        // The composer is a multi-line text area: Enter sends,
        // Shift+Enter is a newline (long prompts, pasted snippets).
        // One row at rest, growing with content up to a cap, a tall
        // empty box made the attach button look lost beside it.
        // The palette is a component entity like the input: created
        // once, parked until Ctrl+K puts it on screen.
        let sidebar_collapsed = !store.store_flag(crate::chat::status::SIDEBAR_EXPANDED_FLAG);
        let palette = cx.new(|cx| CommandState::new(window, cx));
        let palette_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search your history, > for commands…")
        });
        cx.subscribe_in(
            &palette_input,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                let query = input.read(cx).value().to_string();
                this.palette_search(&query, cx);
                // A new query starts at its first row again.
                this.palette.update(cx, |palette, cx| {
                    if palette.selected_index().is_some() {
                        palette.set_selected_index(
                            Some(gpui_kit::component::IndexPath::default()),
                            window,
                            cx,
                        );
                    }
                });
            },
        )
        .detach();
        let turn_diff_list = ListState::new(0, ListAlignment::Top, px(256.));
        let work_list = ListState::new(0, ListAlignment::Top, px(256.));
        let work_scrolled = std::rc::Rc::new(std::cell::Cell::new(false));
        {
            let scrolled = work_scrolled.clone();
            work_list.set_scroll_handler(move |_, _, _| scrolled.set(true));
        }
        let find_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("find in this transcript…"));
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(IDLE_PLACEHOLDER)
                .auto_grow(1, 8)
        });
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter {
                secondary,
                shift: false,
            } = event
            {
                // A popup being open (slash commands or @-mentions)
                // means Enter accepts the top match instead of sending.
                let empty = this.input.read(cx).value().trim().is_empty();
                if empty && !*secondary && this.approve_with_enter(cx) {
                    return;
                }
                if !this.accept_slash_top(window, cx) && !this.accept_mention_top(window, cx) {
                    this.send(*secondary, window, cx)
                }
            }
            // Typing ends the recall walk, but recall's own writes
            // don't: the set text is the walk's, until the user edits.
            if let InputEvent::Change = event {
                // Typing also closes the mode menu: a popup left open
                // over the composer steals the next dispatch (the
                // menu anchors up from the footer chip, over the
                // composer's own area).
                if this.mode_menu {
                    this.mode_menu = false;
                }
                let value = this.input.read(cx).value().to_string();
                // Typing goes back to the chat from the memory page.
                if this.panel == Panel::Memory && !value.is_empty() {
                    this.panel = Panel::None;
                }
                if let Some(recall) = &this.recall
                    && value != recall.set
                {
                    this.recall = None;
                }
                // A new query resets the popup walk: the selection
                // belonged to the last state of the list. The token,
                // not the raw value, decides: Enter's own newline
                // insert keeps the token, so the walked row survives
                // to the acceptor that runs right after.
                let token = this
                    .input
                    .read(cx)
                    .value()
                    .to_string()
                    .trim_end_matches('\n')
                    .split('@')
                    .next_back()
                    .map(|query| format!("@{query}"));
                if this
                    .popup_selection
                    .as_ref()
                    .map(|(_, walked)| walked.clone())
                    != token
                {
                    this.popup_selection = None;
                } else if let Some((_, walked)) = this.popup_selection.as_mut() {
                    *walked = token.unwrap_or_default();
                }
            }
        })
        .detach();
        // The rename field commits on Enter; Escape/clicking away
        // cancels implicitly.
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("New title…"));
        cx.subscribe_in(
            &rename_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.commit_rename(window, cx)
                }
            },
        )
        .detach();
        // The find bar: typing recomputes matches, Enter walks
        // forward, Shift+Enter back, Escape closes and refocuses
        // the composer.
        cx.subscribe_in(
            &find_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => this.find_changed(cx),
                InputEvent::PressEnter { shift, .. } => {
                    this.find_step(!*shift, cx);
                }
                _ => {}
            },
        )
        .detach();
        // A settings save bubbles to the workspace, which reloads the
        // bootstrap and pushes the fresh provider into every tab.
        cx.subscribe_in(
            &settings_panel,
            window,
            |this, _, event: &SettingsEvent, window, cx| match event {
                SettingsEvent::Saved => cx.emit(ChatViewEvent::ConfigSaved),
                SettingsEvent::Dismissed => this.close_settings(window, cx),
            },
        )
        .detach();

        let sessions = store.list_sessions().unwrap_or_default();
        let projects = store.list_projects().unwrap_or_default();
        let other_collapsed = store.store_flag("other_collapsed");
        // Resume the newest unsettled session **of this workspace** if
        // there is one; settled work stays folded (opening it is the
        // un-settle door, and a cold open shouldn't shove put-down work
        // back in your face). The store is one global memory across
        // every folder, but a chat opened in a folder is that folder's
        // chat, resuming the global newest is how one conversation's
        // files end up in another folder's fresh window. Otherwise the
        // first message creates the session (lazy, so no empty rows
        // accumulate).
        let session_id = if resume {
            sessions
                .iter()
                .find(|summary| {
                    !summary.settled
                        && summary
                            .workspace_root
                            .as_deref()
                            .is_some_and(|stored| same_workspace(stored, &workspace_root))
                })
                .map(|summary| summary.id)
        } else {
            None
        };
        session_scope.set(session_id);
        // The chip follows the session: a resumed conversation comes
        // back with the posture it ran under; a blank composer starts
        // at the configured default.
        let mode = session_id
            .and_then(|id| sessions.iter().find(|summary| summary.id == id))
            .map(|summary| summary.mode)
            .unwrap_or(default_mode);

        let (session_usage, context_used) = session_id
            .and_then(|id| sessions.iter().find(|summary| summary.id == id))
            .map(|summary| {
                (
                    (
                        summary.input_tokens,
                        summary.output_tokens,
                        summary.cached_input_tokens,
                    ),
                    summary.context_tokens,
                )
            })
            .unwrap_or(((0, 0, 0), 0));
        let total_usage = store.total_usage();
        // The gauge and /compact read the window compaction works
        // against, the model's capped by the ceiling.
        let context_window = gertie_core::agent_loop::compaction_window(
            provider.as_ref().and_then(|p| p.context_window()),
            compact_at,
        );

        let live = gertie_core::LiveSettings::new(gertie_core::LiveState {
            provider: provider
                .clone()
                .map(|provider| provider as Arc<dyn gertie_core::Provider>),
            tools: tools.clone(),
            sandbox_bash,
            max_tool_rounds,
            grace_rounds,
            max_tokens: max_turn_tokens,
            verify: verify.clone(),
            design: design.settings.clone(),
            tool_guidance,
            memory: memory_store.clone().filter(|_| memory_enabled),
        });
        mode_scope.set(mode);
        let mut view = Self {
            media: Default::default(),
            images: media::ChatImages::new(cx),
            media_sizes: Default::default(),
            media_pages: Default::default(),
            media_online: Default::default(),
            media_subjects: Default::default(),
            render_warned: false,
            viewer: None,
            viewer_focus: cx.focus_handle(),
            live,
            turn_root: None,
            session_router,
            shell_ask: None,
            session_marks: Default::default(),
            store,
            provider,
            snapshots,
            tools,
            endpoint_label,
            system_prompt,
            user_config_dir: config_dir.or_else(|| crate::voice::config_dir_for(None)),
            voice_cache: crate::voice::VoiceCache::default(),
            instructions,
            memory_index,
            memory_enabled,
            memory_store,
            mention_cache: Default::default(),
            mention_listing: Default::default(),
            memory_extract_provider,
            max_tool_rounds,
            grace_rounds,
            max_turn_tokens,
            turn_spend: (0, 0),
            last_memory_extract: std::collections::HashMap::new(),
            turn_extract: None,
            extract_marks: std::collections::HashMap::new(),
            pending_memory_undo: std::collections::HashMap::new(),
            stale_checked: std::collections::HashSet::new(),
            memory_rows: Vec::new(),
            memory_drift: std::collections::HashMap::new(),
            proposal_edit: false,
            writing: Vec::new(),
            work_stuck: true,
            header_slim: false,
            live_open: std::collections::HashSet::new(),
            pending_memory_apply: std::collections::HashMap::new(),
            pending_mode_confirm: None,
            find: None,
            popup_selection: None,
            find_input,
            templates,
            workspace_root,
            settle_command,
            verify,
            design,
            critique_warned: false,
            tool_guidance,
            workspace_state,
            last_check: None,
            compact_at,
            repo_map_budget,
            session_maps: Default::default(),
            palette,
            palette_input,
            palette_open: false,
            palette_hits: Vec::new(),
            palette_total: 0,
            palette_projects: Vec::new(),
            sidebar_scroll: gpui_kit::ScrollHandle::new(),
            palette_commands: Vec::new(),
            palette_query: String::new(),
            turn_diff: None,
            turn_diff_open: None,
            turn_diff_list,
            sent: std::collections::HashMap::new(),
            sent_latest: None,
            sent_panel: None,
            sessions,
            session_id,
            turns: Vec::new(),
            history: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            streaming_assistant: None,
            last_db_id: None,
            activity: "starting…".into(),
            activity_at: Instant::now(),
            last_event_at: Instant::now(),
            run_elapsed: std::time::Duration::ZERO,
            run_started: None,
            tool_starts: std::collections::HashMap::new(),
            worker_progress: gertie_core::WorkerProgress::default(),
            active_worker_call: None,
            activity_echoes_card: false,
            thinking: None,
            tail_following: true,
            before_contents: std::collections::HashMap::new(),
            window_handle: window.window_handle(),
            usage: session_usage,
            total_usage,
            context_used,
            context_window,
            broker: broker.clone(),
            next_card_ask_id: std::cell::Cell::new(0x8000_0000_0000_0000),
            worker_ask_owners: std::collections::HashMap::new(),
            session_scope,
            mode_scope,
            sandbox_bash,
            mode,
            mode_menu: false,
            default_mode,
            input,
            renaming: None,
            rename_input,
            pending_deletes: Vec::new(),
            snoozed: None,
            settled_open: false,
            projects,
            renaming_project: None,
            creating_project: false,
            other_collapsed,
            pending_project: None,
            moving: None,
            panel: Panel::None,
            memory_popover: false,
            memory_show_retired: false,
            memory_popover_closed: None,
            model_card: false,
            steer_rows: Default::default(),
            plan: Default::default(),
            plan_headline: None,
            plan_add: None,
            plan_reword: None,
            work_tab: Default::default(),
            board: Default::default(),
            home: Default::default(),
            issues: Default::default(),
            setting_up: false,
            after_setup: None,
            branch_words: None,
            stopped_by_hand: false,
            model_card_closed: None,
            composer_stacked: false,
            words_tight: false,
            composer_inline_width: px(0.),
            memory_edit: None,
            settings_panel,
            // Tail: follow new content while pinned to the bottom, stop
            // when the user scrolls up, resume when they return.
            list_state: {
                let state = ListState::new(0, ListAlignment::Top, px(256.));
                state.set_follow_mode(gpui_kit::FollowMode::Tail);
                state
            },
            streaming: false,
            steer_tx: None,
            stop_tx: None,
            queued: Vec::new(),
            steers_in_flight: Vec::new(),
            open_round: None,
            resume_calls: Vec::new(),
            stale_calls: std::collections::HashSet::new(),
            recall: None,
            pending_rewind: None,
            retry_endpoint: None,
            skill_changes: None,
            skill_cards: Default::default(),
            retry: None,
            live_elsewhere,
            switch,
            branch_naming,
            sidebar_focus: cx.focus_handle(),
            transcript_focus: cx.focus_handle(),
            side_focus: cx.focus_handle(),
            focus_memory: Default::default(),
            attachments: Vec::new(),
            drafts: Default::default(),
            attachments_dir: crate::config::Config::data_dir().map(|dir| dir.join("attachments")),
            stream_persisted: 0,
            expanded_tools: Default::default(),
            expanded_runs: Default::default(),
            markdown_cache: Default::default(),
            tool_face: Default::default(),
            stream_notify: None,
            approval_replies: Default::default(),
            status_facts: Default::default(),
            status_version: 0,
            status_ground: Default::default(),
            status_collapsed: false,
            call_kinds: Default::default(),
            done_summaries: Default::default(),
            step_labels: Default::default(),
            touch_counts: Default::default(),
            step_counts: Default::default(),
            first_run: Default::default(),
            memory_show_kept: None,
            work_open: false,
            work_split: false,
            work_over_words: false,
            work_shown: false,
            work_turn: None,
            asked_at: Default::default(),
            tool_times: Default::default(),
            approval_up: None,
            scroll_to_call: None,
            scroll_to_checkpoint: None,
            flash: None,
            rail_popover: None,
            work_list,
            work_rows: Default::default(),
            work_scrolled,
            change_spans: Default::default(),
            turn_checked: None,
            started: std::time::Instant::now(),
            first_frame_done: false,
            sidebar_collapsed,
            project_asks: Vec::new(),
            open_asks: Vec::new(),
            answered_from_column: Default::default(),
        };
        view.start_broker_resolution_listener(cx);
        view.reload_session(cx);
        view.refresh_window(cx);
        window.focus(&view.input.read(cx).focus_handle(cx), cx);
        view
    }

    /// The session the transcript is bound to, for tests and tooling.
    /// Work that lives only in this view and would be lost with it: a
    /// delete inside its undo window (the purge timer runs here), an
    /// unsent draft or attachments, a rename in progress. The shell
    /// keeps such a view alive even when it is idle and off screen.
    pub fn holds_unsaved(&self, cx: &App) -> bool {
        !self.pending_deletes.is_empty()
            || !self.attachments.is_empty()
            || !self.drafts.is_empty()
            || self.renaming.is_some()
            || !self.input.read(cx).value().trim().is_empty()
    }

    /// The shell's hook, set once after construction.
    pub fn set_shell_ask(&mut self, ask: ShellAsk) {
        self.shell_ask = Some(ask);
    }

    pub fn shell_ask_for_test(&self) -> Option<ShellAsk> {
        self.shell_ask.clone()
    }

    pub fn open_chat_for_test(
        &mut self,
        session_id: SessionId,
        stored_root: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_chat(session_id, stored_root, window, cx);
    }

    /// The sidebar's markers, pushed by the shell each frame.
    pub fn set_session_marks(&mut self, marks: std::collections::HashMap<SessionId, SessionMark>) {
        self.session_marks = marks;
    }

    /// Reloads the sidebar's list: another view may have made or
    /// renamed a conversation while this one was off screen.
    pub fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        self.reload_lists();
        // The tab came back into view: cited files may have moved
        // while it was away, the grounding re-checks once.
        self.invalidate_grounding();
        cx.notify();
    }

    /// The sidebar's two lists, read together: a project added or
    /// removed in another tab shows up with that tab's next refresh.
    fn reload_lists(&mut self) {
        self.sessions = self.store.list_sessions().unwrap_or_default();
        self.projects = self.store.list_projects().unwrap_or_default();
    }

    pub fn session_id(&self) -> Option<SessionId> {
        self.session_id
    }

    /// Runs the big-paste rule directly (the real paste hook needs a
    /// clipboard item delivered by the textarea). Returns whether the
    /// paste was consumed as a file chip.
    pub fn attach_big_paste_for_test(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        self.attach_big_paste(text, cx)
    }

    /// Parks an image chip the way a paste does (the real hook needs a
    /// clipboard item delivered by the textarea).
    pub fn attach_image_for_test(&mut self, id: u64, png: &[u8], cx: &mut Context<Self>) {
        use base64::Engine as _;
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        );
        self.attach_chip(
            id,
            "image.png".into(),
            AttachmentKind::DataUrl(data_url),
            cx,
        );
    }

    /// Points sent images at a test's own dir, not the user's data dir.
    pub fn set_attachments_dir_for_test(&mut self, dir: &std::path::Path) {
        self.attachments_dir = Some(dir.to_path_buf());
    }

    /// Steers sent but not yet confirmed by the loop, for tests.
    pub fn steers_in_flight_for_test(&self) -> Vec<String> {
        self.steers_in_flight.clone()
    }

    /// Plants a steer the loop will never read (the race where the
    /// words land after its last look), for tests.
    pub fn plant_unread_steer_for_test(&mut self, text: &str) {
        self.steers_in_flight.push(text.to_string());
    }

    /// The queued follow-ups' stored content, oldest first, for tests.
    pub fn queued_for_test(&self) -> Vec<String> {
        self.queued
            .iter()
            .map(|draft| draft.content.clone())
            .collect()
    }

    /// The footer's switch, portal-free: the closure runs and the
    /// answer lands, exactly as the picker path would.
    pub fn switch_workspace_for_test(&mut self, root: &std::path::Path, cx: &mut Context<Self>) {
        let switched = (self.switch)(root, &self.scopes()).expect("test switch should succeed");
        self.apply_switch(switched, cx)
    }

    /// The composer's focus, for tests.
    pub fn composer_focus_for_test(&self, cx: &App) -> gpui_kit::FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }

    /// The composer's current text, for tests.
    pub fn composer_value_for_test(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Whether a turn is driving, for tests.
    /// #174: feed the live line a reasoning count, as the turn does.
    pub fn thinking_for_test(&mut self, chars: usize) {
        self.on_thinking(chars);
    }

    /// Set the live line's activity, as a tool start or a reply does.
    pub fn set_activity_for_test(&mut self, label: &str) {
        self.set_activity(label.to_string());
    }

    pub fn streaming_state_for_test(&self) -> bool {
        self.streaming
    }

    /// Whether the running turn waits on the human (a card or a
    /// question is up), for tests.
    pub fn waiting_on_human_for_test(&self) -> bool {
        self.streaming && self.waiting_on_human()
    }

    /// The first numbered step of the work: `(number, row)`, for tests.
    pub fn first_step_for_test(&self) -> Option<(usize, usize)> {
        (0..self.turns.len()).find_map(|index| match &self.turns[index] {
            Turn::Tool { .. } => Some((self.mark_of(index)?, index)),
            _ => None,
        })
    }

    /// How many turns the transcript holds, for tests and tooling.
    pub fn turn_count_for_test(&self) -> usize {
        self.turns.len()
    }

    /// The project check in force, for tests.
    pub fn verify_for_test(&self) -> Option<String> {
        self.verify.clone()
    }

    /// The memory store recall reads, for tests.
    pub fn memory_store_for_test(&self) -> Option<Arc<gertie_core::MemoryStore>> {
        self.memory_store.clone()
    }

    /// The current permission mode, for tests.
    pub fn mode_for_test(&self) -> PermissionMode {
        self.mode
    }

    /// The footer's ledger words: spend, cached share, the gauge with
    /// its compaction sentence. The footer renders these joined; the
    /// tests read them joined. The compaction sentence (M7 PR 7) is
    /// the mechanism's own words: the gauge shows pressure, the
    /// sentence says what will happen, and the retained tail is the
    /// loop's `KEEP_TAIL`, not a guess.
    fn footer_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.usage.0 + self.usage.1 > 0 {
            parts.push(format!(
                "in {} · out {}",
                human_tokens(self.usage.0),
                human_tokens(self.usage.1)
            ));
        }
        // The cached share is the memory layer's scoreboard: input the
        // prefix cache absorbed, as a percent of all input. Zero or
        // absent (no cache fields this wire) renders nothing.
        if self.usage.0 > 0 && self.usage.2 > 0 {
            let percent = self.usage.2 * 100 / self.usage.0;
            parts.push(format!("cached {percent}%"));
        }
        // The context gauge names itself: "119k (11%)" answered
        // "11% of what?" for nobody. With the label it reads whole.
        let near_compaction = self
            .context_window
            .is_some_and(|window| self.context_used * 100 >= window.max(1) * 75);
        if self.context_used > 0 {
            let mut gauge = format!("ctx {}", human_tokens(self.context_used));
            if let Some(window) = self.context_window {
                let percent = self.context_used.min(window) * 100 / window.max(1);
                gauge = format!("{gauge} ({percent}%)");
                if near_compaction {
                    gauge.push_str(&format!(
                        " · next compaction keeps the last {} messages",
                        gertie_core::agent_loop::KEEP_TAIL
                    ));
                }
            }
            parts.push(gauge);
        }
        parts
    }

    /// The footer's ledger line, for tests.
    pub fn gauge_line_for_test(&self) -> String {
        self.footer_parts().join("  ·  ")
    }

    /// Sets the context window and usage, for tests (the gauge's
    /// compaction sentence rides these).
    pub fn set_context_for_test(&mut self, window: Option<u64>, used: u64, cx: &mut Context<Self>) {
        self.context_window = window;
        self.context_used = used;
        cx.notify();
    }

    /// The find bar's current match row (None = closed or no
    /// matches), for tests: the row highlight reads the same value.
    pub fn current_match_row_for_test(&self) -> Option<usize> {
        let (query, position) = self.find.as_ref()?;
        self.find_matches(query).get(*position).copied()
    }

    /// Whether the find bar is open, for tests.
    pub fn find_open_for_test(&self) -> bool {
        self.find.is_some()
    }

    /// The popup's walked row, for tests.
    pub fn popup_selection_for_test(&self) -> Option<usize> {
        self.popup_selection.as_ref().map(|(index, _)| *index)
    }

    /// Sets the popup's walked row, for tests: the key-dispatch path
    /// is exercised by the PR 4 e2e; what the walk changes is WHICH
    /// row Enter takes, and this pins it.
    pub fn set_popup_selection_for_test(&mut self, selection: Option<usize>, cx: &App) {
        // The test pins the row without a walked token: the token is
        // whatever the current query implies, computed the same way
        // the Change handler computes it.
        let token = self.last_popup_token_for_test(cx).unwrap_or_default();
        self.popup_selection = selection.map(|index| (index, token));
    }

    /// The current query's popup token, for tests.
    fn last_popup_token_for_test(&self, cx: &App) -> Option<String> {
        crate::chat::popup_token_for_test(self.input.read(cx).value().as_ref())
    }

    /// How many attachments wait for the next send, for tests.
    pub fn attachments_count_for_test(&self) -> usize {
        self.attachments.len()
    }

    /// The view's workspace root, for tests (the mention matcher is
    /// rooted here, the test needs to know what it walks).
    pub fn workspace_root_for_test(&self) -> std::path::PathBuf {
        self.workspace_root.clone()
    }

    /// Sets the endpoint label, for tests: the fixture builds views
    /// without an endpoint, and the empty state has both variants.
    pub fn set_endpoint_label_for_test(&mut self, label: &str, cx: &mut Context<Self>) {
        self.endpoint_label = label.to_string();
        cx.notify();
    }

    /// Opens the find bar (the keymap's find-transcript command).
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = Some((String::new(), 0));
        self.find_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the find bar (Escape in the bar).
    fn close_find(&mut self, cx: &mut Context<Self>) {
        self.find = None;
        cx.notify();
    }

    /// The matching turn indices for the query, case-insensitive,
    /// over every turn's visible text (messages, tool labels,
    /// notices: the bar searches what the transcript shows).
    fn find_matches(&self, query: &str) -> Vec<usize> {
        let query = query.to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| {
                let text = match turn {
                    Turn::Message { text, .. } => text.to_string(),
                    Turn::Tool { call, .. } => format!("{} {}", call.name, call.arguments),
                    Turn::LoadEarlier => String::new(),
                };
                text.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Walks the matches (forward or back), scrolling the transcript
    /// to the row and flipping the bar's input back to the composer
    /// on close only.
    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some((query, position)) = self
            .find
            .as_ref()
            .map(|(query, position)| (query.clone(), *position))
        else {
            return;
        };
        let matches = self.find_matches(&query);
        if matches.is_empty() {
            return;
        }
        // Position is an offset into the matches vec, wrapping.
        let position = if forward {
            (position + 1) % matches.len()
        } else {
            (position + matches.len() - 1) % matches.len()
        };
        if let Some((_, slot)) = self.find.as_mut() {
            *slot = position;
        }
        let target = matches[position];
        self.list_state.pause_following_tail();
        self.list_state.scroll_to(gpui_kit::ListOffset {
            item_ix: target,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// The find bar's typed query: update the state and reset the
    /// position (a new query starts at the first match).
    fn find_changed(&mut self, cx: &mut Context<Self>) {
        let Some((query, position)) = &mut self.find else {
            return;
        };
        let value = self.find_input.read(cx).value().to_string();
        *query = value;
        *position = 0;
        cx.notify();
    }

    /// The empty state's headline, for tests.
    pub fn empty_state_headline_for_test(&self) -> &'static str {
        if self.no_endpoint() {
            first_run::FIRST_RUN_HEADLINE
        } else {
            "Ready."
        }
    }

    /// The memory word's count as the footer computes it (a live
    /// scan), for tests. Zero means the word is hidden.
    pub fn memory_rows_count_for_test(&self) -> usize {
        self.memory_rows.len()
    }

    pub fn memory_count_for_test(&self) -> usize {
        self.memory_store
            .as_ref()
            .map(|store| store.scan().len())
            .unwrap_or(0)
    }

    /// Picks a mode as the chip's menu does, for tests.
    pub fn set_mode_for_test(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        self.set_mode(mode, cx);
    }

    /// The mode a new conversation in this chat opens in, and whether
    /// bash runs sandboxed: what a settings save changes, for tests.
    pub fn live_mode_for_test(&self) -> PermissionMode {
        self.mode
    }

    pub fn settings_for_test(&self) -> (PermissionMode, bool, Option<usize>) {
        (self.default_mode, self.sandbox_bash, self.max_tool_rounds)
    }

    /// The transcript index of the oldest pending card whose call name
    /// matches, for tests that drive the card's approve/deny buttons
    /// by their rendered ids (`approve-{index}` / `deny-{index}`).
    pub fn pending_card_index_for_test(&self, name: &str) -> Option<usize> {
        self.turns.iter().position(|turn| {
            matches!(
                turn,
                Turn::Tool { call, status, .. }
                    if call.name == name && matches!(status, ToolStatus::Pending(_))
            )
        })
    }

    /// Tool cards still Pending or Running, as `(call.name, "pending"|"running", worker)`:
    /// tests assert an answered or ended turn leaves none behind.
    pub fn non_done_tool_cards_for_test(&self) -> Vec<(String, &'static str, bool)> {
        self.turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool {
                    call,
                    status,
                    worker,
                    ..
                } => match status {
                    ToolStatus::Pending(_) => Some((call.name.clone(), "pending", *worker)),
                    ToolStatus::Running => Some((call.name.clone(), "running", *worker)),
                    ToolStatus::Done(_) => None,
                },
                _ => None,
            })
            .collect()
    }

    /// Every tool card as `(name, status word, result text when done)`.
    pub fn tool_card_states_for_test(&self) -> Vec<(String, &'static str, Option<String>)> {
        self.turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Tool { call, status, .. } => Some(match status {
                    ToolStatus::Pending(_) => (call.name.clone(), "pending", None),
                    ToolStatus::Running => (call.name.clone(), "running", None),
                    ToolStatus::Done(result) => (call.name.clone(), "done", Some(result.clone())),
                }),
                _ => None,
            })
            .collect()
    }

    /// Types into a card's reply field the way a person at the keyboard does.
    pub fn set_approval_reply_for_test(
        &mut self,
        index: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = self.approval_replies.get(&index) {
            let input = input.clone();
            input.update(cx, |state, cx| {
                state.set_value(text.to_string(), window, cx)
            });
        }
    }

    /// Fills the in-memory history with `pairs` user/assistant pairs
    /// of `chars` characters each, for tests (what /compact selects from).
    pub fn fill_history_for_test(&mut self, pairs: usize, chars: usize) {
        let mut history = self.history.blocking_lock();
        for index in 0..pairs {
            history.push(gertie_core::request::WireMessage::user(format!(
                "question {index} {}",
                "q".repeat(chars)
            )));
            history.push(gertie_core::request::WireMessage::assistant(format!(
                "answer {index} {}",
                "a".repeat(chars)
            )));
        }
    }

    /// `/compact`, for tests.
    pub fn compact_for_test(&mut self, cx: &mut Context<Self>) {
        self.compact_now(cx);
    }

    /// Turns the repo map on at `budget`, for tests.
    pub fn set_repo_map_budget_for_test(&mut self, budget: Option<usize>) {
        self.repo_map_budget = budget;
    }

    /// The map the next turn would carry, for tests.
    pub fn repo_map_for_test(&mut self) -> Option<gertie_core::repo_map::SessionMap> {
        self.repo_map_for_turn()
    }

    /// Whether a run clock is going, for tests.
    pub fn run_clock_running_for_test(&self) -> bool {
        self.run_started.is_some()
    }

    /// The status line's words, for tests.
    pub fn activity_line_for_test(&self) -> String {
        self.activity_line()
    }

    /// Whether the activity row renders right now, for tests: the pin
    /// is that it holds through the run itself, a tool executing, a
    /// worker's steps, and yields only when the human's turn.
    pub fn show_activity_row_for_test(&self) -> bool {
        self.show_activity_row()
    }

    /// The newest running card's clock words, for tests: the
    /// card-is-the-now rule's other half, the run total riding the
    /// card's clock while the row yields to it.
    pub fn running_words_for_test(&self) -> Option<String> {
        self.turns.iter().rev().find_map(|turn| match turn {
            Turn::Tool {
                call,
                status: ToolStatus::Running,
                ..
            } => Some(self.running_clock_words(&call.id)),
            _ => None,
        })
    }

    /// A tool card's cached diff counts, for tests: the (adds, removes)
    /// the face computed for the card at turn `index`. What a reloaded
    /// write card's diff is *of* is only visible here.
    pub fn card_diff_counts_for_test(&self, index: usize) -> Option<(usize, usize)> {
        let Some(Turn::Tool { call, .. }) = self.turns.get(index) else {
            return None;
        };
        self.tool_face_for(index, call)
            .2
            .map(|patch| (patch.adds, patch.removes))
    }

    /// Attaches a memory store to a window built without one, for tests.
    pub fn set_memory_for_test(
        &mut self,
        store: Option<Arc<gertie_core::MemoryStore>>,
        cx: &mut Context<Self>,
    ) {
        self.memory_store = store.clone();
        self.memory_enabled = store.is_some();
        cx.notify();
    }

    /// Puts a memory proposal up for review, the settle's own card
    /// path, for tests: the extraction model is not in the loop.
    pub fn propose_memory_for_test(&mut self, ops: Vec<gertie_core::Op>, cx: &mut Context<Self>) {
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        let proposal = gertie_core::memory_extract::Proposal {
            ops,
            unsupported: Vec::new(),
            notes: Vec::new(),
            proposer: "test".into(),
            flagged: false,
            digest_hash: format!("test-{}", self.turns.len()),
            trigger: "settle",
            keeps: Vec::new(),
            spends: Vec::new(),
        };
        let session = self.session_id.unwrap_or(SessionId(0));
        self.memory_card(proposal, store, session, cx);
    }

    /// A turn-boundary extraction's result at `tier` (#124), for tests:
    /// the model is not in the loop, the split and the cards are.
    pub fn offer_memory_for_test(
        &mut self,
        ops: Vec<gertie_core::Op>,
        tier: gertie_core::memory_turn::AutoTier,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        let proposal = gertie_core::memory_extract::Proposal {
            ops,
            unsupported: Vec::new(),
            notes: Vec::new(),
            proposer: "test".into(),
            flagged: false,
            digest_hash: format!("turn-test-{}", self.turns.len()),
            trigger: "turn",
            keeps: Vec::new(),
            spends: Vec::new(),
        };
        let session = self.session_id.unwrap_or(SessionId(0));
        self.offer_proposal_at(proposal, store, session, tier, cx);
    }

    /// A dream against `provider` (#126), for tests: the cadence is
    /// given, not read from the user's config.
    pub fn dream_for_test(
        &mut self,
        provider: Arc<dyn gertie_core::Provider>,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Task<()>> {
        self.memory_extract_provider = Some(provider);
        self.memory_enabled = true;
        let session = self.session_id.unwrap_or(SessionId(0));
        self.maybe_dream(session, 7, cx)
    }

    /// Ages the status clocks, for tests, quiet's threshold is real
    /// seconds and no test waits them out. Instant arithmetic, not a
    /// mocked clock: both clocks go back together, as a real quiet
    /// stretch would leave them.
    pub fn age_status_clocks_for_test(&mut self, ago: std::time::Duration) {
        if let Some(past) = Instant::now().checked_sub(ago) {
            self.activity_at = past;
            self.last_event_at = past;
        }
    }

    /// Whether a critique runs here, and whether mockups go online.
    pub fn design_for_test(&self) -> &crate::bootstrap::RootDesign {
        &self.design
    }

    /// The text of the transcript's notice rows, for tests.
    pub fn notice_texts_for_test(&self) -> Vec<String> {
        self.turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Message {
                    role: Role::System,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether the palette is on screen, for tests.
    pub fn palette_open_for_test(&self) -> bool {
        self.palette_open
    }

    /// The sidebar's settled sessions, for tests, the ids that folded
    /// out of the active list.
    pub fn settled_ids_for_test(&self) -> Vec<SessionId> {
        self.sessions
            .iter()
            .filter(|summary| summary.settled)
            .map(|summary| summary.id)
            .collect()
    }

    /// How many hits the palette is showing, for tests.
    pub fn palette_hits_for_test(&self) -> usize {
        self.palette_hits.len()
    }

    /// The palette's hit sessions in display order, the MRU boost's
    /// test.
    pub fn palette_hit_sessions_for_test(&self) -> Vec<gertie_core::SessionId> {
        self.palette_hits.iter().map(|hit| hit.session_id).collect()
    }

    /// The `>` mode's matched command names, in row order.
    pub fn palette_command_names_for_test(&self) -> Vec<&'static str> {
        self.palette_commands
            .iter()
            .map(|(name, _, _)| *name)
            .collect()
    }

    /// This chat's session id as memory provenance writes it (tests).
    pub fn session_id_for_test(&self) -> u64 {
        self.session_id.map(|id| id.0).unwrap_or_default()
    }

    /// Which right-column panel is open, for tests.
    pub fn panel_for_test(&self) -> &'static str {
        match self.panel {
            Panel::None => "none",
            Panel::Settings => "settings",
            Panel::Memory => "memory",
        }
    }

    /// The palette state's entity, for tests, the selection mover.
    pub fn palette_entity_for_test(&self) -> Entity<CommandState> {
        self.palette.clone()
    }

    /// Which F6 area holds focus, for the cycle test.
    pub fn focused_area_for_test(&self, window: &Window, cx: &App) -> &'static str {
        let areas = self.focus_areas(cx);
        match self.focused_area(&areas, window, cx) {
            Some(index) => match areas[index].0 {
                FocusArea::Sidebar => "sidebar",
                FocusArea::Transcript => "transcript",
                FocusArea::Composer => "composer",
                FocusArea::SidePanel => "panel",
            },
            None => "none",
        }
    }

    /// Where the transcript's virtual list is scrolled, for tests,
    /// the first visible turn index.
    pub fn scroll_top_for_test(&self) -> usize {
        self.list_state.logical_scroll_top().item_ix
    }

    /// Scrolls the transcript to an absolute row, for tests, the
    /// programmatic stand-in for the user scrolling up (tail-follow
    /// pauses the same way).
    pub fn scroll_to_item_for_test(&self, ix: usize) {
        self.list_state.pause_following_tail();
        self.list_state.scroll_to(gpui_kit::ListOffset {
            item_ix: ix,
            offset_in_item: px(0.),
        });
    }

    /// The turn-diff panel's file count, `None` when closed, `Some(n)`
    /// when open with n files listed, for tests.
    pub fn turn_diff_for_test(&self) -> Option<usize> {
        self.turn_diff.as_ref().map(|panel| panel.files.len())
    }

    /// The open session's title, for the tab bar. Blank chats say so.
    pub fn tab_title(&self) -> SharedString {
        match self
            .session_id
            .and_then(|id| self.sessions.iter().find(|summary| summary.id == id))
        {
            Some(summary) => summary.title.clone().into(),
            None => "new chat".into(),
        }
    }

    /// Whether a turn is alive in this chat, for the tab strip, a tab
    /// working in the background reads as busy even when its window is
    /// elsewhere.
    /// A turn runs, or one is about to: its worktree is being set up.
    pub fn is_streaming(&self) -> bool {
        self.streaming || self.after_setup.is_some()
    }

    /// Swaps the transcript for a session's stored messages and rebuilds
    /// the canonical history the loop will extend. The transcript takes
    /// a bounded window (the newest `RECENT_WINDOW` rows); the wire
    /// history takes everything, the loop resumes with exactly what
    /// the model saw before.
    /// Reloads the draft stack from the store, the rows are the
    /// truth; the vec is their shadow.
    fn sync_queue(&mut self) {
        self.queued = match self.session_id {
            Some(session_id) => self.store.queued_followups(session_id).unwrap_or_default(),
            None => Vec::new(),
        };
    }

    fn reload_session(&mut self, cx: &mut Context<Self>) {
        let (turns, history, last_db_id, archived_session, rows) = match self.session_id {
            Some(session_id) => {
                // One page of rows renders the transcript, however deep
                // the archive grows. `limit + 1` detects a truncation
                // without a COUNT query.
                let mut rows = self
                    .store
                    .load_recent_messages(session_id, RECENT_WINDOW + 1)
                    .unwrap_or_default();
                let older_rows = rows.len() > RECENT_WINDOW;
                // The wire history starts as the page's rows, opening
                // a chat is one page of work, and the archive behind
                // the page loads in the background (below).
                let seed = SessionStore::wire_history_from_rows(&rows);
                if older_rows {
                    rows.remove(0);
                }
                let mut turns: Vec<Turn> = rows.iter().filter_map(turn_from_row).collect();
                if older_rows {
                    turns.insert(0, Turn::LoadEarlier);
                }
                let last_db_id = rows.last().map(|row| row.id);
                (turns, seed, last_db_id, Some(session_id), rows)
            }
            None => (Vec::new(), Vec::new(), None, None, Vec::new()),
        };
        self.turns = turns;
        // The pictures follow the rows: a reload starts them over.
        self.media.clear();
        self.media_pages.clear();
        self.media_online.clear();
        self.media_subjects.clear();
        self.media_sizes.borrow_mut().clear();
        self.images.update(cx, |images, cx| images.clear(cx));
        self.viewer = None;
        self.note_rows_media(&rows);
        // The turn indexes name different turns now, no cached parse
        // or card face may survive the reload. The running clocks go
        // with them: a reloaded transcript has no live cards.
        self.forget_rows();
        self.flash = None;
        self.tool_starts.clear();
        // Pending writes' before-content (whole files) belongs to the
        // transcript being replaced.
        self.before_contents.clear();
        self.history = Arc::new(tokio::sync::Mutex::new(history));
        self.last_db_id = last_db_id;
        // The archive behind the page, every row, every image
        // re-read, loads off the UI thread and lands here: the seed
        // is replaced wholesale, unless the in-memory history diverged
        // meanwhile (a compaction shrank it: never re-inflate it; a
        // send grew it: its new wires ride along).
        if let Some(session_id) = archived_session {
            let store = self.store.clone();
            let history = self.history.clone();
            let seed_len = history.blocking_lock().len();
            cx.spawn(async move |this, cx| {
                // `cx.spawn` runs on the UI thread: the read itself goes
                // to the background executor.
                let full = cx
                    .background_executor()
                    .spawn(async move { store.load_wire_history(session_id).unwrap_or_default() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    {
                        let mut current = history.blocking_lock();
                        if current.len() == seed_len {
                            *current = full;
                        } else if current.len() > seed_len {
                            let grown = current.split_off(seed_len);
                            let mut merged = full;
                            merged.extend(grown);
                            *current = merged;
                        }
                    }
                    // Only once the whole history is in: the resume
                    // edits its last round, which a seed replaced
                    // wholesale would lose.
                    this.resume_open_round(session_id, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        // A rewind confirm names turns of THIS transcript, switching
        // sessions invalidates the question.
        self.pending_rewind = None;
        self.retry = None;
        self.recall = None;
        self.streaming = false;
        self.writing.clear();
        self.live_open.clear();
        self.work_turn = None;
        self.streaming_assistant = None;
        self.expanded_tools.clear();
        self.expanded_runs.clear();
        self.approval_replies.clear();
        // Queued follow-ups are rows: they come back with the session.
        self.sync_queue();
        self.answered_from_column.clear();
        self.load_last_sent();
        self.load_plan();
        self.rebuild_status_facts(cx);
        self.sync_list(cx);
    }

    /// Drops everything cached per row: the rows were replaced, shifted
    /// or cut, so an index (or a reused call id) names another row now.
    /// A new chat, a deleted one and a rewind used to keep these, and
    /// the next rows could show the old ones' faces.
    fn forget_rows(&mut self) {
        self.markdown_cache.borrow_mut().clear();
        self.tool_face.borrow_mut().clear();
        self.change_spans.borrow_mut().clear();
        self.call_kinds.borrow_mut().clear();
        self.done_summaries.borrow_mut().clear();
        self.step_labels.borrow_mut().clear();
        self.touch_counts.borrow_mut().clear();
        self.step_counts.borrow_mut().clear();
    }

    fn sync_list(&mut self, cx: &mut Context<Self>) {
        self.list_state.reset(self.item_count());
        // Jump to the end AND re-engage tail-following (a session switch
        // or a fresh chat starts following again).
        self.list_state.scroll_to_end();
        // The work column starts at its latest too, its rows built anew.
        self.work_stuck = true;
        self.work_rows = Default::default();
        self.work_list.reset(0);
        cx.notify();
    }

    /// "Load earlier": page the next older batch of rows into the
    /// transcript. The prepend shifts every turn index, so index-keyed
    /// state (expanded cards, reply inputs) dies here, and the click is
    /// refused mid-stream, a live turn is still appending and would
    /// race the renumbering.
    fn load_earlier(&mut self, cx: &mut Context<Self>) {
        if self.streaming {
            return;
        }
        let Some(session_id) = self.session_id else {
            return;
        };
        // The anchor is the loaded window's oldest persisted row.
        let Some(oldest) = self.turns.iter().find_map(|turn| match turn {
            Turn::Message {
                db_id: Some(id), ..
            }
            | Turn::Tool {
                db_id: Some(id), ..
            } => Some(*id),
            _ => None,
        }) else {
            return;
        };
        // `limit + 1` detects a truncation without a COUNT query.
        let mut rows = self
            .store
            .load_messages_before(session_id, oldest, RECENT_WINDOW + 1)
            .unwrap_or_default();
        let more = rows.len() > RECENT_WINDOW;
        if more {
            rows.remove(0);
        }
        if rows.is_empty() {
            // The row that got us here was stale, retire it.
            let had_row = matches!(self.turns.first(), Some(Turn::LoadEarlier));
            if had_row {
                self.turns.remove(0);
                self.list_state.splice(0..1, 0);
            }
            cx.notify();
            return;
        }
        // Reading history pauses tail-following, the next append must
        // not yank the view to the bottom. (A user who scrolled up here
        // already paused it; this is for the fresh-session edge.)
        self.list_state.pause_following_tail();
        let mut old = std::mem::take(&mut self.turns);
        old.remove(0); // the clicked row retires; a fresh one leads when more remain
        let mut page: Vec<Turn> = rows.iter().filter_map(turn_from_row).collect();
        self.note_rows_media(&rows);
        if more {
            page.insert(0, Turn::LoadEarlier);
        }
        page.extend(old);
        let added = page.len();
        self.turns = page;
        // The clicked row's slot grew into the new page: one splice
        // keeps the list's height cache and scroll position in step,
        // the reader holds their place, no snap.
        self.list_state.splice(0..1, added);
        // Every turn's index just shifted by the page's size, all
        // index-keyed state is stale at once.
        self.expanded_tools.clear();
        self.expanded_runs.clear();
        self.approval_replies.clear();
        self.forget_rows();
        self.flash = None;
        cx.notify();
    }

    /// The transcript's item count: one row per turn, plus the activity
    /// row while the run is live and the row isn't yielding to the
    /// newest running card (the card-is-the-now rule).
    fn item_count(&self) -> usize {
        self.turns.len() + usize::from(self.show_activity_row())
    }

    /// The status line's text: the label itself is the news, and the
    /// step's clock restarts with it (the activity row renders the
    /// pair). Setting it marks the loop event (the quiet gauge reads
    /// off this) and resets the spinner's step; the run's total clock,
    /// if a run is live, keeps accumulating untouched. The label is
    /// assumed to be news no card is already speaking: the two start
    /// paths that DO echo a card (a call started, a call approved)
    /// flip the echo flag back on themselves.
    fn set_activity(&mut self, label: impl Into<String>) {
        self.activity_echoes_card = false;
        // Any other activity ends a think's count (#174).
        self.thinking = None;
        self.activity = label.into();
        self.activity_at = Instant::now();
        self.last_event_at = Instant::now();
        if self.run_started.is_none() {
            self.run_started = Some(Instant::now());
        }
    }

    /// The run clock's read: accumulated time plus the live segment.
    /// How long the latest run took, or has taken so far.
    pub fn run_elapsed(&self) -> std::time::Duration {
        self.run_elapsed_total()
    }

    fn run_elapsed_total(&self) -> std::time::Duration {
        self.run_elapsed
            + self
                .run_started
                .map(|started| started.elapsed())
                .unwrap_or_default()
    }

    /// The run is over: the number leaves the footer ledger (the next
    /// set_activity starts a fresh run). Human stops and rewinds force
    /// this too: a stopped run's clock does not carry into new work.
    fn end_run(&mut self) {
        self.run_elapsed = self.run_elapsed_total();
        self.run_started = None;
    }

    /// Whether an approval card waits on the human. Quiet's gauge
    /// holds its tongue then: the silence is ours to answer, not the
    /// agent's to explain, and the ask's own clock already tells it.
    fn waiting_on_human(&self) -> bool {
        self.turns.iter().any(|turn| {
            matches!(
                turn,
                Turn::Tool {
                    status: ToolStatus::Pending(_),
                    ..
                }
            )
        })
    }

    /// Whether the activity row belongs at the bottom right now: the
    /// run is live, no ask is waiting on the human (the ask card and
    /// its "Waiting on you" line tell that story), and the label is
    /// not the newest running card's own, the card-is-the-now rule.
    /// That rule: while the user is pinned to the bottom, a running
    /// card is on screen saying the same sentence; the row would only
    /// echo it, twin spinners and all. So the row yields to the card,
    /// and the run total rides the card's clock line. Scrolled up, the
    /// card is off-screen and the row is the now again: full label,
    /// both clocks. The row's own news, thinking, writing, worker
    /// steps, done labels, never yields at all.
    /// One exception to the yield: a consulted memory entry. The
    /// riding card's why is news the running card does not carry, so
    /// the card stays while the work is grounded.
    fn show_activity_row(&self) -> bool {
        // The face on the seam carries the now (#54), but it sits on
        // the work side's edge: in the words, a turn's live run says
        // what is happening on its work line. Before any step, or
        // after a memory seal, there is no such line, so the row says
        // it instead: the long first think must not look like nothing.
        self.streaming && !self.waiting_on_human() && !self.words_show_the_now()
    }

    /// Whether the words already show the turn's now: a reply's words
    /// arriving, or a step run reaching the end (its work line carries
    /// the live part).
    fn words_show_the_now(&self) -> bool {
        for turn in self.turns.iter().rev() {
            match turn {
                Turn::Message {
                    role: Role::Assistant,
                    text,
                    ..
                } if text.trim().is_empty() => continue,
                Turn::Tool { call, .. } => {
                    return match self.kind_of_call(call) {
                        shape::Kind::Quiet | shape::Kind::Plan => continue,
                        shape::Kind::Ask | shape::Kind::Memory => false,
                        _ => true,
                    };
                }
                Turn::Message {
                    role: Role::Assistant,
                    ..
                } => return true,
                _ => return false,
            }
        }
        false
    }

    /// Opens the mode menu: the four postures, the current one
    /// marked, each row's meaning spelled out. Full access is a row
    /// like the rest (so it is discoverable from every session), but
    /// picking it opens the confirm card rather than applying — the
    /// popup names the dangerous choice, the confirm keeps its intent
    /// cost. The old ring died for this: a chip click could only walk
    /// down, so a session born in `auto` (like any the store's row
    /// holds) could never see or reach full access at all.
    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        // The click becomes a menu: the four postures, each spelled
        // out, the current one marked, full access gated behind the
        // confirm card. The ring walk this replaces could never reach
        // full access (M7's de-escalation-only rule), which made
        // sessions born in `auto` unable to even see the option.
        self.mode_menu = !self.mode_menu;
        cx.notify();
    }

    /// Applies the picked row. Full access does not apply from here:
    /// it opens the confirm card (the same card the palette's command
    /// opens), keeping escalation's intent cost inside the menu.
    fn pick_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        self.mode_menu = false;
        if mode == PermissionMode::FullAccess {
            if self.shown_mode() != PermissionMode::FullAccess {
                self.full_access_confirm(cx);
            }
            return;
        }
        self.set_mode(mode, cx);
    }

    /// The palette's "full access" command: the only path to the mode
    /// that removes every guardrail. A confirm card states exactly
    /// what it removes; approve applies (next turn), deny dismisses.
    pub fn full_access_confirm(&mut self, cx: &mut Context<Self>) {
        if self.shown_mode() == PermissionMode::FullAccess {
            return;
        }
        let call = gertie_core::ToolCall {
            id: "mode-full-access-ask".into(),
            name: "mode_confirm".into(),
            arguments: "Full access turns off every approval: edits and bash run \
                        unasked, inside the sandbox when it is enforcing, outside it \
                        when it is not. Resume nothing-asks on purpose?"
                .into(),
        };
        let id = self.next_card_ask_id.get();
        self.next_card_ask_id.set(id + 1);
        self.pending_mode_confirm = Some(id);
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Pending(id),
            auto_approved: false,
            worker: false,
            db_id: None,
        });
        self.sync_list(cx);
    }

    fn set_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        self.mode = mode;
        // Chosen by hand, it holds for a retry too.
        if let Some(retry) = &mut self.retry {
            retry.asks = false;
        }
        self.mode_menu = false;
        // At once: the running turn and its workers read this before
        // their next call.
        self.mode_scope.set(mode);
        if let Some(session_id) = self.session_id {
            let _ = self.store.set_session_mode(session_id, mode);
            self.reload_lists();
        }
        self.settle_cards_the_mode_covers(cx);
        cx.notify();
    }

    /// A looser mode answers the approvals it now covers: the calls
    /// waiting on you that it would have run unasked. Questions, memory
    /// proposals and posts still wait for you.
    fn settle_cards_the_mode_covers(&mut self, cx: &mut Context<Self>) {
        let root = self
            .turn_root
            .clone()
            .unwrap_or_else(|| self.workspace_root.clone());
        let covered: Vec<usize> = self
            .turns
            .iter()
            .enumerate()
            .filter_map(|(index, turn)| match turn {
                Turn::Tool {
                    call,
                    status: ToolStatus::Pending(_),
                    ..
                } if !matches!(
                    self.kind_of_call(call),
                    crate::chat::shape::Kind::Ask | crate::chat::shape::Kind::Memory
                ) =>
                {
                    // A plan waits for a go in supervised mode only (#69).
                    if call.name == gertie_core::PLAN_TOOL {
                        return (self.mode != PermissionMode::Supervised).then_some(index);
                    }
                    let tool = self.tools.get(&call.name)?;
                    let wire = gertie_core::ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    };
                    gertie_core::mode_allows(
                        self.mode,
                        tool.as_ref(),
                        &wire,
                        Some(&root),
                        self.sandbox_bash,
                    )
                    .then_some(index)
                }
                _ => None,
            })
            .collect();
        for index in covered {
            self.decide_tool(index, PermissionDecision::Approve, cx);
        }
    }

    /// The chat's records, for the tools built for it.
    pub fn scopes(&self) -> crate::bootstrap::ChatScopes {
        crate::bootstrap::ChatScopes {
            session: self.session_scope.clone(),
            mode: self.mode_scope.clone(),
        }
    }

    /// Hands the running turn this chat's settings as they are now. A
    /// turn working in another folder (a switch waiting for it to end)
    /// keeps its own until it does.
    pub(crate) fn publish_live(&self) {
        if self.streaming && self.turn_root.as_deref() != Some(self.workspace_root.as_path()) {
            return;
        }
        self.live.set(gertie_core::LiveState {
            provider: self
                .turn_provider()
                .map(|provider| provider as Arc<dyn gertie_core::Provider>),
            tools: self.tools.clone(),
            sandbox_bash: self.sandbox_bash,
            max_tool_rounds: self.max_tool_rounds,
            grace_rounds: self.grace_rounds,
            max_tokens: self.max_turn_tokens,
            verify: self.verify.clone(),
            design: self.design.settings.clone(),
            tool_guidance: self.tool_guidance,
            memory: self.memory_store.clone().filter(|_| self.memory_enabled),
        });
    }

    /// A settings save, applied at once: this folder's tools as
    /// the config now builds them, and the settings this chat reads.
    /// The running turn picks them up at its next round. The frozen
    /// framing (memory index, repo map) stays for the session's cache,
    /// except that turning memory off takes its index away.
    pub fn system_prompt_for_test(&self) -> Option<String> {
        self.system_prompt.clone()
    }

    pub fn set_system_prompt_for_test(&mut self, prompt: Option<String>) {
        self.system_prompt = prompt;
        self.voice_cache = crate::voice::VoiceCache::default();
    }

    pub fn set_user_config_dir_for_test(&mut self, dir: Option<std::path::PathBuf>) {
        self.user_config_dir = dir;
        self.voice_cache = crate::voice::VoiceCache::default();
    }

    pub fn refresh_voice_rules(&mut self) {
        if let Some(next) = self.voice_cache.refresh(
            self.system_prompt.as_deref(),
            self.user_config_dir.as_deref(),
            &self.workspace_root,
        ) {
            self.system_prompt = next;
        }
    }

    pub fn apply_settings(
        &mut self,
        switched: crate::bootstrap::Switched,
        settings: ChatSettings,
        cx: &mut Context<Self>,
    ) {
        self.tools = switched.tools;
        if let Some(path) = &settings.config_path {
            self.user_config_dir = crate::voice::config_dir_for(Some(path.as_path()));
        }
        // A rollback in Settings comes through here: its card says so.
        self.skill_cards.clear();
        self.system_prompt = switched.system_prompt;
        if let Some(dir) = switched.config_dir {
            self.user_config_dir = Some(dir);
        }
        self.voice_cache = crate::voice::VoiceCache::default();
        self.refresh_voice_rules();
        self.instructions = switched.instructions;
        self.templates = switched.templates;
        self.sandbox_bash = switched.sandbox_bash;
        self.verify = switched.verify;
        self.design = switched.design;
        self.memory_store = switched.memory;
        self.memory_extract_provider = switched.memory_extract_provider;
        if settings.memory_enabled && !self.memory_enabled {
            self.memory_index = switched.memory_index;
        } else if !settings.memory_enabled {
            self.memory_index = None;
        }
        self.memory_enabled = settings.memory_enabled;
        self.max_tool_rounds = settings.max_tool_rounds;
        self.grace_rounds = settings.grace_rounds;
        self.max_turn_tokens = settings.max_turn_tokens;
        self.tool_guidance = settings.tool_guidance;
        self.workspace_state = settings.workspace_state;
        self.compact_at = settings.compact_at;
        self.repo_map_budget = settings.repo_map_budget;
        self.settle_command = settings.settle_command;
        self.default_mode = settings.default_mode;
        self.tell_settings_project(cx);
        self.publish_live();
        // Turning the sandbox on can make Auto cover a card waiting now.
        self.settle_cards_the_mode_covers(cx);
        cx.notify();
    }

    fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_streaming() {
            // The running turn keeps its view; the new chat gets one
            // of its own.
            if let Some(ask) = self.shell_ask.clone() {
                ask(ShellRequest::NewChat, window, cx);
            }
            return;
        }
        // Sessions are created lazily by the first message; "New chat" just
        // blanks the transcript until then. The draft stays with the
        // chat it was written in.
        self.swap_draft(None, window, cx);
        self.session_id = None;
        self.pending_project = None;
        self.session_scope.set(None);
        self.retry = None;
        // A fresh chat starts at the configured posture again.
        self.mode = self.default_mode;
        self.usage = (0, 0, 0);
        self.context_used = 0;
        self.turns.clear();
        self.forget_rows();
        self.rebuild_status_facts(cx);
        self.approval_replies.clear();
        self.last_db_id = None;
        self.streaming_assistant = None;
        self.queued.clear();
        self.history.blocking_lock().clear();
        self.load_plan();
        self.tool_starts.clear();
        self.close_turn_diff(cx);
        self.sync_list(cx);
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
    }

    /// The composer's ghost text follows the turn: at rest it invites a
    /// message; while a turn runs it names what Enter and Ctrl+Enter
    /// do, steer the running turn, or queue for the next one. The old
    /// static hint beside the attach button left the composer row
    /// before the eyes ever got there; a placeholder renders exactly
    /// where the user is typing, and only while the input is empty, so
    /// the hint vanishes with anything typed. Swapped through the
    /// window handle captured at construction: both call sites (turn
    /// start, turn end) live in windowless async contexts.
    fn composer_hint(&self) -> &'static str {
        if self.streaming && self.plan.exists() {
            PLAN_PLACEHOLDER
        } else if self.streaming {
            STEER_PLACEHOLDER
        } else if self.slate_showing() {
            SLATE_PLACEHOLDER
        } else if self.shows_home() {
            HOME_PLACEHOLDER
        } else {
            IDLE_PLACEHOLDER
        }
    }

    fn sync_composer_placeholder(&mut self, cx: &mut Context<Self>) {
        let hint = self.composer_hint();
        if self.input.read(cx).presentation().placeholder().as_ref() == hint {
            return;
        }
        let input = self.input.clone();
        let handle = self.window_handle;
        let app: &mut App = cx;
        let _ = handle.update(app, move |_, window, cx| {
            input.update(cx, |input, cx| input.set_placeholder(hint, window, cx));
        });
    }

    /// Loads a session into this view. The routing layer (tabs.rs)
    /// calls it after deciding this tab is where the session belongs.
    pub fn switch_to_session(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_session_state(session_id, window, cx);
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
    }

    /// The body of a session switch, shared with the palette's jump
    /// (which keeps focus on its hit, not the composer).
    pub(crate) fn switch_session_state(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_streaming() {
            return;
        }
        // The composer belongs to the conversation: its draft and
        // chips park with the one being left, and the arriving one's
        // come back. Neither does the turn-diff panel hop: it answers
        // for the session it was opened in.
        self.swap_draft(Some(session_id), window, cx);
        self.close_turn_diff(cx);
        self.session_id = Some(session_id);
        self.session_scope.set(Some(session_id));
        let summary = self
            .sessions
            .iter()
            .find(|summary| summary.id == session_id)
            .cloned();
        // Opening a settled conversation is activity: it comes back to
        // the active list. The one un-settle door besides its own ↩.
        if summary.as_ref().is_some_and(|summary| summary.settled) {
            let _ = self.store.set_session_settled(session_id, false);
            self.reload_lists();
        }
        // The cross-folder check, decided before `summary` is
        // consumed below: a session rooted elsewhere (or pre-dating
        // the root column) is foreign.
        let foreign_root = summary
            .as_ref()
            .and_then(|summary| summary.workspace_root.clone())
            .filter(|stored| !same_workspace(stored, &self.workspace_root));
        self.usage = summary
            .as_ref()
            .map(|summary| {
                (
                    summary.input_tokens,
                    summary.output_tokens,
                    summary.cached_input_tokens,
                )
            })
            .unwrap_or((0, 0, 0));
        // The chip follows the session: its stored posture comes back
        // with the rest of it.
        self.mode = summary
            .as_ref()
            .map(|summary| summary.mode)
            .unwrap_or(self.default_mode);
        self.context_used = summary.map(|summary| summary.context_tokens).unwrap_or(0);
        self.reload_session(cx);
        // A conversation that started in another folder re-roots the
        // tab automatically: the session remembers its workspace, and
        // resuming it *is* the intent to work there. Three stops: a
        // streaming turn keeps its root (the spec cloned it at send;
        // a swap mid-flight is the chaos the old notice guarded), a
        // worktree tab never moves (its root IS its checkout), and a
        // missing root (pre-dating the column) notices instead.
        // After the reload on purpose: the notice is a transcript
        // row, and the reload just rebuilt the transcript.
        if let Some(stored) = foreign_root {
            let stored_path = std::path::PathBuf::from(&stored);
            let moveable = !self.is_streaming() && self.branch_naming.is_none();
            if moveable {
                match (self.switch)(&stored_path, &self.scopes()) {
                    Ok(switched) => {
                        self.apply_switch(switched, cx);
                        self.push_notice(
                            format!(
                                "Resumed in {}, this tab's tools run there. \
                                 /new starts a fresh chat here.",
                                tildify(std::path::Path::new(&stored))
                            ),
                            cx,
                        );
                    }
                    Err(error) => self.push_notice(
                        format!(
                            "This conversation started in {}, the tab stays in {} ({error}).",
                            tildify(std::path::Path::new(&stored)),
                            tildify(&self.workspace_root)
                        ),
                        cx,
                    ),
                }
            } else {
                self.push_notice(
                    format!(
                        "This conversation started in {}, this tab's tools run in {}. \
                         /new starts a fresh chat.",
                        tildify(std::path::Path::new(&stored)),
                        tildify(&self.workspace_root)
                    ),
                    cx,
                );
            }
        }
    }

    /// Ctrl+K (or the sidebar's search button): open the palette over
    /// the store's memory. A fresh query, last time's hits are last
    /// time's; and focus the field so typing starts immediately.
    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.palette_hits.clear();
        self.palette_commands.clear();
        self.palette_query.clear();
        self.palette_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        let handle = Focusable::focus_handle(self.palette_input.read(cx), cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette_open {
            return;
        }
        self.palette_open = false;
        // Focus comes home: the hidden palette field must not keep it,
        // a dead focus strands the next Ctrl+K (no dispatch path) and
        // every keystroke in between.
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The palette's query callback. Two modes: `>` filters the
    /// command list (case-insensitive substring over name and
    /// description); anything else answers from the store's FTS index,
    /// bounded, twenty hits is a page a human can actually scan,
    /// with the query's past picks boosted to the top. Sessions inside
    /// their undo window never show up here.
    fn palette_search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.palette_hits.clear();
        self.palette_commands.clear();
        self.palette_projects.clear();
        self.palette_query = query.trim().to_string();
        if let Some(term) = query.trim().strip_prefix('>') {
            self.palette_commands = crate::palette::command_matches(term);
        } else if !query.trim().is_empty() {
            let needle = query.trim().to_lowercase();
            self.palette_projects = self
                .projects
                .iter()
                .filter(|project| project.name.to_lowercase().contains(&needle))
                .cloned()
                .collect();
            let mut hits: Vec<_> = self
                .store
                .search(query, PALETTE_HITS)
                .unwrap_or_default()
                .into_iter()
                .filter(|hit| {
                    !self
                        .pending_deletes
                        .iter()
                        .any(|pending| pending.session_id == hit.session_id)
                })
                .collect();
            // The MRU boost: threads this query led to before rank
            // first, in pick-recency order; the rest keep the FTS
            // rank. Stable sort, both orders survive inside their
            // class.
            let boosts = self.store.palette_boosts(query.trim());
            hits.sort_by_key(|hit| {
                boosts
                    .iter()
                    .position(|picked| *picked == hit.session_id)
                    .unwrap_or(usize::MAX)
            });
            self.palette_total = self
                .store
                .search_total(query)
                .unwrap_or_default()
                .max(hits.len());
            self.palette_hits = hits;
        }
        cx.notify();
    }

    /// Confirming a palette row. Command mode runs the action; a hit
    /// lands on that turn, a hit from another session switches first,
    /// either way the matching row scrolls into view, and the
    /// (query, session) pair lands in the pick ledger for next time.
    fn palette_confirm(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette_commands.is_empty() {
            let command = self
                .palette_commands
                .get(row)
                .map(|(_, _, command)| *command);
            self.close_palette(window, cx);
            if let Some(command) = command {
                self.run_palette_command(command, window, cx);
            }
            return;
        }
        if let Some(project) = self.palette_projects.get(row) {
            let id = project.id;
            self.close_palette(window, cx);
            self.reveal_project(id, cx);
            return;
        }
        let row = row - self.palette_projects.len();
        let Some(hit) = self.palette_hits.get(row) else {
            self.close_palette(window, cx);
            return;
        };
        let session_id = hit.session_id;
        let message_id = hit.message_id;
        let query = self.palette_query.clone();
        if !query.is_empty() {
            self.store.record_palette_pick(&query, session_id);
        }
        if self.session_id != Some(session_id) {
            self.switch_session_state(session_id, window, cx);
        }
        let turn_index = self.turns.iter().position(|turn| match turn {
            Turn::Message {
                db_id: Some(db_id), ..
            }
            | Turn::Tool {
                db_id: Some(db_id), ..
            } => *db_id == message_id,
            _ => false,
        });
        if let Some(index) = turn_index {
            // The jump is navigation: drop tail-follow first, or the
            // next layout snaps back to the end and the reveal never
            // shows. Scrolling back to the bottom re-engages it.
            self.list_state.pause_following_tail();
            self.list_state.scroll_to_reveal_item(index);
        }
        self.close_palette(window, cx);
    }

    /// A `>`-picked command, run. Same actions the slash commands
    /// drive, one vocabulary, two doors.
    fn run_palette_command(
        &mut self,
        command: crate::palette::PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            crate::palette::PaletteCommand::NewChat => {
                if self.streaming {
                    self.push_notice("A run is in flight, a new chat waits for it to finish.", cx);
                    return;
                }
                self.new_session(window, cx);
            }
            crate::palette::PaletteCommand::Compact => self.compact_now(cx),
            crate::palette::PaletteCommand::Export => self.export_now(cx),
            crate::palette::PaletteCommand::Learn => self.start_learn(window, cx),
            crate::palette::PaletteCommand::Settings => self.open_settings(window, cx),
            crate::palette::PaletteCommand::FullAccess => self.full_access_confirm(cx),
            crate::palette::PaletteCommand::Memory => self.toggle_memory(cx),
        }
    }

    /// "turn diff" on a done tool card: anchor to the card's turn,
    /// the latest user message at or before it, and open the ledger's
    /// answer. Works from any card in the turn; the diff is the turn's,
    /// not the call's.
    fn open_turn_diff(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let end = (index + 1).min(self.turns.len());
        let anchor = self.turns[..end].iter().rev().find_map(|turn| match turn {
            Turn::Message {
                role: Role::User,
                db_id: Some(db_id),
                ..
            } => Some(*db_id),
            _ => None,
        });
        let Some(anchor) = anchor else {
            self.push_notice("This turn has no user message to anchor a diff to.", cx);
            return;
        };
        self.open_turn_diff_for_message(anchor, cx);
        if let Some(focus) = self.turn_diff.as_ref().map(|panel| panel.focus.clone()) {
            window.focus(&focus, cx);
        }
    }

    /// The panel body, window-free, tests call this directly. The
    /// ledger resolves the turn from the user message row, and every
    /// file's before/after is read once, here.
    pub fn open_turn_diff_for_message(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            return;
        };
        let Some(snapshots) = &self.snapshots else {
            return;
        };
        let Some(turn) = snapshots
            .turn_for_message(session_id, message_id)
            .ok()
            .flatten()
        else {
            self.push_notice(
                "No checkpoint ledger for this turn, it predates turn diffs.",
                cx,
            );
            return;
        };
        let changes = snapshots.turn_changes(&turn).unwrap_or_default();
        let files: Vec<TurnFileView> = changes
            .into_iter()
            .map(|change| {
                let before = snapshots
                    .read_object(&change.before_hash)
                    .unwrap_or_default();
                let after = match &change.after {
                    AfterState::Object(hash) => snapshots.read_object(hash).unwrap_or_default(),
                    // Never touched again: disk is the answer, resolved
                    // against the workspace the turn ran in, the
                    // ledger's record, not necessarily this chat's
                    // current root.
                    AfterState::Disk => {
                        let root = snapshots
                            .workspace_of(change.checkpoint)
                            .unwrap_or_else(|| self.workspace_root.clone());
                        // A regular file under the read cap only: the
                        // path may have become a FIFO or a huge file
                        // since the turn ran.
                        let path = resolve_tool_path(&root, &change.path);
                        std::fs::metadata(&path)
                            .ok()
                            .filter(|meta| meta.is_file() && meta.len() <= 10 * 1024 * 1024)
                            .and_then(|_| std::fs::read(&path).ok())
                            .unwrap_or_default()
                    }
                };
                let diff = match (std::str::from_utf8(&before), std::str::from_utf8(&after)) {
                    (Ok(before), Ok(after)) => FileDiff::Text(crate::diff::lines(before, after)),
                    _ => FileDiff::Binary {
                        before: before.len(),
                        after: after.len(),
                    },
                };
                TurnFileView {
                    path: change.path,
                    checkpoint: change.checkpoint,
                    diff,
                }
            })
            .collect();
        // One modal at a time: the panel replaces the palette.
        self.palette_open = false;
        self.turn_diff_open = (!files.is_empty()).then_some(0);
        self.turn_diff_list.reset(0);
        let focus = cx.focus_handle();
        self.turn_diff = Some(TurnDiffPanel { files, focus });
        cx.notify();
    }

    fn close_turn_diff(&mut self, cx: &mut Context<Self>) {
        if self.turn_diff.take().is_some() {
            self.turn_diff_open = None;
            cx.notify();
        }
    }

    /// Restore: every touched path back to its pre-turn content, the
    /// turn's own undo. Bounded local writes; gated on a quiet turn
    /// because files changing under a running loop is chaos.
    fn restore_turn(&mut self, cx: &mut Context<Self>) {
        if self.streaming {
            self.push_notice("A run is in flight, restoring waits for it.", cx);
            return;
        }
        let Some(panel) = self.turn_diff.take() else {
            return;
        };
        self.turn_diff_open = None;
        let mut restored = 0;
        if let Some(snapshots) = &self.snapshots {
            // The writes land where the turn ran, the ledger's
            // recorded root, not this chat's current one, so that is
            // the checkout the guard must see.
            let restore_root = panel
                .files
                .first()
                .and_then(|file| snapshots.workspace_of(file.checkpoint))
                .unwrap_or_else(|| self.workspace_root.clone());
            let caller = cx.entity();
            let guard = self.live_elsewhere.clone();
            if let Err(reason) = guard.as_ref()(cx, &caller, &restore_root) {
                self.push_notice(format!("Files kept, {reason}."), cx);
                self.turn_diff = Some(panel);
                return;
            }
            for file in &panel.files {
                if snapshots
                    .restore_under(file.checkpoint, &self.workspace_root)
                    .is_ok()
                {
                    restored += 1;
                }
            }
        }
        cx.notify();
        self.push_notice(
            format!(
                "Restored {restored} of {} path(s) to their pre-turn state.",
                panel.files.len()
            ),
            cx,
        );
    }

    /// The turn-diff modal's Commit (#redesign frame L): the same
    /// template the work pane's button uses, dropped into the composer
    /// ready to send, then the modal closes.
    fn commit_from_turn_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(template) = self
            .templates
            .iter()
            .find(|template| template.name == "commit")
        else {
            return;
        };
        let text = template.render("");
        self.close_turn_diff(cx);
        self.accept_slash_text(false, text, window, cx);
    }

    /// The turn-diff modal: what this turn changed in the workspace.
    /// The ledger answered at open; the panel only shows.
    fn render_turn_diff(
        &self,
        panel: &TurnDiffPanel,
        view: Entity<Self>,
        cx: &Context<Self>,
    ) -> AnyElement {
        // The rows as data; the list's closure paints them through the
        // view (elements are rebuilt per paint, the transcript works
        // the same way).
        let mut rows: Vec<TurnDiffRow> = Vec::new();
        for (index, file) in panel.files.iter().enumerate() {
            rows.push(TurnDiffRow::Header(index));
            if self.turn_diff_open == Some(index) {
                match &file.diff {
                    FileDiff::Text(patch) if patch.adds + patch.removes == 0 => {
                        rows.push(TurnDiffRow::Note("unchanged".into()));
                    }
                    FileDiff::Text(patch) => {
                        for hunk in crate::diff::hunks(&patch.lines, 3) {
                            rows.push(TurnDiffRow::Hunk(hunk.header));
                            rows.extend(
                                patch.lines[hunk.lines]
                                    .iter()
                                    .cloned()
                                    .map(TurnDiffRow::Diff),
                            );
                        }
                        if patch.omitted > 0 {
                            rows.push(TurnDiffRow::Note(format!("… {} more lines", patch.omitted)));
                        }
                    }
                    FileDiff::Binary { .. } => {
                        rows.push(TurnDiffRow::Note("binary file, contents not shown".into()))
                    }
                }
            }
        }
        self.turn_diff_list.reset(rows.len());
        let paint = std::rc::Rc::new(rows);
        // The header's counts (#redesign frame L): "2 files · +34 −12".
        let (adds, removes) = panel
            .files
            .iter()
            .fold((0usize, 0usize), |(adds, removes), file| match &file.diff {
                FileDiff::Text(patch) => (adds + patch.adds, removes + patch.removes),
                FileDiff::Binary { .. } => (adds, removes),
            });
        let file_word = if panel.files.len() == 1 {
            "file"
        } else {
            "files"
        };
        let counts = format!(
            "{} {file_word} · +{adds} \u{2212}{removes}",
            panel.files.len()
        );
        // The foot's Commit, when the project has the template and the
        // turn actually wrote something (#redesign frame L).
        let commit_available = adds + removes > 0
            && self
                .templates
                .iter()
                .any(|template| template.name == "commit");
        let pal = crate::ink::palette(cx);
        let files = h_flex()
            .flex_shrink_0()
            .px(px(16.))
            .py(px(12.))
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(pal.line)
            .child(
                div()
                    .text_size(px(14.))
                    .text_color(pal.text)
                    .child("Turn changes"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(pal.text_muted)
                    .child(counts),
            );
        // As tall as what it shows, up to the dialog's most.
        let height: f32 = paint
            .iter()
            .map(|row| match row {
                TurnDiffRow::Header(_) => 37.,
                _ => 19.,
            })
            .sum();
        let body = if paint.is_empty() {
            div()
                .px(px(16.))
                .py(px(14.))
                .text_size(px(12.))
                .text_color(pal.text_muted)
                .child("No workspace changes recorded this turn.")
                .into_any_element()
        } else {
            div()
                .h(px((height + 20.).min(420.)))
                .py(px(6.))
                .child(
                    list(self.turn_diff_list.clone(), move |index, _, cx| {
                        let rows = paint.clone();
                        view.update(cx, |view, cx| view.paint_diff_row(&rows[index], cx))
                    })
                    .size_full(),
                )
                .into_any_element()
        };
        let some = !panel.files.is_empty();
        let foot = h_flex()
            .flex_shrink_0()
            .px(px(16.))
            .py(px(11.))
            .gap(px(14.))
            .items_center()
            .border_t_1()
            .border_color(pal.line)
            .text_size(px(11.5))
            .text_color(pal.text_muted)
            .child(div().flex_1().min_w_0().when(commit_available, |words| {
                words.child("Read-only. Commit drops the command into the composer, ready to send.")
            }))
            .child(
                h_flex()
                    .gap(px(8.))
                    .when(some, |row| {
                        row.child(
                            crate::ink::quiet_button(Button::new("restore-turn"), false, cx)
                                .label("Restore the turn")
                                .tooltip(
                                    "Put every file this turn touched back as it was before the \
                                     turn",
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.restore_turn(cx))),
                        )
                    })
                    .child(
                        crate::ink::quiet_button(Button::new("close-turn-diff"), false, cx)
                            .label("Close")
                            .on_click(cx.listener(|this, _, _, cx| this.close_turn_diff(cx))),
                    )
                    .when(commit_available, |row| {
                        row.child(
                            crate::ink::quiet_button(Button::new("commit-turn"), true, cx)
                                .label("Commit")
                                .tooltip("Put the commit command in the composer, ready to send")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.commit_from_turn_diff(window, cx)
                                })),
                        )
                    }),
            );
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(cx.theme().overlay)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_turn_diff(cx)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(52.))
                    .flex()
                    .justify_center()
                    .child(
                        v_flex()
                            .id("turn-diff")
                            .test_support()
                            .w(px(720.))
                            .max_h(px(520.))
                            .key_context("TurnDiffPanel")
                            .track_focus(&panel.focus)
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .bg(pal.sheet)
                            .border_1()
                            .border_color(pal.line)
                            .rounded(px(14.))
                            .shadow_xl()
                            .overflow_hidden()
                            .font_family(crate::ink::SANS)
                            .child(files)
                            .child(body)
                            .child(foot),
                    ),
            )
            .into_any_element()
    }

    /// Paints one panel row from its data. Runs per paint, per row,
    /// nothing here touches the ledger.
    fn paint_diff_row(&self, row: &TurnDiffRow, cx: &mut Context<Self>) -> AnyElement {
        let pal = crate::ink::palette(cx);
        match row {
            TurnDiffRow::Note(text) => div()
                .pl(px(40.))
                .pr(px(16.))
                .text_size(px(11.5))
                .line_height(relative(1.65))
                .text_color(pal.text_muted)
                .child(text.clone())
                .into_any_element(),
            TurnDiffRow::Hunk(text) => div()
                .pl(px(40.))
                .pr(px(16.))
                .font_family(crate::ink::MONO)
                .text_size(px(11.5))
                .line_height(relative(1.65))
                .text_color(pal.faint)
                .child(text.clone())
                .into_any_element(),
            TurnDiffRow::Diff(line) => transcript::diff_line(line, 40., pal.count, pal),
            TurnDiffRow::Header(index) => {
                let Some(panel) = self.turn_diff.as_ref() else {
                    return div().into_any_element();
                };
                let file = &panel.files[*index];
                let index = *index;
                let open = self.turn_diff_open == Some(index);
                h_flex()
                    .id(SharedString::from(format!("diff-{index}")))
                    .test_support()
                    .w_full()
                    .px(px(16.))
                    .py(px(9.))
                    .gap(px(10.))
                    .items_center()
                    .cursor_pointer()
                    .hover(|row| row.bg(pal.text.opacity(0.03)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.turn_diff_open = (!open).then_some(index);
                        cx.notify();
                    }))
                    .child(panes::disclosure(open, pal.faint))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::ink::MONO)
                            .text_size(px(12.))
                            .text_color(pal.text)
                            .child(
                                file.path
                                    .strip_prefix(&self.workspace_root)
                                    .unwrap_or(&file.path)
                                    .display()
                                    .to_string(),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap(px(6.))
                            .font_family(crate::ink::MONO)
                            .text_size(px(11.))
                            .map(|stat| match &file.diff {
                                FileDiff::Text(patch) => stat
                                    .child(
                                        div()
                                            .text_color(pal.live)
                                            .child(format!("+{}", patch.adds)),
                                    )
                                    .child(
                                        div()
                                            .text_color(pal.danger)
                                            .child(format!("\u{2212}{}", patch.removes)),
                                    ),
                                FileDiff::Binary { before, after } => stat
                                    .text_color(pal.text_muted)
                                    .child(format!("{before} → {after} bytes")),
                            }),
                    )
                    .into_any_element()
            }
        }
    }

    /// The settings panel toggle: the right column's only panel now,
    /// the toggle opens and closes it.
    /// Rail / empty-state / backdrop toggle: open hands focus to the
    /// dialog (its Escape rule binds), close gives it back to the
    /// composer.
    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel == Panel::Settings {
            self.close_settings(window, cx);
        } else {
            self.open_settings(window, cx);
        }
    }

    /// Opens the settings dialog, handing it focus so its Escape rule
    /// (close-settings, settingsPanelFocus) binds however it opened.
    /// Each open lands on the Chat section, the settings people reach
    /// for most (mode, theme, settle), instead of wherever the last
    /// visit left off.
    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel != Panel::Settings {
            self.panel = Panel::Settings;
            self.total_usage = self.store.total_usage();
            self.settings_panel.update(cx, |panel, cx| {
                panel.show_section(SettingsSection::Chat, cx)
            });
            self.tell_settings_project(cx);
            cx.notify();
        }
        window.focus(&self.side_focus, cx);
    }

    /// The Design page is about this chat's folder: where it is, and
    /// what the critique and mockups come to there.
    fn tell_settings_project(&self, cx: &mut Context<Self>) {
        let (root, design) = (self.workspace_root.clone(), self.design.clone());
        self.settings_panel
            .update(cx, |panel, cx| panel.set_project(root, design, cx));
    }

    /// Closes the settings dialog, focus going back to the composer.
    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel == Panel::Settings {
            self.panel = Panel::None;
            window.focus(&self.input.read(cx).focus_handle(cx), cx);
            cx.notify();
        }
    }

    /// The mode menu, rendered as the chip's popup: one row per
    /// posture, the current one marked, each meaning spelled out.
    /// Rows are pick_mode listeners; full access keeps its confirm
    /// gate. Lives on the chip (a relative child), so it reads as
    /// what it is: the chip's menu, not a panel.
    fn render_mode_menu(&self, cx: &Context<Self>) -> AnyElement {
        let pal = crate::ink::palette(cx);
        let rows = mode_menu_rows(self.shown_mode())
            .into_iter()
            .map(|(mode, meaning, current)| {
                div()
                    .id(SharedString::from(format!(
                        "mode-menu-{}",
                        mode_label(mode).replace(' ', "-")
                    )))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .when(current, |row| row.bg(pal.square_on))
                    .hover(|style| style.bg(pal.square_on))
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_mode(mode, cx)))
                    .test_support()
                    .child(
                        div()
                            .w(px(82.))
                            .flex_shrink_0()
                            .text_size(px(12.5))
                            // Red is full access here too.
                            .text_color(if mode == PermissionMode::FullAccess {
                                pal.danger
                            } else {
                                pal.text
                            })
                            .child(mode_label(mode)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(pal.text_muted)
                            .child(meaning),
                    )
                    .into_any_element()
            });
        div()
            .id("mode-menu")
            .absolute()
            .test_support()
            .bottom_full()
            .left_0()
            .mb_2()
            .w(px(350.))
            .flex()
            .flex_col()
            .gap_0p5()
            .p(px(6.))
            .rounded(px(14.))
            .border_1()
            .border_color(pal.control)
            .bg(pal.sheet)
            .shadow_lg()
            .children(rows)
            .into_any_element()
    }

    /// The composer chip's click: opens the mode menu (the four
    /// postures, the current one marked). Picking applies from the
    /// next turn on; a running turn keeps the posture it was built
    /// with, and the notice says so when it matters.
    /// Opens the full memory panel (the popover's "see all").
    fn open_memory_panel(&mut self, cx: &mut Context<Self>) {
        self.panel = Panel::Memory;
        self.refresh_memory_rows();
        cx.notify();
    }

    pub fn open_memory_panel_for_test(&mut self, cx: &mut Context<Self>) {
        self.open_memory_panel(cx);
    }

    fn toggle_memory(&mut self, cx: &mut Context<Self>) {
        self.panel = if self.panel == Panel::Memory {
            Panel::None
        } else {
            Panel::Memory
        };
        self.refresh_memory_rows();
        cx.notify();
    }

    /// The panel's data: a fresh scan, project tier first. Cheap
    /// (a directory read per tier) and always current, so the panel
    /// never shows a stale count after a vote or a dream.
    fn refresh_memory_rows(&mut self) {
        self.memory_rows = self
            .memory_store
            .as_ref()
            .map(|store| store.scan())
            .unwrap_or_default();
        self.memory_drift = self
            .memory_store
            .as_ref()
            .map(|store| {
                self.memory_rows
                    .iter()
                    .map(|entry| (entry.id.clone(), store.changed_evidence(entry)))
                    .filter(|(_, changed)| !changed.is_empty())
                    .collect()
            })
            .unwrap_or_default();
    }

    /// The panel's answer to a recheck flag: keep clears it (the entry
    /// still holds), archive retires the entry. Either way the rows and
    /// the index refresh.
    fn settle_recheck(&mut self, id: String, keep: bool, cx: &mut Context<Self>) {
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        let result = if keep {
            store.clear_recheck(&id)
        } else {
            store
                .apply(&[gertie_core::Op::Archive { id: id.clone() }], 16)
                .map(|_| ())
        };
        match result {
            Ok(()) => {
                self.refresh_memory_rows();
                self.refresh_memory_index(cx);
                cx.notify();
            }
            Err(error) => self.push_notice(format!("memory: {id} not updated ({error})"), cx),
        }
    }

    /// One vote: writes through the store, refreshes the rows. The
    /// vote is a real write to the entry's file line, so the sidecar,
    /// the index, and dreaming all see it.
    fn vote_memory(&mut self, id: String, helpful: bool, cx: &mut Context<Self>) {
        let Some(store) = self.memory_store.as_ref() else {
            return;
        };
        match store.vote(&id, helpful) {
            // Success is visible where you're looking: the row's own
            // ▲/▼ labels carry the new counts (the rows just
            // refreshed). A notice per vote would pile one line onto
            // the transcript per click, saying what the panel already
            // shows. Errors still speak.
            Ok(_) => {
                self.refresh_memory_rows();
            }
            Err(error) => self.push_notice(format!("memory vote failed: {error}"), cx),
        }
    }

    /// Puts a sidebar row into rename mode, prefilled with its title.
    fn start_rename(&mut self, session_id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming_project = None;
        self.creating_project = false;
        self.rename_input.update(cx, |state, cx| {
            state.set_placeholder("New title…", window, cx)
        });
        self.renaming = Some(session_id);
        let title = self
            .sessions
            .iter()
            .find(|summary| summary.id == session_id)
            .map(|summary| summary.title.to_string())
            .unwrap_or_default();
        self.rename_input.update(cx, |state, cx| {
            state.set_value(title, window, cx);
        });
        window.focus(&self.rename_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// Enter in the rename field: persist the title, refresh the sidebar.
    /// Empty input cancels, an unnamed session is worse than a stale title.
    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.creating_project) {
            // A blank name makes nothing: Enter on an empty field is
            // the cancel.
            let name = self.rename_input.read(cx).value().to_string();
            if let Err(error) = self.store.add_project(&name) {
                self.push_notice(format!("Project not added, {error}."), cx);
            }
            self.reload_lists();
            window.focus(&self.input.read(cx).focus_handle(cx), cx);
            cx.notify();
            return;
        }
        if let Some(project) = self.renaming_project.take() {
            // A blank name is ignored by the store: the old one stays.
            let name = self.rename_input.read(cx).value().to_string();
            let _ = self.store.rename_project(project, &name);
            self.reload_lists();
            window.focus(&self.input.read(cx).focus_handle(cx), cx);
            cx.notify();
            return;
        }
        let Some(session_id) = self.renaming.take() else {
            return;
        };
        let title = self.rename_input.read(cx).value().trim().to_string();
        if !title.is_empty() {
            let _ = self.store.retitle_session(session_id, &title);
            self.reload_lists();
        }
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// Session-end memory extraction (M6 PR 5): digest the session's
    /// record, propose delta ops to the store, and put them on a
    /// review card. Runs on settle (the human's "done") and after
    /// compaction (the context boundary), debounced once an hour.
    /// Every failure is a notice, never an error: memory must not
    /// become the reason a session feels broken.
    pub(crate) fn maybe_extract(
        &mut self,
        session_id: SessionId,
        trigger: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Task<()>> {
        if !self.memory_enabled {
            return None;
        }
        let store = self.memory_store.clone()?;
        // Entries already saved as status (#125) go to the same card,
        // as archives: offered on settle, never applied unreviewed.
        if trigger != "turn" {
            self.maybe_propose_cleanup(&store, session_id, cx);
        }
        let provider = self.memory_extract_provider.clone()?;
        // The verdicts on its proposals are recorded against it (#49).
        let proposer = provider.label().unwrap_or_else(|| "unknown".into());
        // Debounce: one run per hour per session, the compaction path
        // can fire repeatedly in a long session. The turn path has its
        // own gate: new material since its last pass (#124).
        let turn = trigger == "turn";
        if !turn
            && let Some(last) = self.last_memory_extract.get(&session_id.0)
            && last.elapsed() < std::time::Duration::from_secs(3600)
        {
            return None;
        }
        // Eligibility: skip short sessions (a 2-turn hello holds no
        // durable facts) and anything still streaming.
        if self.streaming {
            return None;
        }
        let index = self.memory_index.clone().unwrap_or_default();
        // Marked before the read, so a second trigger meanwhile is
        // debounced; cleared again if the session turns out ineligible.
        if !turn {
            self.last_memory_extract
                .insert(session_id.0, Instant::now());
        }
        let last_mark = self.extract_marks.get(&session_id.0).copied();
        let session_store = self.store.clone();
        let store = store.clone();
        let denied_feedback_ids = self.broker.denied_feedback_call_ids();
        Some(cx.spawn(async move |this, cx| {
            // The whole session read, the digest and the gate check run
            // off the UI thread: a long session is tens of milliseconds.
            let gate_store = store.clone();
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    let messages = session_store.load_messages(session_id).ok()?;
                    let user_turns = messages
                        .iter()
                        .filter(|message| message.role == gertie_core::Role::User)
                        .count();
                    // A correction (#44) is worth extracting even from a
                    // short session: one denial with a reason is the
                    // whole lesson. A 2-turn hello holds no durable facts.
                    let corrected =
                        !gertie_core::memory_extract::corrections_from(&messages).is_empty();
                    let material = gertie_core::memory_turn::Material::of(&messages);
                    if turn {
                        if !gertie_core::memory_turn::worth_a_pass(material, last_mark) {
                            return None;
                        }
                    } else if user_turns < 4 && !corrected {
                        return None;
                    }
                    let digest = gertie_core::memory_extract::digest_from(
                        &messages,
                        gertie_core::memory_extract::DIGEST_MAX_CHARS,
                    );
                    let touched = gertie_core::memory_extract::touched_files(&messages);
                    let digest_hash = format!("{:x}", sha2::Sha256::digest(digest.as_bytes()));
                    // The once-per-digest gate: the same record never
                    // proposes twice. A denied proposal is marked
                    // consumed too: a deny is a decision, not a nag.
                    if !matches!(gate_store.extracted(&digest_hash), Ok(false)) {
                        return None;
                    }
                    let flagged = gertie_core::memory_extract::read_untrusted(
                        &messages,
                        gertie_core::memory_extract::DIGEST_MAX_CHARS,
                    );
                    let user_quotes = gertie_core::memory_extract::user_quotes_for(
                        &messages,
                        &denied_feedback_ids,
                    );
                    Some((digest, touched, digest_hash, flagged, material, user_quotes))
                })
                .await;
            let Some((digest, touched, digest_hash, flagged, material, user_quotes)) = prepared
            else {
                let _ = this.update(cx, |this, _cx| {
                    if !turn {
                        this.last_memory_extract.remove(&session_id.0);
                    }
                });
                return;
            };
            let raw =
                gertie_core::memory_extract::run_extraction(provider, &digest, &index, &touched)
                    .await;
            let proposal: Result<Option<gertie_core::memory_extract::Proposal>, String> = match raw
            {
                Ok(raw) => match gertie_core::memory_extract::parse_proposed(&raw) {
                    Ok(proposed) if proposed.is_empty() => Ok(None),
                    Ok(proposed) => {
                        // A claim must quote the session it came from
                        // (#48); the rest are dropped before the card.
                        let (mut ops, unsupported) = gertie_core::memory_extract::check_support(
                            proposed,
                            &digest,
                            Some(&user_quotes),
                        );
                        // Only files the session touched count as evidence.
                        gertie_core::memory_extract::restrict_evidence(&mut ops, &touched);
                        // Reconciled against what memory already holds
                        // (#125): repeats and status dropped, a close
                        // match offered as a replacement.
                        let (ops, notes) =
                            gertie_core::memory_reconcile::reconcile_ops(ops, &store.scan());
                        Ok(Some(gertie_core::memory_extract::Proposal {
                            ops,
                            unsupported,
                            notes,
                            proposer: proposer.clone(),
                            flagged,
                            digest_hash: digest_hash.clone(),
                            trigger,
                            ..Default::default()
                        }))
                    }
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                // A pass that ran, whatever it found, spends the
                // material it saw; an error spends nothing.
                if proposal.is_ok() && turn {
                    let count = last_mark.map_or(0, |mark| mark.count) + 1;
                    this.extract_marks.insert(
                        session_id.0,
                        gertie_core::memory_turn::Passes {
                            last: material,
                            count,
                        },
                    );
                }
                match proposal {
                    Err(error) => {
                        // An error is not a decision: the digest stays
                        // unconsumed and the debounce clears, so the next
                        // settle retries (a human pressed it, not a loop).
                        eprintln!("memory: extraction failed: {error}");
                        if turn {
                            // Between turns nobody asked: no notice.
                            return;
                        }
                        this.last_memory_extract.remove(&session_id.0);
                        this.push_notice(
                            format!(
                                "memory: extraction skipped ({error}); the next settle retries"
                            ),
                            cx,
                        );
                    }
                    Ok(None) => {
                        // Silence is a valid extraction outcome; the gate
                        // still consumes the digest, a retry-loop is not.
                        let _ = store.mark_extracted(&digest_hash, Some(session_id.0 as i64));
                        if !turn {
                            this.push_notice("memory: nothing proposed this session", cx);
                        }
                    }
                    Ok(Some(proposal)) if proposal.ops.is_empty() => {
                        // Everything proposed failed its quote: nothing to
                        // review, and the digest is spent like a silence.
                        let _ = store.mark_extracted(&digest_hash, Some(session_id.0 as i64));
                        if !turn {
                            this.push_notice(
                                format!(
                                    "memory: nothing proposed; {} suggested fact(s) weren't \
                                     found in the session and were dropped",
                                    proposal.unsupported.len()
                                ),
                                cx,
                            );
                        }
                    }
                    Ok(Some(proposal)) => {
                        this.offer_proposal(proposal, store, session_id, cx);
                    }
                }
            });
        }))
    }

    /// The turn-boundary pass (#124): after a finished turn and a quiet
    /// stretch, the same extraction settle runs, gated on new material.
    /// A new turn drops it, timer or model call, and never waits on it.
    pub(crate) fn schedule_turn_extract(&mut self, cx: &mut Context<Self>) {
        self.turn_extract = None;
        let Some(session_id) = self.session_id else {
            return;
        };
        if !self.memory_enabled
            || self.memory_store.is_none()
            || self.memory_extract_provider.is_none()
        {
            return;
        }
        self.turn_extract = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TURN_EXTRACT_IDLE).await;
            let pass = this
                .update(cx, |this, cx| {
                    if this.streaming || this.session_id != Some(session_id) {
                        return None;
                    }
                    this.maybe_extract(session_id, "turn", cx)
                })
                .ok()
                .flatten();
            // Awaited here, inside the task the chat holds, so dropping
            // that task cancels the model call too.
            if let Some(pass) = pass {
                pass.await;
            }
            // Evidence flags a change didn't earn settle (#157), off
            // the UI thread, before a dream would judge them.
            let settle = this
                .update(cx, |this, _| {
                    if this.streaming || this.session_id != Some(session_id) {
                        return None;
                    }
                    this.memory_store.clone()
                })
                .ok()
                .flatten();
            if let Some(store) = settle {
                cx.background_executor()
                    .spawn(async move { store.settle_evidence_if_due() })
                    .await;
            }
            // Then, when its cadence is up, a dream (#126), in the same
            // quiet time and dropped by the same new turn.
            let dream = this
                .update(cx, |this, cx| {
                    if this.streaming || this.session_id != Some(session_id) {
                        return None;
                    }
                    let days = crate::config::Config::load()
                        .map(|config| config.memory_dream_days())
                        .unwrap_or(7);
                    this.maybe_dream(session_id, days, cx)
                })
                .ok()
                .flatten();
            if let Some(dream) = dream {
                dream.await;
            }
        }));
    }

    /// Dreaming v2 (#126): candidate groups picked in Rust, one model
    /// call per group, every op validated against its group. New links
    /// apply through the automatic-write changelog; the rest waits on
    /// one dream card. None when memory, the model or the cadence says
    /// not now.
    fn maybe_dream(
        &mut self,
        session_id: SessionId,
        days: u64,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Task<()>> {
        if !self.memory_enabled {
            return None;
        }
        let store = self.memory_store.clone()?;
        let provider = self.memory_extract_provider.clone()?;
        if !store.dream_due(days) {
            return None;
        }
        // Held for the dream's life: another chat in this project
        // doesn't start a second one meanwhile.
        let claim = store.claim_dream()?;
        let proposer = provider.label().unwrap_or_else(|| "unknown".into());
        Some(cx.spawn(async move |this, cx| {
            let _claim = claim;
            let scan = store.clone();
            let (groups, entries) = cx
                .background_executor()
                .spawn(async move { (gertie_core::memory_dream::candidates(&scan), scan.scan()) })
                .await;
            let dream = gertie_core::memory_dream::dream(provider, groups, &entries).await;
            let _ = this.update(cx, |this, cx| {
                store.stamp_dream();
                let date = store.today().unwrap_or_default();
                let judgement = dream.judgement.clone();
                let (links, review): (Vec<gertie_core::Op>, Vec<gertie_core::Op>) = judgement
                    .ops
                    .into_iter()
                    .partition(|op| matches!(op, gertie_core::Op::Link { .. }));
                let applied = if links.is_empty() {
                    Vec::new()
                } else {
                    store
                        .apply_automatically(Some(session_id.0 as i64), &links)
                        .unwrap_or_default()
                };
                let has_card = !review.is_empty()
                    || !judgement.keeps.is_empty()
                    || !judgement.promotes.is_empty();
                store.log_dream(&gertie_core::memory_dream::changelog(
                    &date,
                    &dream,
                    &applied
                        .iter()
                        .map(|change| change.detail.clone())
                        .collect::<Vec<_>>(),
                    if has_card {
                        "waiting for review"
                    } else {
                        "nothing to review"
                    },
                ));
                let digest = format!(
                    "dream-{date}-{:x}",
                    sha2::Sha256::digest(dream.keys.join(",").as_bytes())
                );
                if !applied.is_empty() {
                    this.refresh_memory_index(cx);
                    this.auto_card(
                        applied,
                        store.clone(),
                        gertie_core::memory_extract::Proposal {
                            ops: links,
                            proposer: proposer.clone(),
                            digest_hash: format!("auto-{digest}"),
                            trigger: "dream",
                            ..Default::default()
                        },
                        cx,
                    );
                }
                if !has_card {
                    // Nothing for a human: the groups are spent now.
                    for key in &dream.keys {
                        let _ = store.mark_extracted(key, Some(session_id.0 as i64));
                    }
                    return;
                }
                let mut notes = judgement.reasons.clone();
                for (id, rule) in &judgement.promotes {
                    notes.push(format!("promote {id} to AGENTS.md as: - {rule}"));
                }
                if !judgement.dropped.is_empty() {
                    notes.push(format!(
                        "{} suggestion(s) dropped as invalid (see dreams/dream-{date}.md)",
                        judgement.dropped.len()
                    ));
                }
                this.memory_card(
                    gertie_core::memory_extract::Proposal {
                        ops: review,
                        notes,
                        proposer,
                        digest_hash: digest,
                        trigger: "dream",
                        keeps: judgement.keeps,
                        spends: dream.keys,
                        ..Default::default()
                    },
                    store,
                    session_id,
                    cx,
                );
            });
        }))
    }

    /// A new turn started: any turn-boundary pass in progress stops.
    pub(crate) fn cancel_turn_extract(&mut self) {
        self.turn_extract = None;
    }

    /// A finished extraction, split by trust (#124): what the human
    /// has seen already is dropped, the automatic tier applies with a
    /// card that can undo it, and the rest goes to the review card.
    fn offer_proposal(
        &mut self,
        proposal: gertie_core::memory_extract::Proposal,
        store: Arc<gertie_core::MemoryStore>,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let tier = self
            .auto_apply_config_path()
            .and_then(|path| crate::config::Config::load_from(&path).ok())
            .map(|config| config.memory_auto_tier())
            .unwrap_or_else(|| {
                crate::config::Config::load()
                    .map(|config| config.memory_auto_tier())
                    .unwrap_or_default()
            });
        self.offer_proposal_at(proposal, store, session_id, tier, cx);
    }

    fn auto_apply_config_path(&self) -> Option<std::path::PathBuf> {
        self.user_config_dir
            .as_ref()
            .map(|dir| dir.join("config.toml"))
            .filter(|path| path.exists())
            .or_else(crate::config::Config::path)
    }

    fn offer_proposal_at(
        &mut self,
        mut proposal: gertie_core::memory_extract::Proposal,
        store: Arc<gertie_core::MemoryStore>,
        session_id: SessionId,
        tier: gertie_core::memory_turn::AutoTier,
        cx: &mut Context<Self>,
    ) {
        let waiting: Vec<gertie_core::Op> = self
            .pending_memory_apply
            .values()
            .flat_map(|(pending, _, _)| pending.ops.clone())
            .collect();
        let rejected = store
            .rejected_adds(REJECTED_MEMORY_DAYS)
            .unwrap_or_default();
        let (ops, _known) = gertie_core::memory_turn::drop_known(
            std::mem::take(&mut proposal.ops),
            &waiting,
            &rejected,
        );
        proposal.notes = gertie_core::memory_turn::quiet_notes(proposal.notes, tier);
        let workspace = store.workspace_root();
        let (auto, review) = gertie_core::memory_turn::split_tiers(
            ops,
            &store.scan(),
            proposal.flagged,
            tier,
            workspace.as_deref(),
        );
        let applied = if auto.is_empty() {
            Vec::new()
        } else {
            store
                .apply_automatically(Some(session_id.0 as i64), &auto)
                .unwrap_or_default()
        };
        if !applied.is_empty() {
            self.refresh_memory_index(cx);
            self.auto_card(
                applied,
                store.clone(),
                gertie_core::memory_extract::Proposal {
                    ops: auto,
                    unsupported: Vec::new(),
                    notes: Vec::new(),
                    digest_hash: format!("auto-{}", proposal.digest_hash),
                    ..proposal.clone()
                },
                cx,
            );
        }
        if review.is_empty() {
            let _ = store.mark_extracted(&proposal.digest_hash, Some(session_id.0 as i64));
            return;
        }
        proposal.ops = review;
        self.memory_card(proposal, store, session_id, cx);
    }

    /// The card for automatic writes (#124): it says what landed, keep
    /// leaves it, let go undoes it. Unanswered, the writes stay.
    fn auto_card(
        &mut self,
        changes: Vec<gertie_core::memory::AutoChange>,
        store: Arc<gertie_core::MemoryStore>,
        proposal: gertie_core::memory_extract::Proposal,
        cx: &mut Context<Self>,
    ) {
        let summary = changes
            .iter()
            .map(|change| format!("{} ({})", change.detail, change.entry_id))
            .collect::<Vec<_>>()
            .join("\n");
        let header = "memory applied automatically (let go undoes it)";
        let call = gertie_core::ToolCall {
            id: format!("memory-proposal-{}", proposal.digest_hash),
            name: "memory_proposal".into(),
            // JSON, not Rust's Debug: Debug writes `\u{200b}`, which
            // JSON can't read, and the card lost its text (2.2.0 audit).
            arguments: serde_json::json!({ header: summary }).to_string(),
        };
        let id = self.next_card_ask_id.get();
        self.next_card_ask_id.set(id + 1);
        self.pending_memory_undo.insert(
            call.id.clone(),
            (
                changes.iter().map(|change| change.id).collect(),
                store,
                proposal,
            ),
        );
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Pending(id),
            auto_approved: false,
            worker: false,
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// Proposals another session left waiting a day or more (#124),
    /// offered once on one card at this session's first turn: approve
    /// applies them all, deny lets them all go.
    pub(crate) fn surface_stale_proposals(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            return;
        };
        if !self.memory_enabled || !self.stale_checked.insert(session_id.0) {
            return;
        }
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        let open: std::collections::HashSet<&String> = self.pending_memory_apply.keys().collect();
        let stale: Vec<gertie_core::memory::PendingProposal> = store
            .stale_pending(STALE_PROPOSAL_HOURS, Some(session_id.0 as i64))
            .unwrap_or_default()
            .into_iter()
            .filter(|pending| !open.contains(&pending.key))
            .collect();
        if stale.is_empty() {
            return;
        }
        let keys: Vec<String> = stale.iter().map(|pending| pending.key.clone()).collect();
        let _ = store.mark_surfaced(&keys);
        for key in &keys {
            let _ = store.drop_pending(key);
        }
        let mut proposers: Vec<String> = stale.iter().map(|p| p.proposer.clone()).collect();
        proposers.dedup();
        let proposal = gertie_core::memory_extract::Proposal {
            ops: stale
                .iter()
                .flat_map(|pending| pending.ops.clone())
                .collect(),
            unsupported: Vec::new(),
            notes: vec![format!(
                "waiting since an earlier session ({} proposal{})",
                stale.len(),
                if stale.len() == 1 { "" } else { "s" }
            )],
            proposer: proposers.join(", "),
            flagged: stale.iter().any(|pending| pending.flagged),
            digest_hash: format!(
                "stale-{:x}",
                sha2::Sha256::digest(keys.join(",").as_bytes())
            ),
            trigger: "stale",
            keeps: Vec::new(),
            spends: Vec::new(),
        };
        self.memory_card(proposal, store, session_id, cx);
    }

    /// A verified procedure (#47): the turn's edits passed the check. A
    /// procedure already in memory gets a vote; a new one becomes a
    /// candidate on the review card, never a silent write. One you
    /// denied is never offered again.
    pub(crate) fn on_procedure(
        &mut self,
        check: &str,
        commands: &[String],
        files: &[String],
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.memory_store.clone().filter(|_| self.memory_enabled) else {
            return;
        };
        // A nested project's procedure lives in that project (#90):
        // the repeat is looked for, and voted, where it was saved.
        let routed = store
            .workspace_root()
            .and_then(|workspace| gertie_core::memory::nested_destination(&workspace, files));
        let text = match &routed {
            Some((_, relative)) => gertie_core::memory::procedure_text(check, commands, relative),
            None => gertie_core::memory::procedure_text(check, commands, files),
        };
        let home = match &routed {
            Some((project, _)) => Arc::new(store.for_project(project)),
            None => store.clone(),
        };
        let known = home.scan().into_iter().find(|entry| {
            entry.valid_until.is_none()
                && entry.origin() == gertie_core::memory::Origin::Verified
                && entry.text == text
        });
        if let Some(entry) = known {
            let _ = home.vote(&entry.id, true);
            return;
        }
        let digest_hash = format!("verified-{:x}", sha2::Sha256::digest(text.as_bytes()));
        if !matches!(store.extracted(&digest_hash), Ok(false)) {
            return;
        }
        let proposal = gertie_core::memory_extract::Proposal {
            ops: vec![gertie_core::Op::Add {
                file: "workflows.md".into(),
                text,
                source: Some(gertie_core::memory::VERIFIED_SOURCE.into()),
                evidence: files
                    .iter()
                    .take(gertie_core::memory::EVIDENCE_LIMIT)
                    .cloned()
                    .collect(),
            }],
            unsupported: Vec::new(),
            notes: Vec::new(),
            proposer: "gertie".into(),
            flagged: false,
            digest_hash,
            trigger: "verified",
            keeps: Vec::new(),
            spends: Vec::new(),
        };
        let session = self.session_id.unwrap_or(SessionId(0));
        self.memory_card(proposal, store, session, cx);
    }

    /// Puts the store's current status-shaped entries (#125) on a
    /// review card as archives, once per set: a denied set is marked
    /// consumed and returns only when the set of ids changes.
    fn maybe_propose_cleanup(
        &mut self,
        store: &Arc<gertie_core::MemoryStore>,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some((ops, notes, digest_hash)) =
            gertie_core::memory_reconcile::status_cleanup(&store.scan())
        else {
            return;
        };
        if !matches!(store.extracted(&digest_hash), Ok(false))
            || self
                .pending_memory_apply
                .values()
                .any(|(proposal, _, _)| proposal.digest_hash == digest_hash)
        {
            return;
        }
        let proposal = gertie_core::memory_extract::Proposal {
            ops,
            unsupported: Vec::new(),
            notes,
            proposer: "gertie".into(),
            flagged: false,
            digest_hash,
            trigger: "cleanup",
            keeps: Vec::new(),
            spends: Vec::new(),
        };
        self.memory_card(proposal, store.clone(), session_id, cx);
    }

    /// The review card: one pending card in the transcript, approved
    /// ops apply to the store, a deny marks the digest consumed.
    fn memory_card(
        &mut self,
        proposal: gertie_core::memory_extract::Proposal,
        store: Arc<gertie_core::MemoryStore>,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        // Where each add will land (#90), the same routing approval
        // applies, so the card never promises one place and writes
        // another.
        let workspace = store.workspace_root();
        let paired = proposal
            .ops
            .iter()
            .any(|op| matches!(op, gertie_core::Op::Supersede { by: None, .. }));
        let destination = |evidence: &[String]| -> String {
            match workspace.as_deref() {
                Some(workspace) if !paired => {
                    gertie_core::memory::nested_destination(workspace, evidence)
                        .map(|(project, _)| {
                            format!(
                                " → {}/.gertie/memory",
                                gertie_core::memory::project_label(workspace, &project)
                            )
                        })
                        .unwrap_or_default()
                }
                _ => String::new(),
            }
        };
        let summary = proposal
            .ops
            .iter()
            .map(|op| match op {
                gertie_core::Op::Add {
                    file,
                    text,
                    evidence,
                    source,
                } => {
                    // Corrections say so: the user's own words, turned
                    // into a rule, deserve the closer read.
                    let kind = if gertie_core::memory::Origin::of(source.as_deref())
                        == gertie_core::memory::Origin::Correction
                    {
                        "add correction"
                    } else {
                        "add"
                    };
                    if evidence.is_empty() {
                        format!("{kind} {file} :: {text}")
                    } else {
                        format!(
                            "{kind} {file} :: {text} (evidence: {}){}",
                            evidence.join(", "),
                            destination(evidence)
                        )
                    }
                }
                gertie_core::Op::Update { id, text } => format!("update {id} :: {text}"),
                gertie_core::Op::Supersede { id, by: Some(by) } => {
                    format!("supersede {id} (replaced by {by})")
                }
                gertie_core::Op::Supersede { id, by: None } => format!("supersede {id}"),
                gertie_core::Op::Archive { id } => format!("archive {id}"),
                gertie_core::Op::Merge { keep, drop, .. } => {
                    format!("merge {drop} into {keep}")
                }
                gertie_core::Op::Link { from, to, relation } => {
                    format!("link {from} -{relation}- {to}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Dropped claims (#48) show under the ops, so a reviewer sees
        // what the extraction tried and why it isn't on offer.
        let summary = if proposal.notes.is_empty() {
            summary
        } else {
            format!(
                "{summary}\n\n{}:\n{}",
                if proposal.trigger == "dream" {
                    "why"
                } else {
                    "checked against memory"
                },
                proposal.notes.join("\n")
            )
        };
        // Correction reach (#127): sessions that used an entry this card
        // would retire.
        let reach: Vec<String> = proposal
            .ops
            .iter()
            .filter_map(|op| match op {
                gertie_core::Op::Supersede { id, .. } | gertie_core::Op::Archive { id } => {
                    store.reach_line(id)
                }
                gertie_core::Op::Merge { drop, .. } => store.reach_line(drop),
                _ => None,
            })
            .collect();
        let summary = if reach.is_empty() {
            summary
        } else {
            format!("{summary}\n\nused before:\n{}", reach.join("\n"))
        };
        let summary = if proposal.unsupported.is_empty() {
            summary
        } else {
            format!(
                "{summary}\n\nnot found in the session, dropped:\n{}",
                proposal.unsupported.join("\n")
            )
        };
        let header = if proposal.flagged {
            "memory proposal (session used untrusted web content; review closely)"
        } else if proposal.trigger == "dream" {
            "memory dream (consolidation; keep applies every change listed)"
        } else {
            "memory proposal"
        };
        let call = gertie_core::ToolCall {
            id: format!("memory-proposal-{}", proposal.digest_hash),
            name: "memory_proposal".into(),
            // JSON, not Rust's Debug: Debug writes `\u{200b}`, which
            // JSON can't read, and the card lost its text (2.2.0 audit).
            arguments: serde_json::json!({ header: summary }).to_string(),
        };
        // The card is an ask on the shared broker: the same approve/
        // deny UI, the same card lifecycle, and the answer routes back
        // through decide_tool. The proposal rides the pending map so
        // the decision site can apply it.
        let id = self.next_card_ask_id.get();
        self.next_card_ask_id.set(id + 1);
        // Kept across restarts (#124): a closed window doesn't lose it.
        let _ = store.save_pending(&gertie_core::memory::PendingProposal {
            key: call.id.clone(),
            session_id: session_id.0 as i64,
            proposer: proposal.proposer.clone(),
            flagged: proposal.flagged,
            trigger: proposal.trigger.into(),
            ops: proposal.ops.clone(),
        });
        if proposal.trigger == "stale" {
            let _ = store.mark_surfaced(std::slice::from_ref(&call.id));
        }
        self.pending_memory_apply
            .insert(call.id.clone(), (proposal, store, session_id));
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Pending(id),
            auto_approved: false,
            worker: false,
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// but the store row survives a five-second undo window, the toast
    /// at the sidebar's foot is the speed bump the "sure?" step used to
    /// be. Undo puts it back; the window closing purges it for real.
    /// Deleting the open session returns to the blank transcript.
    fn delete_clicked(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A streaming transcript can't be torn down; also no toast for
        // a row that's already inside its undo window.
        if self.is_streaming() && self.session_id == Some(session_id) {
            return;
        }
        let Some(summary) = self.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        self.pending_deletes.push(PendingDelete {
            session_id,
            title: summary.title.clone(),
        });
        self.renaming = None;
        if self.session_id == Some(session_id) {
            // The human asked for this transcript gone: blank it now,
            // not after the purge, the view never contradicts ✕. Its
            // draft parks with it (an undo brings both back), it
            // doesn't spill into the blank chat.
            self.swap_draft(None, window, cx);
            self.session_id = None;
            self.turns.clear();
            self.forget_rows();
            self.rebuild_status_facts(cx);
            self.approval_replies.clear();
            self.last_db_id = None;
            self.streaming_assistant = None;
            self.history.blocking_lock().clear();
        }
        self.sync_list(cx);
        cx.notify();

        // The window itself: a task holding the deadline. Undo removes
        // the entry first, so this purge finds nothing and does less.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| this.purge_expired_delete(session_id, cx));
        })
        .detach();
    }

    /// The undo window closed on `session_id`: really delete it. If the
    /// human undid first, the entry is gone and this is a no-op.
    fn purge_expired_delete(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        if !self
            .pending_deletes
            .iter()
            .any(|pending| pending.session_id == session_id)
        {
            return;
        }
        self.pending_deletes
            .retain(|pending| pending.session_id != session_id);
        self.drafts.remove(&Some(session_id));
        let _ = self.store.delete_session(session_id);
        self.reload_lists();
        cx.notify();
    }

    /// Undo on the toast (button or Ctrl+Z outside the composer): pop
    /// the most recent pending delete, the row returns to its lists
    /// untouched, the store row was never gone.
    fn undo_delete_clicked(&mut self, cx: &mut Context<Self>) {
        if self.pending_deletes.pop().is_some() {
            self.reload_lists();
            cx.notify();
        }
    }

    /// The ✓ on a sidebar row: settle, the human put the work down.
    /// Out of the active list, never out of the record; opening it
    /// again un-settles. Reversible on the row itself (↩).
    fn settle_clicked(&mut self, session_id: SessionId, settled: bool, cx: &mut Context<Self>) {
        // A live turn is neither done nor abandoned; settling it would
        // lie about the state.
        if settled && self.streaming && self.session_id == Some(session_id) {
            return;
        }
        if self.store.set_session_settled(session_id, settled).is_ok() {
            self.reload_lists();
        }
        if settled {
            if let Some(pass) = self.maybe_extract(session_id, "settle", cx) {
                pass.detach();
            }
            self.run_reclaim(session_id, cx);
        }
        cx.notify();
    }

    /// A new worktree's setup command (#22): runs once, in the
    /// background, and says how it went with the end of what it printed.
    /// A failure is said and the chat works on.
    pub fn set_up_worktree(&mut self, command: String, cx: &mut Context<Self>) {
        let root = self.workspace_root.clone();
        self.setting_up = true;
        let running = format!("Setting up this worktree: {command}");
        self.push_notice(running.clone(), cx);
        let started = std::time::Instant::now();
        cx.spawn(async move |this, cx| {
            let ran = command.clone();
            let result = cx
                .background_executor()
                .spawn(async move { gertie_tools::run_setup(&root, &ran) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (said, output) = match &result {
                    Ok(output) => {
                        let took = started.elapsed().as_secs().max(1);
                        (format!("Worktree set up in {took}s: {command}"), output)
                    }
                    Err(output) => (
                        format!("The worktree setup failed: {command}\nThe chat works without it."),
                        output,
                    ),
                };
                let lines: Vec<&str> = output.trim().lines().collect();
                let tail = lines[lines.len().saturating_sub(SETUP_TAIL)..].join("\n");
                let said = format!("{said}\n{tail}");
                // In place of the line that said it was running, unless
                // the chat moved on to another conversation.
                let line = this.turns.iter_mut().rev().find_map(|turn| match turn {
                    Turn::Message {
                        role: Role::System,
                        text,
                        db_id: None,
                    } if *text == running => Some(text),
                    _ => None,
                });
                match line {
                    Some(text) => {
                        *text = said.trim_end().to_string();
                        this.sync_list(cx);
                        cx.notify();
                    }
                    None => this.push_notice(said.trim_end(), cx),
                }
                this.setting_up = false;
                if let Some((session, first)) = this.after_setup.take()
                    && this.session_id == Some(session)
                {
                    this.deliver_message(session, first.text, first.stored, first.images, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Gives this empty chat its name and says its first message, at
    /// once or when its worktree's `setup` has run.
    pub fn begin(
        &mut self,
        start: &StartChat,
        setup: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<SessionId, String> {
        let title: String = gertie_core::strip_invisible(&start.title)
            .chars()
            .take(TITLE_CHARS)
            .collect();
        let session = self
            .store
            .create_session(&title)
            .map_err(|error| error.to_string())?;
        if let Some(mode) = start.mode {
            self.mode = mode;
        }
        let _ = self.store.set_session_mode(session, self.mode);
        if start.project.is_some() {
            let _ = self.store.set_session_project(session, start.project);
        }
        self.store
            .set_session_workspace(session, &self.workspace_root);
        self.session_id = Some(session);
        self.branch_words = Some(start.title.clone());
        self.reload_lists();
        let message = start.message.clone();
        match setup {
            Some(command) => {
                self.after_setup = Some((session, message));
                self.set_up_worktree(command, cx);
            }
            None => self.deliver_message(session, message.text, message.stored, message.images, cx),
        }
        Ok(session)
    }

    /// The settle_command (config), run in the settling session's
    /// recorded workspace, the reclaim hook (`cargo clean` in a
    /// worktree checkout, say). The command never blocks the UI and
    /// never runs from the auto-settle sweep: a human pressed ✓ here.
    /// A session with no recorded root (older than the column) says so
    /// instead of guessing a folder.
    fn run_reclaim(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        let Some(command) = self.settle_command.clone() else {
            return;
        };
        let Some(root) = self.store.session_workspace(session_id) else {
            self.push_notice(
                "no workspace recorded for this session, settle command skipped",
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let notice_command = command.clone();
            let output = cx
                .background_executor()
                .spawn(async move {
                    std::process::Command::new("sh")
                        .arg("-c")
                        .arg(&command)
                        .current_dir(&root)
                        .output()
                })
                .await;
            let _ = this.update(cx, |this, cx| match output {
                Ok(output) if output.status.success() => {
                    this.push_notice(format!("settle: `{notice_command}`, done"), cx);
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let tail = stderr.lines().next_back().unwrap_or("no output");
                    this.push_notice(format!("settle: `{notice_command}` failed, {tail}"), cx);
                }
                Err(error) => {
                    this.push_notice(format!("settle: `{notice_command}` failed, {error}"), cx)
                }
            });
        })
        .detach();
    }

    /// The attach affordance, three ways in, one destination:
    /// the "attach file" paperclip opens a native file picker;
    /// pasting intercepts images and copied files before the
    /// textarea sees them; both land in the same pending set as
    /// removable chips.
    fn attach_from_picker(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = match picker.await {
                Ok(Ok(Some(paths))) => paths,
                _ => return, // cancelled, or the portal is missing
            };
            let _ = this.update(cx, |this, cx| {
                for path in paths {
                    this.attach_file(path, cx);
                }
            });
        })
        .detach();
    }

    /// The footer's workspace word, clicked: a folder picker, then the
    /// re-root. The rebuild (registry, prompt, overlay answers) is the
    /// bootstrap closure's; the apply is atomic here, between turns,
    /// a running turn keeps the root it started with, the same
    /// doctrine as the permission mode, and the notice says so when
    /// one is in flight.
    fn switch_workspace(&mut self, cx: &mut Context<Self>) {
        if self.branch_naming.is_some() {
            // A worktree tab's root IS its checkout; moving it would
            // break the branch-rename promise the tab was opened for.
            self.push_notice("This tab works in its own worktree, it doesn't move.", cx);
            return;
        }
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose a workspace folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = match picker.await {
                Ok(Ok(Some(paths))) => paths,
                _ => return, // cancelled, or the portal is missing
            };
            let Some(root) = paths.first().cloned() else {
                return;
            };
            let switched = match this.update(cx, |this, _| (this.switch)(&root, &this.scopes())) {
                Ok(Ok(switched)) => switched,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.push_notice(format!("Workspace stays, {error}."), cx)
                    });
                    return;
                }
                Err(_) => return, // the chat is gone
            };
            let _ = this.update(cx, |this, cx| this.apply_switch(switched, cx));
        })
        .detach();
    }

    /// A project header into rename mode, prefilled with its name.
    pub(super) fn start_project_rename(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming = None;
        self.creating_project = false;
        self.renaming_project = Some(id);
        let name = self
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(|project| project.name.clone())
            .unwrap_or_default();
        self.rename_input.update(cx, |state, cx| {
            state.set_placeholder("Project name", window, cx);
            state.set_value(name, window, cx);
        });
        window.focus(&self.rename_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The sidebar's add: a name field at the top of the list; Enter
    /// makes the project, Enter on an empty field cancels.
    pub(super) fn add_project_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = None;
        self.renaming_project = None;
        self.creating_project = true;
        self.rename_input.update(cx, |state, cx| {
            state.set_placeholder("Project name", window, cx);
            state.set_value("", window, cx);
        });
        window.focus(&self.rename_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The palette's project jump: open the group (persisted, like a
    /// click) and scroll its header into the sidebar's view.
    pub fn reveal_project(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.iter_mut().find(|project| project.id == id)
            && project.collapsed
        {
            project.collapsed = false;
            let _ = self.store.set_project_collapsed(id, false);
        }
        if let Some(index) = self.project_row_index(id) {
            self.sidebar_scroll.scroll_to_item(index);
        }
        cx.notify();
    }

    /// Where a project's header sits among the sidebar column's
    /// children: the mark, New chat, New worktree chat (when offered),
    /// the list header, then each earlier group's header and open rows.
    /// Mirrors `grouped_rows`.
    fn project_row_index(&self, id: i64) -> Option<usize> {
        let mut index =
            3 + usize::from(self.shell_ask.is_some()) + usize::from(self.creating_project);
        let visible = self.visible_sessions();
        for project in &self.projects {
            if project.id == id {
                return Some(index);
            }
            index += 1;
            if !project.collapsed {
                index += visible
                    .iter()
                    .filter(|summary| {
                        !summary.settled
                            && gertie_core::project_of(&self.projects, summary)
                                .is_some_and(|owner| owner.id == project.id)
                    })
                    .count();
            }
        }
        None
    }

    /// Opens or closes a conversation's "move to project" list.
    pub(super) fn toggle_moving(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.moving = if self.moving == Some(session_id) {
            None
        } else {
            Some(session_id)
        };
        cx.notify();
    }

    /// Files a conversation under a project, or out of every one.
    pub(super) fn move_session(
        &mut self,
        session_id: SessionId,
        project: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.moving = None;
        if let Err(error) = self.store.set_session_project(session_id, project) {
            self.push_notice(format!("The chat stays where it is, {error}."), cx);
            return;
        }
        self.reload_lists();
        cx.notify();
    }

    /// Takes a chat out of its project (#31), the row's one-click way
    /// out: back to the unfiled chats, kept whole. The notice names the
    /// project, so a slip is one "Move to a project" from undone.
    pub(super) fn unfile_session(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        let name = self
            .sessions
            .iter()
            .find(|summary| summary.id == session_id)
            .and_then(|summary| summary.project_id)
            .and_then(|id| self.projects.iter().find(|project| project.id == id))
            .map(|project| project.name.clone());
        let Some(name) = name else {
            return;
        };
        self.move_session(session_id, None, cx);
        self.push_notice(
            format!("Removed from {name}. The chat is kept; Move to a project files it back."),
            cx,
        );
    }

    /// Folds or opens a project's group; the state persists.
    pub(super) fn toggle_project(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.iter_mut().find(|project| project.id == id) {
            project.collapsed = !project.collapsed;
            let _ = self.store.set_project_collapsed(id, project.collapsed);
            cx.notify();
        }
    }

    pub(super) fn toggle_other(&mut self, cx: &mut Context<Self>) {
        self.other_collapsed = !self.other_collapsed;
        let _ = self
            .store
            .set_store_flag("other_collapsed", self.other_collapsed);
        cx.notify();
    }

    /// Takes a project off the list. Nothing else moves: its chats
    /// show under Other, the folder is untouched, and adding the
    /// folder again brings the group back.
    pub(super) fn remove_project_clicked(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(name) = self
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(|project| project.name.clone())
        else {
            return;
        };
        if let Err(error) = self.store.remove_project(id) {
            self.push_notice(format!("{name} stays, {error}."), cx);
            return;
        }
        self.reload_lists();
        self.push_notice(
            format!(
                "{name} is off the list. Its chats are back in the main list; nothing was deleted."
            ),
            cx,
        );
    }

    /// A project's +: a blank chat in the current folder, filed under
    /// the project when its first message creates it. This view takes
    /// it when it can; a running turn or a worktree tab (whose root is
    /// its checkout) hands it to a new view instead.
    pub fn new_chat_in(&mut self, project: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_streaming() || self.branch_naming.is_some() {
            if let Some(ask) = self.shell_ask.clone() {
                ask(ShellRequest::NewChatIn { project }, window, cx);
            }
            return;
        }
        self.new_session(window, cx);
        self.pending_project = Some(project);
    }

    /// Lands a rebuilt workspace in this chat. The running turn is
    /// safe by construction, its spec cloned the old root and
    /// registry at send, so the swap is plain field assignment, and
    /// the next send runs re-rooted. Steers included in the *old*
    /// root: they join the running turn, which is what the notice's
    /// "when this turn ends" owns.
    fn apply_switch(&mut self, switched: crate::bootstrap::Switched, cx: &mut Context<Self>) {
        self.voice_cache = crate::voice::VoiceCache::default();
        if let Some(dir) = switched.config_dir.clone() {
            self.user_config_dir = Some(dir);
        }
        self.workspace_root = switched.workspace_root;
        self.tools = switched.tools;
        self.system_prompt = switched.system_prompt;
        self.instructions = switched.instructions;
        self.memory_index = switched.memory_index;
        self.templates = switched.templates;
        self.sandbox_bash = switched.sandbox_bash;
        // Per-root answers move with the root: the check is the new
        // project's, and recall on touch reads the new root's memory
        // (the index above already does).
        self.verify = switched.verify;
        self.design = switched.design;
        self.memory_store = switched.memory;
        self.tell_settings_project(cx);
        self.publish_live();
        for warning in switched.warnings {
            self.push_notice(warning, cx);
        }
        // The one notice that states the move in the transcript's own
        // sequence: the turns after this row ran there. It dies with
        // the session's UI life (never stored), the ledger's
        // per-checkpoint workspace is the durable record.
        self.push_notice(
            format!(
                "Workspace switched to {}, the next turn runs there{}.",
                tildify(&self.workspace_root),
                if self.streaming {
                    " when this turn ends"
                } else {
                    ""
                }
            ),
            cx,
        );
        cx.notify();
    }

    /// The paste hook body: image and file payloads become chips and
    /// the paste is consumed; anything else falls through to the
    /// textarea's normal text insertion.
    fn attach_paste(&mut self, item: &gpui_kit::ClipboardItem, cx: &mut Context<Self>) -> bool {
        use base64::Engine as _;
        let mut attached = false;
        for entry in &item.entries {
            match entry {
                gpui_kit::ClipboardEntry::Image(image) => {
                    let (media_type, extension) = match image.format {
                        gpui_kit::ImageFormat::Jpeg => ("image/jpeg", "jpg"),
                        gpui_kit::ImageFormat::Webp => ("image/webp", "webp"),
                        gpui_kit::ImageFormat::Gif => ("image/gif", "gif"),
                        _ => ("image/png", "png"),
                    };
                    let data_url = format!(
                        "data:{media_type};base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&image.bytes)
                    );
                    self.attach_chip(
                        image.id,
                        format!("image.{extension}"),
                        AttachmentKind::DataUrl(data_url),
                        cx,
                    );
                    attached = true;
                }
                gpui_kit::ClipboardEntry::ExternalPaths(paths) => {
                    for path in &paths.0 {
                        self.attach_file(path.clone(), cx);
                        attached = true;
                    }
                }
                // Text entries paste as text, as always, unless the
                // paste is bigger than a message should be, in which
                // case it becomes a file chip and the paste is consumed.
                gpui_kit::ClipboardEntry::String(text) => {
                    attached |= self.attach_big_paste(&text.text, cx);
                }
            }
        }
        attached
    }

    /// A text paste at or above the threshold becomes a file chip
    /// instead of message text: at send the content is filed into the
    /// workspace and the message cites the path, so neither the model
    /// context nor the transcript carries the body. Smaller pastes
    /// fall through as text (returns false). The chip's id is the
    /// content hash, so re-pasting the same text replaces the chip.
    fn attach_big_paste(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        if text.len() < PASTE_ATTACHMENT_BYTES {
            return false;
        }
        let id = {
            use std::hash::{Hash, Hasher as _};
            let mut hasher = std::hash::DefaultHasher::new();
            text.hash(&mut hasher);
            hasher.finish()
        };
        let name = format!("paste-{id:016x}.txt");
        let kb = text.len() / 1024;
        self.attach_chip(
            id,
            format!("{name} · {kb} KB"),
            AttachmentKind::Paste {
                name: name.clone(),
                content: text.to_string(),
            },
            cx,
        );
        self.push_notice(
            format!("Big paste ({kb} KB) filed as {name}, it rides as a path the agent reads with read_file, not as message text."),
            cx,
        );
        true
    }

    /// One file from the picker or a copied path: read it, classify it
    /// by extension, park it as a chip. Refusals speak, an unsupported
    /// type or an oversized file explains itself instead of silently
    /// vanishing on the wire later.
    fn attach_file(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        use base64::Engine as _;
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            return;
        };
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("");
        let Some(media_type) = gertie_core::media_type_for_extension(extension) else {
            self.push_notice(
                format!(
                    "Can't attach {name}, models read images, PDFs, and text files; \
                     .{extension} has no wire shape."
                ),
                cx,
            );
            return;
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                self.push_notice(format!("Couldn't read {name}."), cx);
                return;
            }
        };
        // Endpoints cap requests far below disk sizes; a chip that
        // can never send is a trap.
        const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            self.push_notice(
                format!(
                    "{name} is too large to attach ({} MB limit).",
                    MAX_ATTACHMENT_BYTES / 1024 / 1024
                ),
                cx,
            );
            return;
        }
        // Path hash: re-attaching the same file replaces the chip.
        let id = {
            use std::hash::{Hash, Hasher as _};
            let mut hasher = std::hash::DefaultHasher::new();
            path.hash(&mut hasher);
            hasher.finish()
        };
        let kind = if media_type == "text/plain" {
            AttachmentKind::Text(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            AttachmentKind::DataUrl(format!(
                "data:{media_type};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&bytes)
            ))
        };
        self.attach_chip(id, name, kind, cx);
    }

    /// Parks one classified attachment as a chip, replacing any held
    /// under the same id.
    fn attach_chip(&mut self, id: u64, name: String, kind: AttachmentKind, cx: &mut Context<Self>) {
        self.attachments.retain(|held| held.id != id);
        self.attachments.push(Attachment { id, name, kind });
        cx.notify();
    }
    /// Pulls the chip back off the composer.
    fn remove_attachment(&mut self, id: u64, cx: &mut Context<Self>) {
        self.attachments.retain(|held| held.id != id);
        cx.notify();
    }

    /// Parks the composer (words and chips) with the conversation in
    /// view and loads `to`'s draft in its place: empty when it has
    /// none. Runs before `session_id` moves. A recall walk is over,
    /// its history belongs to the conversation being left.
    fn swap_draft(&mut self, to: Option<SessionId>, window: &mut Window, cx: &mut Context<Self>) {
        let leaving = Draft {
            text: self.input.read(cx).value().to_string(),
            attachments: std::mem::take(&mut self.attachments),
        };
        if leaving.text.trim().is_empty() && leaving.attachments.is_empty() {
            self.drafts.remove(&self.session_id);
        } else {
            self.drafts.insert(self.session_id, leaving);
        }
        let arriving = self.drafts.remove(&to).unwrap_or_default();
        self.attachments = arriving.attachments;
        self.recall = None;
        self.input
            .update(cx, |input, cx| input.set_value(arriving.text, window, cx));
        cx.notify();
    }

    /// Turns stored image markers back into composer chips: the
    /// queue's edit and a queue write that failed both hand a message
    /// back to the composer, and its images come back as chips, not as
    /// marker text. Returns the words without the markers. A file
    /// that's gone says so instead of vanishing.
    fn restore_marker_chips(&mut self, stored: &str, cx: &mut Context<Self>) -> String {
        let (text, paths) = gertie_core::extract_image_markers(stored);
        for path in paths {
            let path = std::path::PathBuf::from(path);
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Filed as `{id}-{name}`: the chip comes back as it left.
            let (id, name) = match file_name.split_once('-') {
                Some((id, name)) if id.parse::<u64>().is_ok() => {
                    (id.parse::<u64>().unwrap_or_default(), name.to_string())
                }
                _ => {
                    use std::hash::{Hash, Hasher as _};
                    let mut hasher = std::hash::DefaultHasher::new();
                    path.hash(&mut hasher);
                    (hasher.finish(), file_name.clone())
                }
            };
            match gertie_core::file_to_data_url(&path) {
                Some(data_url) => {
                    self.attach_chip(id, name, AttachmentKind::DataUrl(data_url), cx);
                }
                None => self.push_notice(format!("The attached {name} is gone from disk."), cx),
            }
        }
        text
    }

    /// Turns pending attachments into (inline text, storage markers,
    /// wire data URLs). Binary bytes land in the attachments dir under
    /// their content hash; the DB keeps only the path, a reload reads
    /// the file back. A write failure degrades to wire-only: the live
    /// turn still sees the image, it just won't survive a restart.
    /// Text attachments never touch the dir, their content joins the
    /// message text itself, so the record and the wire stay identical.
    /// A big paste is filed inside the workspace (.gertie/pastes/) and
    /// the message cites the path for the agent's read_file.
    fn take_attachments(&mut self) -> (String, String, Vec<String>) {
        use base64::Engine as _;
        let mut images = Vec::new();
        let mut markers = String::new();
        let mut inline = String::new();
        let dir = self.attachments_dir.clone();
        for attachment in std::mem::take(&mut self.attachments) {
            match attachment.kind {
                AttachmentKind::Text(content) => {
                    let extension = attachment
                        .name
                        .rsplit('.')
                        .next()
                        .unwrap_or("txt")
                        .to_ascii_lowercase();
                    inline.push_str(&format!(
                        "\n\n--- attached file: {} ---\n```{extension}\n{content}\n```",
                        attachment.name
                    ));
                }
                AttachmentKind::Paste { name, content } => {
                    // Filed into the workspace, the only place the
                    // agent's read_file can reach, and cited by path.
                    // The write is gertie's own, not a tool call, so no
                    // checkpoint: .gertie/ is scratch by convention, and
                    // the local exclude keeps it out of git status the
                    // same way the worktrees are kept out.
                    let pastes = self.workspace_root.join(".gertie").join("pastes");
                    let path = pastes.join(&name);
                    let filed = std::fs::create_dir_all(&pastes).is_ok()
                        && std::fs::write(&path, &content).is_ok();
                    if filed {
                        let _ = crate::worktree::ensure_local_exclude(&self.workspace_root);
                        inline.push_str(&format!(
                            "\n\n--- pasted text: {name} ({} KB), too large for the message, \
                             saved to .gertie/pastes/{name}; read it with read_file ---",
                            content.len() / 1024
                        ));
                    } else {
                        // Couldn't file it, the paste still rides, inline.
                        // Losing the user's text to a disk error is worse
                        // than a fat message.
                        inline.push_str(&format!(
                            "\n\n--- attached paste: {name} (could not be filed to disk) ---\n```\n{content}\n```"
                        ));
                    }
                }
                AttachmentKind::DataUrl(data_url) => {
                    images.push(data_url.clone());
                    let stored = match (dir.as_deref(), gertie_core::data_url_parts(&data_url)) {
                        (Some(dir), Some((_, payload))) => {
                            base64::engine::general_purpose::STANDARD
                                .decode(payload)
                                .ok()
                                .map(|bytes| {
                                    let path =
                                        dir.join(format!("{}-{}", attachment.id, attachment.name));
                                    std::fs::create_dir_all(dir).ok()?;
                                    std::fs::write(&path, bytes).ok()?;
                                    Some(path)
                                })
                                .unwrap_or(None)
                        }
                        _ => None,
                    };
                    if let Some(path) = stored {
                        // `}}}}` is the literal `}}` that closes
                        // the marker (format! halves braces).
                        markers.push_str(&format!(
                            "\n\n{}{}}}}}",
                            gertie_core::IMAGE_MARKER_PREFIX,
                            path.display()
                        ));
                    }
                }
            }
        }
        (inline, markers, images)
    }

    /// Accepts the popup's top match (what Enter does while the slash
    /// popup is open): builtins execute, templates expand into the
    /// composer for editing, args ride along. Returns false when no
    /// popup is open, so Enter falls through to sending.
    fn accept_slash_top(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let value = self.input.read(cx).value().to_string();
        let matches = slash_matches(&value, &self.templates);
        // No walked selection: the top row is the default (the popup
        // is open, Enter means "accept what's highlighted", and the
        // top row is highlighted by default).
        let selected = self
            .popup_selection
            .take()
            .filter(|(selection, _)| *selection < matches.len())
            .map(|(selection, _)| selection)
            .unwrap_or(0);
        let Some(first) = matches.get(selected) else {
            return false;
        };
        let (builtin, text) = match first {
            SlashMatch::Builtin(name, _) => (true, builtin_words(name, &value)),
            SlashMatch::Template(index) => {
                let args = gertie_tools::templates::parse_invocation(&value)
                    .map(|(_, args)| args)
                    .unwrap_or_default();
                (false, self.templates[*index].render(&args))
            }
        };
        self.accept_slash_text(builtin, text, window, cx);
        true
    }

    /// Enter's mention acceptance: the popup's top row attaches.
    fn accept_mention_top(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let value = self.input.read(cx).value().to_string();
        let mut matches = self.mentions(&value);
        let selected = self
            .popup_selection
            .take()
            .filter(|(selection, _)| *selection < matches.len())
            .map(|(selection, _)| selection)
            .unwrap_or(0);
        let Some(matched) = matches.drain(..).nth(selected) else {
            return false;
        };
        self.accept_mention(matched, window, cx);
        true
    }

    /// Accepts one @-mention row: the trailing `@query` token leaves
    /// the composer, the file attaches through the normal path (text
    /// inlines, oversized pastes file into .gertie/pastes, the chip
    /// shows what rides), and the agent reads it by its relative path.
    fn accept_mention(
        &mut self,
        matched: MentionMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = self.input.read(cx).value().to_string();
        // The textarea keeps a trailing newline the buffer owns; the
        // token sits at the end of the user's text, before it. Empty
        // means set_value(""), not a bare newline.
        let body = value.trim_end_matches('\n');
        let trimmed = body.strip_suffix(&matched.token).unwrap_or(body).trim_end();
        self.input.update(cx, |input, cx| {
            input.set_value(trimmed.to_string(), window, cx)
        });
        let path = self.workspace_root.join(&matched.path);
        self.attach_file(path, cx);
    }

    /// Accepts one popup row: builtins execute through the normal send
    /// path; templates expand into the composer, you see the real
    /// prompt, edit it, send it yourself.
    fn accept_slash_text(
        &mut self,
        builtin: bool,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        if builtin {
            self.send(false, window, cx);
        }
        cx.notify();
    }

    /// `steer`: the secondary Enter (Ctrl+Enter). While a turn runs it
    /// joins that turn; at rest both keys send.
    fn send(&mut self, steer: bool, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.input.read(cx).value().trim().to_string();
        // Invisible characters never reach a prompt, or a title. Bidi
        // controls and zero-width letters can't be typed but paste in
        // fine; stripped here at the system's entrance, so the record,
        // the transcript, and the model all read the same words.
        let typed = gertie_core::strip_invisible(&raw);
        if typed.is_empty() || self.home.leaving {
            return;
        }
        // Whatever leaves the composer ends a recall walk, the walk's
        // place in history is superseded by the send itself.
        self.recall = None;
        // Slash commands act on the session, not through the model:
        // builtins first, then file templates. An unknown name reports
        // and keeps the input, the user fixes the spelling instead of
        // retyping the message.
        let text = match gertie_tools::templates::parse_invocation(&typed) {
            Some((name, args)) => match name.as_str() {
                "compact" => {
                    self.input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.compact_now(cx);
                    return;
                }
                "export" => {
                    self.input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.export_now(cx);
                    return;
                }
                "new" => {
                    // The composer blanks only when the new chat
                    // actually happens, a run in flight keeps its
                    // turn's state, and the user hears why.
                    if self.streaming {
                        self.push_notice("A run is in flight, /new waits for it to finish.", cx);
                        return;
                    }
                    self.input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.new_session(window, cx);
                    return;
                }
                // The one builtin that is a message: the model does the
                // learning, and it queues and steers like any other.
                "learn" => match self.learn_text(&args) {
                    Ok(message) => message,
                    Err(why) => {
                        self.push_notice(why, cx);
                        return;
                    }
                },
                "settings" => {
                    self.input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.open_settings(window, cx);
                    return;
                }
                _ => {
                    let Some(template) = gertie_tools::templates::lookup(&self.templates, &name)
                    else {
                        // The same list the bare `/` popup shows,
                        // derived, so the notice can't drift from it.
                        let names: Vec<String> = slash_matches("/", &self.templates)
                            .iter()
                            .map(|matched| match matched {
                                SlashMatch::Builtin(name, _) => format!("/{name}"),
                                SlashMatch::Template(index) => {
                                    format!("/{}", self.templates[*index].name)
                                }
                            })
                            .collect();
                        self.push_notice(
                            format!("No template `/{name}`, available: {}.", names.join(", ")),
                            cx,
                        );
                        return;
                    };
                    template.render(&args)
                }
            },
            None => typed.clone(),
        };
        // A template's body is front-authored too, so it rides through
        // the same strip. One notice when anything was actually
        // removed, the message itself proceeds cleaned.
        let cleaned = gertie_core::strip_invisible(&text);
        if cleaned != text || typed != raw {
            self.push_notice("Invisible characters were removed from the message.", cx);
        }
        let text = cleaned;
        // The run is busy: the words still land. Enter queues a
        // follow-up for when this turn ends (the safe default: it
        // doesn't redirect work in flight); Ctrl+Enter steers, the
        // model reads it at the next round boundary. The queue is rows
        // in the store, so a crash keeps the words; a write that
        // can't land hands the message back, it never pretends.
        // Attachments can't steer (a steer is words joining a running
        // turn), so a message carrying chips always queues, and the
        // chips ride with it: the queue row holds the stored form,
        // image markers included, exactly what a send would persist.
        if self.is_streaming() {
            let carries_attachments = !self.attachments.is_empty();
            let steered = steer && !carries_attachments && self.steer(text.clone());
            if !steered {
                let (inline, markers, _) = self.take_attachments();
                let stored = format!("{text}{inline}{markers}");
                match self
                    .session_id
                    .map(|session_id| self.store.enqueue_followup(session_id, &stored))
                {
                    Some(Ok(())) => self.sync_queue(),
                    _ => {
                        let back = if carries_attachments {
                            self.restore_marker_chips(&stored, cx)
                        } else {
                            raw
                        };
                        self.input
                            .update(cx, |input, cx| input.set_value(back, window, cx));
                        self.push_notice(
                            "The queue didn't take the message, it's back in the composer.",
                            cx,
                        );
                        return;
                    }
                }
                if steer && carries_attachments {
                    self.push_notice(
                        "Attachments can't join a running turn, so this message is queued \
                         and goes out with them when the turn ends.",
                        cx,
                    );
                }
            }
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            window.focus(&self.input.read(cx).focus_handle(cx), cx);
            cx.notify();
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        window.focus(&self.input.read(cx).focus_handle(cx), cx);

        self.dispatch_user_text(text, &typed, Some(window), cx);
    }

    /// `send`'s non-window message-acceptance block: queues drain into
    /// the message, the session row exists (or is born), and
    /// `deliver_message` persists and starts the turn. Shared by `send`
    /// and `submit_remote_text` so persistence cannot drift (#65).
    fn dispatch_user_text(
        &mut self,
        text: String,
        typed: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // Attachments split three ways at send: text files join the
        // message text (record and wire stay identical), binary bytes
        // become storage markers for the DB and data URLs for the wire
        //, the wire text itself stays clean, the model gets files as
        // typed blocks.
        let (inline, markers, images) = if window.is_some() {
            self.take_attachments()
        } else {
            // Remote sends never touch desktop composer attachments.
            (String::new(), String::new(), Vec::new())
        };
        let text = format!("{text}{inline}");
        let stored = format!("{text}{markers}");
        // A held queue (a stopped turn's, or one a restart found) goes
        // with this message, ahead of it: the order they were written.
        let (text, stored, images) = match self.take_queue() {
            Some(held) => {
                let (held_text, mut held_images) = queued_wire(&held);
                held_images.extend(images);
                (
                    format!("{held_text}\n\n{text}"),
                    format!("{held}\n\n{stored}"),
                    held_images,
                )
            }
            None => (text, stored, images),
        };
        if self.session_id.is_none()
            && self.home.worktree
            && self.shows_home()
            && let Some(window) = window
        {
            let first = FirstMessage {
                text,
                stored,
                images,
            };
            return self.leave_home(typed.to_string(), first, window, cx);
        }
        // First message of a chat: the session is born here, titled by
        // what was typed, the invocation, not the expansion.
        let session_id = match self.session_id {
            Some(session_id) => session_id,
            None => {
                let title: String = typed.chars().take(TITLE_CHARS).collect();
                let session_id = self.store.create_session(&title).expect("create session");
                // The chip's posture at birth is the session's record,
                // config default unless the chip moved first. The
                // workspace rides in with `deliver_message`'s re-root
                // check (a fresh session's root reads None → written).
                let _ = self.store.set_session_mode(session_id, self.mode);
                if let Some(project) = self.pending_project.take() {
                    let _ = self.store.set_session_project(session_id, Some(project));
                }
                self.session_id = Some(session_id);
                self.reload_lists();
                session_id
            }
        };
        self.deliver_message(session_id, text, stored, images, cx);
    }

    /// Sends words from a paired remote device (#65) with no window:
    /// mid-turn they steer (or queue when the turn can't take them),
    /// at rest they go straight to the model on the existing session.
    /// Never touches `self.input` or window focus.
    pub fn submit_remote_text(
        &mut self,
        text: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let text = gertie_core::strip_invisible(&text).trim().to_string();
        if text.is_empty() {
            return Err("Message is empty.".into());
        }
        if text.starts_with('/') {
            return Err("Slash commands are desktop-only".into());
        }
        let Some(session_id) = self.session_id else {
            return Err("This chat has no session yet. Send its first message in Gertie.".into());
        };
        self.recall = None;
        if self.is_streaming() {
            if !self.steer(text.clone()) {
                self.store
                    .enqueue_followup(session_id, &text)
                    .map_err(|error| format!("Could not queue the message: {error}"))?;
                self.sync_queue();
            }
            cx.notify();
            return Ok(());
        }
        self.queue_or_send(text, cx)
    }

    /// At-rest send from a remote device: shares `dispatch_user_text`
    /// with the composer's `send`, and wakes a settled chat like opening
    /// it does.
    pub(crate) fn queue_or_send(
        &mut self,
        text: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let Some(session_id) = self.session_id {
            let _ = self.store.set_session_settled(session_id, false);
        }
        self.dispatch_user_text(text.clone(), &text, None, cx);
        Ok(())
    }

    /// The common tail of a real send: the row persists, the ledger
    /// mints, the loop runs. Queue drains and force-sends land here
    /// too, with no attachments of their own (stored == text, no
    /// images). The session already exists by the time this runs.
    fn deliver_message(
        &mut self,
        session_id: SessionId,
        text: String,
        stored: String,
        images: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        // The session runs where this tab runs: a workspace switched
        // from the footer re-roots the session at the next send, so
        // launch resume and the settle hook follow the conversation
        // rather than the folder it was born in. Checked per send, not
        // assumed, the common case (no switch) costs one small read.
        let stored_root = self.store.session_workspace(session_id);
        let moved = match stored_root.as_deref() {
            Some(stored) => !same_workspace(stored, &self.workspace_root),
            None => true,
        };
        if moved {
            self.store
                .set_session_workspace(session_id, &self.workspace_root);
        }
        // The session's first message names the worktree's branch,
        // computed from the same text that's about to be persisted,
        // before any state moves. Only the first: the branch name is
        // the opening request's slug, fixed once. Failures are
        // swallowed (the temporary tab-N name remains, the work goes
        // on), the branch name is a courtesy, never a gate. The git
        // subprocesses run on the background pool: the send must not
        // wait on `git branch -m`.
        let is_first = self.last_db_id.is_none();
        if is_first && let Some(naming) = &self.branch_naming {
            let naming = crate::worktree::BranchNaming {
                root: naming.root.clone(),
                prefix: naming.prefix.clone(),
            };
            let stored = self.branch_words.take().unwrap_or_else(|| stored.clone());
            cx.background_executor()
                .spawn(async move {
                    let _ = crate::worktree::name_branch_from_first_message(&naming, &stored);
                })
                .detach();
        }
        self.fold_status_user(&text);
        cx.notify();
        let db_id = self
            .store
            .append_message(session_id, self.last_db_id, Role::User, &stored)
            .ok();
        if db_id.is_some() {
            self.last_db_id = db_id;
        }
        self.recall = None;
        if let Some(id) = db_id {
            self.note_message_media(id, &stored);
        }
        self.turns.push(Turn::Message {
            role: Role::User,
            text: display_text(&stored),
            db_id,
        });
        // The turn's window into the checkpoint ledger, minted before
        // the loop runs: everything its mutating tools record from here
        // is this turn's work, reviewable as one diff. A mint failure
        // costs the diff view, never the turn.
        if let (Some(snapshots), Some(db_id)) = (&self.snapshots, db_id) {
            let _ = snapshots.begin_turn(session_id, db_id);
        }
        // A fresh send is the human driving again: whatever limit
        // stopped the last turn, this one supersedes it.
        let _ = self.store.set_session_limited(session_id, false);
        self.snoozed = None;
        self.reload_lists();
        self.drive_turn(Some(text), images, cx);
    }

    /// "Send now" on a queued draft: out of the queue, into the live
    /// turn as a steer, or its own turn when none runs.
    fn force_send_followup(&mut self, id: gertie_core::QueuedId, cx: &mut Context<Self>) {
        // A draft carrying images can't steer: it stays queued (its
        // turn comes when this one ends) rather than lose them.
        if self.streaming
            && self
                .queued
                .iter()
                .any(|draft| draft.id == id && carries_image_markers(&draft.content))
        {
            self.push_notice(
                "That message carries attachments, which can't join a running turn. \
                 It stays queued and goes out when the turn ends.",
                cx,
            );
            return;
        }
        let Some(stored) = self.store.take_followup(id).ok().flatten() else {
            // The row vanished under us: refresh the stack and move on.
            self.sync_queue();
            cx.notify();
            return;
        };
        self.sync_queue();
        if self.streaming {
            if !self.steer(stored.clone())
                && let Some(session_id) = self.session_id
            {
                // The turn can't take it after all: back in line.
                let _ = self.store.enqueue_followup(session_id, &stored);
                self.sync_queue();
            }
            cx.notify();
            return;
        }
        let Some(session_id) = self.session_id else {
            return;
        };
        self.deliver_queued(session_id, stored, cx);
    }

    /// Hands words to the running turn and tracks them until the loop
    /// confirms they joined (`on_steered`). False when no turn can take
    /// them: the caller queues instead, nothing is dropped.
    pub(crate) fn steer(&mut self, text: String) -> bool {
        match &self.steer_tx {
            Some(steer_tx) if steer_tx.send(text.clone()).is_ok() => {
                self.steers_in_flight.push(text);
                true
            }
            _ => false,
        }
    }

    /// Takes every queued row, oldest first, joined into one stored
    /// message. `None` when the queue is empty (or vanished under us).
    fn take_queue(&mut self) -> Option<String> {
        let parts: Vec<String> = self
            .queued
            .iter()
            .map(|draft| draft.id)
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|id| self.store.take_followup(id).ok().flatten())
            .collect();
        self.sync_queue();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// Sends the whole queue as one message, `lead` (steers the turn
    /// never read) first. One turn answers all of it: three quick
    /// follow-ups are one request, not three turns that each know a
    /// third of the story.
    pub(crate) fn send_queue(&mut self, lead: Vec<String>, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            return;
        };
        let mut parts = lead;
        parts.extend(self.take_queue());
        if parts.is_empty() {
            return;
        }
        self.deliver_queued(session_id, parts.join("\n\n"), cx);
    }

    /// The held queue's Clear: every queued row goes.
    fn clear_queue(&mut self, cx: &mut Context<Self>) {
        for draft in std::mem::take(&mut self.queued) {
            let _ = self.store.remove_followup(draft.id);
        }
        self.sync_queue();
        cx.notify();
    }

    /// Sends a queued row as its own turn. The row is the stored form
    /// (image markers included): the record keeps it whole, the wire
    /// gets the words plus the images read back from disk, the same
    /// expansion a reload does.
    pub(crate) fn deliver_queued(
        &mut self,
        session_id: SessionId,
        stored: String,
        cx: &mut Context<Self>,
    ) {
        let (text, images) = queued_wire(&stored);
        self.deliver_message(session_id, text, stored, images, cx);
    }

    /// "Edit" on a queued draft: pulled back into the composer (under
    /// any draft already typed there) and out of the queue, editing a
    /// queued message is just drafting it again.
    fn edit_followup(
        &mut self,
        id: gertie_core::QueuedId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.queued.iter().find(|draft| draft.id == id) else {
            return;
        };
        let stored = draft.content.clone();
        let _ = self.store.remove_followup(id);
        self.sync_queue();
        let text = self.restore_marker_chips(&stored, cx);
        let text = gertie_tools::skills::without_learn_prompt(&text).into_owned();
        let existing = self.input.read(cx).value().to_string();
        let value = if existing.trim().is_empty() {
            text
        } else {
            format!("{text}\n\n{existing}")
        };
        self.input
            .update(cx, |input, cx| input.set_value(value, window, cx));
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// "✕" on a queued draft: the row goes from the store, the queue
    /// is rows, so removal is real in every direction.
    fn remove_followup(&mut self, id: gertie_core::QueuedId, cx: &mut Context<Self>) {
        let _ = self.store.remove_followup(id);
        self.sync_queue();
        cx.notify();
    }

    /// `/compact`: replace the in-memory history with its selection now
    /// instead of waiting for the context ceiling. Shapes the next
    /// request, not the record, the DB keeps every row, so a reload
    /// restores full history. No model is called; this works with no
    /// endpoint configured at all.
    fn compact_now(&mut self, cx: &mut Context<Self>) {
        if self.streaming {
            self.push_notice("A run is in flight, wait for it to finish.", cx);
            return;
        }
        let history = self.history.clone();
        // Below twice the kept tail there's nothing to give back,
        // selecting would shrink nothing.
        let big_enough = {
            let current = history.blocking_lock();
            current.len() >= 2 * gertie_core::agent_loop::KEEP_TAIL
        };
        if !big_enough {
            self.push_notice("Nothing to compact, the history is already short.", cx);
            return;
        }
        let budget = gertie_core::agent_loop::compaction_budget(self.context_window);
        cx.spawn(async move |this, cx| {
            let result = gertie_core::agent_loop::compact_history(history.clone(), budget).await;
            // The gauge shows the last request's size, which describes
            // the history before compaction until the next request goes
            // out: re-estimate from what the next request will carry.
            let estimate = gertie_core::agent_loop::estimate_tokens(&history.lock().await);
            let _ = this.update(cx, |this, cx| match result {
                Some((kept, total)) => {
                    this.context_used = estimate;
                    this.on_compacted(kept, total, cx);
                }
                None => this.push_notice("Nothing to compact, history is small.", cx),
            });
        })
        .detach();
    }

    /// `/export`: write the session's persisted rows as JSONL, one
    /// object per message, the shape the model saw. Lands in the data
    /// dir's `exports/`; the notice reports the path.
    fn export_now(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            self.push_notice("Nothing to export, this chat has no messages yet.", cx);
            return;
        };
        let title = self
            .sessions
            .iter()
            .find(|summary| summary.id == session_id)
            .map(|summary| summary.title.clone())
            .unwrap_or_else(|| "session".into());
        let slug: String = title
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let path = crate::config::Config::data_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("exports")
            .join(format!("{}-{}.jsonl", slug.trim_matches('-'), session_id.0));
        match self.store.export_session_jsonl(session_id, &path) {
            Ok(count) => self.push_notice(
                format!("Exported {count} messages → {}", path.display()),
                cx,
            ),
            Err(error) => self.push_notice(format!("Export failed: {error}"), cx),
        }
    }

    /// A muted system row in the transcript, notices, command results.
    /// Display-only: never persisted, never sent.
    /// Re-render the frozen index (post-apply): the new content is
    /// visible next session by design, but the current session's view
    /// of "what memory holds" should not be a lie either.
    fn refresh_memory_index(&mut self, cx: &mut Context<Self>) {
        if let Some(store) = &self.memory_store {
            let rendered = store.render_index(600 * 4);
            self.memory_index = (!rendered.is_empty()).then_some(rendered);
            cx.notify();
        }
    }

    /// Whether this view is a launch-state tab: no session, no turns,
    /// no streaming. The routing's rule 3 lets such a tab adopt a
    /// foreign session's workspace for free. The clicked view answers
    /// this for the shell (ClickOrigin), the shell may not ask the
    /// view itself under a click.
    pub fn is_pristine(&self) -> bool {
        self.session_id.is_none() && self.turns.is_empty() && !self.streaming
    }

    /// Applies the shell's instruction to this view: the clicked
    /// view's share of the routing work. The click listener calls it
    /// right after the router answers; a direct `route_session` call
    /// owes the same follow-through (the tests play that role).
    pub fn apply_routing(
        &mut self,
        session_id: SessionId,
        routing: SessionRouting,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match routing {
            SessionRouting::Here => self.switch_to_session(session_id, window, cx),
            SessionRouting::Adopt(switched) => {
                self.adopt_switch(*switched, cx);
                self.switch_to_session(session_id, window, cx);
            }
            SessionRouting::Refused(notice) => self.push_notice(notice, cx),
            SessionRouting::Elsewhere => {}
        }
    }

    /// Takes a `Switched` without a user pick (the routing layer's
    /// rules 3 and 4 adopt a session's workspace): the same field
    /// assignments apply_switch does, minus the portal flow.
    pub fn adopt_switch(&mut self, switched: crate::bootstrap::Switched, cx: &mut Context<Self>) {
        self.apply_switch(switched, cx);
    }

    fn push_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.turns.push(Turn::Message {
            role: Role::System,
            text: text.into(),
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// A notice from the harness side, the window-close gate is the
    /// one caller, saying why something the user just did did
    /// nothing. Display-only, like every notice row.
    pub fn warn(&mut self, text: &str, cx: &mut Context<Self>) {
        self.push_notice(text, cx);
    }

    /// The snooze is up. It only keeps its promise if this very session
    /// is still the open one, still limited, and not mid-turn, a
    /// manual resume, a new send, a switch away, or a fresh limit all
    /// dissolved it already, and then the fire is a quiet no-op.
    fn snooze_fired(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        if self.snoozed != Some(session_id) {
            return;
        }
        self.snoozed = None;
        if self.session_id == Some(session_id) && !self.streaming && self.open_session_limited() {
            self.push_notice(
                format!("Snooze is up, resuming the limited turn ({SNOOZE_MINUTES} min)."),
                cx,
            );
            self.resume_clicked(cx);
        }
    }

    /// Cancel the snooze: the session stays limited and quiet, the
    /// pending timer no-ops when it fires. The Resume button stays.
    fn cancel_snooze_clicked(&mut self, cx: &mut Context<Self>) {
        self.snoozed = None;
        cx.notify();
    }

    /// A decided memory proposal's row says which way it went: the
    /// seal and the work header read it (#54).
    fn worker_outcome_words(decision: &PermissionDecision, is_ask_user: bool) -> String {
        if is_ask_user {
            return match decision {
                PermissionDecision::Approve => {
                    "the user dismissed the question without answering".to_string()
                }
                PermissionDecision::Deny {
                    feedback: Some(text),
                } if !text.trim().is_empty() => text.clone(),
                PermissionDecision::Deny { .. } => "the user did not answer".to_string(),
            };
        }
        match decision {
            PermissionDecision::Approve => "approved".to_string(),
            PermissionDecision::Deny {
                feedback: Some(text),
            } if !text.trim().is_empty() => format!("denied by user, their reply: {text}"),
            PermissionDecision::Deny { .. } => "denied by user".to_string(),
        }
    }

    /// True for UI-only cards that are not model tool calls: never write
    /// a tool result row for these or close them because a turn ended.
    pub(crate) fn is_ui_only_card(call: &ToolCall) -> bool {
        call.name == "mode_confirm" || call.name == "memory_proposal"
    }

    /// Closes a leader model tool card at turn end without leaving the
    /// SQLite record or `self.history` half-written. A card whose
    /// `db_id` is already set has its result row in SQLite, so only the
    /// card's label updates; an unwritten card goes through
    /// `on_tool_result` so SQLite and `history` get the result row.
    pub(crate) fn close_model_card_at_turn_end(
        &mut self,
        index: usize,
        words: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(Turn::Tool {
            call,
            status,
            db_id,
            worker,
            ..
        }) = self.turns.get(index)
        else {
            return;
        };
        if *worker || Self::is_ui_only_card(call) || matches!(status, ToolStatus::Done(_)) {
            return;
        }
        let call = call.clone();
        let has_row = db_id.is_some();
        if has_row {
            self.settle_proposal_row(index, words);
            self.approval_replies.remove(&index);
            self.tool_starts.remove(&call.id);
        } else {
            self.on_tool_result(&call.id, &call.name, &call.arguments, words, &[], cx);
        }
        self.record_history_tool_result(&call, words);
        cx.notify();
    }

    /// Appends a tool result to `self.history` when its call is there
    /// and has no answer yet (`agent_loop` pushes normal results itself,
    /// so never double-push one it already recorded).
    pub(crate) fn record_history_tool_result(&mut self, call: &ToolCall, words: &str) {
        let mut history = self.history.blocking_lock();
        let called = history
            .iter()
            .any(|message| message.tool_calls.iter().any(|known| known.id == call.id));
        let answered = history
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some(call.id.as_str()));
        if called && !answered {
            history.push(gertie_core::WireMessage::tool_result(call, words));
        }
    }

    fn settle_proposal_row(&mut self, index: usize, outcome: &str) {
        if let Some(Turn::Tool { status, .. }) = self.turns.get_mut(index) {
            *status = ToolStatus::Done(outcome.to_string());
        }
    }

    /// Answers a pending permission card through the broker. A dropped
    /// request (UI closed) counts as a deny in the loop; here the human
    /// did answer.
    pub(crate) fn decide_tool(
        &mut self,
        index: usize,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        // A worker's ask lives on the broker, not the leader loop: no
        // ToolResult ever comes back for it, so settle it directly.
        if let Some(Turn::Tool {
            worker: true,
            status: ToolStatus::Pending(id),
            ..
        }) = self.turns.get(index)
        {
            let id = *id;
            self.answer_worker_ask(id, decision, cx);
            return;
        }
        if let Some(Turn::Tool { call, status, .. }) = self.turns.get_mut(index) {
            // The mode confirm routes here first: the ask id lives in
            // pending_mode_confirm, approve applies the mode, deny
            // dismisses. Nothing executes either way.
            if call.name == "mode_confirm" {
                let confirm_id = self.pending_mode_confirm.take();
                if let ToolStatus::Pending(id) = std::mem::replace(status, ToolStatus::Running) {
                    debug_assert_eq!(Some(id), confirm_id, "confirm card id matches");
                    match decision {
                        PermissionDecision::Approve => {
                            self.set_mode(PermissionMode::FullAccess, cx);
                            self.push_notice("Full access from the next turn on.", cx);
                            self.settle_proposal_row(index, "Full access on");
                        }
                        PermissionDecision::Deny { .. } => {
                            self.push_notice("Full access not applied.", cx);
                            self.settle_proposal_row(index, "Full access not applied");
                        }
                    }
                } else {
                    *status = ToolStatus::Done("not applied".into());
                }
                cx.notify();
                return;
            }
            match std::mem::replace(status, ToolStatus::Running) {
                ToolStatus::Pending(id) => {
                    // The card is settled; its reply input goes with it.
                    self.approval_replies.remove(&index);
                    // Automatic writes (#124): keep leaves them, let go
                    // undoes them. Either way the verdict is recorded.
                    if let Some((changes, store, proposal)) =
                        self.pending_memory_undo.remove(&call.id)
                    {
                        let verdict = match decision {
                            PermissionDecision::Approve => gertie_core::memory::Verdict::Approved,
                            PermissionDecision::Deny { .. } => {
                                gertie_core::memory::Verdict::Rejected
                            }
                        };
                        let _ = store.record_review_from(
                            &proposal.proposer,
                            &proposal.ops,
                            proposal.flagged,
                            verdict,
                            "auto",
                        );
                        if matches!(decision, PermissionDecision::Deny { .. }) {
                            let results: Vec<String> = changes
                                .iter()
                                .map(|change| {
                                    store.undo_auto(*change).unwrap_or_else(|error| error)
                                })
                                .collect();
                            self.push_notice(format!("memory: {}", results.join("; ")), cx);
                            self.refresh_memory_index(cx);
                            self.settle_proposal_row(index, crate::chat::panes::PROPOSAL_LET_GO);
                        } else {
                            self.settle_proposal_row(index, crate::chat::panes::PROPOSAL_KEPT);
                        }
                        cx.notify();
                        return;
                    }
                    // A memory proposal routes through here: approve
                    // applies the ops, deny marks the digest consumed.
                    if let Some((proposal, store, session_id)) =
                        self.pending_memory_apply.remove(&call.id)
                    {
                        let _ = store.drop_pending(&call.id);
                        let digest_hash = proposal.digest_hash.clone();
                        // A dream's groups are spent by any answer
                        // (#126), and its keeps clear their flags on yes.
                        for key in &proposal.spends {
                            let _ = store.mark_extracted(key, Some(session_id.0 as i64));
                        }
                        if matches!(decision, PermissionDecision::Approve) {
                            for id in &proposal.keeps {
                                let _ = store.clear_recheck(id);
                                let _ = store.reverify_evidence(id);
                            }
                        }
                        if proposal.trigger == "dream" {
                            store.log_dream(&format!(
                                "- reviewed: {}\n\n",
                                if matches!(decision, PermissionDecision::Approve) {
                                    "kept"
                                } else {
                                    "let go"
                                }
                            ));
                        }
                        // Every verdict judges the proposer (#49).
                        let edited = std::mem::take(&mut self.proposal_edit);
                        let verdict = match decision {
                            PermissionDecision::Approve if edited => {
                                gertie_core::memory::Verdict::Edited
                            }
                            PermissionDecision::Approve => gertie_core::memory::Verdict::Approved,
                            PermissionDecision::Deny { .. } => {
                                gertie_core::memory::Verdict::Rejected
                            }
                        };
                        let _ = store.record_review_from(
                            &proposal.proposer,
                            &proposal.ops,
                            proposal.flagged,
                            verdict,
                            proposal.trigger,
                        );
                        match decision {
                            PermissionDecision::Approve => {
                                let budget = 600;
                                // The web flag outlives the card (#45):
                                // approved adds carry it on their line.
                                let mut ops = proposal.ops.clone();
                                gertie_core::memory::stamp_session(&mut ops, session_id.0);
                                if proposal.flagged {
                                    gertie_core::memory::mark_web(&mut ops);
                                }
                                // Each entry to the project it's about
                                // (#90): the card named the destination.
                                let (ops, nested) = match store.workspace_root() {
                                    Some(workspace) => {
                                        gertie_core::memory::route_ops(&workspace, &ops)
                                    }
                                    None => (ops, Vec::new()),
                                };
                                let mut elsewhere = Vec::new();
                                for (project, project_ops) in nested {
                                    let label = store
                                        .workspace_root()
                                        .map(|workspace| {
                                            gertie_core::memory::project_label(&workspace, &project)
                                        })
                                        .unwrap_or_else(|| project.display().to_string());
                                    elsewhere.push(
                                        match store
                                            .for_project(&project)
                                            .apply(&project_ops, budget)
                                        {
                                            Ok(report) => {
                                                format!("{} saved to {label}", report.applied.len())
                                            }
                                            Err(error) => {
                                                format!("saving to {label} failed ({error})")
                                            }
                                        },
                                    );
                                }
                                let report = store.apply(&ops, budget);
                                let _ =
                                    store.mark_extracted(&digest_hash, Some(session_id.0 as i64));
                                let applied = report
                                    .map(|report| {
                                        let mut notice = format!(
                                            "memory: {} applied, {} skipped",
                                            report.applied.len(),
                                            report.skipped.len()
                                        );
                                        // A correction's dependents, named:
                                        // the panel holds the keep/archive.
                                        for (corrected, flagged) in &report.flagged {
                                            notice.push_str(&format!(
                                                "; {corrected} was corrected, recheck {} in the memory panel",
                                                flagged.join(", ")
                                            ));
                                        }
                                        notice
                                    })
                                    .unwrap_or_else(|error| {
                                        format!("memory: apply failed ({error})")
                                    });
                                let applied = if elsewhere.is_empty() {
                                    applied
                                } else {
                                    format!("{applied}; {}", elsewhere.join("; "))
                                };
                                self.push_notice(applied, cx);
                                self.refresh_memory_index(cx);
                                self.settle_proposal_row(index, crate::chat::panes::PROPOSAL_KEPT);
                            }
                            PermissionDecision::Deny { .. } => {
                                let _ =
                                    store.mark_extracted(&digest_hash, Some(session_id.0 as i64));
                                self.push_notice("memory: proposal denied", cx);
                                self.settle_proposal_row(
                                    index,
                                    crate::chat::panes::PROPOSAL_LET_GO,
                                );
                            }
                        }
                        cx.notify();
                        return;
                    }
                    // The approved call starts executing now, its
                    // clock starts here, not when the ask arrived.
                    self.tool_starts.insert(call.id.clone(), Instant::now());
                    if self.broker.respond(id, decision) {
                        // The human's answer is an event: the status
                        // line stops saying "waiting" and its clock
                        // hands over to the call, otherwise a long
                        // wait would surface, un-reset, as instant
                        // quiet against a stale label. The label is
                        // the now-running card's own: the row yields
                        // to the card while the user is at the bottom.
                        let label =
                            crate::tools_ui::action_label(&call.name, &call.arguments, true);
                        self.set_activity(label);
                        self.activity_echoes_card = true;
                    } else {
                        // Unknown id (already answered): put nothing
                        // back; the card was settled elsewhere.
                    }
                }
                // Not actually pending (double click): put it back.
                other => *status = other,
            }
        }
        cx.notify();
    }

    /// Answers a worker's broker ask and settles its card on this view.
    /// Returns false when this view holds no pending card for `ask_id`.
    pub(crate) fn answer_worker_ask(
        &mut self,
        ask_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) -> bool {
        // First answer wins on the broker: if another surface already
        // resolved this ask, its resolution owns the card.
        if !self.broker.respond(ask_id, decision.clone()) {
            let actual = self.broker.recent_resolution(ask_id);
            if let Some(actual) = actual {
                self.settle_worker_card_for_decision(ask_id, &actual, cx);
            }
            return false;
        }
        self.settle_worker_card_for_decision(ask_id, &decision, cx);
        true
    }

    fn settle_worker_card_for_decision(
        &mut self,
        ask_id: u64,
        decision: &PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        self.worker_ask_owners.remove(&ask_id);
        let Some(index) = self.turns.iter().position(|turn| {
            matches!(
                turn,
                Turn::Tool { worker: true, status: ToolStatus::Pending(id), .. } if *id == ask_id
            )
        }) else {
            return;
        };
        self.settle_worker_ask_row(index, decision, cx);
        self.sync_list(cx);
        cx.notify();
    }

    fn settle_worker_ask_row(
        &mut self,
        index: usize,
        decision: &PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        let is_ask_user = matches!(
            self.turns.get(index),
            Some(Turn::Tool { call, .. }) if call.name == "ask_user"
        );
        let outcome = Self::worker_outcome_words(decision, is_ask_user);
        let activity = match (decision, self.turns.get(index)) {
            (PermissionDecision::Approve, Some(Turn::Tool { call, .. })) if !is_ask_user => {
                crate::tools_ui::action_label(&call.name, &call.arguments, true)
            }
            (PermissionDecision::Deny { .. }, _) if !is_ask_user => "Worker denied".to_string(),
            _ => "Working".to_string(),
        };
        self.approval_replies.remove(&index);
        if let Some(Turn::Tool { call, status, .. }) = self.turns.get(index) {
            let call_id = call.id.clone();
            self.tool_starts.remove(&call_id);
            if let ToolStatus::Pending(id) = status {
                self.worker_ask_owners.remove(id);
            }
        }
        self.set_activity(activity);
        self.activity_echoes_card = true;
        self.settle_proposal_row(index, &outcome);
        self.sync_list(cx);
    }

    /// One long-lived listener per view: whenever any ask on this shared
    /// broker resolves (a card here, another tab, a remote device), close
    /// the matching card on this view. Never tied to a single turn's stream.
    fn start_broker_resolution_listener(&mut self, cx: &mut Context<Self>) {
        let mut resolved = self.broker.subscribe_resolved();
        cx.spawn(async move |this, cx| {
            loop {
                match resolved.recv().await {
                    Ok((ask_id, decision)) => {
                        if this
                            .update(cx, |this, cx| {
                                this.settle_resolved_ask(ask_id, decision, cx)
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if this
                            .update(cx, |this, cx| {
                                let pending = this.broker.pending_asks();
                                this.reconcile_broker_asks(&pending, cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .detach();
    }

    /// A broker ask resolved somewhere else. If a card on this view is
    /// still waiting on that broker id, move it off Pending.
    pub(crate) fn settle_resolved_ask(
        &mut self,
        ask_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        let found = self
            .turns
            .iter()
            .enumerate()
            .find_map(|(i, turn)| match turn {
                Turn::Tool {
                    call,
                    status: ToolStatus::Pending(id),
                    worker,
                    ..
                } if *id == ask_id => Some((i, *worker)),
                _ => None,
            });
        self.worker_ask_owners.remove(&ask_id);
        let Some((index, worker)) = found else {
            return;
        };
        if worker {
            self.settle_worker_ask_row(index, &decision, cx);
            return;
        }
        // Leader loop ask answered on another surface (not through this
        // card's decide_tool): leave it Running so on_tool_result writes
        // the real model-facing result onto the card.
        if let Some(Turn::Tool { status, call, .. }) = self.turns.get_mut(index) {
            self.tool_starts
                .entry(call.id.clone())
                .or_insert_with(Instant::now);
            *status = ToolStatus::Running;
        }
        self.approval_replies.remove(&index);
        if let Some(Turn::Tool { call, .. }) = self.turns.get(index) {
            self.set_activity(crate::tools_ui::action_label(
                &call.name,
                &call.arguments,
                true,
            ));
        }
        self.activity_echoes_card = true;
        self.sync_list(cx);
        cx.notify();
    }

    /// After a Lagged burst on the resolution broadcast: close any card
    /// whose broker id is no longer pending and isn't a local card id.
    pub(crate) fn reconcile_broker_asks(
        &mut self,
        _pending: &[gertie_core::PendingAsk],
        cx: &mut Context<Self>,
    ) {
        // Re-read live broker state right here, never trusting a snapshot
        // taken before another surface answered an ask in the interim.
        let pending_ids: std::collections::HashSet<u64> = self
            .broker
            .pending_asks()
            .into_iter()
            .map(|ask| ask.id)
            .collect();
        let mut worker_settled: Vec<(usize, PermissionDecision)> = Vec::new();
        let mut leader_running = Vec::new();
        for (index, turn) in self.turns.iter().enumerate() {
            if let Turn::Tool {
                status,
                worker,
                call,
                ..
            } = turn
                && let ToolStatus::Pending(id) = status
                && *id < 0x8000_0000_0000_0000
                && !pending_ids.contains(id)
            {
                if *worker {
                    let decision = self
                        .broker
                        .recent_resolution(*id)
                        .unwrap_or(PermissionDecision::Deny { feedback: None });
                    self.worker_ask_owners.remove(id);
                    worker_settled.push((index, decision));
                } else if call.name != "mode_confirm" {
                    // The leader loop owns the result row: leave it
                    // Running for on_tool_result (or on_stopped).
                    leader_running.push((index, call.id.clone()));
                }
            }
        }
        if worker_settled.is_empty() && leader_running.is_empty() {
            return;
        }
        for (index, decision) in worker_settled {
            self.settle_worker_ask_row(index, &decision, cx);
        }
        for (index, call_id) in leader_running {
            self.approval_replies.remove(&index);
            if let Some(Turn::Tool { status, .. }) = self.turns.get_mut(index) {
                *status = ToolStatus::Running;
            }
            self.tool_starts.entry(call_id).or_insert_with(Instant::now);
        }
        self.sync_list(cx);
        cx.notify();
    }

    pub(crate) fn sweep_turn_end_cards(
        &mut self,
        turn_token: gertie_core::TurnToken,
        _stopped: bool,
        cx: &mut Context<Self>,
    ) {
        // Runs after `drop(stream)` at turn end: no further `ToolResult`
        // can arrive from this turn's loop. Worker cards that stay on
        // the broker stay Pending (and answerable); `settle_resolved_ask`
        // (fed by the broker's `resolved` broadcast) closes them when
        // they are answered. `cancel_turn` removes this turn's own asks
        // from the broker, so a deferred worker ask (unscoped, or owned
        // by another turn) is never swept out from under its worker.
        self.broker.cancel_turn(turn_token);
        let live_pending = self.broker.pending_asks();
        let pending_by_id: std::collections::HashMap<u64, bool> =
            live_pending.iter().map(|ask| (ask.id, true)).collect();

        let mut worker_settled: Vec<(usize, PermissionDecision)> = Vec::new();
        let mut worker_local_done: Vec<(usize, u64)> = Vec::new();
        let mut leader_close: Vec<(usize, String)> = Vec::new();

        for (index, turn) in self.turns.iter().enumerate() {
            let Turn::Tool {
                call,
                status,
                worker,
                ..
            } = turn
            else {
                continue;
            };
            if Self::is_ui_only_card(call) || (*worker && matches!(status, ToolStatus::Done(_))) {
                continue;
            }
            if *worker {
                let ToolStatus::Pending(id) = status else {
                    continue;
                };
                let owned_by_other = self
                    .worker_ask_owners
                    .get(id)
                    .is_some_and(|owner| *owner != turn_token);
                if owned_by_other {
                    continue;
                }
                if *id >= 0x8000_0000_0000_0000 {
                    worker_local_done.push((index, *id));
                    continue;
                }
                if !pending_by_id.contains_key(id) {
                    let decision = self
                        .broker
                        .recent_resolution(*id)
                        .unwrap_or(PermissionDecision::Deny { feedback: None });
                    worker_settled.push((index, decision));
                }
                // Otherwise still on the broker (e.g. an unscoped ask
                // owned by another turn or a fallback): leave Pending.
                continue;
            }
            if !matches!(status, ToolStatus::Pending(_) | ToolStatus::Running) {
                continue;
            }
            // Leader model card: on a stop `on_stopped` already closed
            // it; on any other exit, close it and reconcile SQLite and
            // `history`.
            let words = match status {
                ToolStatus::Pending(id) if pending_by_id.contains_key(id) => continue,
                ToolStatus::Pending(id) => self
                    .broker
                    .recent_resolution(*id)
                    .map(|d| Self::worker_outcome_words(&d, call.name == "ask_user"))
                    .unwrap_or_else(|| {
                        if call.name == "ask_user" {
                            "the user did not answer".to_string()
                        } else {
                            "the turn ended before this tool finished".to_string()
                        }
                    }),
                _ => {
                    if call.name == "ask_user" {
                        "the user did not answer".to_string()
                    } else {
                        "the turn ended before this tool finished".to_string()
                    }
                }
            };
            leader_close.push((index, words));
        }

        for (index, decision) in worker_settled {
            self.settle_worker_ask_row(index, &decision, cx);
        }
        for (index, id) in worker_local_done {
            self.worker_ask_owners.remove(&id);
            let outcome = Self::worker_outcome_words(
                &PermissionDecision::Deny {
                    feedback: Some("not answered: the turn ended".to_string()),
                },
                false,
            );
            self.settle_proposal_row(index, &outcome);
        }
        for (index, words) in leader_close {
            self.close_model_card_at_turn_end(index, &words, cx);
        }
        self.sync_list(cx);
    }
    /// An empty reply is a bare deny. The model sees the text in the
    /// tool result and can act on it in the next round.
    fn reply_tool(&mut self, index: usize, cx: &mut Context<Self>) {
        let feedback = self
            .approval_replies
            .get(&index)
            .map(|reply| reply.read(cx).value().trim().to_string())
            .unwrap_or_default();
        self.decide_tool(
            index,
            PermissionDecision::Deny {
                feedback: (!feedback.is_empty()).then_some(feedback),
            },
            cx,
        );
    }

    /// The reply input for a pending card, created at first render,
    /// that's where a window handle exists, and remembered until the
    /// card is answered. Per-card, never shared: two pending asks must
    /// not merge their drafts.
    fn approval_reply_for(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        self.approval_replies
            .entry(index)
            .or_insert_with(|| {
                let hint = match self.turns.get(index) {
                    Some(Turn::Tool { call, .. }) if call.name == gertie_core::PLAN_TOOL => {
                        "Or say what to change"
                    }
                    _ => "Or say what to do instead",
                };
                let reply = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
                // Enter sends the correction. With nothing typed it does
                // nothing: an empty no has its own button.
                cx.subscribe(&reply, move |this, reply, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. })
                        && !reply.read(cx).value().trim().is_empty()
                    {
                        this.reply_tool(index, cx);
                    }
                })
                .detach();
                reply
            })
            .clone()
    }

    /// "Fork from here" on a persisted user turn: branch the conversation
    /// into a new session seeded with everything up to that message, and
    /// switch to it. The original keeps running its own life.
    fn fork_from(&mut self, upto: MessageId, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming {
            self.push_notice("A run is in flight, wait for it to finish.", cx);
            return;
        }
        let Some(session_id) = self.session_id else {
            return;
        };
        let title = self
            .sessions
            .iter()
            .find(|summary| summary.id == session_id)
            .map(|summary| format!("{} (fork)", summary.title))
            .unwrap_or_else(|| "fork".to_string());
        match self.store.fork_session(session_id, upto, &title) {
            Ok((new_id, _fork_point)) => {
                // The plan as it was at that point goes along (#69).
                let rows = self.store.load_messages(new_id).unwrap_or_default();
                let _ = self.store.save_plan(new_id, self.plan_at(&rows).as_ref());
                self.reload_lists();
                self.switch_to_session(new_id, window, cx);
            }
            Err(error) => self.push_notice(format!("Fork failed: {error}"), cx),
        }
    }

    /// The folder this chat's tools run in, the guard's identity of
    /// "the same checkout".
    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    /// The repo this chat works on: its folder, or the main checkout
    /// when it is in one of Gertie's worktrees.
    pub fn repo_root(&self) -> std::path::PathBuf {
        crate::worktree::main_checkout(&self.workspace_root)
            .unwrap_or_else(|| self.workspace_root.clone())
    }

    /// "Edit from here" on a sent user turn: the transcript rewinds to
    /// the turn's question, which returns to the composer as a draft.
    /// The rewind is real on the next send, until then nothing is
    /// lost, and the confirm row (kept changes vs. files too) waits
    /// above the queue.
    fn begin_rewind(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.streaming {
            self.push_notice("A run is in flight, stop it before rewinding.", cx);
            return;
        }
        let Some(Turn::Message {
            role: Role::User,
            text,
            db_id: Some(edit_id),
        }) = self.turns.get(index)
        else {
            return;
        };
        let edit_id = *edit_id;
        let text = text.clone();
        let keep_point = self.store.message_parent(edit_id).ok().flatten();
        let restore_points = self.rewind_restore_points(keep_point);
        self.pending_rewind = Some(PendingRewind {
            turn_index: index,
            edit_id,
            keep_point,
            restore_points,
            text,
        });
        cx.notify();
    }

    /// What restoring "files too" would rewrite, oldest first: every
    /// turn after the keep-point, its first checkpoint per path. No
    /// ledger or no later turns means the files choice has nothing to
    /// offer, the keep-changes rewind still stands.
    fn rewind_restore_points(
        &self,
        keep_point: Option<MessageId>,
    ) -> Vec<(gertie_core::CheckpointId, std::path::PathBuf)> {
        let Some(snapshots) = &self.snapshots else {
            return Vec::new();
        };
        let Some(session_id) = self.session_id else {
            return Vec::new();
        };
        let turns = match snapshots.turns_for_session(session_id) {
            Ok(turns) => turns,
            Err(_) => return Vec::new(),
        };
        let mut seen = std::collections::HashSet::new();
        let mut points = Vec::new();
        for turn in turns
            .iter()
            .filter(|turn| keep_point.is_none_or(|keep| turn.user_message_id > keep))
        {
            let Ok(changes) = snapshots.turn_changes(turn) else {
                continue;
            };
            for change in changes {
                if seen.insert(change.path.clone()) {
                    points.push((change.checkpoint, change.path));
                }
            }
        }
        points
    }

    /// Runs the confirmed rewind. Files restore first, any failure
    /// aborts the whole thing with the view untouched (never
    /// files-without-history, never the reverse either), then the
    /// transcript and the loop's history truncate to the kept prefix.
    fn complete_rewind(
        &mut self,
        restore_files: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Peeking, not taking: a refused rewind keeps the confirm row
        // open, the user's question doesn't vanish because the files
        // were busy. Only the commit point consumes it.
        let Some(pending) = self.pending_rewind.clone() else {
            return;
        };
        if self.streaming {
            self.push_notice("A run is in flight, stop it before rewinding.", cx);
            return;
        }
        // The turn we're rewinding must still be the one the user
        // pointed at (pagination can have reshuffled the list in
        // between), a stale confirm closes itself.
        let still_there = matches!(
            self.turns.get(pending.turn_index),
            Some(Turn::Message {
                db_id: Some(id),
                ..
            }) if *id == pending.edit_id
        );
        if !still_there {
            self.pending_rewind = None;
            self.push_notice("The conversation moved, rewind cancelled.", cx);
            return;
        }
        if restore_files {
            let Some(snapshots) = &self.snapshots else {
                self.push_notice("No checkpoint ledger, files can't be restored.", cx);
                return;
            };
            // The restores write where the turn ran (the ledger's
            // recorded root), so that's the checkout the guard must
            // see, not the live root, which a moved-on chat no
            // longer points at.
            let restore_root = pending
                .restore_points
                .first()
                .and_then(|(checkpoint, _)| snapshots.workspace_of(*checkpoint))
                .unwrap_or_else(|| self.workspace_root.clone());
            let caller = cx.entity();
            let guard = self.live_elsewhere.clone();
            if let Err(reason) = guard.as_ref()(cx, &caller, &restore_root) {
                self.push_notice(format!("Files kept, {reason}."), cx);
                return;
            }
            for (checkpoint, path) in &pending.restore_points {
                if let Err(error) = snapshots.restore_under(*checkpoint, &self.workspace_root) {
                    self.push_notice(
                        format!(
                            "Rewind stopped, {} could not be restored: {error}. \
                             The choice stays open; fix the file and try again.",
                            path.display()
                        ),
                        cx,
                    );
                    return;
                }
            }
        }
        let PendingRewind {
            turn_index,
            keep_point,
            text,
            ..
        } = pending;
        // Commit point. View surgery now that every fallible step is
        // behind us. The next send parents to the keep point, the
        // abandoned branch stays in the ledger as audit, off every
        // read.
        self.pending_rewind = None;
        self.last_db_id = keep_point;
        self.turns.truncate(turn_index);
        // The rows after the cut are gone, and the next turn's rows
        // take their indexes: nothing cached for them may survive.
        self.forget_rows();
        // The kept prefix, rebuilt as the loop's wire history. Rows at
        // or before the keep point are identical on every branch, so
        // filtering the canonical path by id is branch-independent.
        let prefix = match (self.session_id, pending.keep_point) {
            (Some(session_id), Some(keep)) => self
                .store
                .load_messages(session_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|row| row.id <= keep)
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        *self.history.blocking_lock() = SessionStore::wire_history_from_rows(&prefix);
        let plan = self.plan_at(&prefix);
        self.plan.set(plan);
        self.save_plan();
        // The expanded tool cards and unanswered reply boxes belonged
        // to turns the transcript no longer shows.
        self.expanded_tools.clear();
        self.expanded_runs.clear();
        self.approval_replies.clear();
        // The edited question returns as the composer's draft.
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        window.dispatch_action(Box::new(MoveToEnd), cx);
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        self.sync_list(cx);
        cx.notify();
    }

    /// "Never mind" on the rewind confirm: nothing was changed by
    /// asking.
    fn cancel_rewind(&mut self, cx: &mut Context<Self>) {
        self.pending_rewind = None;
        cx.notify();
    }

    /// "Copy" on an assistant turn: the raw markdown rides the
    /// clipboard, out of the transcript and into wherever the user
    /// actually needs it (a PR description, a commit body, a ticket).
    /// Ctrl+C on its way to `Root`, which copies the window's text
    /// selection (what the transcript shows, as it shows it). With a
    /// selection it goes on. Without one, a press that copied nothing
    /// would be silent, so the chat says how to select instead; the
    /// clipboard is left alone (guessing what to copy would overwrite
    /// whatever the user had there), and the hint isn't repeated.
    fn copy_or_hint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !gpui_kit::base::TextSelection::selected_text(window, cx)
            .trim()
            .is_empty()
        {
            cx.propagate();
            return;
        }
        if !matches!(self.panel, Panel::None) {
            // A settings or memory field's own Ctrl+C: not the chat's.
            cx.propagate();
            return;
        }
        let already = matches!(
            self.turns.last(),
            Some(Turn::Message { role: Role::System, text, .. }) if text == NOTHING_SELECTED
        );
        if !already {
            self.push_notice(NOTHING_SELECTED, cx);
        }
    }

    fn copy_turn_to_clipboard(&mut self, text: std::sync::Arc<str>, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.to_string()));
        self.push_notice("copied", cx);
    }

    /// "Quote" on an assistant turn: the response lands in the composer
    /// as a blockquote and your comment types after it, sending shows
    /// the model exactly which words you're talking about. A long
    /// response quotes bounded: enough to pin the referent, never the
    /// whole answer back into the prompt.
    fn quote_into_composer(
        &mut self,
        text: std::sync::Arc<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const QUOTE_LIMIT: usize = 800;
        let mut quoted = text.trim().to_string();
        if quoted.len() > QUOTE_LIMIT {
            let mut cut = QUOTE_LIMIT;
            while !quoted.is_char_boundary(cut) {
                cut -= 1;
            }
            quoted = format!("{}… [truncated]", &quoted[..cut]);
        }
        let quoted = quoted
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let draft = self.input.read(cx).value().to_string();
        let value = if draft.trim().is_empty() {
            format!("{quoted}\n\n")
        } else {
            // The comment you already typed rides under the quote,
            // the quote is context, the draft is the point.
            format!("{quoted}\n\n{draft}")
        };
        self.input
            .update(cx, |input, cx| input.set_value(value, window, cx));
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The sent prompts recall walks, newest first: user turns that
    /// actually landed in the ledger. A queued draft was never sent,
    /// and a rewound-away branch is no longer this view's history.
    fn sent_user_texts(&self) -> Vec<String> {
        self.turns
            .iter()
            .rev()
            .filter_map(|turn| match turn {
                Turn::Message {
                    role: Role::User,
                    text,
                    db_id: Some(_),
                } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// One ArrowUp/Down step in the composer. Recall claims the
    /// keystroke only when the composer is focused and empty (or
    /// already riding the walk); every other case hands the cursor
    /// move back, a half-typed draft never gets clobbered, and other
    /// inputs on the surface keep their own arrow behavior.
    fn recall_step(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let value = self.input.read(cx).value().to_string();
        // A composer popup (slash commands or @-mentions) owns the
        // arrows while it's open: the walk moves its selection, the
        // composer's text is the query, recall waits. The count is
        // the popup's, recomputed the same way the render computes it.
        // Same trailing-newline trim the matcher does: the buffer's
        // newline is the textarea's, not the user's.
        let query = value.trim_end_matches('\n');
        let slash_rows = slash_matches(query, &self.templates).len();
        let popup_rows = if slash_rows == 0 {
            self.mentions(query).len()
        } else {
            slash_rows
        };
        if focused && popup_rows > 0 {
            let walked = self.popup_selection.take();
            let current = match walked {
                Some((index, _)) => index,
                None if up => popup_rows,
                None => usize::MAX,
            };
            let step = if up { -1isize } else { 1isize };
            let next = (current as isize + step).rem_euclid(popup_rows as isize) as usize;
            // The token is the query the walk happened under: the
            // reset-on-Change comparison uses it.
            let token = if slash_rows == 0 {
                format!("@{}", query.rsplit('@').next().unwrap_or(""))
            } else {
                query.to_string()
            };
            self.popup_selection = Some((next, token));
            cx.notify();
            return;
        }
        if !focused || (!value.trim().is_empty() && self.recall.is_none()) {
            let move_cursor: Box<dyn Action> = if up {
                Box::new(MoveUp)
            } else {
                Box::new(MoveDown)
            };
            window.dispatch_action(move_cursor, cx);
            return;
        }
        let entries = self.sent_user_texts();
        if entries.is_empty() {
            // Nothing sent yet, nothing to recall. (The composer is
            // empty; the cursor move this keystroke would have done
            // has nothing to move past either.)
            self.recall = None;
            return;
        }
        let Some(active) = self.recall.take() else {
            // Starting the walk: save the (empty) draft, land on the
            // newest sent prompt. Down with nothing riding is just a
            // cursor move.
            if !up {
                window.dispatch_action(Box::new(MoveDown), cx);
                return;
            }
            let text = entries[0].clone();
            self.recall = Some(Recall {
                index: 0,
                saved: value,
                set: text.clone(),
            });
            self.input
                .update(cx, |input, cx| input.set_value(text, window, cx));
            window.dispatch_action(Box::new(MoveToEnd), cx);
            return;
        };
        // Riding the walk: Up goes older (clamped at the oldest sent
        // prompt), Down goes newer.
        let index = if up {
            (active.index + 1).min(entries.len() - 1)
        } else {
            active.index.saturating_sub(1)
        };
        // Down past the newest hands the composer back its saved draft
        //, the walk ends where it started.
        if !up && active.index == 0 {
            self.input
                .update(cx, |input, cx| input.set_value(active.saved, window, cx));
            return;
        }
        let text = entries[index].clone();
        self.recall = Some(Recall {
            index,
            saved: active.saved,
            set: text.clone(),
        });
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        window.dispatch_action(Box::new(MoveToEnd), cx);
    }

    /// The area cycle's ordered list: sidebar, transcript, composer,
    /// and the right column when one is open. The composer's handle is
    /// the input's own, its dominant control and its identity.
    fn focus_areas(&self, cx: &App) -> Vec<(FocusArea, gpui_kit::FocusHandle)> {
        let mut areas = vec![
            (FocusArea::Sidebar, self.sidebar_focus.clone()),
            (FocusArea::Transcript, self.transcript_focus.clone()),
            (FocusArea::Composer, self.input.read(cx).focus_handle(cx)),
        ];
        if self.panel != Panel::None {
            areas.push((FocusArea::SidePanel, self.side_focus.clone()));
        }
        areas
    }

    /// The area (if any) that currently holds focus, a container or
    /// any control inside it counts.
    fn focused_area(
        &self,
        areas: &[(FocusArea, gpui_kit::FocusHandle)],
        window: &Window,
        cx: &App,
    ) -> Option<usize> {
        areas
            .iter()
            .position(|(_, handle)| handle.contains_focused(window, cx))
    }

    /// F6 / Shift+F6: move focus between the surface's areas, wrapping
    /// at the ends. The control that held focus inside an area is
    /// remembered when the cycle leaves it and restored when it comes
    /// back (a stale restore, a control since unmounted, falls back
    /// to the area's container; the next press self-heals from
    /// wherever focus really sits). A modal on screen (palette, turn
    /// diff) owns focus exclusively; the cycle stands down.
    fn cycle_focus(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.turn_diff.is_some() || self.palette_open {
            return;
        }
        let areas = self.focus_areas(cx);
        let current = self.focused_area(&areas, window, cx);
        // Leaving: remember the exact control.
        if let Some(index) = current
            && let Some(focused) = window.focused(cx)
        {
            self.focus_memory.insert(areas[index].0, focused);
        }
        let next = match current {
            Some(index) => {
                if backwards {
                    (index + areas.len() - 1) % areas.len()
                } else {
                    (index + 1) % areas.len()
                }
            }
            // Focus sits nowhere the cycle knows: forward enters at
            // the sidebar, backward at the last area.
            None if backwards => areas.len() - 1,
            None => 0,
        };
        let (area, container) = &areas[next];
        let remembered = self.focus_memory.get(area).cloned();
        match remembered {
            Some(handle) if !handle.is_focused(window) => {
                window.focus(&handle, cx);
                // A stale restore leaves focus where it was, fall
                // back to the container so the cycle always lands.
                if !handle.is_focused(window) {
                    window.focus(container, cx);
                }
            }
            _ => window.focus(container, cx),
        }
        cx.notify();
    }

    /// The status line's words, spinner aside: the action, the step's
    /// own elapsed clock, the run's total while a run is live, and,
    /// past [`QUIET_AFTER`] of no loop events, the quiet gauge. The
    /// step clock starts over when the activity changes, so its number
    /// answers "how long has THIS been going on", "is it stuck or just
    /// slow", the question the words alone answer too late. The run
    /// total accumulates across the whole run (pauses included, the
    /// wait is part of the work) and rides the same line, so the
    /// conversation carries the whole run's time where the user is
    /// actually looking. Quiet stays silent while an approval card
    /// waits on the human: that silence is the human's, and the ask's
    /// own clock tells it.
    fn activity_line(&self) -> String {
        let mut line = format!("{} · {}", self.activity, clock(self.activity_at.elapsed()));
        if self.run_started.is_some() {
            line.push_str(&format!(" · run {}", clock(self.run_elapsed_total())));
        }
        let quiet = self.last_event_at.elapsed();
        if quiet >= QUIET_AFTER && !self.waiting_on_human() {
            line.push_str(&format!(" · quiet {}", clock(quiet)));
        }
        line
    }

    /// A running tool card's clock words: the card's own elapsed time,
    /// plus the run's total when this card is the now. The card and the
    /// activity row trade the total between them: the card carries it
    /// while the row yields to it (echo label, user at the bottom), the
    /// row carries it otherwise. Never both on screen at once.
    fn running_clock_words(&self, call_id: &str) -> String {
        match self.tool_starts.get(call_id) {
            Some(started) => {
                let words = format!("running · {}", clock(started.elapsed()));
                if self.activity_echoes_card && self.tail_following && self.run_started.is_some() {
                    format!("{words} · run {}", clock(self.run_elapsed_total()))
                } else {
                    words
                }
            }
            None => "running".to_string(),
        }
    }

    /// The empty transcript's center: the two-line "Ready." state,
    /// with one more line for a fresh install (no chats ever).
    fn render_empty_state(&self, cx: &Context<Self>) -> AnyElement {
        // A config that does not load has no endpoint either: say that,
        // with what is wrong, rather than "Ready.".
        let broken = self.endpoint_label.strip_prefix("config error, ");
        let fresh = self.sessions.is_empty() && broken.is_none();
        v_flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .font_family(crate::ink::SERIF)
                    .text_size(px(23.))
                    .line_height(gpui_kit::relative(1.3))
                    .text_color(crate::ink::palette(cx).text)
                    .child(match broken {
                        Some(_) => "The config file does not load.",
                        None => "Ready.",
                    }),
            )
            .child(
                div()
                    .max_w(px(540.))
                    .text_center()
                    .text_size(px(13.))
                    .text_color(cx.theme().muted_foreground)
                    .child(match broken {
                        Some(error) => error.to_string(),
                        None => "Ask, paste, or point me at a file.".to_string(),
                    }),
            )
            .when(fresh, |state| {
                state.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(cx.theme().muted_foreground)
                        .pt_1()
                        .child("Ctrl+K finds anything you've ever asked; memory remembers what matters."),
                )
            })
            .into_any_element()
    }

    /// The quiet-state row: what's happening now, rendered as the
    /// riding card (the #33 mockup's `.riding`, see
    /// `status::render_riding_card`). Its pulse is the no-animation
    /// doctrine's one carve-out, time-derived on the working tick
    /// (2 fps, only while a turn runs), because "is it stuck or just
    /// slow" is a question the words alone answer too late.
    fn render_activity_row(&self, cx: &Context<Self>) -> AnyElement {
        self.render_now_row(cx)
    }

    /// How much this workspace remembers, for the footer. Shown when
    /// the store holds *entries*; when it only holds files (prose
    /// notes, not yet indexed entries) the word still shows, with the
    /// file count: an existing store with a blank word reads as
    /// "memory does not exist", and the word is the door to the panel
    /// either way. Truly empty stores show nothing (a memoryless
    /// session pays zero attention). Cached.
    /// The @-mention matches for the composer's text, memoized on the
    /// text and the root (see `mention_cache`), filtered from a listing
    /// at most [`MENTION_LISTING_FRESH`] old, so a file created while
    /// the popup is open shows within seconds.
    fn mentions(&self, input: &str) -> Vec<MentionMatch> {
        if let Some((query, root, matches)) = self.mention_cache.borrow().as_ref()
            && query == input
            && *root == self.workspace_root
        {
            return matches.clone();
        }
        let files = {
            let mut listing = self.mention_listing.borrow_mut();
            match listing.as_ref() {
                Some((root, at, files))
                    if *root == self.workspace_root && at.elapsed() < MENTION_LISTING_FRESH =>
                {
                    files.clone()
                }
                _ => {
                    let files = std::rc::Rc::new(mention_files(&self.workspace_root));
                    *listing = Some((
                        self.workspace_root.clone(),
                        std::time::Instant::now(),
                        files.clone(),
                    ));
                    files
                }
            }
        };
        let matches = mention_matches(input, &files);
        self.mention_cache.replace(Some((
            input.to_string(),
            self.workspace_root.clone(),
            matches.clone(),
        )));
        matches
    }

    /// The palette, floating over the whole chat: a backdrop that
    /// eats stray clicks, the card centered above the fold. The
    /// kit's Command owns the field and the keyboard nav; the
    /// callbacks here own what a row means.
    fn render_palette_overlay(&self, view: Entity<Self>, cx: &Context<Self>) -> AnyElement {
        let pal = crate::ink::palette(cx);
        let jump_view = view.clone();
        let cancel_view = view;
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(cx.theme().overlay)
            // Backdrop click dismisses; the card stops propagation so
            // choosing text or moving focus never closes it.
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_palette(window, cx)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(96.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .relative()
                            .w(px(600.))
                            .rounded(px(14.))
                            .shadow_xl()
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                Command::new(&self.palette)
                                    .items(if self.palette_commands.is_empty() {
                                        let mut items =
                                            crate::palette::project_items(&self.palette_projects);
                                        items.extend(crate::palette::search_items(
                                            &self.palette_hits,
                                        ));
                                        items
                                    } else {
                                        crate::palette::command_items(&self.palette_commands)
                                    })
                                    .searchable(false)
                                    .header({
                                        let field = self.palette_input.clone();
                                        let prompt = self.palette_query == ">";
                                        move |_, _, cx| {
                                            let pal = crate::ink::palette(cx);
                                            h_flex()
                                                .flex_shrink_0()
                                                .w_full()
                                                .h(px(49.))
                                                .px(px(18.))
                                                .gap(px(3.))
                                                .border_b_1()
                                                .border_color(pal.control)
                                                .child(
                                                    Icon::new(IconName::Search)
                                                        .size(px(14.))
                                                        .text_color(pal.text_muted),
                                                )
                                                .child(
                                                    Input::new(&field)
                                                        .appearance(false)
                                                        .flex_1()
                                                        .text_size(px(14.))
                                                        // A bare ">" is the prompt,
                                                        // not a query yet.
                                                        .when(prompt, |field| {
                                                            field.text_color(pal.vermilion)
                                                        }),
                                                )
                                                .child(crate::palette::key_cap("esc", cx))
                                        }
                                    })
                                    .rounded(px(14.))
                                    .bg(pal.sheet)
                                    .border_color(pal.control)
                                    .max_h(px(420.))
                                    .footer({
                                        let tally = if self.palette_query.starts_with('>') {
                                            crate::palette::Tally::Commands(
                                                self.palette_commands.len(),
                                            )
                                        } else {
                                            let projects = self.palette_projects.len();
                                            crate::palette::Tally::Found {
                                                shown: projects + self.palette_hits.len(),
                                                total: projects + self.palette_total,
                                            }
                                        };
                                        move |_, _, cx| crate::palette::footer(&tally, cx)
                                    })
                                    .empty(|_, _, cx| {
                                        div()
                                            .px_4()
                                            .py_3()
                                            .text_size(px(12.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Nothing in memory matches.")
                                            .into_any_element()
                                    })
                                    .on_confirm(move |path, window, cx| {
                                        jump_view.update(cx, |chat, cx| {
                                            chat.palette_confirm(path.row, window, cx)
                                        });
                                    })
                                    .on_cancel(move |window, cx| {
                                        cancel_view
                                            .update(cx, |chat, cx| chat.close_palette(window, cx));
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// How many history hits the palette shows: a page a person can scan.
const PALETTE_HITS: usize = 20;

/// Which right-column panel is open, if any: settings alone now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Panel {
    #[default]
    None,
    Settings,
    /// The memory surface: both tiers, entries as rows, voting. A
    /// read-and-vote view; editing stays the files' job (M7 PR 2).
    Memory,
}

/// Bubbles out of the chat: a settings save landed. The workspace
/// (which owns the bootstrap) reloads and fans the result to every tab.
pub enum ChatViewEvent {
    ConfigSaved,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl ChatView {
    /// Checks the local server's context window off the UI thread
    /// (#68), when the user set none, then moves the gauge to it. The
    /// next turn compacts against what was found; a failed check
    /// leaves everything as it was.
    pub(crate) fn refresh_window(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let checked = provider.clone();
            cx.background_executor()
                .spawn(async move { checked.refresh_window() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.streaming {
                    this.context_window = gertie_core::agent_loop::compaction_window(
                        provider.context_window(),
                        this.compact_at,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Applies a fresh bootstrap snapshot, what a settings save
    /// triggers. The provider swap takes effect on the next turn's
    /// send (a running turn keeps the provider it started with).
    pub fn apply_provider(&mut self, update: Reloaded, cx: &mut Context<Self>) {
        self.provider = update.provider;
        self.retry_endpoint = update.config.retry_endpoint();
        self.publish_live();
        self.endpoint_label = update.model_label;
        self.refresh_window(cx);
        self.templates = update.templates;
        let config = update.config.clone();
        let summary = (*update.settings).clone();
        self.settings_panel.update(cx, |panel, cx| {
            panel.set_config(&config, summary, cx);
        });
        cx.notify();
    }
}

impl ChatView {
    /// The sessions the UI may show: everything in the store except
    /// rows inside their undo window, ✕ already answered, the purge
    /// pending. The sidebar, its fold, and the palette all look here.
    fn visible_sessions(&self) -> Vec<gertie_core::SessionSummary> {
        self.sessions
            .iter()
            .filter(|summary| {
                !self
                    .pending_deletes
                    .iter()
                    .any(|pending| pending.session_id == summary.id)
            })
            .cloned()
            .collect()
    }

    /// Whether the open session's last turn ended on a rate limit,
    /// the resume bar's condition. Test-visible: the limited state is
    /// the §2.3 contract.
    /// Whether this tab finished unseen work: a turn just ended
    /// (streaming flipped off) and the tab hasn't been focused since.
    /// The tab bar's done-unseen dot reads this; the workspace clears
    /// it on activation. Tracked by the caller (it owns the previous
    /// streaming state), this is only the completion probe.
    pub fn turn_just_finished(&self, prev_streaming: bool) -> bool {
        prev_streaming && !self.streaming
    }

    pub fn open_session_limited(&self) -> bool {
        self.session_id
            .and_then(|id| self.sessions.iter().find(|summary| summary.id == id))
            .is_some_and(|summary| summary.limited)
    }

    /// The fold's rows: settled work, muted, restore affordance up front.
    fn settled_session_rows(
        &self,
        sessions: &[gertie_core::SessionSummary],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        sessions
            .iter()
            .filter(|summary| summary.settled)
            .map(|summary| self.session_row(summary, cx))
            .collect()
    }

    /// One sidebar row, active or settled; the settled variant renders
    /// muted with the restore glyph. The one shape both lists share.
    /// Opens a chat from a list (the sidebar's rows, the rail's
    /// popover). The shell decides, but never touches this view: the
    /// click holds its lease, so this view's share of the work comes
    /// back as an instruction.
    pub(crate) fn open_chat(
        &mut self,
        session_id: SessionId,
        stored_root: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.session_router {
            Some(router) => {
                let origin = ClickOrigin {
                    root: self.workspace_root.clone(),
                    session: self.session_id,
                    streaming: self.is_streaming(),
                    scopes: self.scopes(),
                    view_id: Some(cx.entity_id()),
                };
                let routing = router(session_id, stored_root, origin, window, cx);
                self.apply_routing(session_id, routing, window, cx);
            }
            None => self.switch_to_session(session_id, window, cx),
        }
    }

    fn session_row(
        &self,
        summary: &gertie_core::SessionSummary,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let session_id = summary.id;
        let settled = summary.settled;
        if !settled && self.renaming == Some(session_id) {
            // Rename row: the field replaces the row; Enter commits.
            return h_flex()
                .w_full()
                .child(Input::new(&self.rename_input).small())
                .into_any_element();
        }
        let is_active = self.session_id == Some(session_id);
        let theme = cx.theme();
        let (foreground, muted, hover_bg) = (
            theme.foreground,
            theme.muted_foreground,
            theme.foreground.opacity(0.06),
        );
        // The row's actions show while the pointer is on the row (or
        // the row is the open one), so a list of conversations reads
        // as titles, not as three glyphs per line.
        let group = SharedString::from(format!("session-row-{}", session_id.0));
        let pal = crate::ink::palette(cx);
        let title = summary.title.clone();
        let project_name = summary.project_id.and_then(|id| {
            self.projects
                .iter()
                .find(|project| project.id == id)
                .map(|project| project.name.clone())
        });
        let stored_root = summary.workspace_root.clone();
        let action = |id: String, icon: IconName, tip: &'static str| {
            Button::new(SharedString::from(id))
                .icon(icon)
                .xsmall()
                .ghost()
                .size(px(18.))
                .tooltip(tip)
        };
        let row = div()
            .id(SharedString::from(format!("session-{}", session_id.0)))
            // Observed so the harness can click the row; a no-op
            // outside test-support builds.
            .test_support()
            .group(group.clone())
            .relative()
            .w_full()
            .min_w_0()
            .h(px(34.))
            .pl_2()
            .pr_1()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(9.))
            .border_1()
            .border_color(if is_active {
                pal.square_line
            } else {
                gpui_kit::transparent_black()
            })
            .cursor_pointer()
            .when(is_active, |row| row.bg(pal.square_on))
            .hover(move |row| row.bg(hover_bg))
            .tooltip({
                let title = title.clone();
                move |window, cx| Tooltip::new(title.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_chat(session_id, stored_root.clone(), window, cx)
            }))
            // Dropped on a project, it is filed there (#30).
            .on_drag(
                sidebar::DraggedChat {
                    session: session_id,
                    title: title.clone().into(),
                },
                |chat, _, _, cx| cx.new(|_| chat.clone()),
            )
            .children(
                self.session_marks
                    .get(&session_id)
                    .map(|mark| session_marker(*mark, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    // Settled work reads muted; the open one at full
                    // weight.
                    .text_color(if is_active { foreground } else { muted })
                    .when(settled, |text| text.text_color(muted.opacity(0.7)))
                    .when(is_active, |text| {
                        text.font_weight(gpui_kit::FontWeight::MEDIUM)
                    })
                    .child(title),
            )
            // The limited chip: the session's last turn died on the
            // provider's rate limit. Static text, warning tint, the
            // open transcript carries the Resume button.
            .when(
                summary.limited
                    && self.session_marks.get(&session_id) != Some(&SessionMark::Limited),
                |row| {
                    row.child(
                        div()
                            .text_size(px(10.))
                            .text_color(cx.theme().warning)
                            .child("limited"),
                    )
                },
            )
            .child(
                // Over the title's end, not beside it: at rest the title
                // has the row, and five buttons stay clear of its middle,
                // where a click means "open this chat".
                h_flex()
                    .absolute()
                    .right(px(4.))
                    .rounded(px(6.))
                    .bg(if is_active { pal.square_on } else { pal.rail })
                    .opacity(0.)
                    .group_hover(group, |actions| actions.opacity(1.))
                    .child(
                        action(
                            format!("rename-{}", session_id.0),
                            IconName::Pencil,
                            "Rename this conversation",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                // The row opens the session; its tools must not.
                                cx.stop_propagation();
                                this.start_rename(session_id, window, cx);
                            },
                        )),
                    )
                    .when(!self.projects.is_empty(), |actions| {
                        actions.child(
                            action(
                                format!("move-{}", session_id.0),
                                IconName::FolderInput,
                                "Move to a project",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    // The row opens the session; its tools must not.
                                    cx.stop_propagation();
                                    this.toggle_moving(session_id, cx);
                                },
                            )),
                        )
                    })
                    // Leaving a project is one click, like the delete
                    // beside it (#31): the chat goes back to the unfiled
                    // list, nothing else about it changes.
                    .when_some(project_name.clone(), |actions, name| {
                        actions.child(
                            Button::new(SharedString::from(format!("unfile-{}", session_id.0)))
                                .icon(IconName::FolderOutput)
                                .xsmall()
                                .ghost()
                                .size(px(18.))
                                .tooltip(format!("Remove from {name}, back to the unfiled chats"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    // The row opens the session; its tools must not.
                                    cx.stop_propagation();
                                    this.unfile_session(session_id, cx);
                                })),
                        )
                    })
                    .child(
                        action(
                            format!("settle-{}", session_id.0),
                            if settled {
                                IconName::ArchiveRestore
                            } else {
                                IconName::Archive
                            },
                            if settled {
                                "Un-settle, back to the active list"
                            } else {
                                "Settle, done; folds out of the list"
                            },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // The row opens the session; its tools must not.
                            cx.stop_propagation();
                            this.settle_clicked(session_id, !settled, cx);
                        })),
                    )
                    .child(
                        action(
                            format!("delete-{}", session_id.0),
                            IconName::Trash,
                            "Delete this conversation, five seconds to undo",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                // The row opens the session; its tools must not.
                                cx.stop_propagation();
                                this.delete_clicked(session_id, window, cx);
                            },
                        )),
                    ),
            );
        if self.moving != Some(session_id) {
            return row.into_any_element();
        }
        // The move list: every project but the current one, and a way
        // out of projects for a filed chat.
        let target = |id: String, label: String, project: Option<i64>, cx: &mut Context<Self>| {
            div()
                .id(SharedString::from(id))
                .test_support()
                .h(px(26.))
                .pl_3()
                .flex()
                .items_center()
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(muted)
                .hover(move |item| item.bg(hover_bg).text_color(foreground))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.move_session(session_id, project, cx)),
                )
                .child(label)
        };
        let mut list = v_flex().pl_3().pb_1();
        for project in &self.projects {
            if summary.project_id == Some(project.id) {
                continue;
            }
            list = list.child(target(
                format!("move-{}-to-{}", session_id.0, project.id),
                format!("→ {}", project.name),
                Some(project.id),
                cx,
            ));
        }
        if let Some(name) = &project_name {
            list = list.child(target(
                format!("move-{}-out", session_id.0),
                format!("→ Out of {name}"),
                None,
                cx,
            ));
        }
        v_flex().w_full().child(row).child(list).into_any_element()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_header_slim();
        self.prepare_first_run(window, cx);
        self.prepare_plan(window, cx);
        self.prepare_issues(window, cx);
        self.prepare_slate();
        self.prepare_home(cx);
        // Owned copy: the overlay below reads it after the mutable
        // cx borrows begin.
        let theme = cx.theme().clone();
        // The two panes: the words take the room and the work rests as
        // a strip, until someone opens it. It shows the running turn,
        // or the latest turn that did work.
        let work = self.work_view();
        self.note_approval();
        let setup = self.no_endpoint() && self.turns.is_empty();
        self.note_question();
        let narrow = self.narrow(window);
        let work_shown = self.work_open && self.panel != Panel::Memory;
        // Under the fold width the work side never splits the window:
        // it opens over the words, beside its strip (#54). A call that
        // needs your OK is in the words, so nothing lies over them then.
        // A plan that asks for its go is what the work side shows, so it
        // may (#69).
        let covers = self
            .approval_up
            .is_some_and(|(index, _)| self.plan_card() != Some(index));
        let overlay = work_shown && narrow && !covers;
        let work_shown = work_shown && (overlay || !narrow);
        self.work_shown = work_shown;
        self.work_split = work_shown && !overlay;
        self.work_over_words = overlay;
        let hint = self.composer_hint();
        if self.input.read(cx).presentation().placeholder().as_ref() != hint {
            self.input
                .update(cx, |input, cx| input.set_placeholder(hint, window, cx));
        }
        let words_width = self.words_width(window, work_shown && !overlay);
        self.words_tight = self.words_are_tight(window, words_width);
        let (work_side, work_overlay) = match work_shown.then_some(work) {
            Some(view) if overlay => {
                let width = self.overlay_width(window);
                let pane = self.render_work_pane(view, cx);
                (
                    self.render_work_strip(cx),
                    Some(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .right(px(crate::chat::panes::STRIP_WIDTH))
                            .w(px(width))
                            .shadow_lg()
                            // Clicks stay here, off the words under it.
                            .occlude()
                            .flex()
                            .child(pane),
                    ),
                )
            }
            Some(view) => (self.render_work_pane(view, cx), None),
            // Nothing to open there yet but the Slate, which it names.
            None if self.shows_home() => (div().into_any_element(), None),
            None => (self.render_work_strip(cx), None),
        };
        let home = self.shows_home();
        let tall = window.viewport_size().height > px(700.);
        if std::env::var_os("GERTIE_BOOT_TRACE").is_some() && !self.first_frame_done {
            self.first_frame_done = true;
            eprintln!(
                "boot: view first render {}ms after start",
                self.started.elapsed().as_millis()
            );
        }
        // The tail-follow snapshot: taken here, outside the list's
        // paint (which holds the state's borrow and would panic on a
        // read), after this frame's scroll events have landed. The
        // row and the cards read the copy.
        self.tail_following = self.list_state.is_following_tail();
        let view = cx.entity().downgrade();
        // The composer's slash and mention matches, computed once per
        // frame: the popups' guards and rows share the one computation.
        let value = self.input.read(cx).value().to_string();
        let slash = slash_matches(&value, &self.templates);
        let mentions = if slash.is_empty() {
            self.mentions(&value)
        } else {
            Vec::new()
        };
        let selected_popup_index = self.popup_selection.as_ref().map(|(index, _)| *index);
        // The sidebar's session snapshot, same contract: one clone
        // feeds the rows, the fold's guard, and its count.
        h_flex()
            .size_full()
            // The view is a flex item of the workspace's tab column:
            // without this, its minimum height is the sidebar's
            // content height, and a store with enough sessions grew
            // the whole view past the window, clipping the bottom
            // chrome (the footer, the sidebar's Settings) off-screen.
            // Zero lets the view shrink to its slot; the sidebar's
            // scroll area absorbs the pressure instead.
            .min_h_0()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            // The turnRunning `when` context, present only while a
            // turn drives, so keymap rules can gate on it.
            .map(|root| {
                let waiting = self.approval_up.is_some();
                match (self.streaming, waiting) {
                    (true, true) => root.key_context("TurnRunning ApprovalWaiting"),
                    (true, false) => root.key_context("TurnRunning"),
                    (false, true) => root.key_context("ApprovalWaiting"),
                    (false, false) => root,
                }
            })
            // The palette's trigger fires from wherever focus sits,
            // the root catches it on the way up the dispatch path.
            .on_action(cx.listener(
                |this, _: &crate::palette::OpenPalette, window, cx| {
                    this.open_palette(window, cx);
                },
            ))
            // Ctrl+C that nothing below took (the composer has no
            // selection of its own): see copy_or_hint.
            .on_action(cx.listener(
                |this, _: &gpui_kit::base::input::Copy, window, cx| {
                    this.copy_or_hint(window, cx);
                },
            ))
            // Prompt recall: ArrowUp/Down in an empty composer walks
            // the session's sent prompts (see recall_step).
            .on_action(cx.listener(|this, _: &RecallUp, window, cx| {
                this.recall_step(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RecallDown, window, cx| {
                this.recall_step(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInTranscript, window, cx| {
                this.open_find(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindClose, _, cx| {
                this.close_find(cx);
            }))
            // Escape inside the turn-diff panel closes it (focus is
            // handed to the panel on open).
            .on_action(cx.listener(
                |this, _: &CloseTurnDiff, _, cx| this.close_turn_diff(cx),
            ))
            // Escape inside the settings dialog closes it (focus is
            // handed to the dialog on every open path).
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.close_settings(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                this.run_palette_command(crate::palette::PaletteCommand::NewChat, window, cx);
            }))
            // Escape with a call waiting on you refuses it.
            .on_action(cx.listener(|this, _: &RefuseCall, _, cx| {
                this.refuse_with_escape(cx);
            }))
            // Ctrl+Z outside the composer: undo a sidebar delete still
            // inside its window.
            .on_action(cx.listener(|this, _: &UndoDeleteSession, _, cx| {
                this.undo_delete_clicked(cx)
            }))
            // F6 / Shift+F6: the focus cycle between areas.
            .on_action(cx.listener(|this, _: &CycleFocus, window, cx| {
                this.cycle_focus(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleFocusBack, window, cx| {
                this.cycle_focus(true, window, cx);
            }))
            // h_flex centers children on the cross axis by default,
            // stretch instead, so the main row fills the window height
            // and the transcript list keeps its flex sizing.
            .items_stretch()
            .relative()
            .child(self.render_sidebar(&mut *cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    // Zero minimum width, here and on the transcript:
                    // a right column (status, settings, memory) takes
                    // its fixed width and the transcript yields, instead
                    // of the row overflowing the window and clipping
                    // the column off its right edge.
                    .min_w_0()
                    .items_stretch()
                    .child(
                        // The transcript: horizontal padding is
                        // per-item (see render_turn), gpui's list
                        // paints items at the container edge and would
                        // ignore px_* here. The pt/pb DO apply.
                        v_flex()
                            .id("words-pane")
                            .when_some(words_width, |pane, width| {
                                pane.w(px(width)).flex_shrink_0()
                            })
                            .when(words_width.is_none(), |pane| pane.flex_1())
                            .min_h_0()
                            .min_w_0()
                            .relative()
                            .bg(crate::ink::palette(cx).paper)
                            .map(|pane| {
                                if home {
                                    pane.items_center().px(px(22.)).child(
                                        div()
                                            .w_full()
                                            .max_w(px(home::HOME_WIDTH))
                                            .child(self.render_home_head(tall, cx)),
                                    )
                                } else {
                                    pane.child(self.render_words_header(cx))
                                }
                            })
                            .child(
                                // The transcript area's container wraps
                                // exactly the list, not the composer
                                // chrome below it: F6's detection walks
                                // ancestors, and a container over both
                                // would read a focused composer as
                                // transcript. The wrapper carries the
                                // flex sizing; the list fills it.
                                div()
                                    .id("transcript-area")
                                    .test_support()
                                    .relative()
                                    .w_full()
                                    .when(!home, |area| area.flex_1())
                                    .min_h_0()
                                    .key_context("Transcript")
                                    .track_focus(&self.transcript_focus)
                                    .child(
                                        list(self.list_state.clone(), move |index, window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.render_turn(index, window, cx)
                                            })
                                            .unwrap_or_else(|_| div().into_any_element())
                                        })
                                        .h_full()
                                        .overflow_hidden()
                                        .pb_4(),
                                    )
                                    .children(self.render_back_to_now(cx)),
                            )
                            // Empty state: the transcript is quiet until
                            // it isn't, say so, quietly. The state says
                            // more when a first-run needs to know it
                            // (M7 PR 3): no endpoint is the one blocking
                            // fact, a fresh install gets the one-minute
                            // tour.
                            .when(self.turns.is_empty() && !setup && !home, |col| {
                                col.child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(self.render_empty_state(cx)),
                                )
                            })
                            .child(
                                // Composer + footer: the input and the
                                // token ledger live under the
                                // conversation, the sidebar owns the
                                // full window height, so nothing here
                                // spans the window.
                                v_flex()
                                    .w_full()
                                    .flex_shrink_0()
                                    .when(home, |composer| {
                                        composer.max_w(px(home::HOME_WIDTH))
                                    })
                                    .when(self.find.is_some(), |composer| {
                                        // The find bar: query, match
                                        // count, walk, close. Focus sits
                                        // here while open; Escape (the
                                        // find-close rule, FindBar
                                        // context) hands focus back.
                                        let (query, position) = self
                                            .find
                                            .clone()
                                            .unwrap_or_default();
                                        let count = self.find_matches(&query).len();
                                        composer.child(
                                            h_flex()
                                                .id("find-bar")
                                                .key_context("FindBar")
                                                .track_focus(&self.find_input.read(cx).focus_handle(cx))
                                                // The composer's own edges,
                                                // a card above it.
                                                .mx(px(22.))
                                                .mb(px(8.))
                                                .pl(px(14.))
                                                .pr(px(8.))
                                                .h(px(38.))
                                                .gap(px(6.))
                                                .items_center()
                                                .rounded(px(11.))
                                                .border_1()
                                                .border_color(crate::ink::palette(cx).control)
                                                .bg(crate::ink::palette(cx).card)
                                                .child(
                                                    Icon::new(IconName::Search)
                                                        .size(px(13.))
                                                        .text_color(cx.theme().muted_foreground),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .child(
 Input::new(&self.find_input).small().appearance(false),
),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(if count == 0 {
                                                            "no matches".to_string()
                                                        } else {
                                                            format!("{}/{count}", position + 1)
                                                        }),
                                                )
                                                .child(
                                                    Button::new("find-prev")
                                                        .icon(IconName::ArrowUp)
                                                        .tooltip("The match before")
                                                        .xsmall()
                                                        .ghost()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.find_step(false, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("find-next")
                                                        .icon(IconName::ArrowDown)
                                                        .tooltip("The next match")
                                                        .xsmall()
                                                        .ghost()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.find_step(true, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("find-close")
                                                        .icon(IconName::Close)
                                                        .tooltip("Close (Esc)")
                                                        .xsmall()
                                                        .ghost()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.close_find(cx);
                                                        })),
                                                ),
                                        )
                                    })
                                    // The resume bar: the open session's
                                    // last turn paused (the provider's
                                    // rate limit, or the round budget's
                                    // grace window closing). One static
                                    // line, one button, the way back in
                                    // without retyping the ask; the
                                    // transcript's note says which
                                    // pause it was. Snoozed, the line
                                    // says the resume will happen by
                                    // itself, and "now" plus "cancel"
                                    // replace the snooze.
                                    .when(
                                        self.open_session_limited() && !self.streaming,
                                        |composer| {
                                            let snoozed = self
                                                .session_id
                                                .is_some_and(|id| self.snoozed == Some(id));
                                            composer.child(
                                                h_flex()
                                                    .px_4()
                                                    .pt_2()
                                                    .gap_2()
                                                    .items_center()
                                                    .text_size(px(11.))
                                                    .text_color(cx.theme().warning)
                                                    .child(if snoozed {
                                                        format!(
                                                            "the turn paused, snoozed, it \
                                                             resumes by itself ({SNOOZE_MINUTES} min)"
                                                        )
                                                    } else {
                                                        "the turn paused, it can pick up \
                                                         where it stopped"
                                                            .into()
                                                    })
                                                    .child(
                                                        Button::new("resume-turn")
                                                            .label(if snoozed {
                                                                "Resume now"
                                                            } else {
                                                                "Resume"
                                                            })
                                                            .xsmall()
                                                            .outline()
                                                            .tooltip(
                                                                "Continue from where the turn stopped",
                                                            )
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.resume_clicked(cx)
                                                                },
                                                            )),
                                                    )
                                                    .when(!snoozed, |bar| {
                                                        bar.child(
                                                            Button::new("snooze-turn")
                                                                .label(format!(
                                                                    "Snooze {SNOOZE_MINUTES} min"
                                                                ))
                                                                .xsmall()
                                                                .outline()
                                                                .tooltip(
                                                                    "Retry the turn by itself, \
                                                                     half an hour out",
                                                                )
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.snooze_clicked(cx)
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .when(snoozed, |bar| {
                                                        bar.child(
                                                            Button::new("cancel-snooze")
                                                                .label("cancel")
                                                                .xsmall()
                                                                .ghost()
                                                                .tooltip(
                                                                    "Keep the session limited; \
                                                                     resume by hand",
                                                                )
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.cancel_snooze_clicked(cx)
                                                                    },
                                                                )),
                                                        )
                                                    }),
                                            )
                                        },
                                    )
                                    .when(self.pending_rewind.is_some(), |composer| {
                                        // The rewind confirm: which
                                        // flavor, keep the files as
                                        // they are, or restore their
                                        // pre-turn content from the
                                        // checkpoint ledger. The
                                        // files choice only shows
                                        // when the ledger holds
                                        // something to restore.
                                        let pending = self
                                            .pending_rewind
                                            .as_ref()
                                            .expect("just checked");
                                        let files = pending.restore_points.len();
                                        composer.child(
                                            v_flex()
                                                .mx_4()
                                                .mt_2()
                                                .gap_1()
                                                .border_1()
                                                .border_dashed()
                                                .border_color(cx.theme().border)
                                                .rounded_md()
                                                .px_3()
                                                .py_2()
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(
                                                            "Rewind to here, the conversation \
                                                             after this question leaves the \
                                                             transcript; the question returns \
                                                             as a draft.",
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .child(
                                                            Button::new("rewind-keep")
                                                                .label("Revert and keep changes")
                                                                .xsmall()
                                                                .outline()
                                                                .tooltip(
                                                                    "Keep every file as it is, \
                                                                     only the conversation rewinds",
                                                                )
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.complete_rewind(
                                                                            false, window, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .when(files > 0, |row| {
                                                            row.child(
                                                                Button::new("rewind-files")
                                                                    .label(format!(
                                                                        "Revert files too ({files})"
                                                                    ))
                                                                    .xsmall()
                                                                    .outline()
                                                                    .tooltip(
                                                                        "Restore each touched \
                                                                         file to its content \
                                                                         before these turns",
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        |this, _, window, cx| {
                                                                            this.complete_rewind(
                                                                                true, window, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                        })
                                                        .child(
                                                            Button::new("rewind-cancel")
                                                                .label("Cancel")
                                                                .xsmall()
                                                                .ghost()
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.cancel_rewind(cx);
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                    })
                                    .children(self.render_queue_status(cx))
                                    .when(!self.queued.is_empty(), |composer| {
                                        // Queued follow-ups as dashed
                                        // drafts: visible words, not a
                                        // count. Each can be sent now,
                                        // pulled back into the composer,
                                        // or dropped, the queue is
                                        // rows, so every action is real
                                        // in both directions.
                                        composer.child(
                                            v_flex().gap_1().children(
                                                self.queued.clone()
                                                    .into_iter()
                                                    .map(|draft| {
                                                        let id = draft.id.0;
                                                        let first_line =
                                                            queued_label(&draft.content);
                                                        h_flex()
                                                            .mx_4()
                                                            .mt_2()
                                                            .gap_2()
                                                            .items_center()
                                                            .border_1()
                                                            .border_dashed()
                                                            .border_color(cx.theme().border)
                                                            .rounded_md()
                                                            .px_2()
                                                            .py_1()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .text_size(px(12.))
                                                                    .text_color(
                                                                        cx.theme()
                                                                            .muted_foreground,
                                                                    )
                                                                    .truncate()
                                                                    .child(first_line),
                                                            )
                                                            .child(
                                                                Button::new(format!(
                                                                    "queue-send-{id}"
                                                                ))
                                                                .label("send now")
                                                                .xsmall()
                                                                .ghost()
                                                                .tooltip(
                                                                    "Send this one now: steers the \
                                                                     running turn, or sends it alone",
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this
                                                                            .force_send_followup(
                                                                                gertie_core::QueuedId(id),
                                                                                cx,
                                                                            );
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(format!(
                                                                    "queue-edit-{id}"
                                                                ))
                                                                .label("edit")
                                                                .xsmall()
                                                                .ghost()
                                                                .tooltip(
                                                                    "Pull back into the composer",
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.edit_followup(
                                                                            gertie_core::QueuedId(id),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(format!(
                                                                    "queue-drop-{id}"
                                                                ))
                                                                .icon(IconName::Close)
                                                                .xsmall()
                                                                .ghost()
                                                                .tooltip(
                                                                    "Drop this queued message",
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.remove_followup(
                                                                            gertie_core::QueuedId(id),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                    }),
                                            ),
                                        )
                                    })
                                    .when(!mentions.is_empty(), |composer| {
                                        // Mention discovery: typing `@`
                                        // offers the workspace's files,
                                        // narrowed by the query; Enter (or
                                        // a click) attaches through the
                                        // normal path, the chip shows what
                                        // rides. The agent reads the file
                                        // by its relative path.
                                        composer.child(
                                            v_flex()
                                                .id("mention-popup")
                                                .mx_4()
                                                .mt_2()
                                                .max_h(px(220.))
                                                .overflow_y_scroll()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(cx.theme().border)
                                                .bg(cx.theme().background)
                                                .py_1()
                                                .children(mentions.iter().take(12).enumerate().map(
                                                    |(row_index, matched)| {
                                                        let path = matched.path.clone();
                                                        let token = matched.token.clone();
                                                        let selected = selected_popup_index
                                                            == Some(row_index);
                                                        h_flex()
                                                            .id(SharedString::from(format!(
                                                                "mention-row-{path}"
                                                            )))
                                                            .w_full()
                                                            .px_3()
                                                            .py_1()
                                                            .rounded_sm()
                                                            .justify_between()
                                                            .when(selected, |row| {
                                                                row.bg(cx.theme().secondary)
                                                            })
                                                            .hover(|style| {
                                                                style.bg(cx.theme().secondary)
                                                            })
                                                            .on_click(cx.listener({
                                                                move |this, _, window, cx| {
                                                                    let matched =
                                                                        MentionMatch {
                                                                            path: path.clone(),
                                                                            token: token.clone(),
                                                                        };
                                                                    this.accept_mention(
                                                                        matched, window, cx,
                                                                    );
                                                                }
                                                            }))
                                                            .child(
                                                                div()
                                                                    .text_size(px(12.5))
                                                                    .child(matched.path.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.5))
                                                                    .text_color(cx.theme().muted_foreground)
                                                                    .child("attach"),
                                                            )
                                                    },
                                                )),
                                        )
                                    })
                                    .when(!slash.is_empty(), |composer| {
                                        // Slash discovery: typing `/` lists
                                        // every command; typing narrows it.
                                        // Enter (or a click) accepts, a
                                        // template expands into the composer
                                        // so the real prompt is visible
                                        // before it goes anywhere.
                                        composer.child(
                                            v_flex()
                                                .id("slash-popup")
                                                .mx_4()
                                                .mt_2()
                                                .max_h(px(220.))
                                                .overflow_y_scroll()
                                                .rounded_md()
                                                .border_1()
                                                    .border_color(cx.theme().border)
                                                    .bg(cx.theme().background)
                                                    .py_1()
                                                    .children(slash.iter().enumerate().map(
                                                        |(row_index, matched)| {
                                                            let (name, description, builtin,
                                                                accept_text) = match matched {
                                                                SlashMatch::Builtin(
                                                                    name,
                                                                    description,
                                                                ) => (
                                                                    format!("/{name}"),
                                                                    description.to_string(),
                                                                    true,
                                                                    builtin_words(name, &value),
                                                                ),
                                                                SlashMatch::Template(index) => {
                                                                    let template =
                                                                        &self.templates
                                                                            [*index];
                                                                    let args =
                                                                        gertie_tools::templates::parse_invocation(
                                                                            &value,
                                                                        )
                                                                        .map(|(_, args)| args)
                                                                        .unwrap_or_default();
                                                                    (
                                                                        format!(
                                                                            "/{}",
                                                                            template.name
                                                                        ),
                                                                        template
                                                                            .description
                                                                            .clone(),
                                                                        false,
                                                                        template.render(&args),
                                                                    )
                                                                }
                                                            };
                                                            let selected = selected_popup_index
                                                                == Some(row_index);
                                                            div()
                                                                .id(("slash-row", row_index))
                                                                .w_full()
                                                                .px_3()
                                                                .py_1()
                                                                .rounded_sm()
                                                                .cursor_pointer()
                                                                .when(selected, |row| {
                                                                    row.bg(
                                                                        cx.theme()
                                                                            .accent
                                                                            .opacity(0.14),
                                                                    )
                                                                })
                                                                .hover(|style| {
                                                                    style.bg(
                                                                        cx.theme()
                                                                            .accent
                                                                            .opacity(0.14),
                                                                    )
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.accept_slash_text(
                                                                            builtin,
                                                                            accept_text
                                                                                .clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child(
                                                                    h_flex()
                                                                        .gap_2()
                                                                        .items_center()
                                                                        .min_w_0()
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(
                                                                                    13.
                                                                                ))
                                                                                .text_color(
                                                                                    cx.theme()
                                                                                        .foreground,
                                                                                )
                                                                                .child(name
                                                                                    .clone()),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(
                                                                                    11.
                                                                                ))
                                                                                .text_color(
                                                                                    cx.theme()
                                                                                        .muted_foreground,
                                                                                )
                                                                                .truncate()
                                                                                .child(
                                                                                    description
                                                                                        .clone(),
                                                                                ),
                                                                        ),
                                                                )
                                                        },
                                                    )),
                                            )
                                        },
                                    )
                                    .when(!self.attachments.is_empty(), |composer| {
                                        // Pending attachments: one removable
                                        // chip per file, above the input.
                                        composer.child(
                                            h_flex().px_4().pt_2().gap_2().flex_wrap().children(
                                                self.attachments.iter().map(|attachment| {
                                                    let id = attachment.id;
                                                    let name = attachment.name.clone();
                                                    Button::new(format!("attach-{id}"))
                                                        .label(format!("{name} ×"))
                                                        .xsmall()
                                                        .ghost()
                                                        .tooltip("Remove attachment")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.remove_attachment(id, cx);
                                                            },
                                                        ))
                                                }),
                                            ),
                                        )
                                    })
                                    .child(self.render_composer_area(cx))

                            )
                            .when(home, |pane| {
                                pane.child(
                                    v_flex()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .max_w(px(home::HOME_WIDTH))
                                        .child(self.render_home_lists(cx)),
                                )
                            })
                            // Over the conversation, which waits under
                            // it: the setup, or what the memory is.
                            .when(setup, |pane| pane.child(self.render_first_run(cx)))
                            .when(self.panel == Panel::Memory && !setup, |pane| {
                                pane.child(self.render_memory_words(cx))
                            }),
                    )
                    // The work side (#54), the pane or its strip, with
                    // Gertie's face at its head.
                    .relative()
                    .when(self.panel != Panel::Memory, |row| row.child(work_side))
                    .children(work_overlay)
                    .when(self.panel == Panel::Memory, |row| {
                        row.child(self.render_memory_panel(cx))
                    }),
            )
            // The palette floats over everything, last child so it
            // paints on top.
            .when(self.palette_open, |root| {
                root.child(self.render_palette_overlay(cx.entity(), cx))
            })
            // The turn-diff panel: same modal pattern, palette first
            // (opening either closes the other).
            .when_some(self.turn_diff.as_ref(), |root, panel| {
                root.child(self.render_turn_diff(panel, cx.entity(), cx))
            })
            .when_some(self.sent_panel.as_ref(), |root, panel| {
                root.child(self.render_sent(panel, cx))
            })
            // Settings: a modal over everything (the turn-diff
            // pattern), not a page wedged into a column. Last, so it
            // paints over the palette's leftovers too.
            .when(self.panel == Panel::Settings, |root| {
                root.child(
                    div()
                        .id("settings-backdrop")
                        .test_support()
                        .absolute()
                        .inset_0()
                        // The chat under it takes no scroll or hover.
                        .occlude()
                        .bg(theme.overlay)
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.toggle_settings(window, cx)
                            }),
                        )
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .p_4()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .w(px(760.))
                                        .max_w_full()
                                        .h(px(600.))
                                        .max_h_full()
                                        .key_context("SettingsPanel")
                                        .track_focus(&self.side_focus)
                                        .on_mouse_down(
                                            gpui_kit::MouseButton::Left,
                                            |_, _, cx| cx.stop_propagation(),
                                        )
                                        .bg(crate::ink::palette(cx).sheet)
                                        .border_1()
                                        .border_color(theme.border)
                                        .rounded(px(14.))
                                        .overflow_hidden()
                                        .shadow_lg()
                                        .child(self.settings_panel.clone()),
                                ),
                        ),
                )
            })
            // The full-size picture, over everything.
            .children(self.render_viewer(window, cx))
    }
}

const NO_ENDPOINT_NOTICE: &str = "Gertie needs a model first. Start a new chat and pick a \
    provider there, or add any OpenAI-compatible or Anthropic endpoint under Settings, Endpoints \
    (type `/settings`). `gertie doctor` checks the setup.";

/// A stored row as a transcript turn: tool rows render as finished
/// cards, everything else as its role's bubble. The one mapping both
/// the reload and the "load earlier" pagination share, a row must
/// look the same however it reached the screen. An empty assistant
/// row is none: it marks a round that only called tools, for the
/// history's sake, and the live transcript never showed a bubble.
pub(crate) fn turn_from_row(row: &gertie_core::Message) -> Option<Turn> {
    if row.role == Role::Assistant && row.content.trim().is_empty() {
        return None;
    }
    Some(match row.role {
        Role::Tool => Turn::Tool {
            call: ToolCall {
                id: row.tool_call_id.clone().unwrap_or_default(),
                name: row.tool_name.clone().unwrap_or_default(),
                arguments: row.tool_arguments.clone().unwrap_or_default(),
            },
            status: ToolStatus::Done(row.content.clone()),
            auto_approved: false,
            worker: false,
            db_id: Some(row.id),
        },
        role => Turn::Message {
            role,
            text: display_text(&row.content),
            db_id: Some(row.id),
        },
    })
}

/// The footer's word for a mode, the enum's snake_case config
/// spelling, spoken the way the UI speaks.
pub fn mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Supervised => "supervised",
        PermissionMode::AcceptEdits => "accept edits",
        PermissionMode::Auto => "auto",
        PermissionMode::FullAccess => "full access",
    }
}

/// The permission chip's hover text: what the current mode asks. The
/// one control that can remove every guardrail says plainly what it
/// does.
fn mode_tooltip(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Supervised => "Every edit and command asks. Click to change.",
        PermissionMode::AcceptEdits => {
            "Edits run unasked and can be undone; commands ask. Click to change."
        }
        PermissionMode::Auto => "Edits and sandboxed commands run unasked. Click to change.",
        PermissionMode::FullAccess => "Nothing asks. Click to change.",
    }
}

/// Stored text as display text: attachment markers become a quiet note
/// naming the files, the bytes live in the attachments dir, not the
/// transcript. Invisible-character hygiene applies at this render
/// boundary too: stored text predating the tool-seam strip (or from a
/// provider gone strange) renders without bidi or zero-width tricks.
/// File names, not paths: the dir is gertie's own.
/// What Ctrl+C says when nothing is selected.
const NOTHING_SELECTED: &str =
    "nothing selected: drag across the words to select them, or use a turn's Copy button";

pub(crate) fn display_text(text: &str) -> String {
    let text = &gertie_tools::skills::without_learn_prompt(text);
    let (clean, images) = gertie_core::extract_image_markers(&gertie_core::strip_invisible(text));
    if images.is_empty() {
        clean
    } else {
        let names: Vec<String> = images
            .iter()
            .map(|path| {
                std::path::Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone())
            })
            .collect();
        format!("{clean}\n\n[attached: {}]", names.join(", "))
            .trim_start()
            .to_string()
    }
}

/// A queued draft's one-line face: its first line of words, and a
/// count of the images riding with it (the markers never show).
fn queued_label(stored: &str) -> String {
    let (text, images) = gertie_core::extract_image_markers(stored);
    let first = text.lines().next().unwrap_or_default();
    match images.len() {
        0 => first.to_string(),
        1 => format!("{first} (+1 image)"),
        count => format!("{first} (+{count} images)"),
    }
}

/// Whether stored text carries an image marker (an image filed on disk).
fn carries_image_markers(stored: &str) -> bool {
    !gertie_core::extract_image_markers(stored).1.is_empty()
}

/// A queued row's wire shape: the words without markers, and each
/// marked image read back as a data URL. A file gone from disk rides
/// as the same `[missing image]` note a reload uses.
fn queued_wire(stored: &str) -> (String, Vec<String>) {
    let (text, paths) = gertie_core::extract_image_markers(stored);
    let images = paths
        .iter()
        .map(|path| {
            gertie_core::file_to_data_url(std::path::Path::new(path))
                .unwrap_or_else(|| "[missing image]".to_string())
        })
        .collect();
    (text, images)
}

/// Whether a session's stored root and a tab's root are the same
/// folder. Canonical compare when both resolve (symlinks, `..`
/// segments, bind mounts); a folder that no longer exists falls back
/// to the literal strings, the store recorded what the OS handed it.
pub(crate) fn same_workspace(stored: &str, current: &std::path::Path) -> bool {
    let stored = std::path::Path::new(stored);
    match (stored.canonicalize(), current.canonicalize()) {
        (Ok(stored), Ok(current)) => stored == current,
        _ => stored == current,
    }
}

/// Elapsed as the status line speaks it: `14s`, then `2m 05s`. The
/// status line ticks at whole seconds; nobody times a model in
/// milliseconds.
/// 32768 → "32,768".
pub(crate) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn clock(elapsed: std::time::Duration) -> String {
    let whole = elapsed.as_secs();
    if whole >= 60 {
        format!("{}m {:02}s", whole / 60, whole % 60)
    } else {
        format!("{whole}s")
    }
}

/// One row of the slash popup: a builtin (executes on accept) or a file
/// template (expands into the composer).
enum SlashMatch {
    Builtin(&'static str, &'static str),
    Template(usize),
}

/// The popup token for a composer value: the trailing `@query` run
/// after the buffer's newline is trimmed. The walk's reset check and
/// the tests share it.
pub fn popup_token_for_test(value: &str) -> Option<String> {
    let trimmed = value.trim_end_matches('\n');
    trimmed.rfind('@').map(|at| trimmed[at..].to_string())
}

/// A tool card's parsed face, memoized per turn index: the label in
/// both tenses and the diff's line data. Element construction stays
/// per-frame, gpui elements are consumed on render, but the JSON
/// parses and label shaping behind a card only need happen once: a
/// card's arguments never change, only its tense. Cleared wherever
/// the turns are replaced or shifted, with the other index-keyed
/// state.
struct ToolFace {
    label_running: String,
    label_done: String,
    diff: Option<crate::diff::Patch>,
}

/// What accepting a builtin's row runs: the command alone, or as typed for
/// the one that takes an argument.
fn builtin_words(name: &str, value: &str) -> String {
    match gertie_tools::templates::parse_invocation(value.trim()) {
        Some((typed, args)) if name == "learn" && typed == name => format!("/{name} {args}"),
        _ => format!("/{name}"),
    }
}

/// What the current composer text would complete to, for the popup and
/// for Enter routing. Builtins first, they always win over same-named
/// files, then templates, filtered by prefix on the typed name. Empty
/// = no popup: not an invocation, or nothing matches.
fn slash_matches(input: &str, templates: &[gertie_tools::templates::Template]) -> Vec<SlashMatch> {
    // The bare slash is the discovery moment: list everything.
    let parsed = if input == "/" {
        Some((String::new(), String::new()))
    } else {
        gertie_tools::templates::parse_invocation(input)
    };
    let Some((name, args)) = parsed else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    if "compact".starts_with(name.as_str()) {
        matches.push(SlashMatch::Builtin(
            "compact",
            "Summarize older history now, frees context, leaves the record whole",
        ));
    }
    if "export".starts_with(name.as_str()) {
        matches.push(SlashMatch::Builtin(
            "export",
            "Write this conversation out as JSONL",
        ));
    }
    if "learn".starts_with(name.as_str()) {
        matches.push(SlashMatch::Builtin(
            "learn",
            "Keep what this chat worked out as a skill, or learn from a file or URL",
        ));
    }
    if "new".starts_with(name.as_str()) {
        matches.push(SlashMatch::Builtin("new", "Start a fresh chat in this tab"));
    }
    if "settings".starts_with(name.as_str()) {
        matches.push(SlashMatch::Builtin("settings", "Open the settings panel"));
    }
    for (index, template) in templates.iter().enumerate() {
        if template.name.starts_with(name.as_str()) {
            matches.push(SlashMatch::Template(index));
        }
    }
    // With args present the name is already chosen, the popup narrows
    // to the exact row, as a confirm-and-expand.
    if !args.is_empty() {
        matches.retain(|matched| match matched {
            SlashMatch::Builtin(found, _) => *found == name,
            SlashMatch::Template(index) => templates[*index].name == name,
        });
    }
    matches
}

/// The mode menu's rows: the four postures with their one-line
/// meanings, in escalation order. The current mode is marked; the
/// The gertie mark, rendered from the launcher icon's SVG.
static LOGO: std::sync::LazyLock<Arc<gpui_kit::Image>> = std::sync::LazyLock::new(|| {
    Arc::new(gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Svg,
        include_bytes!("../../assets/gertie-icon.svg").to_vec(),
    ))
});

fn logo(size: f32) -> impl IntoElement {
    gpui_kit::img(LOGO.clone()).size(px(size)).flex_shrink_0()
}

/// A sidebar destination: icon, label, an optional muted hint (a
/// shortcut), tinted while its surface is open. The caller adds the
/// tooltip and the click.
fn sidebar_row(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    hint: Option<&'static str>,
    selected: bool,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    let (foreground, muted) = (theme.foreground, theme.muted_foreground);
    let (hover_bg, active_bg) = (
        theme.foreground.opacity(0.06),
        theme.foreground.opacity(0.09),
    );
    div()
        .id(id)
        .w_full()
        .h(px(34.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(10.))
        .rounded(px(9.))
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(if selected { foreground } else { muted })
        .when(selected, |row| row.bg(active_bg))
        .hover(move |row| row.bg(hover_bg).text_color(foreground))
        .child(Icon::new(icon).with_size(px(15.)))
        .child(div().flex_1().child(label))
        .when_some(hint, |row, hint| {
            row.child(
                div()
                    .font_family(crate::ink::MONO)
                    .text_size(px(10.5))
                    .text_color(muted.opacity(0.8))
                    .child(hint),
            )
        })
}

/// A sidebar row's marker: blue dot for a running turn, gray for a
/// finish not yet seen, the pause icon for a rate-limited run.
fn session_marker(mark: SessionMark, cx: &App) -> AnyElement {
    let dot = |color: gpui_kit::Hsla| {
        div()
            .size(px(7.))
            .rounded_full()
            .bg(color)
            .flex_shrink_0()
            .into_any_element()
    };
    match mark {
        SessionMark::Running => dot(crate::ink::palette(cx).live),
        SessionMark::Unseen => dot(crate::ink::palette(cx).text_muted),
        SessionMark::Limited => Icon::new(IconName::Pause)
            .with_size(px(12.))
            .text_color(cx.theme().warning)
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    //! The diff face's pure layer: what the arguments (and a captured
    //! before-content) produce for a card to render. The rendering
    //! itself is exercised by the fixture tests in chat_input.rs.

    use super::*;
    use crate::chat::transcript::{DiffRow, diff_data, hunk_rows};
    use crate::diff::Line;

    #[test]
    fn a_message_with_an_image_keeps_its_words_on_screen() {
        let stored = "look at this\n\n{{image:/data/attachments/7-image.png}}";
        assert_eq!(
            display_text(stored),
            "look at this\n\n[attached: 7-image.png]"
        );
    }

    #[test]
    fn a_queued_row_shows_its_words_and_counts_its_images() {
        let stored = "see this\nsecond line\n\n{{image:/a/1-x.png}}\n\n{{image:/a/2-y.png}}";
        assert_eq!(queued_label(stored), "see this (+2 images)");
        assert_eq!(queued_label("plain"), "plain");
        assert!(carries_image_markers(stored));
        assert!(!carries_image_markers("plain"));
    }

    fn kinds(patch: &crate::diff::Patch) -> Vec<&'static str> {
        patch
            .lines
            .iter()
            .map(|line| match line {
                Line::Same(_) => " ",
                Line::Add(_) => "+",
                Line::Remove(_) => "-",
            })
            .collect()
    }

    #[test]
    fn an_edit_face_diffs_old_against_new_with_context() {
        let call = ToolCall {
            id: "c1".into(),
            name: "edit_file".into(),
            arguments: r#"{"path": "f.txt", "old_text": "a\nb\nc\n", "new_text": "a\nx\nc\n"}"#
                .into(),
        };
        let patch = diff_data(&call, None).expect("edit face");
        assert_eq!(kinds(&patch), vec![" ", "-", "+", " "]);
        assert_eq!((patch.adds, patch.removes), (1, 1));
        assert_eq!(patch.omitted, 0);
    }

    #[test]
    fn a_write_face_diffs_against_the_captured_before() {
        let call = ToolCall {
            id: "c2".into(),
            name: "write_file".into(),
            arguments: r#"{"path": "out.txt", "content": "one\ntwo\n"}"#.into(),
        };
        // The file held one line: the second is the whole change, told
        // as a real diff, not a dump of the new content.
        let patch = diff_data(&call, Some("one\n")).expect("write face");
        assert_eq!(kinds(&patch), vec![" ", "+"]);
        assert_eq!((patch.adds, patch.removes), (1, 0));
        // No capture (a reloaded card): the honest fallback is all
        // additions, the file may as well be new.
        let patch = diff_data(&call, None).expect("write face");
        assert_eq!(kinds(&patch), vec!["+", "+"]);
        assert_eq!((patch.adds, patch.removes), (2, 0));
    }

    #[test]
    fn tools_without_a_natural_diff_have_no_face() {
        let call = ToolCall {
            id: "c3".into(),
            name: "bash".into(),
            arguments: r#"{"command": "cargo test"}"#.into(),
        };
        assert!(diff_data(&call, None).is_none());
    }

    #[test]
    fn hunk_trims_keep_context_beside_changes_and_elide_the_rest() {
        // Nine unchanged lines, one change, nine unchanged: the trim
        // keeps three lines of context on each side of the change and
        // a single elision row for the rest.
        let mut text = String::new();
        text.push_str(&(1..=9).map(|i| format!("top {i}\n")).collect::<String>());
        text.push_str("changed\n");
        text.push_str(&(1..=9).map(|i| format!("end {i}\n")).collect::<String>());
        let before = text.replace("changed\n", "old\n");
        let call = ToolCall {
            id: "c4".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "f.txt", "content": text}).to_string(),
        };
        let patch = diff_data(&call, Some(&before)).expect("write face");
        assert_eq!(
            (patch.adds, patch.removes),
            (1, 1),
            "counts ignore the trim"
        );
        let rows = hunk_rows(&patch.lines);
        let elided = rows
            .iter()
            .filter(|row| matches!(row, DiffRow::Elided))
            .count();
        assert_eq!(elided, 2, "one elision per side: {rows:?}");
        let kept = rows
            .iter()
            .filter(|row| matches!(row, DiffRow::Line(_)))
            .count();
        assert_eq!(kept, 3 + 2 + 3, "context, the change's two rows, context");
        // Every change survives the trim.
        assert!(rows.iter().any(|row| matches!(
            row,
            DiffRow::Line(crate::diff::Line::Add(text)) if text == "changed"
        )));
    }

    #[test]
    fn an_unchanged_write_says_unchanged_not_a_file_dump() {
        // Same content before and after: adds and removes are zero and
        // the face has nothing to show, the render says "unchanged".
        let call = ToolCall {
            id: "c5".into(),
            name: "write_file".into(),
            arguments: r#"{"path": "f.txt", "content": "same\n"}"#.into(),
        };
        let patch = diff_data(&call, Some("same\n")).expect("write face");
        assert_eq!((patch.adds, patch.removes), (0, 0));
    }
}
