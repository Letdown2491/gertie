//! The window shell: parallel chats in one window, chosen from the
//! sidebar (there is no tab bar). Each open chat is a full `ChatView`,
//! its own session, transcript, and stream; store, provider, broker,
//! and the root-independent tools are shared, so worker asks land on
//! one approval queue no matter which chat dispatched them. Only the
//! active view is on screen. A view stays alive while it has
//! something to say (a running turn, an unseen finish, a rate-limit
//! pause) and is dropped once it is idle and off screen: the
//! conversation itself lives in the store and the sidebar.
//!
//! A worktree chat additionally gets its own tool registry rooted at
//! a fresh git worktree: its file tools and subagents work in a
//! separate checkout of the same repo, invisible to the chat next
//! door.

// The internals keep the old "tab" names: one TabState per open view.

use crate::bootstrap::Bootstrap;
use crate::chat::slate_view::CardChat;
use crate::chat::{
    ChatView, ChatViewConfig, ChatViewEvent, SessionMark, ShellRequest, StartChat, same_workspace,
};
use gertie_core::PermissionMode;
use gertie_core::slate::{Card, Outcome, Start};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::v_flex;
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, EntityId, IntoElement, Render, Window};
use std::sync::Arc;

pub struct WorkspaceView {
    boot: Arc<Bootstrap>,
    remote_chat_ids: std::collections::HashMap<gpui_kit::EntityId, String>,
    remote_next_id: u64,
    remote_housekeeping_started: bool,
    tabs: Vec<TabState>,
    active: usize,
    /// Worktree names are stable across runs (`tab-0`, `tab-1`, …) so
    /// an earlier run's worktree is reused, not duplicated.
    next_worktree: usize,
    /// The view the last frame showed: a change means a switch, and
    /// the newly shown view reloads its sidebar list.
    shown: Option<EntityId>,
    /// When the close gate refused the first close attempt: the second
    /// one inside the confirm window means it.
    armed_close: Option<std::time::Instant>,
    /// Desktop notifications (#57): the rules, where they post, and
    /// whether the window has focus (nothing posts while it does).
    notices: crate::notices::Notices,
    desk: Box<dyn crate::notices::Desk>,
    focused: bool,
    /// The Slate (#71): the change last looked at, and the cards whose
    /// chats are being made.
    slate_version: u64,
    starting: std::collections::HashSet<i64>,
}

/// How long a refused close stays armed: the notice says "close
/// again", and for this long, closing again is believed.
const CLOSE_CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// What a tab's marker says, loudest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attention {
    None,
    /// A live turn: work running while another tab is up (a static
    /// dot, no repaint to say busy).
    Running,
    /// A run paused on its rate limit: the tab waits for the human.
    Limited,
    /// A turn finished unseen: the blue "something new" dot, cleared
    /// when the tab activates.
    Unseen,
}

/// One tab's attention mark and the state it leaves behind, the tab
/// bar's whole logic as a pure function. The falling streaming edge is
/// how a finish is seen without a callback.
fn tab_attention(
    streaming: bool,
    prev_streaming: bool,
    limited: bool,
    done_unseen: bool,
) -> (Attention, bool, bool) {
    if streaming {
        return (Attention::Running, true, done_unseen);
    }
    let finished_unseen = prev_streaming || done_unseen;
    if limited {
        return (Attention::Limited, false, finished_unseen);
    }
    if finished_unseen {
        return (Attention::Unseen, false, true);
    }
    (Attention::None, false, false)
}

impl Attention {
    fn mark(self) -> Option<SessionMark> {
        match self {
            Attention::None => None,
            Attention::Running => Some(SessionMark::Running),
            Attention::Limited => Some(SessionMark::Limited),
            Attention::Unseen => Some(SessionMark::Unseen),
        }
    }
}

/// Whether a window close goes through. A turn running anywhere holds
/// the first close, an accidental quit kills a running agent turn,
/// and arms the second.
fn close_confirmed(
    any_streaming: bool,
    armed_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if !any_streaming {
        return true;
    }
    match armed_at {
        Some(armed_at) => now.duration_since(armed_at) <= CLOSE_CONFIRM_WINDOW,
        None => false,
    }
}

struct TabState {
    view: Entity<ChatView>,
    /// The previous render's streaming state: the rising/falling edge
    /// is how a finished turn is seen without a callback.
    prev_streaming: bool,
    /// What the shell last saw of this view (streaming, limited, open
    /// session): a repaint that changes none of it is not the shell's
    /// business.
    seen: Option<(bool, bool, Option<gertie_core::SessionId>, usize)>,
    /// Its face on the Slate and the home view, while one is on screen.
    card: Option<CardChat>,
    /// A turn finished (or the run limited) while another tab was up.
    /// The dot on this tab's label; cleared when the tab activates.
    done_unseen: bool,
}

/// The rewind safety guard every chat shares: a file restore refuses
/// while another tab's turn is streaming in the same checkout, the
/// workspace is what knows every tab, so it builds the closure.
/// Fail-closed: if the workspace itself is unreachable, nothing
/// restores.
fn live_elsewhere(cx: &Context<WorkspaceView>) -> crate::chat::LiveElsewhere {
    let workspace = cx.weak_entity();
    Arc::new(move |cx, caller, root| {
        let Some(workspace) = workspace.upgrade() else {
            return Err("the workspace is gone".to_string());
        };
        // Read-only walk over the tab strip. The strong handle means
        // the read can't fail; the Result inside is the guard's own
        // verdict.
        workspace.read_with(cx, |workspace, cx| {
            for tab in &workspace.tabs {
                // The asking tab never guards against itself.
                if tab.view.entity_id() == caller.entity_id() {
                    continue;
                }
                let view = tab.view.read(cx);
                if view.is_streaming() && view.workspace_root() == root {
                    return Err(format!(
                        "'{}' is streaming in this checkout",
                        view.tab_title()
                    ));
                }
            }
            Ok(())
        })
    })
}

/// The switch every chat shares: a bootstrap question, asked by the
/// footer's word, answered with a full re-root. The closure shape
/// keeps the chat free of the bootstrap.
/// The first chat's records: the boot built its own tools with them.
fn boot_scopes(boot: &Bootstrap) -> crate::bootstrap::ChatScopes {
    crate::bootstrap::ChatScopes {
        session: boot.session_scope.clone(),
        mode: boot.mode_scope.clone(),
    }
}

fn switch_to_root(boot: &Arc<Bootstrap>) -> crate::chat::SwitchWorkspace {
    let boot = boot.clone();
    Arc::new(move |root, scopes| boot.workspace_for_root(root, scopes))
}

impl WorkspaceView {
    /// The first tab resumes the newest stored session; every later tab
    /// starts blank, two views on one session would diverge their
    /// in-memory histories against one database.
    pub fn new(boot: Arc<Bootstrap>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut trace_start = std::time::Instant::now();
        let trace_stage = |name: &str, since: &mut std::time::Instant| {
            if std::env::var_os("GERTIE_BOOT_TRACE").is_some() {
                eprintln!("boot: view {name} {}ms", since.elapsed().as_millis());
            }
            *since = std::time::Instant::now();
        };
        let mut this = Self {
            boot,
            tabs: Vec::new(),
            remote_chat_ids: std::collections::HashMap::new(),
            remote_next_id: 1,
            remote_housekeeping_started: false,
            active: 0,
            next_worktree: 0,
            shown: None,
            armed_close: None,
            notices: Default::default(),
            desk: Box::new(crate::notices::Quiet),
            focused: true,
            slate_version: 0,
            starting: Default::default(),
        };
        let boot = this.boot.clone();
        // Launch resume, take two. The old rule resumed only this
        // launch's workspace — but a desktop launcher launches from
        // home, so "the newest chat of the workspace" was whatever was
        // newest in ~, never the conversation you actually put down.
        // So: a launcher launch (the workspace is home, an accident of
        // the spawn) resumes the newest unsettled conversation anywhere
        // and the tab opens in that conversation's own folder; a
        // terminal launch (`cd kuma && gertie`) keeps the folder
        // rule — you named a folder, open its chat.
        trace_stage("pre-decide", &mut trace_start);
        let first_root = this.decide_first_root();
        let first = match first_root {
            Some(root)
                if !same_workspace(root.to_string_lossy().as_ref(), &boot.workspace_root) =>
            {
                // A foreign folder's chat: build the view at that
                // root, booting the folder's tools, memory and
                // overlays through workspace_for_root. The view's own
                // launch resume takes it from here: the root is by
                // construction the newest unsettled session's folder,
                // and that session is the exactly-one chat the filter
                // matches. A refusal (gone folder, bad overlay) falls
                // through to the plain boot-rooted view.
                trace_stage("workspace_for_root", &mut trace_start);
                match boot.workspace_for_root(&root, &boot_scopes(&boot)) {
                    Ok(switched) => {
                        this.view_from(boot_scopes(&boot), &switched, None, true, window, cx)
                    }
                    Err(_) => this.make_boot_view(window, cx),
                }
            }
            _ => this.make_boot_view(window, cx),
        };
        trace_stage("view built", &mut trace_start);
        this.push_view(first, window, cx);
        // The window-close gate: registered once, asked on every close
        // attempt (titlebar ✕, Alt+F4, WM gesture, there is no other
        // quit). Returning false holds the window open.
        let handle = cx.entity();
        window.on_window_should_close(cx, move |_, cx| {
            handle.update(cx, |this, cx| this.confirm_close(cx))
        });
        this.focused = window.is_window_active();
        cx.observe_window_activation(window, |this, window, _| {
            this.set_focused(window.is_window_active());
        })
        .detach();
        this.start_remote_housekeeping(cx);
        this
    }

    /// The window gained or lost the focus. Gaining it withdraws every
    /// notification: you are looking now.
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        if focused {
            for notice in self.notices.focused() {
                self.desk.tell(notice);
            }
        }
    }

    /// Where notifications go: the desktop in the app, a recorder in
    /// tests. Until this is called nothing posts.
    pub fn set_desk(&mut self, desk: Box<dyn crate::notices::Desk>) {
        self.desk = desk;
    }

    /// Posts this window's notifications to the desktop, and opens the
    /// chat a clicked one names.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn notify_the_desktop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use futures_util::StreamExt as _;
        let (clicked, mut clicks) = futures_channel::mpsc::unbounded();
        let Some(desk) = crate::notices::SystemDesk::start(clicked) else {
            return;
        };
        self.desk = Box::new(desk);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(session) = clicks.next().await {
                let opened = this.update_in(cx, |this, window, cx| {
                    this.open_from_notice(session, window, cx)
                });
                if opened.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Collects `(chat_id, view)` pairs for the remote controller using
    /// the same id assignment as `sync_remote_views`.
    pub fn collect_remote_views(
        &mut self,
        next_id: &mut u64,
        out: &mut Vec<(String, Entity<ChatView>)>,
        _cx: &Context<Self>,
    ) {
        for tab in &self.tabs {
            let eid = tab.view.entity_id();
            let chat_id = self
                .remote_chat_ids
                .entry(eid)
                .or_insert_with(|| {
                    let id = *next_id;
                    *next_id += 1;
                    format!("tab-{id}")
                })
                .clone();
            out.push((chat_id, tab.view.clone()));
        }
        self.remote_next_id = (*next_id).max(self.remote_next_id);
    }

    /// Opens a stored conversation for a paired remote device without
    /// bringing it forward on this computer's screen or moving window
    /// focus. Returns its `tab-{n}` remote chat id once the controller's
    /// view map is refreshed.
    pub fn open_session_for_remote(
        &mut self,
        session_id: gertie_core::SessionId,
        stored_root: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.view.read(cx).session_id() == Some(session_id))
        {
            let view = tab.view.clone();
            self.sync_remote_views(cx);
            let id = self.remote_chat_ids.get(&view.entity_id()).cloned()?;
            return Some(id);
        }

        // Build in the session's own folder when it lives elsewhere, so
        // its tools run where the conversation works.
        let session_root = stored_root
            .as_deref()
            .map(std::path::Path::new)
            .filter(|p| p.is_dir())
            .map(std::path::Path::to_path_buf);
        let target_root = session_root
            .clone()
            .unwrap_or_else(|| self.boot.workspace_root.clone());
        let scopes = crate::bootstrap::ChatScopes::new();
        let switched = self.boot.workspace_for_root(&target_root, &scopes).ok()?;
        let view = self.view_from(scopes, &switched, None, false, window, cx);
        view.update(cx, |view, cx| {
            view.switch_session_state(session_id, window, cx);
        });
        // keep_view (not push_view) leaves `self.active` and window focus
        // untouched on the desktop.
        self.keep_view(view.clone(), window, cx);
        self.sync_remote_views(cx);
        self.remote_chat_ids.get(&view.entity_id()).cloned()
    }

    /// A notification was clicked: Gertie comes forward on that chat.
    pub fn open_from_notice(
        &mut self,
        session: gertie_core::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.activate_window();
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.view.read(cx).session_id() == Some(session))
        {
            self.activate(index, cx);
        }
    }

    /// One chat's state reached the shell: the notification rules
    /// decide whether the desktop hears of it.
    fn tell_the_desk(&mut self, view: &Entity<ChatView>, cx: &Context<Self>) {
        let choice = crate::notices::choice();
        let chat = view.read(cx);
        let Some(session) = chat.session_id() else {
            return;
        };
        let streaming = chat.is_streaming();
        let waiting = if chat.pending_ask_count() > 0 {
            chat.pending_asks()
                .into_iter()
                .next()
                .map(|ask| ask.question)
        } else {
            None
        };
        let signal = crate::notices::ChatSignal {
            session,
            title: chat.tab_title().to_string(),
            streaming,
            waiting,
            // The settled face's word: worked out only once the turn
            // is over, never per streamed token.
            verb: if streaming {
                ""
            } else {
                chat.seam_state().verb
            },
            elapsed: chat.run_elapsed(),
        };
        for notice in self.notices.observe(&signal, self.focused, choice) {
            self.desk.tell(notice);
        }
    }

    /// The close gate's body: a turn running anywhere holds the first
    /// close and says so in that tab; a second close inside the
    /// confirm window means it.
    fn confirm_close(&mut self, cx: &mut Context<Self>) -> bool {
        let any_streaming = self.tabs.iter().any(|tab| tab.view.read(cx).is_streaming());
        let now = std::time::Instant::now();
        let confirmed = close_confirmed(any_streaming, self.armed_close, now);
        if confirmed {
            self.armed_close = None;
        } else {
            self.armed_close = Some(now);
            // Say why in every tab that's running, the refused close
            // leaves no other trace, and the running tab may be in
            // the background.
            for tab in &self.tabs {
                if tab.view.read(cx).is_streaming() {
                    tab.view.update(cx, |chat, cx| {
                        chat.warn(
                            "A turn is still running, close the window again to stop it \
                             and quit.",
                            cx,
                        );
                    });
                }
            }
        }
        confirmed
    }

    /// Connects a new view to the shell: a settings save anywhere
    /// reloads the bootstrap once and fans the fresh provider out to
    /// every open view; any repaint of a view repaints the shell (an
    /// off-screen view's finish must reach the sidebar's markers);
    /// and the view gets the hook for the views it cannot make.
    fn wire_view(&mut self, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.tabs[tab].view.clone();
        cx.subscribe_in(&view, window, |this, _, event, _, cx| match event {
            ChatViewEvent::ConfigSaved => this.reload_and_apply(cx),
        })
        .detach();
        // A view repaints on every streamed token; the shell only
        // cares when what the sidebar shows changes (running, limited,
        // which conversation). An off-screen view's other repaints
        // must not redraw the window.
        cx.observe_in(&view, window, |this, view, window, cx| {
            this.sync_remote_views(cx);
            let watched = this
                .tabs
                .get(this.active)
                .is_some_and(|tab| tab.view.read(cx).watches_chats());
            let chat = view.read(cx);
            let card = watched.then(|| chat.as_card());
            // The pending-card count too: an ask arriving here must
            // reach the status column of the chat on screen.
            let seen = (
                chat.is_streaming(),
                chat.open_session_limited(),
                chat.session_id(),
                chat.pending_ask_count(),
            );
            let Some(tab) = this.tabs.iter_mut().find(|tab| tab.view == view) else {
                return;
            };
            if tab.card != card {
                tab.card = card;
                cx.notify();
            }
            if tab.seen != Some(seen) {
                let before = tab.seen.replace(seen);
                let ended =
                    before.is_some_and(|(ran, _, session, _)| ran && !seen.0 && session == seen.2);
                this.tell_the_desk(&view, cx);
                if ended {
                    this.turn_ended(&view, window, cx);
                }
                cx.notify();
            }
            this.follow_slate(window, cx);
        })
        .detach();
        let shell = cx.entity().downgrade();
        let ask: crate::chat::ShellAsk = std::sync::Arc::new(move |request, window, cx| {
            // The asking ChatView is leased by its own click, and any
            // cross-view read here can land on that very view (AnswerAsk
            // and ShowSession walk every tab). Defer past all leases so
            // the shell never touches a leased ChatView.
            let shell = shell.clone();
            let window_handle = window.window_handle();
            cx.defer(move |cx| {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let Some(shell) = shell.upgrade() else { return };
                    shell.update(cx, |shell, cx| match request {
                        ShellRequest::NewChat => shell.add_tab(window, cx),
                        ShellRequest::NewWorktreeChat { repo } => {
                            shell.add_worktree_tab(repo, None, window, cx)
                        }
                        ShellRequest::Start(start) => shell.start_chat(*start, window, cx),
                        ShellRequest::StartCard { repo, id, worktree } => {
                            let cards = shell.boot.store.slate(&repo);
                            if let Some(card) = cards.iter().find(|card| card.id == id) {
                                shell.start_card(repo, card, worktree, None, window, cx);
                            }
                        }
                        ShellRequest::NewChatIn { project } => {
                            shell.add_tab(window, cx);
                            let view = shell.tabs[shell.active].view.clone();
                            view.update(cx, |view, cx| view.new_chat_in(project, window, cx));
                        }
                        ShellRequest::AnswerAsk {
                            session,
                            ask,
                            answer,
                        } => {
                            // The owning chat applies the answer to its own
                            // card: the record is the one a click there makes.
                            if let Some(owner) = shell.view_of(session, cx) {
                                let applied = owner.update(cx, |owner, cx| {
                                    owner.answer_from_column(ask, answer, cx)
                                });
                                if !applied {
                                    shell.tell_active(
                                        "That question was already answered.".into(),
                                        cx,
                                    );
                                }
                            }
                            cx.notify();
                        }
                        ShellRequest::ShowSession { session } => {
                            if let Some(index) = shell
                                .tabs
                                .iter()
                                .position(|tab| tab.view.read(cx).session_id() == Some(session))
                            {
                                shell.activate(index, cx);
                            }
                        }
                    });
                });
            });
        });
        view.update(cx, |view, _| view.set_shell_ask(ask));
    }

    /// Says something in the view on screen: the shell has no surface
    /// of its own. Deferred, because the active view may be leased by
    /// the click that led here.
    fn tell_active(&self, text: String, cx: &mut Context<Self>) {
        let view = self.tabs[self.active].view.clone();
        cx.defer(move |cx| view.update(cx, |chat, cx| chat.warn(&text, cx)));
    }

    fn start_remote_housekeeping(&mut self, cx: &mut Context<Self>) {
        if self.remote_housekeeping_started {
            return;
        }
        self.remote_housekeeping_started = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        this.sync_remote_views(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn sync_remote_views(&mut self, cx: &mut Context<Self>) {
        let running = crate::remote::global_controller(cx)
            .is_some_and(|c| c.update(cx, |c, _| c.is_running()));
        if !running {
            return;
        }
        let live: std::collections::HashSet<gpui_kit::EntityId> =
            self.tabs.iter().map(|tab| tab.view.entity_id()).collect();
        self.remote_chat_ids.retain(|id, _| live.contains(id));
        let next_id = &mut self.remote_next_id;
        let pairs: Vec<(String, Entity<ChatView>)> = self
            .tabs
            .iter()
            .map(|tab| {
                let eid = tab.view.entity_id();
                let chat_id = self
                    .remote_chat_ids
                    .entry(eid)
                    .or_insert_with(|| {
                        let id = *next_id;
                        *next_id += 1;
                        format!("tab-{id}")
                    })
                    .clone();
                (chat_id, tab.view.clone())
            })
            .collect();
        if let Some(controller) = crate::remote::global_controller(cx) {
            controller.update(cx, |c, cx| {
                c.sync_views(pairs, cx);
            });
        }
    }

    fn reload_and_apply(&mut self, cx: &mut Context<Self>) {
        let servers_changed = match self.boot.reload() {
            Ok(changed) => changed,
            Err(error) => {
                // The written config doesn't parse, leave the live state
                // alone and say so.
                self.tell_active(format!("The saved config does not load: {error}"), cx);
                return;
            }
        };
        self.apply_settings_to_chats(cx);
        {
            let cfg = self.boot.live_config();
            let config_path = self.boot.config_path.clone();
            if let Some(controller) = crate::remote::global_controller(cx) {
                controller.update(cx, |c, cx| {
                    c.config_path = config_path;
                    c.reconcile_config(
                        cfg.remote.enabled,
                        cfg.remote.port,
                        cfg.remote.device_name.as_deref(),
                        cx,
                    );
                });
            }
        }
        self.start_remote_housekeeping(cx);
        self.sync_remote_views(cx);
        if servers_changed {
            // MCP servers can take tens of seconds to start: they
            // connect off the UI thread, and every chat takes their
            // tools when they are up.
            self.tell_active("Connecting the MCP servers...".to_string(), cx);
            let boot = self.boot.clone();
            cx.spawn(async move |this, cx| {
                let warnings = cx
                    .background_executor()
                    .spawn(async move { boot.reconnect_mcp() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.apply_settings_to_chats(cx);
                    let said = if warnings.is_empty() {
                        "MCP servers connected.".to_string()
                    } else {
                        format!("MCP servers: {}", warnings.join("; "))
                    };
                    this.tell_active(said, cx);
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Every open chat takes the config as it is now: the model,
    /// its folder's tools rebuilt with its own records, and the settings
    /// it reads. A running turn picks them up at its next round.
    fn apply_settings_to_chats(&mut self, cx: &mut Context<Self>) {
        let update = self.boot.snapshot();
        for tab in &self.tabs {
            let (root, scopes) = {
                let view = tab.view.read(cx);
                (view.workspace_root().to_path_buf(), view.scopes())
            };
            let switched = self.boot.workspace_for_root(&root, &scopes);
            let settings = crate::chat::ChatSettings {
                memory_enabled: self.boot.memory_enabled(),
                max_tool_rounds: self.boot.max_tool_rounds(),
                grace_rounds: self.boot.grace_rounds(),
                max_turn_tokens: self.boot.max_turn_tokens(),
                tool_guidance: self.boot.tool_guidance(),
                workspace_state: self.boot.workspace_state(),
                compact_at: self.boot.live_config().resolve_compact_at(),
                repo_map_budget: self.boot.repo_map_budget(),
                settle_command: self.boot.settle_command(),
                default_mode: self.boot.default_mode(),
                config_path: self.boot.config_path.clone(),
            };
            let update = update.clone();
            tab.view.update(cx, |chat, cx| {
                chat.apply_provider(update, cx);
                match switched {
                    Ok(switched) => chat.apply_settings(switched, settings, cx),
                    Err(error) => chat.warn(&format!("Settings not applied here: {error}"), cx),
                }
            });
        }
    }

    /// The folder the first tab opens in: None keeps the boot's own
    /// root. A launcher launch roots the process at $HOME (the
    /// .desktop file runs bare `gertie`), and nobody starts work by
    /// opening a terminal in ~ — so home as the launch root means "no
    /// folder was chosen": resume the newest unsettled conversation
    /// anywhere, in its own folder. Any other root is a named folder
    /// (`cd kuma && gertie`): keep the old rule, that folder's newest
    /// chat.
    fn decide_first_root(&self) -> Option<std::path::PathBuf> {
        let home = std::env::var("HOME").ok().map(std::path::PathBuf::from)?;
        if !same_workspace(self.boot.workspace_root.to_string_lossy().as_ref(), &home) {
            return None;
        }
        self.boot
            .store
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .find(|summary| !summary.settled)
            .and_then(|summary| summary.workspace_root)
            .map(std::path::PathBuf::from)
    }

    /// The plain first view at the boot's own root.
    fn make_boot_view(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<ChatView> {
        let boot = &self.boot;
        self.make_view(
            boot_scopes(boot),
            boot.tools.clone(),
            boot.system_prompt.clone(),
            boot.instructions.clone(),
            boot.memory_index.clone(),
            boot.memory_enabled(),
            boot.memory.clone(),
            boot.memory_extract_provider(),
            boot.workspace_root.clone(),
            boot.verify_command(),
            boot.design(),
            None,
            true,
            window,
            cx,
        )
    }

    /// A view at the root a workspace was built for.
    fn view_from(
        &self,
        scopes: crate::bootstrap::ChatScopes,
        switched: &crate::bootstrap::Switched,
        naming: Option<crate::worktree::BranchNaming>,
        first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ChatView> {
        self.make_view(
            scopes,
            switched.tools.clone(),
            switched.system_prompt.clone(),
            switched.instructions.clone(),
            switched.memory_index.clone(),
            self.boot.memory_enabled(),
            switched.memory.clone(),
            switched.memory_extract_provider.clone(),
            switched.workspace_root.clone(),
            switched.verify.clone(),
            switched.design.clone(),
            naming,
            first,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn make_view(
        &self,
        // The chat's own records, the ones its tools were built with.
        scopes: crate::bootstrap::ChatScopes,
        tools: gertie_core::ToolRegistry,
        system_prompt: Option<String>,
        instructions: Option<String>,
        memory_index: Option<String>,
        memory_enabled: bool,
        memory: Option<Arc<gertie_core::MemoryStore>>,
        memory_extract_provider: Option<Arc<dyn gertie_core::Provider>>,
        // The view's root and its check: the boot's for a view in the
        // shared workspace, the checkout's for a worktree tab.
        workspace_root: std::path::PathBuf,
        verify: Option<String>,
        design: crate::bootstrap::RootDesign,
        naming: Option<crate::worktree::BranchNaming>,
        first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ChatView> {
        let panel = cx.new(|_| {
            let mut panel = self.boot.settings_panel();
            panel.set_skill_record(self.boot.skill_changes.clone().map(|changes| {
                crate::settings_edit::SkillRecord {
                    changes,
                    user_skills: self.boot.skills_user_dir(),
                }
            }));
            panel
        });
        let guard = live_elsewhere(cx);
        let switch = switch_to_root(&self.boot);
        let router = Self::session_router(cx);
        let view = cx.new(|cx| {
            ChatView::new(
                ChatViewConfig {
                    store: self.boot.store.clone(),
                    provider: self.boot.provider(),
                    snapshots: self.boot.snapshots.clone(),
                    tools,
                    endpoint_label: self.boot.model_label(),
                    system_prompt,
                    instructions,
                    config_dir: self
                        .boot
                        .config_path
                        .as_ref()
                        .and_then(|p| p.parent().map(|d| d.to_path_buf())),
                    memory_index,
                    memory_enabled,
                    memory_store: memory,
                    memory_extract_provider,
                    max_tool_rounds: self.boot.max_tool_rounds(),
                    grace_rounds: self.boot.grace_rounds(),
                    max_turn_tokens: self.boot.max_turn_tokens(),
                    templates: self.boot.templates.clone(),
                    workspace_root,
                    settle_command: self.boot.settle_command(),
                    verify,
                    design,
                    tool_guidance: self.boot.tool_guidance(),
                    workspace_state: self.boot.workspace_state(),
                    compact_at: self.boot.live_config().resolve_compact_at(),
                    repo_map_budget: self.boot.repo_map_budget(),
                    broker: self.boot.broker.clone(),
                    session_scope: scopes.session,
                    mode_scope: scopes.mode,
                    sandbox_bash: self.boot.sandbox_on(),
                    default_mode: self.boot.default_mode(),
                    settings_panel: panel,
                    resume: first,
                    branch_naming: naming,
                    live_elsewhere: guard,
                    switch,
                    session_router: Some(router),
                },
                window,
                cx,
            )
        });
        let retry = self.boot.live_config().retry_endpoint();
        let skill_changes = self.boot.skill_changes.clone();
        view.update(cx, |view, _| {
            view.set_retry_endpoint(retry);
            view.set_skill_changes(skill_changes);
        });
        // Wiring needs &mut self, the caller does it (push_view).
        view
    }

    /// The sidebar's routing hook for a view: weak self, strong at
    /// click time.
    fn session_router(cx: &mut Context<Self>) -> crate::chat::SessionRouter {
        let shell = cx.entity().downgrade();
        Arc::new(move |session_id, session_root, origin, window, cx| {
            let Some(shell) = shell.upgrade() else {
                return crate::chat::SessionRouting::Elsewhere;
            };
            shell.update(cx, |shell, cx| {
                shell.route_session(session_id, session_root, origin, window, cx)
            })
        })
    }

    /// Adds a made view to the shell, shows it and wires it.
    fn push_view(&mut self, view: Entity<ChatView>, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_view(view, window, cx);
        self.active = self.tabs.len() - 1;
    }

    /// Adds a made view behind the one on screen.
    fn keep_view(&mut self, view: Entity<ChatView>, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs.push(TabState {
            view,
            prev_streaming: false,
            seen: None,
            card: None,
            done_unseen: false,
        });
        self.wire_view(self.tabs.len() - 1, window, cx);
        cx.notify();
    }

    /// A new view: a parallel chat in the shared workspace (New chat
    /// while a turn runs).
    fn add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Its own records and its own tools over them: the boot's
        // registry belongs to the first chat.
        let scopes = crate::bootstrap::ChatScopes::new();
        let root = self.boot.workspace_root.clone();
        let switched = match self.boot.workspace_for_root(&root, &scopes) {
            Ok(switched) => switched,
            Err(error) => {
                self.tell_active(format!("No new chat: {error}"), cx);
                return;
            }
        };
        let view = self.view_from(scopes, &switched, None, false, window, cx);
        for warning in &switched.warnings {
            view.update(cx, |view, cx| view.warn(warning, cx));
        }
        self.push_view(view, window, cx);
    }

    /// A worktree chat: parallel chat in its own checkout of the repo,
    /// the DESIGN promise, "parallel sessions run against separate
    /// worktrees". The worktree persists on disk after the run. With a
    /// `start` it says its first message by itself, and gets a checkout
    /// no chat has worked in.
    fn add_worktree_tab(
        &mut self,
        repo_root: std::path::PathBuf,
        start: Option<StartChat>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `git worktree add` is a subprocess against the object store,
        // hundreds of ms on a big repo, so it runs on the background
        // pool and the tab opens when the checkout exists. The tab-N
        // name is reserved up front: a failed create leaves a gap in
        // the numbering, which is cosmetic.
        let name = start.is_none().then(|| {
            self.next_worktree += 1;
            format!("tab-{}", self.next_worktree - 1)
        });
        let config = self.boot.live_config();
        let prefix = crate::config::Config::overlay_branch_prefix(
            crate::config::Config::load_project_overlay(&repo_root)
                .0
                .as_ref(),
        );
        let this = cx.entity();
        window
            .spawn(cx, async move |cx| {
                let created = cx
                    .background_executor()
                    .spawn(async move {
                        let (root, fresh) = match name {
                            Some(name) => crate::worktree::open(&repo_root, &name)?,
                            None => (crate::worktree::open_unused(&repo_root)?, true),
                        };
                        // Once: a worktree from an earlier run has what
                        // it was given then.
                        let given = if fresh {
                            config.new_worktree(&repo_root)
                        } else {
                            Default::default()
                        };
                        let refused = crate::worktree::furnish(&repo_root, &root, &given);
                        Ok::<_, String>((root, given.setup, refused))
                    })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    // The same per-root build a workspace switch uses:
                    // one place decides what a root's registry holds.
                    let scopes = crate::bootstrap::ChatScopes::new();
                    let switched = created.and_then(|(root, setup, refused)| {
                        this.boot
                            .workspace_for_root(&root, &scopes)
                            .map(|switched| (root, setup, refused, switched))
                    });
                    let (root, setup, refused, mut switched) = match switched {
                        Ok(made) => made,
                        Err(error) => return this.not_started(start.as_ref(), error, cx),
                    };
                    let naming = crate::worktree::BranchNaming { root, prefix };
                    let view = this.view_from(scopes, &switched, Some(naming), false, window, cx);
                    if !refused.is_empty() {
                        let left = refused.join("; ");
                        switched
                            .warnings
                            .push(format!("Not brought into the worktree: {left}."));
                    }
                    match start {
                        Some(start) => {
                            this.begin(view, start, switched.warnings, setup, window, cx)
                        }
                        None => {
                            view.update(cx, |view, cx| {
                                for warning in &switched.warnings {
                                    view.warn(warning, cx);
                                }
                                if let Some(command) = setup {
                                    view.set_up_worktree(command, cx);
                                }
                            });
                            this.push_view(view, window, cx);
                        }
                    }
                });
            })
            .detach();
    }

    /// Opens a chat that says its first message by itself (#70, #71).
    fn start_chat(&mut self, start: StartChat, window: &mut Window, cx: &mut Context<Self>) {
        if start.worktree {
            return self.add_worktree_tab(start.repo.clone(), Some(start), window, cx);
        }
        let scopes = crate::bootstrap::ChatScopes::new();
        match self.boot.workspace_for_root(&start.repo, &scopes) {
            Ok(switched) => {
                let view = self.view_from(scopes, &switched, None, false, window, cx);
                self.begin(view, start, switched.warnings, None, window, cx);
            }
            Err(error) => self.not_started(Some(&start), error, cx),
        }
    }

    fn begin(
        &mut self,
        view: Entity<ChatView>,
        start: StartChat,
        warnings: Vec<String>,
        setup: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Deferred: it may have been asked for by a view's own click,
        // and the new one tells the shell of its turn at once.
        if start.show {
            self.push_view(view.clone(), window, cx);
        } else {
            self.keep_view(view.clone(), window, cx);
        }
        let begun = view.update(cx, |view, cx| {
            let begun = view.begin(&start, setup, cx);
            for warning in &warnings {
                view.warn(warning, cx);
            }
            begun
        });
        match (begun, start.card) {
            (Ok(session), Some(card)) => {
                self.starting.remove(&card);
                let _ = self.boot.store.card_started(card, session);
            }
            (Ok(_), None) => {}
            (Err(error), _) => self.not_started(Some(&start), error, cx),
        }
        cx.notify();
    }

    /// A chat that could not start is said on the chat on screen.
    fn not_started(&mut self, start: Option<&StartChat>, error: String, cx: &mut Context<Self>) {
        let said = match start {
            Some(start) => format!("\u{201c}{}\u{201d} didn't start: {error}", start.title),
            None => format!("No worktree chat: {error}"),
        };
        if let Some(card) = start.and_then(|start| start.card) {
            self.starting.remove(&card);
        }
        // The message comes back to the chat it was typed in, or it
        // would be gone.
        if let Some(start) = start.filter(|start| start.show) {
            let view = self.tabs[self.active].view.clone();
            let text = start.message.text.clone();
            cx.defer(move |cx| {
                view.update(cx, |chat, cx| {
                    if chat.shows_home() {
                        chat.hand_back(&text, cx)
                    }
                })
            });
        }
        self.tell_active(said, cx);
        cx.notify();
    }

    /// Starts a card of the Slate, behind the chat on screen.
    fn start_card(
        &mut self,
        repo: String,
        card: &Card,
        worktree: bool,
        mode: Option<PermissionMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if card.session.is_some() || !self.starting.insert(card.id) {
            return;
        }
        let _ = self.boot.store.card_taken(card.id);
        let mut message = card.message();
        message.push_str(&self.what_it_follows(&repo, card, worktree));
        let start = StartChat {
            repo: repo.into(),
            title: match card.issue {
                Some(issue) => format!("#{issue} {}", card.title),
                None => card.title.clone(),
            },
            message: message.into(),
            worktree,
            mode,
            project: None,
            card: Some(card.id),
            show: false,
        };
        self.start_chat(start, window, cx);
        cx.notify();
    }

    /// Where the work a card waited for is, when its own chat won't have
    /// it: a new worktree has only what is committed in the main folder.
    fn what_it_follows(&self, repo: &str, card: &Card, worktree: bool) -> String {
        let store = &self.boot.store;
        let mut said = String::new();
        for before in store.slate(repo) {
            if !card.after.contains(&before.id) || !before.done() {
                continue;
            }
            let Some(root) = before.session.and_then(|it| store.session_workspace(it)) else {
                continue;
            };
            let branch = crate::worktree::branch(std::path::Path::new(&root));
            let place = match &branch {
                Some(branch) => format!("in {root}, on the branch {branch}"),
                None if worktree => format!("in {root}"),
                None => continue,
            };
            said.push_str(&format!(
                "\n\nThis comes after {}, whose work is {place}. Check whether this folder has \
                 it before you build on it.",
                before.name()
            ));
        }
        said
    }

    /// What new chats may do here, short of full access: a chat nobody
    /// is looking at starts no higher.
    fn careful_mode(&self) -> PermissionMode {
        match self.boot.default_mode() {
            PermissionMode::FullAccess => PermissionMode::Auto,
            mode => mode,
        }
    }

    /// The Slate changed somewhere: start what Gertie was allowed to.
    fn follow_slate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let version = self.boot.store.slate_version();
        if version == self.slate_version {
            return;
        }
        self.slate_version = version;
        let mode = self.careful_mode();
        for (repo, card) in self.boot.store.wanted_cards() {
            let worktree = card.wanted == Some(Start::Worktree);
            self.start_card(repo, &card, worktree, Some(mode), window, cx);
        }
        cx.notify();
    }

    /// A chat's turn ended: its card says how, and what waited for it
    /// may start.
    fn turn_ended(&mut self, view: &Entity<ChatView>, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.boot.store.clone();
        let chat = view.read(cx);
        let Some(session) = chat.session_id() else {
            return;
        };
        let _ = store.set_session_ended(session, chat.ended_words());
        let Some((repo, card)) = store.card_of(session) else {
            return;
        };
        let (outcome, words) = chat.turn_outcome();
        let words = Some(words.as_str()).filter(|words| !words.is_empty());
        let Ok(ready) = store.card_ended(&repo, card, outcome, words) else {
            return;
        };
        debug_assert!(outcome == Outcome::Done || ready.is_empty());
        for card in ready {
            if card.auto {
                self.start_card(repo.clone(), &card, true, Some(card.auto_mode), window, cx);
            } else if !self.focused
                && let Some(notice) =
                    crate::notices::ready(session, &card.title, crate::notices::choice())
            {
                self.desk.tell(notice);
            }
        }
    }
}

impl WorkspaceView {
    /// Tests: the active tab's chat handle, the tab count, and the
    /// active tab's root. The routing assertions read these.
    /// A second chat in the shared workspace, as New chat opens one.
    pub fn add_tab_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_tab(window, cx);
    }

    /// Every open chat, in tab order.
    pub fn views_for_test(&self) -> Vec<Entity<ChatView>> {
        self.tabs.iter().map(|tab| tab.view.clone()).collect()
    }

    /// A settings save landing, as the panel's Save does after writing
    /// the config.
    pub fn apply_saved_settings_for_test(&mut self, cx: &mut Context<Self>) {
        self.reload_and_apply(cx);
    }

    pub fn tab_probe(&self, cx: &gpui_kit::App) -> (usize, Entity<ChatView>, std::path::PathBuf) {
        (
            self.tabs.len(),
            self.tabs[self.active].view.clone(),
            self.tabs[self.active]
                .view
                .read(cx)
                .workspace_root()
                .to_path_buf(),
        )
    }

    /// Routes a sidebar click to the view where the session belongs:
    /// 0. a view already has it open → show that view (two views on
    ///    one session would diverge their histories);
    /// 1. the clicked view is idle at the session's root → it loads
    ///    the session;
    /// 2. an idle off-screen view sits at the session's root → show
    ///    it and load there;
    /// 3. the clicked view is idle → it adopts the session's root and
    ///    loads it;
    /// 4. the clicked view is running a turn → a new view opens at the
    ///    session's root. A running turn is never dragged anywhere.
    ///
    /// The clicked view is leased by its own click, so this method
    /// never reads or updates it: its state arrives in `origin`, and
    /// its share of the work (rules 1 and 3, the refusals) leaves as
    /// the returned instruction. Whatever the shell does itself
    /// touches only off-screen views.
    pub fn route_session(
        &mut self,
        session_id: gertie_core::SessionId,
        session_root: Option<String>,
        origin: crate::chat::ClickOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::chat::SessionRouting {
        // The clicked view is leased by its own click: this method may
        // not read or update it (a re-entrant access is the gpui
        // crash). Its state arrives in `origin`, and its share of the
        // work leaves as the return value.
        let active_root = origin.root;
        let session_root = session_root
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| active_root.clone());
        let same_root =
            |a: &std::path::Path, b: &std::path::Path| match (a.canonicalize(), b.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
        // Never read the view that asked: it may be off-screen (not
        // `self.active`) yet still leased by its own click.
        let caller_view = origin.view_id;
        let is_caller = |index: usize| {
            caller_view.map_or(index == self.active, |id| {
                self.tabs[index].view.entity_id() == id
            })
        };
        // Rule 0: already open. In the clicked view, a reload (it
        // also brings a settled session back); elsewhere, show it.
        if origin.session == Some(session_id) {
            return crate::chat::SessionRouting::Here;
        }
        if let Some(index) = (0..self.tabs.len())
            .filter(|index| !is_caller(*index))
            .find(|index| self.tabs[*index].view.read(cx).session_id() == Some(session_id))
        {
            self.activate(index, cx);
            return crate::chat::SessionRouting::Elsewhere;
        }
        // Rule 1: the clicked view is idle at the session's root (or
        // the session predates the root column: its home is wherever
        // it's opened).
        let session_matches_active =
            session_root == active_root || same_root(&session_root, &active_root);
        if session_matches_active && !origin.streaming {
            return crate::chat::SessionRouting::Here;
        }
        // Rule 2: an off-screen view at the session's root with nothing
        // to say (idle, nothing unseen) takes it.
        let holder = (0..self.tabs.len())
            .filter(|index| *index != self.active && !is_caller(*index))
            .find(|index| {
                let tab = &self.tabs[*index];
                let view = tab.view.read(cx);
                let view_root = view.workspace_root().to_path_buf();
                !view.is_streaming()
                    && !tab.done_unseen
                    && !view.open_session_limited()
                    && (view_root == session_root || same_root(&view_root, &session_root))
            });
        if let Some(index) = holder {
            let view = self.tabs[index].view.clone();
            self.activate(index, cx);
            view.update(cx, |view, cx| {
                view.switch_to_session(session_id, window, cx)
            });
            return crate::chat::SessionRouting::Elsewhere;
        }
        // Rule 3: the clicked view is idle: it adopts the root. The
        // adoption is the clicked view's work: the Switched rides back
        // to it.
        if !origin.streaming {
            return match self.boot.workspace_for_root(&session_root, &origin.scopes) {
                Ok(switched) => crate::chat::SessionRouting::Adopt(Box::new(switched)),
                Err(error) => crate::chat::SessionRouting::Refused(format!(
                    "This conversation started in a folder that refuses the switch ({error})."
                )),
            };
        }
        // Rule 4: open a new view at the session's root and load there.
        let scopes = crate::bootstrap::ChatScopes::new();
        let switched = match self.boot.workspace_for_root(&session_root, &scopes) {
            Ok(switched) => switched,
            Err(error) => {
                // The refusal rides back to the clicked view, which
                // shows it; the shell builds nothing.
                return crate::chat::SessionRouting::Refused(format!(
                    "This conversation's folder refuses the switch ({error})."
                ));
            }
        };
        let view = self.view_from(scopes, &switched, None, false, window, cx);
        view.update(cx, |view, cx| {
            view.adopt_switch(switched, cx);
            view.switch_to_session(session_id, window, cx);
        });
        self.push_view(view, window, cx);
        crate::chat::SessionRouting::Elsewhere
    }

    /// The open view holding a conversation, if any.
    fn view_of(
        &self,
        session: gertie_core::SessionId,
        cx: &gpui_kit::App,
    ) -> Option<Entity<ChatView>> {
        self.tabs
            .iter()
            .map(|tab| tab.view.clone())
            .find(|view| view.read(cx).session_id() == Some(session))
    }

    /// Shows the view at `index`: its unseen finish is now seen.
    fn activate(&mut self, index: usize, cx: &mut Context<Self>) {
        self.active = index;
        self.tabs[index].done_unseen = false;
        cx.notify();
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        self.sync_remote_views(cx);
        // Each view's attention, by the pure state machine; the shown
        // view has nothing unseen.
        let mut attention = Vec::with_capacity(self.tabs.len());
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let view = tab.view.read(cx);
            let (mark, prev_streaming, done_unseen) = tab_attention(
                view.is_streaming(),
                tab.prev_streaming,
                view.open_session_limited(),
                tab.done_unseen && index != self.active,
            );
            tab.prev_streaming = prev_streaming;
            tab.done_unseen = done_unseen && index != self.active;
            let mark = match mark {
                Attention::Unseen if index == self.active => Attention::None,
                mark => mark,
            };
            attention.push(mark);
        }
        // Drop the off-screen views with nothing to say and nothing
        // unsaved (holds_unsaved): their
        // conversations are in the store, a sidebar click reopens them.
        let unsaved: Vec<bool> = self
            .tabs
            .iter()
            .map(|tab| tab.view.read(cx).holds_unsaved(cx))
            .collect();
        let mut index = 0;
        let mut kept_attention = Vec::with_capacity(attention.len());
        let active = self.active;
        let mut new_active = 0;
        self.tabs.retain(|_| {
            let keep = index == active || attention[index] != Attention::None || unsaved[index];
            if keep {
                if index == active {
                    new_active = kept_attention.len();
                }
                kept_attention.push(attention[index]);
            }
            index += 1;
            keep
        });
        self.active = new_active;
        // The sidebar's markers, keyed by conversation.
        let marks: std::collections::HashMap<_, _> = self
            .tabs
            .iter()
            .zip(&kept_attention)
            .filter_map(|(tab, attention)| {
                Some((tab.view.read(cx).session_id()?, attention.mark()?))
            })
            .collect();
        let view = self.tabs[self.active].view.clone();
        // Pending asks in the other open chats (issue #33): all of
        // them for the rail popover, where a question is answered in
        // place; those of the shown chat's project for its rail mark.
        // The shown view's list answers which project each chat is in.
        let (asks, open_asks) = {
            let shown = view.read(cx);
            let others: Vec<(Option<i64>, Vec<crate::chat::status::ProjectAsk>)> = self
                .tabs
                .iter()
                .filter(|tab| tab.view != view)
                .filter_map(|tab| {
                    let other = tab.view.read(cx);
                    let id = other.session_id()?;
                    Some((shown.project_of(id), other.pending_asks()))
                })
                .collect();
            let open: Vec<_> = others.iter().flat_map(|(_, asks)| asks.clone()).collect();
            (
                crate::chat::status::project_asks_for(shown.project_id(), others),
                open,
            )
        };
        // The chats behind the cards, and on the home view.
        let watched = view.read(cx).watches_chats();
        let chats = if watched {
            let chat_of = |tab: &TabState| {
                let chat = tab.view.read(cx);
                Some((chat.session_id()?, chat.as_card()))
            };
            self.tabs.iter().filter_map(chat_of).collect()
        } else {
            Default::default()
        };
        let starting = self.starting.clone();
        let switched = self.shown != Some(view.entity_id());
        self.shown = Some(view.entity_id());
        view.update(cx, |chat, cx| {
            chat.set_project_asks(asks);
            chat.set_open_asks(open_asks);
            chat.set_session_marks(marks);
            if watched {
                chat.set_card_chats(chats, starting);
            }
            if switched {
                chat.refresh_sessions(cx);
            }
        });

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_launcher_launch_resumes_the_newest_unsettled_conversation_anywhere() {
        // A real store, an in-memory one: the decision reads sessions
        // only, nothing is written.
        let store = Arc::new(gertie_core::SessionStore::open(Path::new(":memory:")).unwrap());
        // Two unsettled conversations in two folders; the older is
        // this folder's own chat, the newer lives elsewhere. A
        // launcher launch (root = $HOME, an accident of the spawn)
        // must resume the newer one and open its folder.
        let older = store.create_session("this folder's chat").unwrap();
        store
            .append_message(older, None, gertie_core::Role::User, "hello")
            .unwrap();
        store.set_session_workspace(older, Path::new("/tmp/launch-resume-here"));
        let newer = store.create_session("the last conversation").unwrap();
        store
            .append_message(newer, None, gertie_core::Role::User, "hi")
            .unwrap();
        let elsewhere = Path::new("/tmp/launch-resume-there");
        std::fs::create_dir_all(elsewhere).unwrap();
        store.set_session_workspace(newer, elsewhere);

        // The shell struct as the decision sees it: a boot whose
        // store is ours and whose root is home (the launcher's
        // accident).
        let template = Bootstrap::load_at(None, true, PathBuf::from("."), None);
        let shell = WorkspaceView {
            boot: Arc::new(Bootstrap {
                store: store.clone(),
                workspace_root: PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())),
                ..template
            }),
            tabs: Vec::new(),
            remote_chat_ids: std::collections::HashMap::new(),
            remote_next_id: 1,
            remote_housekeeping_started: false,
            active: 0,
            next_worktree: 0,
            shown: None,
            armed_close: None,
            notices: Default::default(),
            desk: Box::new(crate::notices::Quiet),
            focused: true,
            slate_version: 0,
            starting: Default::default(),
        };
        let root = shell
            .decide_first_root()
            .expect("a home launch with an unsettled chat decides a root");
        assert!(
            same_workspace(root.to_string_lossy().as_ref(), elsewhere),
            "the newest unsettled conversation's folder wins, got {root:?}"
        );
    }

    #[test]
    fn the_attention_marks_follow_the_work() {
        // Running: the dot, and the rising edge is remembered.
        let (marked, prev, done) = tab_attention(true, false, false, false);
        assert_eq!(marked, Attention::Running);
        assert!(prev);
        assert!(!done);

        // The falling edge turns the remembered streaming into a
        // finished-unseen mark.
        let (marked, prev, done) = tab_attention(false, true, false, false);
        assert_eq!(marked, Attention::Unseen);
        assert!(!prev);
        assert!(done);

        // The mark survives further quiet renders (a repaint without
        // a focus must not lose the signal).
        let (marked, _, done) = tab_attention(false, false, false, true);
        assert_eq!(marked, Attention::Unseen);
        assert!(done);

        // Limited outranks the unseen dot: the tab waits for the human.
        let (marked, prev, done) = tab_attention(false, true, true, false);
        assert_eq!(marked, Attention::Limited);
        assert!(!prev);
        assert!(done, "limited clears unseen only on focus");

        // Activating clears the mark: done=false renders plain.
        let (marked, _, done) = tab_attention(false, false, false, false);
        assert_eq!(marked, Attention::None);
        assert!(!done);
    }

    #[test]
    fn a_running_turn_holds_the_first_close_the_second_inside_the_window_goes() {
        let now = std::time::Instant::now();
        // Nothing running: a close is a close, armed or not.
        assert!(close_confirmed(false, None, now));
        assert!(close_confirmed(false, Some(now), now));
        // Turn running: the first close holds, the second inside the
        // confirm window means it, and a late one holds again, the
        // arm expires with the notice it came from.
        assert!(!close_confirmed(true, None, now));
        assert!(close_confirmed(true, Some(now), now + CLOSE_CONFIRM_WINDOW));
        assert!(!close_confirmed(
            true,
            Some(now),
            now + CLOSE_CONFIRM_WINDOW + std::time::Duration::from_millis(1)
        ));
    }
}
