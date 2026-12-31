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
use gertie_core::SessionStore;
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
pub const PAIR_MAX_FAILURES: u32 = 10;
pub const PAIR_BACKOFF: Duration = Duration::from_secs(60);
const PAIR_FAIL_WINDOW: Duration = Duration::from_secs(60);
const RING_CAPACITY: usize = 500;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const COOKIE_NAME: &str = "gertie_session";

pub const CSP_HEADER: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src data:; base-uri 'none'; form-action 'self'";

const REMOTE_HTML: &str = include_str!("remote.html");
const PAIR_HTML: &str = include_str!("pair.html");

#[cfg(test)]
mod tests;

// ── Snapshot hub (reads are served from here, never from ChatView on tokio) ──

#[derive(Clone, Debug, Serialize)]
pub struct RemoteWorkspace {
    pub chats: Vec<RemoteChatSummary>,
}

#[derive(Clone, Debug, Serialize)]
struct FullSnapshot {
    workspace: RemoteWorkspace,
    details: Vec<RemoteChatDetail>,
}

#[derive(Clone, Debug)]
pub enum RemoteEventKind {
    Workspace(RemoteWorkspace),
    Chat(Box<RemoteChatDetail>),
}

#[derive(Clone, Debug)]
pub struct RemoteEvent {
    pub id: u64,
    pub event: String,
    pub data: serde_json::Value,
    pub kind: RemoteEventKind,
}

#[derive(Default)]
struct HubData {
    chats: HashMap<String, RemoteChatDetail>,
    chat_order: Vec<String>,
    ring: VecDeque<RemoteEvent>,
    next_seq: u64,
    full_seq: u64,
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
        let (events, _) = broadcast::channel(256);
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
        let chats = inner
            .chat_order
            .iter()
            .filter_map(|id| inner.chats.get(id).map(|d| d.summary.clone()))
            .collect();
        RemoteWorkspace { chats }
    }

    fn full_snapshot(&self) -> (u64, FullSnapshot) {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut chats = Vec::new();
        let mut details = Vec::new();
        for id in &inner.chat_order {
            if let Some(d) = inner.chats.get(id) {
                chats.push(d.summary.clone());
                details.push(d.clone());
            }
        }
        (
            inner.full_seq,
            FullSnapshot {
                workspace: RemoteWorkspace { chats },
                details,
            },
        )
    }

    pub fn chat(&self, chat_id: &str) -> Option<RemoteChatDetail> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .chats
            .get(chat_id)
            .cloned()
    }

    /// Replays events after `last_id` from the ring, or None if `last_id`
    /// fell out of the ring (caller sends a full snapshot instead).
    pub fn since(&self, last_id: u64) -> Option<Vec<RemoteEvent>> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if last_id >= inner.next_seq.saturating_sub(1) {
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

    /// True when anything besides streaming text or tool output changed:
    /// chat set/order, face/state, permission label, pending-ask count, or a
    /// card's answerability. Those push SSE immediately (never coalesced).
    pub fn structural_difference(&self, next: &[(String, RemoteChatDetail)]) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let next_order: Vec<&str> = next.iter().map(|(id, _)| id.as_str()).collect();
        let cur_order: Vec<&str> = inner.chat_order.iter().map(String::as_str).collect();
        if next_order != cur_order {
            return true;
        }
        for (id, detail) in next {
            let Some(prev) = inner.chats.get(id) else {
                return true;
            };
            let a = &prev.summary;
            let b = &detail.summary;
            if a.title != b.title
                || a.workspace != b.workspace
                || a.face != b.face
                || a.face_detail != b.face_detail
                || a.mode != b.mode
                || a.streaming != b.streaming
                || a.waiting_on_you != b.waiting_on_you
                || a.limited != b.limited
                || a.needs_you != b.needs_you
                || a.pending_asks != b.pending_asks
            {
                return true;
            }
            if prev.cards.len() != detail.cards.len() {
                return true;
            }
            for (pc, nc) in prev.cards.iter().zip(detail.cards.iter()) {
                if pc.turn_index != nc.turn_index
                    || pc.call_id != nc.call_id
                    || pc.status != nc.status
                    || pc.remote_answerable != nc.remote_answerable
                    || pc.outcome != nc.outcome
                {
                    return true;
                }
            }
            if prev.queued.len() != detail.queued.len() {
                return true;
            }
        }
        false
    }

    pub fn latest_seq(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
            .saturating_sub(1)
    }

    /// Main-thread update from a full window pass. Emits workspace and
    /// per-chat events only when something changed, so token deltas
    /// coalesce into one event per chat per pass.
    pub fn replace_all(&self, chats: Vec<(String, RemoteChatDetail)>, force: bool) {
        let to_send = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let order: Vec<String> = chats.iter().map(|(id, _)| id.clone()).collect();
            let mut next_map = HashMap::with_capacity(chats.len());
            let mut summaries = Vec::with_capacity(chats.len());
            let mut chat_events = Vec::new();
            let mut summary_changed = inner.chat_order != order;

            for (id, mut detail) in chats {
                // The stored detail carries the seq of its last change; incoming
                // snapshots carry 0. Compare with that field aligned so a quiet
                // tick never looks like a change.
                let stored_seq = inner.chats.get(&id).map_or(0, |p| p.summary.last_event_seq);
                let mut aligned = detail.clone();
                aligned.summary.last_event_seq = stored_seq;
                let prev_summary_matches = inner
                    .chats
                    .get(&id)
                    .is_some_and(|p| p.summary == aligned.summary);
                let changed =
                    force || !prev_summary_matches || inner.chats.get(&id) != Some(&aligned);
                if changed {
                    let seq = inner.next_seq;
                    inner.next_seq += 1;
                    detail.summary.last_event_seq = seq;
                    chat_events.push(RemoteEvent {
                        id: seq,
                        event: "chat".into(),
                        data: serde_json::to_value(&detail).unwrap_or_default(),
                        kind: RemoteEventKind::Chat(Box::new(detail.clone())),
                    });
                }
                if !summary_changed && !prev_summary_matches {
                    summary_changed = true;
                }
                summaries.push(detail.summary.clone());
                next_map.insert(id, detail);
            }

            inner.chats = next_map;
            inner.chat_order = order;
            if summary_changed {
                let seq = inner.next_seq;
                inner.next_seq += 1;
                let ws = RemoteWorkspace { chats: summaries };
                chat_events.push(RemoteEvent {
                    id: seq,
                    event: "workspace".into(),
                    data: serde_json::to_value(&ws).unwrap_or_default(),
                    kind: RemoteEventKind::Workspace(ws),
                });
            }
            inner.full_seq = inner.next_seq.saturating_sub(1);
            for event in &chat_events {
                inner.ring.push_back(event.clone());
            }
            while inner.ring.len() > RING_CAPACITY {
                inner.ring.pop_front();
            }
            chat_events
        };
        for event in to_send {
            let _ = self.events.send(event);
        }
    }

    pub fn clear(&self) {
        let ws = RemoteWorkspace { chats: Vec::new() };
        let event = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            inner.chats.clear();
            inner.chat_order.clear();
            let seq = inner.next_seq;
            inner.next_seq += 1;
            inner.full_seq = seq;
            let ev = RemoteEvent {
                id: seq,
                event: "workspace".into(),
                data: serde_json::to_value(&ws).unwrap_or_default(),
                kind: RemoteEventKind::Workspace(ws),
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
}

#[derive(Default)]
struct FailWindow {
    fails: Vec<Instant>,
    blocked_until: Option<Instant>,
}

struct PendingCommand {
    command: RemoteCommand,
    reply: futures_channel::oneshot::Sender<Result<(), RemoteCommandError>>,
}

pub struct RemoteShared {
    pub hub: Arc<RemoteSnapshotHub>,
    store: Arc<SessionStore>,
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

    /// Mints a fresh 128-bit pairing code and returns it (shown only in
    /// Settings; only its SHA-256 hash stays in memory).
    pub fn mint_pair_code(&self) -> String {
        let code = random_token(16);
        let hash = sha256_hex(code.as_bytes());
        let expires_at = self.clock.now() + PAIR_CODE_TTL;
        *self.pair_code.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(ActivePairCode { hash, expires_at });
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

        let offered = sha256_hex(code.as_bytes());
        let ok = {
            let mut guard = self.pair_code.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(active)
                    if now < active.expires_at
                        && constant_time_eq(active.hash.as_bytes(), offered.as_bytes()) =>
                {
                    *guard = None;
                    true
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
        if entry.fails.len() >= PAIR_MAX_FAILURES as usize {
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

    async fn run_command(&self, command: RemoteCommand) -> Result<(), RemoteCommandError> {
        let (reply_tx, reply_rx) = futures_channel::oneshot::channel();
        self.cmd_tx
            .unbounded_send(PendingCommand {
                command,
                reply: reply_tx,
            })
            .map_err(|_| RemoteCommandError::new(503, "Gertie's window is not running."))?;
        let mut reply_rx = Box::pin(reply_rx);
        match tokio::time::timeout(COMMAND_TIMEOUT, &mut reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RemoteCommandError::new(503, "Gertie's window closed.")),
            Err(_) => Err(RemoteCommandError::new(
                504,
                "Gertie took too long to answer.",
            )),
        }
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
    with_security_headers_mut(&mut res, true);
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
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(CSP_HEADER),
    );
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

pub fn router(shared: Arc<RemoteShared>) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/pair", get(pair_page))
        .route("/api/pair", post(pair_api))
        .route("/api/chats", get(list_chats))
        .route("/api/chats/{id}", get(get_chat))
        .route("/api/chats/{id}/answer", post(answer_card))
        .route("/api/chats/{id}/steer", post(steer_chat))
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
                "That pairing code is wrong or has expired. Get a fresh one from Settings > Remote access.",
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
    with_security_headers(
        (StatusCode::OK, Json(shared.hub.workspace())).into_response(),
        true,
    )
}

async fn get_chat(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match shared.hub.chat(&id) {
        Some(detail) => with_security_headers((StatusCode::OK, Json(detail)).into_response(), true),
        None => json_error(StatusCode::NOT_FOUND, "That chat is no longer open."),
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

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum AnswerRequest {
    Approve {
        turn_index: usize,
        call_id: String,
    },
    Deny {
        turn_index: usize,
        call_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    Reply {
        turn_index: usize,
        call_id: String,
        text: String,
    },
}

impl AnswerRequest {
    fn parts(self) -> (usize, String, AnswerBody) {
        match self {
            AnswerRequest::Approve {
                turn_index,
                call_id,
            } => (turn_index, call_id, AnswerBody::Approve),
            AnswerRequest::Deny {
                turn_index,
                call_id,
                reason,
            } => (turn_index, call_id, AnswerBody::Deny { reason }),
            AnswerRequest::Reply {
                turn_index,
                call_id,
                text,
            } => (turn_index, call_id, AnswerBody::Reply { text }),
        }
    }
}

async fn answer_card(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Result<Json<AnswerRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(request)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid answer body.");
    };
    let (turn_index, call_id, body) = request.parts();
    let answer = match body {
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
    let cmd = RemoteCommand::AnswerCard {
        chat_id: id.clone(),
        turn_index,
        call_id,
        card_kind: String::new(),
        answer,
    };
    match shared.run_command(cmd).await {
        Ok(()) => with_security_headers(
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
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
}

async fn steer_chat(
    State(shared): State<Arc<RemoteShared>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Result<Json<SteerBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Expected a JSON message.");
    };
    if body.text.trim_start().starts_with('/') {
        return json_error(StatusCode::BAD_REQUEST, "Slash commands are desktop-only");
    }
    let cmd = RemoteCommand::SubmitText {
        chat_id: id,
        text: body.text,
    };
    match shared.run_command(cmd).await {
        Ok(()) => with_security_headers(
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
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
        .data(ev.data.to_string())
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
    hub: Arc<RemoteSnapshotHub>,
    shared: Option<Arc<RemoteShared>>,
    running: Option<RunningServer>,
    bridge_generation: u64,
    bridge_running: bool,
    pending_cmd_rx: Option<futures_channel::mpsc::UnboundedReceiver<PendingCommand>>,
    clock: Arc<dyn RemoteClock>,
    pub last_error: Option<String>,
    pub noscat_status: Option<(String, bool)>,
    pub noscat_exposed_url: Option<String>,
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
            hub: Arc::new(RemoteSnapshotHub::new()),
            shared: None,
            running: None,
            bridge_generation: 0,
            bridge_running: false,
            pending_cmd_rx: None,
            clock,
            last_error: None,
            noscat_status: None,
            noscat_exposed_url: None,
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
        };
        let shared = Arc::new(shared);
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
                    if let Err(e) = server.await {
                        eprintln!("remote access server stopped: {e}");
                    }
                });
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
        let mut snapshots = Vec::with_capacity(chats.len());
        let mut any_streaming = false;
        for (chat_id, entity) in &chats {
            map.insert(chat_id.clone(), entity.downgrade());
            order.push(chat_id.clone());
            let detail = entity.read(cx).remote_detail(chat_id.clone());
            any_streaming |= detail.summary.streaming;
            snapshots.push((chat_id.clone(), detail));
        }
        self.views = map;
        self.view_order = order;
        let structural = self.hub.structural_difference(&snapshots);
        if structural || !any_streaming {
            self.hub.replace_all(snapshots, false);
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
        let mut snapshots = Vec::with_capacity(self.view_order.len());
        for chat_id in &self.view_order {
            if let Some(entity) = self.views.get(chat_id).and_then(|w| w.upgrade()) {
                snapshots.push((
                    chat_id.clone(),
                    entity.read(cx).remote_detail(chat_id.clone()),
                ));
            }
        }
        self.hub.replace_all(snapshots, false);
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
                    let _ = pending.reply.send(Err(RemoteCommandError::new(
                        503,
                        "Remote access restarted. Try again.",
                    )));
                    continue;
                }
                let result = this
                    .update(cx, |this, cx| this.run_bridge_command(&pending.command, cx))
                    .unwrap_or_else(|_| {
                        Err(RemoteCommandError::new(503, "Gertie's window is closed."))
                    });
                let _ = pending.reply.send(result);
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
        let (chat_id, cmd) = match command {
            RemoteCommand::SubmitText { chat_id, text } => (
                chat_id.clone(),
                RemoteCommand::SubmitText {
                    chat_id: chat_id.clone(),
                    text: text.clone(),
                },
            ),
            RemoteCommand::AnswerCard {
                chat_id,
                turn_index,
                call_id,
                card_kind,
                answer,
            } => {
                let cloned_answer = match answer {
                    RemoteAnswer::Approve => RemoteAnswer::Approve,
                    RemoteAnswer::Deny { feedback } => RemoteAnswer::Deny {
                        feedback: feedback.clone(),
                    },
                };
                (
                    chat_id.clone(),
                    RemoteCommand::AnswerCard {
                        chat_id: chat_id.clone(),
                        turn_index: *turn_index,
                        call_id: call_id.clone(),
                        card_kind: card_kind.clone(),
                        answer: cloned_answer,
                    },
                )
            }
        };
        let Some(entity) = self.views.get(&chat_id).and_then(|weak| weak.upgrade()) else {
            return Err(RemoteCommandError::new(404, "That chat is no longer open."));
        };
        self.views.insert(chat_id.clone(), entity.downgrade());
        let result = entity.update(cx, |view, cx| view.run_remote_command(cmd, cx));
        // Refresh snapshots immediately after a state change so the SSE
        // broadcast and the HTTP response agree.
        self.dirty = true;
        self.dirty_since = None;
        self.flush_dirty_now(cx);
        result
    }

    pub fn best_qr_link(&self, device_name: Option<&str>, code: &str) -> String {
        let device = self
            .running
            .as_ref()
            .and_then(|r| r.device_name.as_deref())
            .or(device_name);
        pairing_url(device, self.running_port().unwrap_or(DEFAULT_PORT), code)
    }

    pub fn noscat_service_url(&self, device_name: Option<&str>) -> String {
        noscat_service_url(device_name)
    }

    pub fn expose_with_noscat(&mut self, port: u16, device_name: Option<&str>) {
        let (msg, ok, _stdout) = expose_via_noscat(port);
        self.noscat_exposed_url = ok.then(|| noscat_service_url(device_name));
        self.noscat_status = Some((msg, ok));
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

pub fn effective_device_label(device_name: Option<&str>) -> String {
    let raw = device_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_device_name);
    url_label(&raw).unwrap_or_else(|| "desktop".to_string())
}

/// URL shown and encoded in the QR (port 7080 is noscat's default proxy port;
/// the Host allowlist accepts any port because phones can use ephemeral ports).
pub fn noscat_service_url(device_name: Option<&str>) -> String {
    let label = effective_device_label(device_name);
    format!("http://gertie.{label}.localhost:7080")
}

pub fn pairing_url(device_name: Option<&str>, port: u16, code: &str) -> String {
    let _ = port;
    format!("{}/pair?code={code}", noscat_service_url(device_name))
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

/// User-initiated Settings click only (never on the model's tool surface).
pub fn expose_via_noscat(port: u16) -> (String, bool, Option<String>) {
    let Some(bin) = noscat_binary_on_path() else {
        return (
            "noscat is not on PATH. Add the service from the Noscat Services tab instead.".into(),
            false,
            None,
        );
    };
    let output = std::process::Command::new(&bin)
        .args(["expose", "add", "gertie", &port.to_string()])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let message = if stdout.is_empty() {
                format!("Exposed `gertie` on port {port} through noscat.")
            } else {
                stdout.clone()
            };
            (message, true, Some(stdout))
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            (
                if stderr.is_empty() {
                    format!("noscat expose exited with {}.", out.status)
                } else {
                    stderr
                },
                false,
                None,
            )
        }
        Err(err) => (format!("Could not run noscat: {err}"), false, None),
    }
}

fn session_db_path(config_path: Option<&Path>) -> PathBuf {
    // `--config` only moves config.toml, not sessions.db (see Bootstrap).
    let _ = config_path;
    crate::config::Config::data_dir()
        .map(|dir| dir.join("sessions.db"))
        .unwrap_or_else(|| PathBuf::from("sessions.db"))
}
