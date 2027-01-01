//! Remote access web page (#65): a loopback-only axum server on its own
//! tokio runtime, started only when the user enables Remote access in
//! Settings. Noscat's named services carry it to paired devices.
//!
//! Security invariants:
//! - Binds `127.0.0.1` only; off by default.
//! - `Host` allowlist on every request (DNS-rebinding defense).
//! - `Origin` match + `Sec-Fetch-Site` rejection + zero CORS headers.
//! - One-time 128-bit pairing codes (5 min, max 10 fails / IP per 60s).
//! - Session tokens are 256-bit random; only SHA-256 hashes touch SQLite.
//! - Mutating commands never run on tokio threads: they cross to GPUI's
//!   main thread over a channel and await a oneshot reply.

use crate::chat::remote::{
    RemoteAnswer, RemoteChatDetail, RemoteChatSummary, RemoteCommand, RemoteCommandError,
};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use gertie_core::{SessionId, SessionStore};
use gpui_kit::AppContext as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

pub const DEFAULT_PORT: u16 = 7171;
pub const PAIR_CODE_TTL: Duration = Duration::from_secs(300);
/// Five wrong guesses per IP inside a minute trigger a backoff...
pub const PAIR_MAX_FAILURES: u32 = 5;
pub const PAIR_BACKOFF: Duration = Duration::from_secs(60);
/// ...and five wrong guesses burn a 6-digit code for everyone, so a
/// distributed guesser cannot grind through 10^6 codes.
pub const PAIR_CODE_MAX_ATTEMPTS: u32 = 5;
pub const NOSCAT_DEFAULT_PROXY_PORT: u16 = 7080;
const PAIR_FAIL_WINDOW: Duration = Duration::from_secs(60);
const RING_CAPACITY: usize = 500;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the list of stored chats is looked at again unasked.
const SIDEBAR_EVERY: Duration = Duration::from_secs(5);
/// How long open connections get to finish once the server is told to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const COOKIE_NAME: &str = "gertie_session";

pub const CSP_HEADER: &str = "default-src 'none'; style-src 'unsafe-inline'; font-src 'self'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'";

const REMOTE_HTML: &str = include_str!("remote.html");
const PAIR_HTML: &str = include_str!("pair.html");

#[cfg(test)]
mod tests;

// ── Snapshot hub (reads are served from here, never from ChatView on tokio) ──

#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkspace {
    pub chats: Vec<RemoteChatSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversations: Option<crate::chat::remote_feed::RemoteSidebar>,
}

/// Initial or lag-recovery SSE frame: summaries only, never transcripts.
/// Clients fetch `/api/chats/{id}` over the bridge for the open chat.
#[derive(Clone, Debug, Serialize)]
struct FullSnapshot {
    workspace: RemoteWorkspace,
}

/// One SSE frame with pre-serialized JSON (`Arc<str>`) so cloning into the
/// ring and broadcasting to subscribers never copies a `Value` DOM or a
/// transcript.
#[derive(Clone, Debug)]
pub struct RemoteEvent {
    pub id: u64,
    pub event: String,
    pub data: std::sync::Arc<str>,
}

#[derive(Default)]
struct HubData {
    summaries: HashMap<String, RemoteChatSummary>,
    chat_order: Vec<String>,
    ring: VecDeque<RemoteEvent>,
    next_seq: u64,
    sidebar: Option<crate::chat::remote_feed::RemoteSidebar>,
}

pub struct RemoteSnapshotHub {
    inner: RwLock<HubData>,
    events: broadcast::Sender<RemoteEvent>,
}

impl Default for RemoteSnapshotHub {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSnapshotHub {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            inner: RwLock::new(HubData {
                next_seq: 1,
                ..Default::default()
            }),
            events,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RemoteEvent> {
        self.events.subscribe()
    }

    pub fn workspace(&self) -> RemoteWorkspace {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        RemoteWorkspace {
            chats: inner
                .chat_order
                .iter()
                .filter_map(|id| inner.summaries.get(id).cloned())
                .collect(),
            conversations: inner.sidebar.clone(),
        }
    }

    /// Publishes the merged sidebar whenever it changes, emitting one
    /// `sidebar` SSE frame so open phones update without polling.
    pub fn set_sidebar(&self, next: crate::chat::remote_feed::RemoteSidebar) {
        let event = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            if inner.sidebar.as_ref() == Some(&next) {
                return;
            }
            inner.sidebar = Some(next.clone());
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let payload = serde_json::to_string(&next).unwrap_or_else(|_| "{}".into());
            let ev = RemoteEvent {
                id: seq,
                event: "sidebar".into(),
                data: std::sync::Arc::from(payload),
            };
            inner.ring.push_back(ev.clone());
            while inner.ring.len() > RING_CAPACITY {
                inner.ring.pop_front();
            }
            ev
        };
        let _ = self.events.send(event);
    }

    pub fn has_chat(&self, chat_id: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .summaries
            .contains_key(chat_id)
    }

    pub fn summary(&self, chat_id: &str) -> Option<RemoteChatSummary> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .summaries
            .get(chat_id)
            .cloned()
    }

    fn full_snapshot(&self) -> (u64, FullSnapshot) {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let seq = inner.next_seq.saturating_sub(1);
        let chats = inner
            .chat_order
            .iter()
            .filter_map(|id| inner.summaries.get(id).cloned())
            .collect();
        (
            seq,
            FullSnapshot {
                workspace: RemoteWorkspace {
                    chats,
                    conversations: inner.sidebar.clone(),
                },
            },
        )
    }

    /// Replays events after `last_id` from the ring, or None if `last_id`
    /// fell out of the ring (caller sends a full snapshot instead).
    pub fn since(&self, last_id: u64) -> Option<Vec<RemoteEvent>> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        // From another run of Gertie: nothing here can say what it missed.
        if last_id >= inner.next_seq {
            return None;
        }
        if last_id == inner.next_seq.saturating_sub(1) {
            return Some(Vec::new());
        }
        let Some(oldest) = inner.ring.front().map(|e| e.id) else {
            return Some(Vec::new());
        };
        if last_id < oldest.saturating_sub(1) {
            return None;
        }
        Some(
            inner
                .ring
                .iter()
                .filter(|e| e.id > last_id)
                .cloned()
                .collect(),
        )
    }

    pub fn latest_seq(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
            .saturating_sub(1)
    }

    /// True when a non-streaming field changed (chat set/order, title,
    /// workspace, mode, face mood, streaming/waiting/limited/needs_you flags,
    /// or pending-ask count). Excludes `face_detail`, which carries a live
    /// clock while a turn streams; those pushes are coalesced instead.
    pub fn structural_summary_difference(&self, next: &[RemoteChatSummary]) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let next_order: Vec<&str> = next.iter().map(|s| s.id.as_str()).collect();
        let cur_order: Vec<&str> = inner.chat_order.iter().map(String::as_str).collect();
        if next_order != cur_order {
            return true;
        }
        for summary in next {
            let Some(prev) = inner.summaries.get(&summary.id) else {
                return true;
            };
            if prev.title != summary.title
                || prev.workspace != summary.workspace
                || prev.mode != summary.mode
                || prev.mode_key != summary.mode_key
                || prev.face != summary.face
                || prev.streaming != summary.streaming
                || prev.waiting_on_you != summary.waiting_on_you
                || prev.limited != summary.limited
                || prev.needs_you != summary.needs_you
                || prev.pending_asks != summary.pending_asks
            {
                return true;
            }
        }
        false
    }

    /// Main-thread summary update. Stores only small `RemoteChatSummary`
    /// values and emits at most one `workspace` event per pass when a summary
    /// actually changed. Transcripts never enter the hub, ring, or broadcast.
    pub fn replace_summaries(&self, summaries: Vec<RemoteChatSummary>, force: bool) {
        let to_send = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let order: Vec<String> = summaries.iter().map(|s| s.id.clone()).collect();
            let mut next_map = HashMap::with_capacity(summaries.len());
            let mut summary_changed = force || inner.chat_order != order;
            let mut changed_payload = Vec::with_capacity(summaries.len());

            for mut summary in summaries {
                let stored_seq = inner
                    .summaries
                    .get(&summary.id)
                    .map_or(0, |p| p.last_event_seq);
                let mut stored_cmp = summary.clone();
                stored_cmp.last_event_seq = stored_seq;
                let unchanged = inner
                    .summaries
                    .get(&summary.id)
                    .is_some_and(|p| p == &stored_cmp);
                if !unchanged {
                    summary_changed = true;
                }
                summary.last_event_seq = if force || !unchanged {
                    inner.next_seq
                } else {
                    stored_seq
                };
                if force || !unchanged {
                    changed_payload.push(summary.clone());
                }
                next_map.insert(summary.id.clone(), summary);
            }

            if !summary_changed {
                return;
            }

            inner.summaries = next_map;
            inner.chat_order = order;
            let mut events = Vec::with_capacity(changed_payload.len() + 1);
            for summary in &changed_payload {
                let seq = inner.next_seq;
                inner.next_seq += 1;
                let payload = serde_json::json!({ "summary": summary }).to_string();
                events.push(RemoteEvent {
                    id: seq,
                    event: "chat".into(),
                    data: std::sync::Arc::from(payload),
                });
            }
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let ws = RemoteWorkspace {
                chats: inner
                    .chat_order
                    .iter()
                    .filter_map(|id| inner.summaries.get(id).cloned())
                    .collect(),
                conversations: inner.sidebar.clone(),
            };
            let payload = serde_json::to_string(&ws).unwrap_or_else(|_| "{\"chats\":[]}".into());
            events.push(RemoteEvent {
                id: seq,
                event: "workspace".into(),
                data: std::sync::Arc::from(payload),
            });
            for event in &events {
                inner.ring.push_back(event.clone());
            }
            while inner.ring.len() > RING_CAPACITY {
                inner.ring.pop_front();
            }
            events
        };
        for event in to_send {
            let _ = self.events.send(event);
        }
    }

    pub fn clear(&self) {
        let ws = RemoteWorkspace {
            chats: Vec::new(),
            conversations: None,
        };
        let event = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            inner.summaries.clear();
            inner.chat_order.clear();
            inner.sidebar = None;
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let payload = serde_json::to_string(&ws).unwrap_or_else(|_| "{\"chats\":[]}".into());
            let ev = RemoteEvent {
                id: seq,
                event: "workspace".into(),
                data: std::sync::Arc::from(payload),
            };
            inner.ring.push_back(ev.clone());
            while inner.ring.len() > RING_CAPACITY {
                inner.ring.pop_front();
            }
            ev
        };
        let _ = self.events.send(event);
    }
}

// ── Clocks, pairing codes, command bridge ────────────────────────────────────

pub trait RemoteClock: Send + Sync {
    fn now(&self) -> Instant;
}

struct RealClock;
impl RemoteClock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct ActivePairCode {
    hash: String,
    expires_at: Instant,
    wrong_attempts: u32,
}

#[derive(Default)]
struct FailWindow {
    fails: Vec<Instant>,
    blocked_until: Option<Instant>,
}

enum BridgeReply {
    Command(Result<(), RemoteCommandError>),
    Detail(Result<Box<RemoteChatDetail>, RemoteCommandError>),
    OpenSession(Result<String, RemoteCommandError>),
}

struct PendingCommand {
    chat_id: String,
    action: BridgeAction,
    /// Who asked, checked again when a command's turn comes.
    device: Option<String>,
    reply: futures_channel::oneshot::Sender<BridgeReply>,
}

enum BridgeAction {
    Detail,
    OpenSession(u64),
    Command(RemoteCommand),
}

pub struct RemoteShared {
    pub hub: Arc<RemoteSnapshotHub>,
    store: Arc<SessionStore>,
    tools: std::sync::RwLock<gertie_core::ToolRegistry>,
    skill_changes: std::sync::RwLock<Option<Arc<gertie_core::SkillChangeStore>>>,
    /// The pictures the details served so far show, by their id. Only these
    /// files are served.
    media: RwLock<HashMap<String, PathBuf>>,
    clock: Arc<dyn RemoteClock>,
    pair_code: Mutex<Option<ActivePairCode>>,
    failures: Mutex<HashMap<IpAddr, FailWindow>>,
    _shutdown_tx: watch::Sender<bool>,
    cmd_tx: futures_channel::mpsc::UnboundedSender<PendingCommand>,
    /// Fires when Remote access is disabled or restarted; closes every SSE stream.
    pub stop_rx: watch::Receiver<bool>,
    /// Fires when a paired device is forgotten, carrying its token hash.
    revocations: broadcast::Sender<String>,
}

impl RemoteShared {
    pub fn invalidate_pair_code(&self) {
        *self.pair_code.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn revoke_hash(&self, token_hash: &str) {
        let _ = self.revocations.send(token_hash.to_string());
    }

    pub fn revoke_hashes<I: IntoIterator<Item = String>>(&self, hashes: I) {
        for hash in hashes {
            self.revoke_hash(&hash);
        }
    }

    /// Mints a fresh 6-digit pairing code (shown only in Settings; only
    /// its SHA-256 hash stays in memory). One code is live at a time, for
    /// five minutes, and at most `PAIR_CODE_MAX_ATTEMPTS` wrong guesses
    /// burn it. Short enough to type from a screen into a phone.
    pub fn mint_pair_code(&self) -> String {
        // Rejection sampling avoids modulo bias on 2^32.
        const ZONE: u32 = u32::MAX - (u32::MAX % 1_000_000);
        let n = loop {
            let mut buf = [0u8; 4];
            fill_random(&mut buf);
            let v = u32::from_le_bytes(buf);
            if v < ZONE {
                break v % 1_000_000;
            }
        };
        let code = format!("{n:06}");
        let hash = sha256_hex(code.as_bytes());
        let expires_at = self.clock.now() + PAIR_CODE_TTL;
        *self.pair_code.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActivePairCode {
            hash,
            expires_at,
            wrong_attempts: 0,
        });
        code
    }

    pub fn pair_code_remaining(&self) -> Option<Duration> {
        let guard = self.pair_code.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.as_ref()?;
        active
            .expires_at
            .checked_duration_since(self.clock.now())
            .filter(|left| *left > Duration::ZERO)
    }

    fn redeem_code(&self, ip: std::net::IpAddr, code: &str) -> Result<(), StatusCode> {
        let now = self.clock.now();
        {
            let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            let entry = failures.entry(ip).or_default();
            if let Some(until) = entry.blocked_until {
                if now < until {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
                entry.blocked_until = None;
                entry.fails.clear();
            }
            entry.fails.retain(|t| {
                now.checked_duration_since(*t)
                    .is_none_or(|d| d < PAIR_FAIL_WINDOW)
            });
        }

        let digits = normalize_pair_code(code);
        let offered = sha256_hex(digits.as_bytes());
        let mut burned = false;
        let ok = {
            let mut guard = self.pair_code.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(active)
                    if now < active.expires_at
                        && constant_time_eq(active.hash.as_bytes(), offered.as_bytes()) =>
                {
                    *guard = None;
                    true
                }
                Some(active) if now < active.expires_at => {
                    active.wrong_attempts += 1;
                    if active.wrong_attempts >= PAIR_CODE_MAX_ATTEMPTS {
                        *guard = None;
                        burned = true;
                    }
                    false
                }
                _ => false,
            }
        };

        if ok {
            return Ok(());
        }
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let entry = failures.entry(ip).or_default();
        entry.fails.push(now);
        if burned || entry.fails.len() >= PAIR_MAX_FAILURES as usize {
            entry.blocked_until = Some(now + PAIR_BACKOFF);
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        Err(StatusCode::UNAUTHORIZED)
    }

    fn authenticate(&self, headers: &HeaderMap, touch: bool) -> Result<String, StatusCode> {
        let Some(token) = cookie_value(headers, COOKIE_NAME) else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        let hash = sha256_hex(token.as_bytes());
        if !self.store.remote_device_hash_exists(&hash) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if touch {
            let _ = self.store.touch_remote_device(&hash);
        }
        Ok(hash)
    }

    async fn send_bridge(
        &self,
        chat_id: String,
        action: BridgeAction,
        device: Option<String>,
    ) -> Result<BridgeReply, RemoteCommandError> {
        let (reply_tx, reply_rx) = futures_channel::oneshot::channel();
        self.cmd_tx
            .unbounded_send(PendingCommand {
                chat_id,
                action,
                device,
                reply: reply_tx,
            })
            .map_err(|_| RemoteCommandError::new(503, "Gertie's window is not running."))?;
        // Given up on, it is dropped from the queue unrun: the page says it
        // failed, and sending again must not do it twice. Turning remote
        // access off gives up at once, since the window then waits for this
        // server to end.
        let mut stop_rx = self.stop_rx.clone();
        let reply = tokio::select! {
            reply = tokio::time::timeout(COMMAND_TIMEOUT, reply_rx) => reply,
            _ = stop_rx.wait_for(|stopped| *stopped) => {
                return Err(RemoteCommandError::new(503, "Remote access was turned off."));
            }
        };
        match reply {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(RemoteCommandError::new(503, "Gertie's window closed.")),
            Err(_) => Err(RemoteCommandError::new(
                504,
                "Gertie took too long to answer.",
            )),
        }
    }

    async fn run_command(
        &self,
        command: RemoteCommand,
        device: String,
    ) -> Result<(), RemoteCommandError> {
        let chat_id = match &command {
            RemoteCommand::SubmitText { chat_id, .. }
            | RemoteCommand::AnswerCard { chat_id, .. } => chat_id.clone(),
        };
        match self
            .send_bridge(chat_id, BridgeAction::Command(command), Some(device))
            .await?
        {
            BridgeReply::Command(result) => result,
            BridgeReply::Detail(_) | BridgeReply::OpenSession(_) => {
                Err(RemoteCommandError::new(500, "Unexpected bridge reply."))
            }
        }
    }

    /// Builds one chat's detail on the main thread on demand. When no bridge
    /// is attached (headless server tests), falls back to an empty detail
    /// built from the hub summary if the chat is listed.
    async fn chat_detail(&self, chat_id: &str) -> Result<RemoteChatDetail, RemoteCommandError> {
        let summary = self
            .hub
            .summary(chat_id)
            .ok_or_else(|| RemoteCommandError::new(404, "That chat is no longer open."))?;
        match self
            .send_bridge(chat_id.to_string(), BridgeAction::Detail, None)
            .await
        {
            Ok(BridgeReply::Detail(result)) => {
                let mut detail = *result?;
                self.note_media(&detail.extras);
                detail.summary.last_event_seq = self
                    .hub
                    .summary(chat_id)
                    .map_or(summary.last_event_seq, |s| s.last_event_seq);
                Ok(detail)
            }
            Ok(BridgeReply::Command(_)) | Ok(BridgeReply::OpenSession(_)) => {
                Err(RemoteCommandError::new(500, "Unexpected bridge reply."))
            }
            Err(err) if err.status == 503 => Ok(RemoteChatDetail {
                extras: crate::chat::remote_feed::RemoteDetailExtras::empty(),
                summary,
                messages: Vec::new(),
                cards: Vec::new(),
                thinking_tokens: None,
                queued: Vec::new(),
                plan: None,
            }),
            Err(err) => Err(err),
        }
    }
}

impl RemoteShared {
    pub fn set_tools(&self, tools: gertie_core::ToolRegistry) {
        *self.tools.write().unwrap_or_else(|e| e.into_inner()) = tools;
    }

    fn note_media(&self, extras: &crate::chat::remote_feed::RemoteDetailExtras) {
        if !extras.media.is_empty() {
            let mut media = self.media.write().unwrap_or_else(|e| e.into_inner());
            // What is on a page is registered again when it next loads.
            if media.len() > MEDIA_MAX_ENTRIES {
                media.clear();
            }
            media.extend(extras.media.iter().cloned());
        }
    }

    fn tools_snapshot(&self) -> gertie_core::ToolRegistry {
        self.tools.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Rebuilds the grouped sidebar from open hub summaries + the store.
    pub fn refresh_sidebar(&self) {
        let open = self.hub.workspace().chats;
        let sessions = self.store.list_sessions().unwrap_or_default();
        let projects = self.store.list_projects().unwrap_or_default();
        let sidebar = crate::chat::remote_feed::sidebar_from(
            &open,
            sessions,
            projects,
            self.store.store_flag("other_collapsed"),
        );
        self.hub.set_sidebar(sidebar);
    }

    /// Finds the live `tab-{n}` chat id for a stored `session:{id}` key or
    /// stored session number, if one is open in a window.
    fn live_id_for_session(&self, session_id: u64) -> Option<String> {
        self.hub
            .workspace()
            .chats
            .into_iter()
            .find(|c| c.session_id == Some(session_id))
            .map(|c| c.id)
    }

    /// Resolves any accepted chat id (`tab-{n}` or `session:{id}`) to an
    /// open `tab-{n}` chat id via the bridge (opening it in a background
    /// tab when needed).
    async fn resolve_open_chat_id(&self, id: &str) -> Result<String, RemoteCommandError> {
        if self.hub.summary(id).is_some() {
            return Ok(id.to_string());
        }
        if let Some(sid) = id
            .strip_prefix("session:")
            .and_then(|s| s.parse::<u64>().ok())
        {
            if let Some(live) = self.live_id_for_session(sid) {
                return Ok(live);
            }
            match self
                .send_bridge(
                    format!("session:{sid}"),
                    BridgeAction::OpenSession(sid),
                    None,
                )
                .await
            {
                Ok(BridgeReply::OpenSession(result)) => {
                    let live = result?;
                    self.refresh_sidebar();
                    Ok(live)
                }
                Ok(BridgeReply::Command(_)) | Ok(BridgeReply::Detail(_)) => {
                    Err(RemoteCommandError::new(500, "Unexpected bridge reply."))
                }
                Err(err) => Err(err),
            }
        } else {
            Err(RemoteCommandError::new(404, "That chat is no longer open."))
        }
    }

    fn stored_session_detail(
        &self,
        session_id: u64,
        before: Option<u64>,
    ) -> Result<RemoteChatDetail, RemoteCommandError> {
        let tools = self.tools_snapshot();
        let envelope = crate::chat::remote_feed::stored_detail(
            &self.store,
            &tools,
            self.skill_changes
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref(),
            SessionId(session_id),
            before,
        )
        .map_err(|msg| RemoteCommandError::new(404, msg))?;
        self.note_media(&envelope.extras);
        Ok(RemoteChatDetail {
            extras: envelope.extras,
            summary: envelope.inner.summary,
            messages: envelope.inner.messages,
            cards: envelope.inner.cards,
            thinking_tokens: envelope.inner.thinking_tokens,
            queued: envelope.inner.queued,
            plan: envelope.inner.plan,
        })
    }

    async fn chat_detail_with_before(
        &self,
        chat_id: &str,
        before: Option<u64>,
    ) -> Result<RemoteChatDetail, RemoteCommandError> {
        let session_id = self
            .hub
            .summary(chat_id)
            .and_then(|summary| summary.session_id)
            .or_else(|| chat_id.strip_prefix("session:")?.parse::<u64>().ok());

        if before.is_some() {
            let Some(sid) = session_id else {
                return Err(RemoteCommandError::new(404, "That chat is no longer open."));
            };
            return self.stored_session_detail(sid, before);
        }

        if self.hub.summary(chat_id).is_some() {
            return self.chat_detail(chat_id).await;
        }
        if let Some(sid) = session_id {
            if let Some(live) = self.live_id_for_session(sid) {
                return self.chat_detail(&live).await;
            }
            return self.stored_session_detail(sid, None);
        }
        Err(RemoteCommandError::new(404, "That chat is no longer open."))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Accepts a 6-digit code typed with a space (`123 456`) or pasted.
fn normalize_pair_code(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 6 {
        digits
    } else {
        raw.trim().to_string()
    }
}

fn random_token(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    fill_random(&mut raw);
    let mut out = String::with_capacity(bytes * 2);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn fill_random(buf: &mut [u8]) {
    // Fail closed: never mint a session token or pairing secret from weak bytes.
    getrandom::fill(buf).expect("OS randomness unavailable");
}

// ── Host / Origin / CSRF gates and security headers ──────────────────────────

/// Strips `:port` port-agnostically (`[::1]:8080`, `name.localhost:49152`).
pub fn host_name_only(host: &str) -> String {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return format!("[{}]", &rest[..end]).to_ascii_lowercase();
    }
    let bare = match trimmed.rsplit_once(':') {
        Some((head, port)) if !head.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            head
        }
        Some((head, "")) if !head.contains(':') => head,
        _ => trimmed,
    };
    bare.to_ascii_lowercase()
}

pub fn host_allowed(host: &str) -> bool {
    let name = host_name_only(host);
    name == "localhost" || name == "127.0.0.1" || name == "[::1]" || name.ends_with(".localhost")
}

fn check_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let origin_authority = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
    let Some(req_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    !origin_authority.is_empty() && origin_authority == req_host.trim().to_ascii_lowercase()
}

async fn gate_middleware(
    State(shared): State<Arc<RemoteShared>>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api/");
    let is_pair_post = path == "/api/pair" && req.method() == axum::http::Method::POST;

    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(host_allowed);
    if !host_ok {
        return with_security_headers(
            (StatusCode::MISDIRECTED_REQUEST, "Host not allowed").into_response(),
            true,
        );
    }

    // Never reflect CORS; never answer preflights with CORS headers.
    if req.method() == axum::http::Method::OPTIONS {
        return with_security_headers(StatusCode::NO_CONTENT.into_response(), true);
    }

    if is_api
        && req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
    {
        return with_security_headers(
            (StatusCode::FORBIDDEN, "Cross-site request refused").into_response(),
            true,
        );
    }

    if req.method() != axum::http::Method::GET
        && req.method() != axum::http::Method::HEAD
        && !check_origin(req.headers())
    {
        return with_security_headers(
            (StatusCode::FORBIDDEN, "Origin mismatch").into_response(),
            true,
        );
    }

    // Session cookie check on every route except `/pair` and `POST /api/pair`.
    if !(is_pair_post || path == "/pair") {
        match shared.authenticate(req.headers(), true) {
            Ok(token_hash) => {
                req.extensions_mut().insert(TokenHashExt(token_hash));
            }
            Err(_) => {
                let res = if is_api {
                    json_error(StatusCode::UNAUTHORIZED, "Not paired.")
                } else {
                    axum::response::Redirect::temporary("/pair").into_response()
                };
                return with_security_headers(res, true);
            }
        }
    }

    let mut res = next.run(req).await;
    // Fonts and pictures say how long they keep; nothing else is kept.
    let no_store = !res.headers().contains_key(header::CACHE_CONTROL);
    with_security_headers_mut(&mut res, no_store);
    res
}

#[derive(Clone)]
struct TokenHashExt(String);

fn with_security_headers(mut res: Response, no_store: bool) -> Response {
    with_security_headers_mut(&mut res, no_store);
    res
}

fn with_security_headers_mut(res: &mut Response, no_store: bool) {
    let headers = res.headers_mut();
    headers
        .entry("content-security-policy")
        .or_insert(HeaderValue::from_static(CSP_HEADER));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if no_store {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    headers.remove("access-control-allow-origin");
}

fn json_error(status: StatusCode, message: &str) -> Response {
    with_security_headers(
        (status, Json(serde_json::json!({ "error": message }))).into_response(),
        true,
    )
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{name}="))
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

// ── Routes ───────────────────────────────────────────────────────────────────

async fn open_chat_api(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match shared.resolve_open_chat_id(&id).await {
        Ok(live_id) => {
            // Return fresh detail from the live bridge so the phone can
            // immediately render streaming + answerable cards.
            let detail = shared.chat_detail(&live_id).await.ok();
            with_security_headers(
                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "id": live_id,
                        "detail": detail,
                    })),
                )
                    .into_response(),
                true,
            )
        }
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_error(status, &err.message)
        }
    }
}

fn font_bytes(name: &str) -> Option<&'static [u8]> {
    match name {
        "Inter-Regular.ttf" => Some(include_bytes!("../../../assets/fonts/Inter-Regular.ttf")),
        "Inter-Medium.ttf" => Some(include_bytes!("../../../assets/fonts/Inter-Medium.ttf")),
        "Inter-SemiBold.ttf" => Some(include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf")),
        "ShipporiMincho-Regular.ttf" => Some(include_bytes!(
            "../../../assets/fonts/ShipporiMincho-Regular.ttf"
        )),
        "ShipporiMincho-SemiBold.ttf" => Some(include_bytes!(
            "../../../assets/fonts/ShipporiMincho-SemiBold.ttf"
        )),
        "IBMPlexMono-Regular.ttf" => Some(include_bytes!(
            "../../../assets/fonts/IBMPlexMono-Regular.ttf"
        )),
        "IBMPlexMono-Medium.ttf" => Some(include_bytes!(
            "../../../assets/fonts/IBMPlexMono-Medium.ttf"
        )),
        "GertieMarks-Regular.ttf" => Some(include_bytes!(
            "../../../assets/fonts/GertieMarks-Regular.ttf"
        )),
        _ => None,
    }
}

async fn font_file(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let Some(bytes) = font_bytes(&name) else {
        return json_error(StatusCode::NOT_FOUND, "Font not found.");
    };
    let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, "font/ttf")], bytes).into_response();
    with_security_headers_mut(&mut res, false);
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    res
}

/// How many pictures stay reachable at once.
const MEDIA_MAX_ENTRIES: usize = 4_096;
/// The largest picture the page is sent.
const MEDIA_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// A picture one of the served conversations shows, by its id. The page
/// can't name a file: an id no detail has carried is a 404.
async fn media_file(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let path = shared
        .media
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    let Some(path) = path else {
        return json_error(StatusCode::NOT_FOUND, "Picture not found.");
    };
    let read = tokio::task::spawn_blocking(move || read_picture(&path)).await;
    let Ok(Some((kind, bytes))) = read else {
        return json_error(StatusCode::NOT_FOUND, "Picture not found.");
    };
    let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, kind)], bytes).into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    // An SVG opened on its own is a document: it gets no scripts, and no
    // share in the page's origin.
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    with_security_headers(res, false)
}

/// A picture's type and bytes. The file a link leads to is the one checked.
fn read_picture(path: &Path) -> Option<(&'static str, Vec<u8>)> {
    let path = std::fs::canonicalize(path).ok()?;
    let kind = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => return None,
    };
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MEDIA_MAX_BYTES {
        return None;
    }
    Some((kind, std::fs::read(&path).ok()?))
}

/// What the sidebar shows of an open chat.
fn sidebar_face(chat: &RemoteChatSummary) -> (&str, &str, Option<u64>, bool, bool, bool) {
    (
        &chat.id,
        &chat.title,
        chat.session_id,
        chat.streaming,
        chat.needs_you,
        chat.limited,
    )
}

fn window_closed() -> RemoteCommandError {
    RemoteCommandError::new(503, "Gertie's window is closed.")
}

/// The session a chat's stored name (`session:7`) is for.
fn stored_session_id(chat_id: &str) -> Option<u64> {
    chat_id.strip_prefix("session:")?.parse().ok()
}

fn open_session_in_root(
    root_view: &gpui_kit::AnyView,
    session_id: u64,
    stored_root: Option<&str>,
    window: &mut gpui_kit::Window,
    app: &mut gpui_kit::App,
) -> Option<String> {
    let sid = SessionId(session_id);
    if let Ok(shell) = root_view.clone().downcast::<crate::tabs::WorkspaceView>() {
        return shell.update(app, |shell, cx| {
            shell.open_session_for_remote(sid, stored_root.map(str::to_string), window, cx)
        });
    }
    if let Ok(base_root) = root_view.clone().downcast::<gpui_kit::component::Root>() {
        let inner = base_root.read(app).view().clone();
        if let Ok(shell) = inner.downcast::<crate::tabs::WorkspaceView>() {
            return shell.update(app, |shell, cx| {
                shell.open_session_for_remote(sid, stored_root.map(str::to_string), window, cx)
            });
        }
    }
    None
}

pub fn router(shared: Arc<RemoteShared>) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/pair", get(pair_page))
        .route("/api/pair", post(pair_api))
        .route("/api/chats", get(list_chats))
        .route("/api/chats/{id}", get(get_chat))
        .route("/api/chats/{id}/answer", post(answer_card))
        .route("/api/chats/{id}/steer", post(steer_chat))
        .route("/api/chats/{id}/open", post(open_chat_api))
        .route("/api/media/{id}", get(media_file))
        .route("/fonts/{name}", get(font_file))
        .route("/api/events", get(events_sse))
        .route("/api/devices", get(list_devices_api))
        .route("/api/devices/forget", post(forget_device_api))
        .route("/api/devices/forget-all", post(forget_all_devices_api))
        .fallback(fallback_route)
        .layer(middleware::from_fn_with_state(
            shared.clone(),
            gate_middleware,
        ))
        .with_state(shared)
}

async fn fallback_route(method: axum::http::Method) -> Response {
    if method == axum::http::Method::OPTIONS {
        return with_security_headers(StatusCode::NO_CONTENT.into_response(), true);
    }
    json_error(StatusCode::NOT_FOUND, "Not found.")
}

async fn index_page() -> Response {
    with_security_headers(Html(REMOTE_HTML).into_response(), true)
}

async fn pair_page() -> Response {
    with_security_headers(Html(PAIR_HTML).into_response(), true)
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
    #[serde(default)]
    label: Option<String>,
}

fn device_label_from_ua(ua: &str) -> String {
    let ua = ua.to_ascii_lowercase();
    let device = if ua.contains("iphone") {
        "iPhone"
    } else if ua.contains("ipad") {
        "iPad"
    } else if ua.contains("android") {
        "Android device"
    } else if ua.contains("mac os") || ua.contains("macintosh") {
        "Mac"
    } else if ua.contains("windows") {
        "Windows PC"
    } else if ua.contains("linux") || ua.contains("x11") {
        "Linux PC"
    } else {
        "Browser"
    };
    format!("{device} browser")
}

async fn pair_api(
    State(shared): State<Arc<RemoteShared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<PairBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Expected a JSON pairing code.");
    };
    if let Err(status) = shared.redeem_code(peer.ip(), body.code.trim()) {
        return match status {
            StatusCode::TOO_MANY_REQUESTS => json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many tries. Wait a minute, then get a fresh code from Settings > Remote access.",
            ),
            _ => json_error(
                StatusCode::UNAUTHORIZED,
                "That code is wrong or has expired (or was used up). Check the 6 digits in Gertie under Settings > Remote access, or get a new code.",
            ),
        };
    }

    let token = random_token(32);
    let token_hash = sha256_hex(token.as_bytes());
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.chars().take(60).collect::<String>())
        .or_else(|| {
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(device_label_from_ua)
        })
        .unwrap_or_else(|| "Paired device".to_string());

    if shared.store.add_remote_device(&token_hash, &label).is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the paired device.",
        );
    }
    let cookie = format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/");
    let mut res = (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, value);
    }
    with_security_headers(res, true)
}

async fn list_devices_api(State(shared): State<Arc<RemoteShared>>) -> Response {
    let devices: Vec<serde_json::Value> = shared
        .store
        .list_remote_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "id": d.id,
                "label": d.label,
                "created_at": d.created_at,
                "last_seen_at": d.last_seen_at,
            })
        })
        .collect();
    with_security_headers((StatusCode::OK, Json(devices)).into_response(), true)
}

#[derive(Deserialize)]
struct ForgetBody {
    id: i64,
}

async fn forget_device_api(
    State(shared): State<Arc<RemoteShared>>,
    body: Result<Json<ForgetBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Expected a device id.");
    };
    match shared.store.remove_remote_device(body.id) {
        Ok(Some(hash)) => {
            shared.revoke_hash(&hash);
            with_security_headers(
                (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
                true,
            )
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "That device is no longer paired."),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not forget that device.",
        ),
    }
}

async fn forget_all_devices_api(State(shared): State<Arc<RemoteShared>>) -> Response {
    let hashes: Vec<String> = shared
        .store
        .list_remote_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.token_hash)
        .collect();
    if shared.store.clear_remote_devices().is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not forget the paired devices.",
        );
    }
    shared.revoke_hashes(hashes);
    with_security_headers(
        (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        true,
    )
}

async fn list_chats(State(shared): State<Arc<RemoteShared>>) -> Response {
    shared.refresh_sidebar();
    let ws = shared.hub.workspace();
    with_security_headers((StatusCode::OK, Json(ws)).into_response(), true)
}

#[derive(Deserialize)]
struct DetailQuery {
    before: Option<u64>,
}

async fn get_chat(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<DetailQuery>,
) -> Response {
    match shared.chat_detail_with_before(&id, query.before).await {
        Ok(detail) => with_security_headers((StatusCode::OK, Json(detail)).into_response(), true),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_error(status, &err.message)
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum AnswerBody {
    Approve,
    Deny {
        #[serde(default)]
        reason: Option<String>,
    },
    Reply {
        text: String,
    },
}

/// An answer names the wait it is for (`RemoteCard::ask_id`) and its call.
#[derive(Deserialize)]
struct AnswerRequest {
    /// Left out by a page from before this existed: it then names no wait,
    /// and is told the card is no longer there.
    ask_id: Option<String>,
    call_id: String,
    #[serde(flatten)]
    answer: AnswerBody,
}

async fn answer_card(
    State(shared): State<Arc<RemoteShared>>,
    axum::Extension(device): axum::Extension<TokenHashExt>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Result<Json<AnswerRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(request)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid answer body.");
    };
    let AnswerRequest {
        ask_id,
        call_id,
        answer,
    } = request;
    let answer = match answer {
        AnswerBody::Approve => RemoteAnswer::Approve,
        AnswerBody::Deny { reason } => RemoteAnswer::Deny {
            feedback: reason
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty()),
        },
        AnswerBody::Reply { text } => {
            let text = gertie_core::strip_invisible(&text).trim().to_string();
            if text.is_empty() {
                return json_error(StatusCode::BAD_REQUEST, "Type a reply first.");
            }
            RemoteAnswer::Deny {
                feedback: Some(text),
            }
        }
    };
    // Only an open chat waits for anything: an answer never opens one.
    let target_id = match stored_session_id(&id) {
        Some(sid) => shared.live_id_for_session(sid),
        None => shared.hub.summary(&id).map(|summary| summary.id),
    };
    let Some(target_id) = target_id else {
        return json_error(
            StatusCode::CONFLICT,
            "That card is no longer waiting for an answer.",
        );
    };
    let cmd = RemoteCommand::AnswerCard {
        chat_id: target_id.clone(),
        ask_id: ask_id.unwrap_or_default(),
        call_id,
        answer,
    };
    match shared.run_command(cmd, device.0).await {
        Ok(()) => with_security_headers(
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "chat_id": target_id })),
            )
                .into_response(),
            true,
        ),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_error(status, &err.message)
        }
    }
}

#[derive(Deserialize)]
struct SteerBody {
    text: String,
    /// The page saw a chat with no conversation in it yet.
    #[serde(default)]
    new_chat: bool,
}

async fn steer_chat(
    State(shared): State<Arc<RemoteShared>>,
    axum::Extension(device): axum::Extension<TokenHashExt>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Result<Json<SteerBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Expected a JSON message.");
    };
    if body.text.trim_start().starts_with('/') {
        return json_error(StatusCode::BAD_REQUEST, "Slash commands are desktop-only");
    }
    // A message goes to a conversation, by its session: a tab can turn to
    // another one while the page looks away. A stored chat is opened by the
    // message itself, in the same go.
    let session = stored_session_id(&id);
    if session.is_none() && shared.hub.summary(&id).is_none() {
        return json_error(StatusCode::NOT_FOUND, "That chat is no longer open.");
    }
    let target_id = id;
    let cmd = RemoteCommand::SubmitText {
        chat_id: target_id.clone(),
        text: body.text,
        new_chat: body.new_chat,
    };
    match shared.run_command(cmd, device.0).await {
        Ok(()) => with_security_headers(
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "chat_id": session
                        .and_then(|sid| shared.live_id_for_session(sid))
                        .unwrap_or(target_id) })),
            )
                .into_response(),
            true,
        ),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_error(status, &err.message)
        }
    }
}

fn initial_or_defer(st: &mut SseState, ev: RemoteEvent) {
    st.initial.push_back(format_sse(&ev));
}

struct SseState {
    hub: Arc<RemoteSnapshotHub>,
    rx: broadcast::Receiver<RemoteEvent>,
    shared: Arc<RemoteShared>,
    token_hash: String,
    last_sent_id: u64,
    initial: VecDeque<axum::response::sse::Event>,
    revoked_pending: bool,
    stop_rx: watch::Receiver<bool>,
    revoked_rx: broadcast::Receiver<String>,
}

fn full_event_from(seq: u64, snap: &FullSnapshot) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .id(seq.to_string())
        .event("full")
        .data(serde_json::to_string(snap).unwrap_or_else(|_| "{}".into()))
}

fn format_sse(ev: &RemoteEvent) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .id(ev.id.to_string())
        .event(&ev.event)
        .data(ev.data.as_ref())
}

fn revoked_event() -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .event("revoked")
        .data("{}")
}

async fn events_sse(State(shared): State<Arc<RemoteShared>>, req: Request) -> Response {
    let token_hash = req
        .extensions()
        .get::<TokenHashExt>()
        .map(|t| t.0.clone())
        .or_else(|| cookie_value(req.headers(), COOKIE_NAME).map(|t| sha256_hex(t.as_bytes())))
        .unwrap_or_default();

    let last_event_id = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| {
            let q = req.uri().query()?;
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=')
                    && (k == "lastEventId" || k == "last_event_id")
                {
                    return v.parse::<u64>().ok();
                }
            }
            None
        });

    let hub = Arc::clone(&shared.hub);
    // Subscribe before reading the ring/snapshot so nothing published in
    // between can be lost; queued rx messages at or below last_sent_id are skipped.
    let rx = hub.subscribe();

    let mut initial = VecDeque::new();
    let last_sent_id = match last_event_id {
        Some(last_id) if last_id > 0 => match hub.since(last_id) {
            Some(missed) => {
                let mut newest = last_id;
                for ev in missed {
                    newest = newest.max(ev.id);
                    initial.push_back(format_sse(&ev));
                }
                newest
            }
            None => {
                let (seq, snap) = hub.full_snapshot();
                initial.push_back(full_event_from(seq, &snap));
                seq
            }
        },
        _ => {
            let (seq, snap) = hub.full_snapshot();
            initial.push_back(full_event_from(seq, &snap));
            seq
        }
    };

    let st = SseState {
        hub,
        rx,
        revoked_pending: false,
        stop_rx: shared.stop_rx.clone(),
        revoked_rx: shared.revocations.subscribe(),
        shared,
        token_hash,
        last_sent_id,
        initial,
    };

    // Timers live outside `select!` so each branch resets ONLY its own timer,
    // never starving heartbeats or revocation checks.
    let heartbeat = Box::pin(tokio::time::sleep(HEARTBEAT_INTERVAL));
    let check_timer = Box::pin(tokio::time::sleep(Duration::from_secs(1)));

    let stream = futures_util::stream::unfold(
        (st, heartbeat, check_timer),
        |(mut st, mut hb, mut chk)| async move {
            loop {
                if st.revoked_pending {
                    return None;
                }
                if *st.stop_rx.borrow() {
                    return None;
                }
                if !st.shared.store.remote_device_hash_exists(&st.token_hash) {
                    return Some((
                        Ok(revoked_event()),
                        (
                            {
                                st.revoked_pending = true;
                                st
                            },
                            hb,
                            chk,
                        ),
                    ));
                }
                // Check pending revocation signals before sending any queued
                // replay or snapshot frames: a forgotten device never receives
                // chat content queued before its revocation.
                loop {
                    match st.revoked_rx.try_recv() {
                        Ok(hash) if hash == st.token_hash => {
                            st.revoked_pending = true;
                            return Some((Ok(revoked_event()), (st, hb, chk)));
                        }
                        Ok(_) => continue,
                        Err(broadcast::error::TryRecvError::Lagged(_)) => {
                            if !st.shared.store.remote_device_hash_exists(&st.token_hash) {
                                st.revoked_pending = true;
                                return Some((Ok(revoked_event()), (st, hb, chk)));
                            }
                            break;
                        }
                        Err(broadcast::error::TryRecvError::Empty) => break,
                        Err(broadcast::error::TryRecvError::Closed) => return None,
                    }
                }
                if let Some(ev) = st.initial.pop_front() {
                    return Some((Ok::<_, std::convert::Infallible>(ev), (st, hb, chk)));
                }
                tokio::select! {
                    biased;
                    _ = &mut chk => {
                        chk.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(1));
                        if !st.shared.store.remote_device_hash_exists(&st.token_hash) {
                            st.revoked_pending = true;
                            return Some((Ok(revoked_event()), (st, hb, chk)));
                        }
                    }
                    res = st.stop_rx.changed() => {
                        if res.is_err() || *st.stop_rx.borrow() {
                            return None;
                        }
                    }
                    res = st.revoked_rx.recv() => {
                        match res {
                            Ok(hash) if hash == st.token_hash => {
                                st.revoked_pending = true;
                                return Some((Ok(revoked_event()), (st, hb, chk)));
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                                if !st.shared.store.remote_device_hash_exists(&st.token_hash) {
                                    st.revoked_pending = true;
                                    return Some((Ok(revoked_event()), (st, hb, chk)));
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                    _ = &mut hb => {
                        hb.as_mut().reset(tokio::time::Instant::now() + HEARTBEAT_INTERVAL);
                        return Some((
                            Ok(axum::response::sse::Event::default().comment("ping")),
                            (st, hb, chk),
                        ));
                    }
                    msg = st.rx.recv() => {
                        match msg {
                            Ok(ev) => {
                                if ev.id > st.last_sent_id {
                                    st.last_sent_id = ev.id;
                                    return Some((Ok(format_sse(&ev)), (st, hb, chk)));
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let (seq, snap) = st.hub.full_snapshot();
                                st.last_sent_id = seq;
                                // Drain anything already queued in rx so stale
                                // pre-snapshot events never follow the full state.
                                while let Ok(queued) = st.rx.try_recv() {
                                    if queued.id > st.last_sent_id {
                                        st.last_sent_id = queued.id;
                                        initial_or_defer(&mut st, queued);
                                    }
                                }
                                return Some((Ok(full_event_from(seq, &snap)), (st, hb, chk)));
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                return None;
                            }
                        }
                    }
                }
            }
        },
    );

    let mut res = Sse::new(stream).into_response();
    with_security_headers_mut(&mut res, true);
    res
}

// ── Listener, process-global controller, and main-thread bridge ─────────────

struct RunningServer {
    port: u16,
    device_name: Option<String>,
    shutdown_tx: watch::Sender<bool>,
    join: Option<std::thread::JoinHandle<()>>,
    /// Flips `stop_rx` to true, immediately closing every open SSE stream.
    stop_tx: watch::Sender<bool>,
}

impl RunningServer {
    fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        let _ = self.shutdown_tx.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub struct RemoteController {
    store: Arc<SessionStore>,
    tools: gertie_core::ToolRegistry,
    skill_changes: Option<Arc<gertie_core::SkillChangeStore>>,
    sidebar_dirty: bool,
    sidebar_at: Instant,
    hub: Arc<RemoteSnapshotHub>,
    shared: Option<Arc<RemoteShared>>,
    running: Option<RunningServer>,
    bridge_generation: u64,
    bridge_running: bool,
    pending_cmd_rx: Option<futures_channel::mpsc::UnboundedReceiver<PendingCommand>>,
    clock: Arc<dyn RemoteClock>,
    pub last_error: Option<String>,
    pub noscat_probe: Option<(u16, NoscatServiceState)>,
    noscat_probe_pending: bool,
    noscat_probe_at: Option<Instant>,
    pub views: HashMap<String, gpui_kit::WeakEntity<crate::chat::ChatView>>,
    view_order: Vec<String>,
    dirty: bool,
    dirty_since: Option<Instant>,
    timer_running: bool,
    pub config_path: Option<PathBuf>,
}

impl RemoteController {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self::with_clock(store, Arc::new(RealClock))
    }

    pub fn with_clock(store: Arc<SessionStore>, clock: Arc<dyn RemoteClock>) -> Self {
        Self {
            store,
            tools: gertie_core::agent_loop::ToolRegistry::default(),
            skill_changes: None,
            sidebar_dirty: true,
            sidebar_at: Instant::now(),
            hub: Arc::new(RemoteSnapshotHub::new()),
            shared: None,
            running: None,
            bridge_generation: 0,
            bridge_running: false,
            pending_cmd_rx: None,
            clock,
            last_error: None,
            noscat_probe: None,
            noscat_probe_pending: false,
            noscat_probe_at: None,
            views: HashMap::new(),
            view_order: Vec::new(),
            dirty: false,
            dirty_since: None,
            timer_running: false,
            config_path: None,
        }
    }

    pub fn hub(&self) -> Arc<RemoteSnapshotHub> {
        Arc::clone(&self.hub)
    }

    pub fn set_tools(&mut self, tools: gertie_core::ToolRegistry) {
        self.tools = tools;
        if let Some(shared) = &self.shared {
            shared.set_tools(self.tools.clone());
            shared.refresh_sidebar();
        }
    }

    /// Where proposed skills are kept, for the cards of stored chats.
    pub fn set_skill_changes(&mut self, store: Option<Arc<gertie_core::SkillChangeStore>>) {
        self.skill_changes = store.clone();
        if let Some(shared) = &self.shared {
            *shared
                .skill_changes
                .write()
                .unwrap_or_else(|e| e.into_inner()) = store;
        }
    }

    fn refresh_sidebar_if_due(&mut self, cx: &mut gpui_kit::App) {
        let Some(shared) = self.shared.clone() else {
            return;
        };
        // What a chat does marks it dirty. A rename or a new project on the
        // desktop does not, and is picked up by looking now and then.
        if self.sidebar_dirty || self.sidebar_at.elapsed() >= SIDEBAR_EVERY {
            self.sidebar_dirty = false;
            self.sidebar_at = Instant::now();
            shared.refresh_sidebar();
        }
        let _ = cx;
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn running_port(&self) -> Option<u16> {
        self.running.as_ref().map(|r| r.port)
    }

    pub fn shutdown(&mut self) {
        if let Some(server) = self.running.take() {
            server.stop();
        }
        self.shared = None;
        self.bridge_generation = self.bridge_generation.wrapping_add(1);
        self.bridge_running = false;
        self.pending_cmd_rx = None;
        self.hub.clear();
    }

    pub fn start(
        &mut self,
        port: u16,
        device_name: Option<&str>,
        config_path: Option<&Path>,
    ) -> Result<(), String> {
        if port != 0 && self.running.as_ref().is_some_and(|r| r.port == port) {
            if let Some(running) = &mut self.running {
                running.device_name = device_name.map(str::to_string);
            }
            return Ok(());
        }
        self.shutdown();

        // The server opens its own SessionStore on the same SQLite file so
        // tokio threads never touch the UI thread's store mutex or write lock.
        // (In-memory test stores share their existing Arc via `store` below.)
        let fallback_path = session_db_path(config_path);
        let chosen_path = self
            .store
            .db_path()
            .map(Path::to_path_buf)
            .or_else(|| fallback_path.is_file().then(|| fallback_path.clone()));
        let store_for_server = match chosen_path {
            Some(db_path) => Arc::new(
                SessionStore::open(&db_path)
                    .map_err(|e| format!("Could not open session store: {e}"))?,
            ),
            None => Arc::clone(&self.store),
        };

        let (cmd_tx, cmd_rx) = futures_channel::mpsc::unbounded::<PendingCommand>();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (revocations, _) = broadcast::channel::<String>(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let hub = Arc::clone(&self.hub);
        let shared = RemoteShared {
            hub: Arc::clone(&hub),
            store: store_for_server,
            clock: Arc::clone(&self.clock),
            pair_code: Mutex::new(None),
            failures: Mutex::new(HashMap::new()),
            _shutdown_tx: shutdown_tx.clone(),
            cmd_tx,
            stop_rx: stop_rx.clone(),
            revocations,
            tools: std::sync::RwLock::new(self.tools.clone()),
            skill_changes: std::sync::RwLock::new(self.skill_changes.clone()),
            media: RwLock::new(HashMap::new()),
        };
        let shared = Arc::new(shared);
        shared.refresh_sidebar();
        let app_router = router(Arc::clone(&shared));

        let (bound_tx, bound_rx) = std::sync::mpsc::channel::<Result<u16, String>>();
        let join = std::thread::Builder::new()
            .name("gertie-remote".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = bound_tx.send(Err(format!("Could not start runtime: {e}")));
                        return;
                    }
                };
                let mut hard_stop_rx = shutdown_rx.clone();
                rt.block_on(async move {
                    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                    let listener = match tokio::net::TcpListener::bind(addr).await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = bound_tx
                                .send(Err(format!("Could not listen on 127.0.0.1:{port}: {e}")));
                            return;
                        }
                    };
                    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
                    let _ = bound_tx.send(Ok(actual_port));

                    let server = axum::serve(
                        listener,
                        app_router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(async move {
                        let mut shutdown_rx = shutdown_rx;
                        while !*shutdown_rx.borrow() {
                            if shutdown_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    });
                    // The window waits for this thread, so a reader that
                    // has stopped reading is not waited for long.
                    let late = async move {
                        let _ = hard_stop_rx.wait_for(|stopped| *stopped).await;
                        tokio::time::sleep(SHUTDOWN_GRACE).await;
                    };
                    tokio::select! {
                        ended = async { server.await } => {
                            if let Err(e) = ended {
                                eprintln!("remote access server stopped: {e}");
                            }
                        }
                        _ = late => {}
                    }
                });
                rt.shutdown_timeout(SHUTDOWN_GRACE);
            })
            .map_err(|e| format!("Could not spawn server thread: {e}"))?;

        let bound_port = match bound_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                let _ = join.join();
                return Err(e);
            }
            Err(_) => {
                let _ = shutdown_tx.send(true);
                let _ = join.join();
                return Err("Remote access server did not start in time.".into());
            }
        };

        self.last_error = None;
        self.shared = Some(shared);
        self.pending_cmd_rx = Some(cmd_rx);
        self.running = Some(RunningServer {
            port: bound_port,
            device_name: device_name.map(str::to_string),
            shutdown_tx,
            join: Some(join),
            stop_tx,
        });
        Ok(())
    }

    pub fn stop(&mut self) {
        self.shutdown();
    }

    pub fn mint_pair_code(&self) -> Option<String> {
        self.shared.as_ref().map(|s| s.mint_pair_code())
    }

    pub fn latest_seq(&self) -> u64 {
        self.hub.latest_seq()
    }

    pub fn pair_code_remaining(&self) -> Option<Duration> {
        self.shared.as_ref().and_then(|s| s.pair_code_remaining())
    }

    pub fn invalidate_pair_code(&self) {
        if let Some(s) = &self.shared {
            s.invalidate_pair_code();
        }
    }

    pub fn paired_devices(&self) -> Vec<gertie_core::remote::PairedDevice> {
        self.store.list_remote_devices().unwrap_or_default()
    }

    pub fn unpair_device(&self, token_hash: &str) {
        let _ = self
            .store
            .remove_remote_device_hashes(&[token_hash.to_string()]);
        if let Some(shared) = &self.shared {
            shared.revoke_hash(token_hash);
        }
    }

    pub fn forget_device_by_id(&self, id: i64) -> bool {
        let hash = self.store.remove_remote_device(id).ok().flatten();
        if let Some(hash) = hash {
            self.unpair_device(&hash);
            true
        } else {
            false
        }
    }

    pub fn unpair_all(&self) {
        let hashes: Vec<String> = self
            .store
            .list_remote_devices()
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.token_hash)
            .collect();
        let _ = self.store.clear_remote_devices();
        if let Some(shared) = &self.shared {
            shared.revoke_hashes(hashes);
        }
    }

    pub fn sync_views(
        &mut self,
        chats: Vec<(String, gpui_kit::Entity<crate::chat::ChatView>)>,
        cx: &mut gpui_kit::App,
    ) {
        let mut map = HashMap::with_capacity(chats.len());
        let mut order = Vec::with_capacity(chats.len());
        let mut summaries = Vec::with_capacity(chats.len());
        let mut any_streaming = false;
        for (chat_id, entity) in &chats {
            map.insert(chat_id.clone(), entity.downgrade());
            order.push(chat_id.clone());
            let summary = entity.read(cx).remote_summary(chat_id.clone());
            any_streaming |= summary.streaming;
            summaries.push(summary);
        }
        self.views = map;
        self.view_order = order;
        let moved = self
            .hub
            .workspace()
            .chats
            .iter()
            .map(sidebar_face)
            .ne(summaries.iter().map(sidebar_face));
        self.sidebar_dirty |= moved;
        let structural = self.hub.structural_summary_difference(&summaries);
        if structural || !any_streaming {
            self.hub.replace_summaries(summaries, false);
            self.dirty = false;
            self.dirty_since = None;
        } else {
            self.dirty = true;
            self.dirty_since.get_or_insert_with(Instant::now);
        }
    }

    pub fn flush_dirty(&mut self, cx: &mut gpui_kit::App) {
        if !self.dirty {
            return;
        }
        if self
            .dirty_since
            .is_some_and(|since| since.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.flush_dirty_now(cx);
    }

    fn flush_dirty_now(&mut self, cx: &mut gpui_kit::App) {
        self.dirty = false;
        self.dirty_since = None;
        self.views.retain(|_, w| w.upgrade().is_some());
        self.view_order.retain(|id| self.views.contains_key(id));
        let mut known: std::collections::HashSet<String> =
            self.view_order.iter().cloned().collect();
        // Any views not yet seen by sync_views follow in sorted order so
        // HashMap iteration order never scrambles chat_order.
        let mut extras: Vec<String> = self
            .views
            .keys()
            .filter(|id| !known.contains(*id))
            .cloned()
            .collect();
        extras.sort();
        for id in extras {
            if known.insert(id.clone()) {
                self.view_order.push(id);
            }
        }
        let mut summaries = Vec::with_capacity(self.view_order.len());
        for chat_id in &self.view_order {
            if let Some(entity) = self.views.get(chat_id).and_then(|w| w.upgrade()) {
                summaries.push(entity.read(cx).remote_summary(chat_id.clone()));
            }
        }
        self.hub.replace_summaries(summaries, false);
    }

    pub fn reconcile_config(
        &mut self,
        enabled: bool,
        port: u16,
        device_name: Option<&str>,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        if enabled {
            let current_port = self.running_port();
            if current_port.is_some_and(|p| p != port) {
                self.stop();
            }
            let cfg_path = self.config_path.clone();
            if let Err(err) = self.start(port, device_name, cfg_path.as_deref()) {
                self.last_error = Some(err);
            } else {
                self.last_error = None;
            }
            if !self.bridge_running {
                self.pump_bridge(cx);
            }
        } else {
            self.stop();
            self.last_error = None;
        }

        let start_timer = !self.timer_running;
        if start_timer {
            self.timer_running = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let alive = this
                        .update(cx, |this, cx| {
                            this.flush_dirty(cx);
                            this.refresh_sidebar_if_due(cx);
                            if this.noscat_desktop_or_proxy_hint_due() {
                                this.poll_noscat_proxy(cx);
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn pump_bridge(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let Some(mut cmd_rx) = self.pending_cmd_rx.take() else {
            self.bridge_running = false;
            return;
        };
        self.bridge_generation = self.bridge_generation.wrapping_add(1);
        let generation = self.bridge_generation;
        self.bridge_running = true;
        cx.spawn(async move |this, cx| {
            while let Some(pending) = cmd_rx.next().await {
                // A newer bridge generation owns newer commands now: drop
                // this stale receiver's item without executing it.
                let current = this
                    .update(cx, |this, _| this.bridge_generation == generation)
                    .unwrap_or(false);
                if !current {
                    let err =
                        || RemoteCommandError::new(503, "Remote access restarted. Try again.");
                    let reply = match &pending.action {
                        BridgeAction::Detail => {
                            BridgeReply::Detail(Err(err()).map(|v: Box<RemoteChatDetail>| v))
                        }
                        BridgeAction::Command(_) => BridgeReply::Command(Err(err())),
                        BridgeAction::OpenSession(_) => BridgeReply::OpenSession(Err(err())),
                    };
                    let _ = pending.reply.send(reply);
                    continue;
                }
                if pending.reply.is_canceled() {
                    continue;
                }
                // A device forgotten while this waited does nothing more.
                if let Some(device) = &pending.device {
                    let paired = this
                        .update(cx, |this, _| this.store.remote_device_hash_exists(device))
                        .unwrap_or(false);
                    if !paired {
                        let _ =
                            pending
                                .reply
                                .send(BridgeReply::Command(Err(RemoteCommandError::new(
                                    401,
                                    "Not paired.",
                                ))));
                        continue;
                    }
                }
                let reply = match &pending.action {
                    BridgeAction::Detail => {
                        let chat_id = pending.chat_id.clone();
                        this.update(cx, |this, cx| {
                            BridgeReply::Detail(this.run_bridge_detail(&chat_id, cx).map(Box::new))
                        })
                        .unwrap_or_else(|_| {
                            BridgeReply::Detail(Err(RemoteCommandError::new(
                                503,
                                "Gertie's window is closed.",
                            )))
                        })
                    }
                    BridgeAction::OpenSession(session_id) => {
                        BridgeReply::OpenSession(match this.upgrade() {
                            Some(this) => {
                                cx.update(|cx| Self::open_stored_session(&this, *session_id, cx))
                            }
                            None => Err(window_closed()),
                        })
                    }
                    BridgeAction::Command(cmd) => BridgeReply::Command(match this.upgrade() {
                        Some(this) => cx.update(|cx| Self::run_command_opening(&this, cmd, cx)),
                        None => Err(window_closed()),
                    }),
                };
                let _ = pending.reply.send(reply);
            }
            let _ = this.update(cx, |this, _| {
                if this.bridge_generation == generation {
                    this.bridge_running = false;
                }
            });
        })
        .detach();
    }

    fn run_bridge_command(
        &mut self,
        command: &RemoteCommand,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<(), RemoteCommandError> {
        let (RemoteCommand::SubmitText { chat_id, .. } | RemoteCommand::AnswerCard { chat_id, .. }) =
            command;
        let chat_id = chat_id.clone();
        let chat_id = self.find_live_chat_id(&chat_id, cx).unwrap_or(chat_id);
        let Some(entity) = self.views.get(&chat_id).and_then(|weak| weak.upgrade()) else {
            return Err(RemoteCommandError::new(404, "That chat is no longer open."));
        };
        self.views.insert(chat_id.clone(), entity.downgrade());
        let result = entity.update(cx, |view, cx| view.run_remote_command(command.clone(), cx));
        // Refresh summaries immediately after a state change so the SSE
        // broadcast and the HTTP response agree. Never builds transcripts.
        self.dirty = true;
        self.dirty_since = None;
        self.flush_dirty_now(cx);
        result
    }

    fn find_live_chat_id(&self, chat_id: &str, cx: &gpui_kit::App) -> Option<String> {
        if self.views.get(chat_id).and_then(|w| w.upgrade()).is_some() {
            return Some(chat_id.to_string());
        }
        let sid = chat_id
            .strip_prefix("session:")
            .and_then(|s| s.parse::<u64>().ok())?;
        self.view_order
            .iter()
            .chain(self.views.keys())
            .find(|id| {
                self.views
                    .get(*id)
                    .and_then(|w| w.upgrade())
                    .is_some_and(|e| e.read(cx).session_id_for_remote() == Some(SessionId(sid)))
            })
            .cloned()
    }

    /// Opens a stored chat in a window, for a message sent to it. The
    /// controller is free while the window works: the shell tells it about
    /// every tab it opens, and an entity told something while it is being
    /// updated ends the process.
    fn open_stored_session(
        this: &gpui_kit::Entity<Self>,
        session_id: u64,
        cx: &mut gpui_kit::App,
    ) -> Result<String, RemoteCommandError> {
        let sid = SessionId(session_id);
        let key = format!("session:{session_id}");
        if let Some(live_id) = this.read(cx).find_live_chat_id(&key, cx) {
            return Ok(live_id);
        }
        let store = this.read(cx).store.clone();
        if !store
            .list_sessions()
            .is_ok_and(|sessions| sessions.iter().any(|session| session.id == sid))
        {
            return Err(RemoteCommandError::new(
                404,
                "That conversation is no longer in the archive.",
            ));
        }
        // Without its folder the chat would work in whatever folder Gertie
        // has open. On the desktop a person sees that; from here nobody does.
        let stored_root = store.session_workspace(sid);
        if stored_root
            .as_deref()
            .is_some_and(|root| !Path::new(root).is_dir())
        {
            return Err(RemoteCommandError::new(
                409,
                "This chat's folder is gone or not mounted. Open it in Gertie to choose another.",
            ));
        }
        let windows = cx.windows();
        // The shell opens a tab behind the others.
        let mut opened = windows.iter().find_map(|handle| {
            handle
                .update(cx, |root_view, window, app| {
                    open_session_in_root(
                        &root_view,
                        session_id,
                        stored_root.as_deref(),
                        window,
                        app,
                    )
                })
                .ok()
                .flatten()
        });
        // A window that is one chat and no shell, as in tests: an idle chat
        // turns to the session.
        if opened.is_none() {
            let controller = this.read(cx);
            let mut ids = controller.view_order.clone();
            for id in controller.views.keys() {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            let views: Vec<(String, gpui_kit::Entity<crate::chat::ChatView>)> = ids
                .into_iter()
                .filter_map(|id| {
                    let view = controller.views.get(&id)?.upgrade()?;
                    Some((id, view))
                })
                .collect();
            opened = windows.iter().find_map(|handle| {
                handle
                    .update(cx, |_, window, app| {
                        let (id, view) = views
                            .iter()
                            .find(|(_, view)| !view.read(app).is_streaming())?;
                        view.update(app, |view, cx| {
                            view.switch_session_state(sid, window, cx);
                        });
                        Some(id.clone())
                    })
                    .ok()
                    .flatten()
            });
        }
        let Some(chat_id) = opened else {
            return Err(RemoteCommandError::new(
                503,
                "No Gertie window is available to open that conversation. Open Gertie and try again.",
            ));
        };
        this.update(cx, |this, cx| {
            this.sidebar_dirty = true;
            this.sync_shell_views_once(cx);
            this.flush_dirty_now(cx);
        });
        Ok(chat_id)
    }

    /// Runs a command, opening the stored chat a message is for first. Both
    /// happen in one go: the shell lets an idle chat out of sight go at its
    /// next frame, and one opened a moment earlier would be gone.
    fn run_command_opening(
        this: &gpui_kit::Entity<Self>,
        command: &RemoteCommand,
        cx: &mut gpui_kit::App,
    ) -> Result<(), RemoteCommandError> {
        if let RemoteCommand::SubmitText { chat_id, .. } = command
            && let Some(sid) = stored_session_id(chat_id)
        {
            Self::open_stored_session(this, sid, cx)?;
        }
        this.update(cx, |this, cx| this.run_bridge_command(command, cx))
    }

    fn sync_shell_views_once(&mut self, cx: &mut gpui_kit::App) {
        // Collect all (chat_id, Entity<ChatView>) from controller's tracked
        // views plus windows' WorkspaceViews so a background tab appears in
        // `self.views` immediately without waiting 500ms for housekeeping.
        let mut pairs: Vec<(String, gpui_kit::Entity<crate::chat::ChatView>)> = Vec::new();
        let mut next_id: u64 = 1;
        let mut seen_entities = std::collections::HashSet::new();
        let windows = cx.windows();
        for handle in windows {
            let mut got: Vec<(String, gpui_kit::Entity<crate::chat::ChatView>)> = Vec::new();
            let _ = handle.update(cx, |root_view, _window, app| {
                let any_view: gpui_kit::AnyView = root_view;
                if let Ok(shell) = any_view.clone().downcast::<crate::tabs::WorkspaceView>() {
                    shell.update(app, |shell, cx| {
                        shell.collect_remote_views(&mut next_id, &mut got, cx);
                    });
                } else if let Ok(base_root) = any_view.downcast::<gpui_kit::component::Root>() {
                    let inner = base_root.read(app).view().clone();
                    if let Ok(shell) = inner.downcast::<crate::tabs::WorkspaceView>() {
                        shell.update(app, |shell, cx| {
                            shell.collect_remote_views(&mut next_id, &mut got, cx);
                        });
                    }
                }
            });
            for (id, e) in got {
                if seen_entities.insert(e.entity_id()) {
                    pairs.push((id, e));
                }
            }
        }
        for (id, weak) in &self.views {
            if let Some(e) = weak.upgrade()
                && seen_entities.insert(e.entity_id())
            {
                pairs.push((id.clone(), e));
            }
        }
        if !pairs.is_empty() {
            self.sync_views(pairs, cx);
        }
    }

    fn run_bridge_detail(
        &mut self,
        chat_id: &str,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Result<RemoteChatDetail, RemoteCommandError> {
        let resolved = self.find_live_chat_id(chat_id, cx);
        let Some(entity) = resolved
            .as_deref()
            .and_then(|id| self.views.get(id))
            .and_then(|weak| weak.upgrade())
        else {
            return Err(RemoteCommandError::new(404, "That chat is no longer open."));
        };
        let mut detail = entity
            .read(cx)
            .remote_detail(resolved.unwrap_or_else(|| chat_id.to_string()));
        detail.summary.id = chat_id.to_string();
        if let Some(stored) = self.hub.summary(chat_id) {
            detail.summary.last_event_seq = stored.last_event_seq;
        }
        Ok(detail)
    }

    pub fn noscat_service_url(&self, device_name: Option<&str>) -> String {
        noscat_service_url(device_name)
    }

    /// Checks whether Noscat's local proxy (default port 7080) is serving
    /// `gertie` as a Web service, so Settings can say what is wrong before
    /// Martin scans a QR code. Runs the loopback read off the UI thread.
    pub fn poll_noscat_proxy(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.noscat_probe_pending {
            return;
        }
        self.noscat_probe_pending = true;
        let proxy_port = noscat_proxy_port();
        let task = cx
            .background_executor()
            .spawn(async move { probe_noscat_service_state_on(proxy_port) });
        cx.spawn(async move |this, cx| {
            let state = task.await;
            let _ = this.update(cx, |this, cx| {
                this.noscat_probe_pending = false;
                this.noscat_probe = Some((proxy_port, state));
                cx.notify();
            });
        })
        .detach();
    }

    fn noscat_desktop_or_proxy_hint_due(&mut self) -> bool {
        let now = Instant::now();
        match self.noscat_probe_at {
            Some(at) if now.saturating_duration_since(at) < Duration::from_secs(5) => false,
            _ => {
                self.noscat_probe_at = Some(now);
                true
            }
        }
    }
}

impl Drop for RemoteController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct GlobalRemoteEntity(gpui_kit::Entity<RemoteController>);
impl gpui_kit::Global for GlobalRemoteEntity {}

pub fn global_controller(cx: &gpui_kit::App) -> Option<gpui_kit::Entity<RemoteController>> {
    cx.try_global::<GlobalRemoteEntity>().map(|g| g.0.clone())
}

pub fn ensure_global_controller(
    cx: &mut gpui_kit::App,
    store: Arc<SessionStore>,
) -> gpui_kit::Entity<RemoteController> {
    if let Some(existing) = global_controller(cx) {
        return existing;
    }
    let entity = cx.new(|_| RemoteController::new(store));
    cx.set_global(GlobalRemoteEntity(entity.clone()));
    entity
}

/// Local data directory on Linux, for locating Noscat Desktop's files.
fn local_data_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".local/share"))
}

/// Best-known device name for the Noscat service URL a phone opens.
/// Priority: explicit override > running server's `device_name` > Noscat
/// Desktop's saved `settings.json` device_name > `~/.local/share/noscat/name`
/// (the CLI's saved name file) > hostname > `desktop`.
pub fn effective_device_label(device_name: Option<&str>) -> String {
    effective_device_label_from(device_name, None)
}

/// Pure-ish core of `effective_device_label` with an optional running
/// server's configured name (kept testable without global state).
pub fn effective_device_label_from(
    device_name: Option<&str>,
    running_device_name: Option<&str>,
) -> String {
    if let Some(label) = device_name.and_then(url_label) {
        return label;
    }
    if let Some(label) = running_device_name.and_then(url_label) {
        return label;
    }
    if let Some(data) = local_data_dir() {
        // noscat-desktop persists the friendly name it publishes in adverts.
        let settings_path = data.join("noscat-desktop").join("settings.json");
        if let Ok(text) = std::fs::read_to_string(&settings_path)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(name) = value.get("device_name").and_then(|v| v.as_str())
            && let Some(label) = url_label(name)
        {
            return label;
        }
        // The CLI saves its `--name` / `device name` in `<dir>/name`.
        if let Ok(name) = std::fs::read_to_string(data.join("noscat").join("name"))
            && let Some(label) = url_label(&name)
        {
            return label;
        }
    }
    url_label(&default_device_name()).unwrap_or_else(|| "desktop".to_string())
}

/// Port the phone's Noscat services proxy listens on. Defaults to Noscat's
/// `DEFAULT_PROXY_PORT` (7080) because Android, desktop and CLI all bind it
/// when no `--proxy-port` is configured.
pub fn noscat_proxy_port() -> u16 {
    noscat_proxy_port_from_settings(
        std::env::var_os("NOSCAT_PROXY_PORT")
            .as_deref()
            .map(std::ffi::OsStr::new),
    )
}

pub(crate) fn noscat_proxy_port_from_settings(env_val: Option<&std::ffi::OsStr>) -> u16 {
    if let Some(v) = env_val.and_then(|s| s.to_str())
        && let Ok(port) = v.trim().parse::<u16>()
        && port != 0
    {
        return port;
    }
    // noscat-desktop persists `proxy_port` in `<data>/noscat-desktop/settings.json`
    // when the user picks a non-default port (None means the default 7080).
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        });
    if let Some(dir) = data_dir {
        let settings = dir.join("noscat-desktop").join("settings.json");
        if let Ok(text) = std::fs::read_to_string(settings)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(port) = json.get("proxy_port").and_then(|v| v.as_u64())
            && (1..=u16::MAX as u64).contains(&port)
        {
            return port as u16;
        }
    }
    NOSCAT_DEFAULT_PROXY_PORT
}

/// URL a phone browser opens for the exposed `gertie` Web service through
/// Noscat's services proxy (`http://gertie.<device-label>.localhost:7080`).
pub fn noscat_service_url(device_name: Option<&str>) -> String {
    let label = effective_device_label(device_name);
    format!("http://gertie.{label}.localhost:{}", noscat_proxy_port())
}

pub fn pairing_url(device_name: Option<&str>, port: u16, code: &str) -> String {
    let _ = port;
    format!("{}/pair?code={code}", noscat_service_url(device_name))
}

/// What Noscat's local proxy directory (`http://127.0.0.1:<proxy>/`) says
/// about this machine's `gertie` service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoscatServiceState {
    /// Noscat's proxy is not answering on loopback.
    ProxyOffline,
    /// Proxy is up, but no service named `gertie` is saved on this machine.
    NotShared,
    /// `gertie` is saved as a TCP service: browsers cannot open it.
    Tcp,
    /// `gertie` is saved as a Web service and the proxy serves it.
    Web,
}

/// Reads the `<h2>... (this device)</h2><ul>...</ul>` block out of the
/// proxy's HTML index so we never mistake another device's `gertie` for ours.
pub fn noscat_service_state_from_index(html: &str) -> NoscatServiceState {
    let Some(h2) = html.find("(this device)</h2>") else {
        return NoscatServiceState::NotShared;
    };
    let rest = &html[h2..];
    let block_end = rest.find("</ul>").unwrap_or(rest.len());
    let block = &rest[..block_end];
    let mut search = block;
    while let Some(li) = search.find("<li>") {
        let after_li = &search[li + 4..];
        let item_end = after_li.find("</li>").unwrap_or(after_li.len());
        let item = &after_li[..item_end];
        // Web rows render `<a href="...">gertie</a> <small>...`; TCP rows
        // render `gertie <small>TCP, port ...`.
        let label = if let Some(a_open) = item.find(">") {
            if item.starts_with("<a ") {
                item[a_open + 1..].split('<').next().unwrap_or("").trim()
            } else {
                item.split('<').next().unwrap_or("").trim()
            }
        } else {
            item.split('<').next().unwrap_or("").trim()
        };
        if label == "gertie" {
            if item.contains("<small>TCP,") {
                return NoscatServiceState::Tcp;
            }
            if item.contains("href=") {
                return NoscatServiceState::Web;
            }
        }
        search = &after_li[item_end..];
    }
    NoscatServiceState::NotShared
}

/// Loopback GET of the local proxy directory (never blocks GPUI: run on a
/// background executor or inside an async task).
pub fn probe_noscat_service_state() -> NoscatServiceState {
    probe_noscat_service_state_on(noscat_proxy_port())
}

fn probe_noscat_service_state_on(port: u16) -> NoscatServiceState {
    use std::io::{Read as _, Write as _};
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400))
    else {
        return NoscatServiceState::ProxyOffline;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    if stream
        .write_all(
            format!(
                "GET / HTTP/1.1\r\nHost: localhost:{port}\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\nSec-Fetch-Site: none\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .is_err()
    {
        return NoscatServiceState::ProxyOffline;
    }
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 256 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let Some(head_end) = text.find("\r\n\r\n") else {
        return NoscatServiceState::ProxyOffline;
    };
    if !text.starts_with("HTTP/1.1 200") && !text.starts_with("HTTP/1.0 200") {
        return NoscatServiceState::ProxyOffline;
    }
    noscat_service_state_from_index(&text[head_end + 4..])
}

pub fn local_port_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

pub fn default_device_name() -> String {
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            return trimmed.split('.').next().unwrap_or(trimmed).to_string();
        }
    }
    if let Ok(h) = std::env::var("HOSTNAME")
        && !h.trim().is_empty()
    {
        return h.trim().split('.').next().unwrap_or(h.trim()).to_string();
    }
    "desktop".to_string()
}

/// Matches `noscat-core::services::url_label` verbatim.
pub fn url_label(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    const MAX_LABEL: usize = 63;
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c.to_ascii_lowercase());
        } else {
            dash = true;
        }
    }
    if out.len() > MAX_LABEL {
        out.truncate(MAX_LABEL);
        while out.ends_with('-') {
            out.pop();
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Direct PATH lookup for `noscat` (`which` failed on Martin's machine).
pub fn noscat_binary_on_path() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join("noscat");
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if let Ok(meta) = candidate.metadata()
                    && meta.permissions().mode() & 0o111 != 0
                {
                    return Some(candidate);
                }
            }
            #[cfg(not(unix))]
            return Some(candidate);
        }
    }
    None
}

/// True when `noscat-desktop` is running (its services live in its own
/// directory and its own identity, not the `noscat` CLI's default dir).
pub fn noscat_desktop_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let first = cmdline.split(|b| *b == 0).next().unwrap_or(&[]);
        let exe = String::from_utf8_lossy(first);
        if exe.rsplit('/').next().unwrap_or(&exe) == "noscat-desktop" {
            return true;
        }
    }
    false
}

/// User-initiated Settings click only (never on the model's tool surface).
///
/// Runs `noscat expose add gertie <port> --everyone` (no `--tcp`, so the
/// service is a **Web** service browsers can open; re-adding a name in
/// Noscat replaces its kind in place while keeping its existing access
/// rule). `noscat expose` only reaches a CLI node (`~/.local/share/noscat`)
/// or an active CLI control socket: when `noscat-desktop` is running (and
/// no CLI control socket answers for it), `noscat` CLI would start a
/// separate, ephemeral node on a different identity. Refuse that and point
/// the user at Noscat Desktop's own Services page instead of creating a
/// phantom service on a throwaway identity.
pub fn expose_via_noscat(port: u16) -> (String, bool, Option<String>) {
    if noscat_desktop_running() {
        let msg = format!(
            "Noscat Desktop is running. It saves its services in its own window, not from a `noscat` command. Open Services in Noscat, click Add service, use name `gertie` and port {port}, choose Web (not TCP), and set access to Everyone (or Chosen devices with your phone ticked)."
        );
        return (msg, false, None);
    }
    let Some(bin) = noscat_binary_on_path() else {
        return (
            format!(
                "noscat CLI is not on PATH. In the Noscat app on this computer, open Services, add a Web service named `gertie` on port {port}, and allow Everyone (or your phone)."
            ),
            false,
            None,
        );
    };
    // Bounded 10s timeout so a starting CLI holder cannot hang the UI thread
    // indefinitely. Spawn on a short poll loop.
    let mut child = match std::process::Command::new(&bin)
        .args(["expose", "add", "gertie", &port.to_string(), "--everyone"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => return (format!("Could not run noscat: {err}"), false, None),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let out = child.wait_with_output();
                let stdout = out
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                let message = if stdout.is_empty() {
                    format!(
                        "Added `gertie` as a Web service on port {port} for everyone in Noscat. Open {} on your phone, or tap Open next to gertie in its Noscat app.",
                        noscat_service_url(None)
                    )
                } else {
                    format!("{stdout}\nOpen {} on your phone.", noscat_service_url(None))
                };
                return (message, true, Some(stdout));
            }
            Ok(Some(status)) => {
                let out = child.wait_with_output();
                let stderr = out
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                    .unwrap_or_default();
                return (
                    if stderr.is_empty() {
                        format!("noscat expose exited with {status}.")
                    } else {
                        stderr
                    },
                    false,
                    None,
                );
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (
                        "noscat did not answer within 12 seconds. Check that a Noscat node is running with `noscat up`, or add `gertie` from the Noscat app's Services tab.".into(),
                        false,
                        None,
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                return (format!("Could not wait for noscat: {err}"), false, None);
            }
        }
    }
}

fn session_db_path(config_path: Option<&Path>) -> PathBuf {
    // `--config` only moves config.toml, not sessions.db (see Bootstrap).
    let _ = config_path;
    crate::config::Config::data_dir()
        .map(|dir| dir.join("sessions.db"))
        .unwrap_or_else(|| PathBuf::from("sessions.db"))
}
