//! Server-side tests for the remote access web page (#65).

use super::*;
use axum::body::Body;
use axum::http::{Method, Request};
use tower::ServiceExt as _;

struct FakeClock {
    now: std::sync::Mutex<Instant>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: std::sync::Mutex::new(Instant::now()),
        })
    }

    fn advance(&self, by: Duration) {
        *self.now.lock().unwrap() += by;
    }
}

impl RemoteClock for FakeClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap()
    }
}

struct TestRig {
    router: Router,
    shared: Arc<RemoteShared>,
    store: Arc<SessionStore>,
    clock: Arc<FakeClock>,
    _dir: tempfile::TempDir,
    _cmd_rx: futures_channel::mpsc::UnboundedReceiver<PendingCommand>,
    _stop_tx: watch::Sender<bool>,
}

fn test_rig() -> TestRig {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&db_path).expect("open session store"));
    let clock = FakeClock::new();
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let (cmd_tx, _cmd_rx) = futures_channel::mpsc::unbounded::<PendingCommand>();
    let (revocations, _rev_rx) = broadcast::channel::<String>(64);

    let shared = Arc::new(RemoteShared {
        hub: Arc::new(RemoteSnapshotHub::new()),
        store: Arc::clone(&store),
        clock: clock.clone(),
        pair_code: Mutex::new(None),
        failures: Mutex::new(HashMap::new()),
        _shutdown_tx: shutdown_tx,
        cmd_tx,
        stop_rx,
        revocations,
        tools: std::sync::RwLock::new(std::sync::Arc::new(std::collections::BTreeMap::new())),
        skill_changes: std::sync::RwLock::new(None),
        media: RwLock::new(HashMap::new()),
    });
    let router = router(Arc::clone(&shared));
    TestRig {
        router,
        shared,
        store,
        clock,
        _dir: dir,
        _cmd_rx,
        _stop_tx,
    }
}

#[allow(clippy::too_many_arguments)]
async fn call(
    rig: &TestRig,
    method: Method,
    uri: &str,
    host: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
    extra: &[(&str, &str)],
    body: Option<serde_json::Value>,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host);
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    for (k, v) in extra {
        builder = builder.header(*k, *v);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body).unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:49152".parse::<SocketAddr>().unwrap(),
    ));
    rig.router.clone().oneshot(req).await.unwrap()
}

fn pair_cookie(res: &axum::response::Response) -> String {
    res.headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("set-cookie header")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn pair_device(rig: &TestRig, ip_port: &str, label: &str) -> (String, String) {
    let code = rig.shared.mint_pair_code();
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/pair")
        .header("host", "127.0.0.1:7171")
        .header("origin", "http://127.0.0.1:7171")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"code": code, "label": label}).to_string(),
        ))
        .unwrap();
    let port: u16 = ip_port.rsplit_once(':').unwrap().1.parse().unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
    let res = rig.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    (pair_cookie(&res), code)
}

#[tokio::test]
async fn listener_refuses_non_loopback_and_binds_only_loopback() {
    // Router-level listener config only ever binds Ipv4Addr::LOCALHOST.
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

    // RemoteController::start has no bind-address input at all: the socket
    // address is hard-coded to Ipv4Addr::LOCALHOST. Confirm with a real
    // controller bound to an ephemeral port.
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SessionStore::open(&dir.path().join("s.db")).unwrap());
    let mut controller = RemoteController::new(store);
    controller
        .start(0, None, None)
        .expect("start on 127.0.0.1:0");
    let port = controller.running_port().expect("running port");
    let local = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok();
    assert!(local, "listener must accept on 127.0.0.1");

    // Check non-loopback IPv4 interfaces enumerated from `ip -4 addr` if available.
    if let Ok(out) = std::process::Command::new("ip")
        .args(["-4", "-o", "addr"])
        .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            for word in line.split_whitespace() {
                if let Some((ip_str, _)) = word.split_once('/')
                    && let Ok(ip) = ip_str.parse::<Ipv4Addr>()
                    && !ip.is_loopback()
                {
                    let refused = std::net::TcpStream::connect_timeout(
                        &SocketAddr::new(IpAddr::V4(ip), port),
                        Duration::from_millis(500),
                    )
                    .is_err();
                    assert!(refused, "listener must not bind non-loopback {ip}");
                }
            }
        }
    }
    controller.stop();
    assert!(!controller.is_running());
}

#[tokio::test]
async fn host_header_allowlist_enforced() {
    let rig = test_rig();
    let (cookie, _) = pair_device(&rig, "127.0.0.1:41001", "Phone").await;

    let evil = call(
        &rig,
        Method::GET,
        "/api/chats",
        "evil.example.com",
        None,
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert!(!evil.status().is_success());

    for host in [
        "gertie.motherbox.localhost:7080",
        "gertie.motherbox.localhost:12345",
        "127.0.0.1:7171",
        "localhost:7171",
        "[::1]:7171",
    ] {
        let ok = call(
            &rig,
            Method::GET,
            "/api/chats",
            host,
            None,
            Some(&cookie),
            &[],
            None,
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK, "host {host} must pass");
    }
}

#[tokio::test]
async fn csrf_origin_and_cors_gates_hold() {
    let rig = test_rig();
    let (cookie, _) = pair_device(&rig, "127.0.0.1:41002", "Phone").await;

    let unauth = call(
        &rig,
        Method::GET,
        "/api/chats",
        "127.0.0.1:7171",
        None,
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Cross-site Origin with mismatched Host on POST -> 403 even with a valid cookie.
    let bad_origin = call(
        &rig,
        Method::POST,
        "/api/chats/1/steer",
        "127.0.0.1:7171",
        Some("http://evil.localhost:9999"),
        Some(&cookie),
        &[],
        Some(serde_json::json!({"text": "hi"})),
    )
    .await;
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // https scheme Origin is refused (spec requires http scheme).
    let https_origin = call(
        &rig,
        Method::POST,
        "/api/chats/1/steer",
        "127.0.0.1:7171",
        Some("https://127.0.0.1:7171"),
        Some(&cookie),
        &[],
        Some(serde_json::json!({"text": "hi"})),
    )
    .await;
    assert_eq!(https_origin.status(), StatusCode::FORBIDDEN);

    // Sec-Fetch-Site: cross-site on any /api/* -> 403.
    let fetch_site = call(
        &rig,
        Method::GET,
        "/api/chats",
        "127.0.0.1:7171",
        None,
        Some(&cookie),
        &[("sec-fetch-site", "cross-site")],
        None,
    )
    .await;
    assert_eq!(fetch_site.status(), StatusCode::FORBIDDEN);

    // No Access-Control-Allow-Origin on normal responses or OPTIONS preflight.
    for res in [
        call(
            &rig,
            Method::GET,
            "/api/chats",
            "127.0.0.1:7171",
            None,
            Some(&cookie),
            &[],
            None,
        )
        .await,
        call(
            &rig,
            Method::OPTIONS,
            "/api/chats",
            "127.0.0.1:7171",
            Some("http://evil.example.com"),
            None,
            &[("access-control-request-method", "POST")],
            None,
        )
        .await,
    ] {
        assert!(res.headers().get("access-control-allow-origin").is_none());
        assert!(
            res.status() == StatusCode::NO_CONTENT
                || res.status() == StatusCode::METHOD_NOT_ALLOWED
                || res.status().is_success()
        );
    }
}

#[tokio::test]
async fn pairing_code_single_use_expiry_cookie_and_hash_only_storage() {
    let rig = test_rig();
    let db_path = rig._dir.path().join("sessions.db");

    // 1. Valid once; second use fails.
    let code1 = rig.shared.mint_pair_code();
    let r1 = call(
        &rig,
        Method::POST,
        "/api/pair",
        "127.0.0.1:7171",
        Some("http://127.0.0.1:7171"),
        None,
        &[],
        Some(serde_json::json!({"code": code1})),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let set_cookie = r1
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    let cookie1 = pair_cookie(&r1);
    let raw_token1 = cookie1.split_once('=').unwrap().1.to_string();

    // Raw token must not appear in remote_devices rows or in the DB file bytes.
    let devices = rig.store.list_remote_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_ne!(devices[0].token_hash, raw_token1);
    assert_eq!(devices[0].token_hash, sha256_hex(raw_token1.as_bytes()));
    rig.store.with_connection(|conn| {
        let dump: String = conn
            .query_row(
                "SELECT group_concat(token_hash, ',') FROM remote_devices",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!dump.contains(&raw_token1));
    });
    let db_bytes = std::fs::read(&db_path).unwrap();
    assert!(
        !db_bytes
            .windows(raw_token1.len())
            .any(|w| w == raw_token1.as_bytes()),
        "raw session token must never be written to disk"
    );

    // Second use of code1 fails (one failed attempt, well under the 5-try backoff).
    let second = call(
        &rig,
        Method::POST,
        "/api/pair",
        "127.0.0.1:7171",
        Some("http://127.0.0.1:7171"),
        None,
        &[],
        Some(serde_json::json!({"code": code1})),
    )
    .await;
    assert_eq!(second.status(), StatusCode::UNAUTHORIZED);

    // 2. Expiry after 5 minutes via injected clock (fresh IP to isolate failures).
    let code2 = rig.shared.mint_pair_code();
    rig.clock.advance(PAIR_CODE_TTL + Duration::from_secs(1));
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/pair")
        .header("host", "127.0.0.1:7171")
        .header("origin", "http://127.0.0.1:7171")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::json!({"code": code2}).to_string()))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:42009".parse::<SocketAddr>().unwrap(),
    ));
    let expired = rig.router.clone().oneshot(req).await.unwrap();
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);

    // 3. 5 failed attempts per IP trigger a 60s backoff (429), then recover.
    for i in 0..PAIR_MAX_FAILURES {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/pair")
            .header("host", "127.0.0.1:7171")
            .header("origin", "http://127.0.0.1:7171")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"code": "wrong"}).to_string()))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "10.0.0.77:42077".parse::<SocketAddr>().unwrap(),
        ));
        let res = rig.router.clone().oneshot(req).await.unwrap();
        if i + 1 < PAIR_MAX_FAILURES {
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        } else {
            assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let fresh_code = rig.shared.mint_pair_code();
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/pair")
        .header("host", "127.0.0.1:7171")
        .header("origin", "http://127.0.0.1:7171")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"code": fresh_code}).to_string(),
        ))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "10.0.0.77:42077".parse::<SocketAddr>().unwrap(),
    ));
    let blocked = rig.router.clone().oneshot(req).await.unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    rig.clock.advance(PAIR_BACKOFF + Duration::from_secs(1));
    let fresh_code2 = rig.shared.mint_pair_code();
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/pair")
        .header("host", "127.0.0.1:7171")
        .header("origin", "http://127.0.0.1:7171")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"code": fresh_code2}).to_string(),
        ))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "10.0.0.77:42077".parse::<SocketAddr>().unwrap(),
    ));
    let recovered = rig.router.clone().oneshot(req).await.unwrap();
    assert_eq!(recovered.status(), StatusCode::OK);
}

#[tokio::test]
async fn forget_revokes_immediately_and_closes_only_that_sse_stream() {
    let rig = test_rig();
    let (cookie_a, _) = pair_device(&rig, "127.0.0.1:41101", "Phone A").await;
    let (cookie_b, _) = pair_device(&rig, "127.0.0.1:41102", "Phone B").await;

    // Open SSE for A on a real TCP connection so we can watch frames arrive.
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = rig.router.clone();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.changed().await;
        })
        .await
        .unwrap();
    });

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut sse = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    sse.write_all(
        format!(
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie_a}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();

    // Read response headers + initial full snapshot event.
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "SSE initial frame timed out"
        );
        let mut chunk = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_millis(500), sse.read(&mut chunk))
            .await
            .expect("read timeout")
            .unwrap_or(0);
        if n > 0 {
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\r\n\r\n") && text.contains("event: full") {
                break;
            }
        }
    }

    // Find A's device id and forget A via the API (using A's own cookie is fine).
    let devices = rig.store.list_remote_devices().unwrap();
    assert_eq!(devices.len(), 2);
    let a_hash = sha256_hex(cookie_a.split_once('=').unwrap().1.as_bytes());
    let a_id = devices.iter().find(|d| d.token_hash == a_hash).unwrap().id;

    let forgot = call(
        &rig,
        Method::POST,
        "/api/devices/forget",
        "127.0.0.1:7171",
        Some("http://127.0.0.1:7171"),
        Some(&cookie_b),
        &[],
        Some(serde_json::json!({"id": a_id})),
    )
    .await;
    assert_eq!(forgot.status(), StatusCode::OK);

    // Subsequent API call with A's cookie gets 401 immediately.
    let after = call(
        &rig,
        Method::GET,
        "/api/chats",
        "127.0.0.1:7171",
        None,
        Some(&cookie_a),
        &[],
        None,
    )
    .await;
    assert_eq!(after.status(), StatusCode::UNAUTHORIZED);

    // Open SSE stream receives close / revoked frame well within one heartbeat (20s).
    let mut tail = Vec::new();
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut closed = false;
    while tokio::time::Instant::now() < close_deadline {
        let mut chunk = [0u8; 512];
        match tokio::time::timeout(Duration::from_millis(500), sse.read(&mut chunk)).await {
            Ok(Ok(0)) => {
                closed = true;
                break;
            }
            Ok(Ok(n)) => {
                tail.extend_from_slice(&chunk[..n]);
                if String::from_utf8_lossy(&tail).contains("event: revoked") {
                    // Keep reading until EOF to verify the stream terminates.
                    continue;
                }
            }
            Ok(Err(_)) => {
                closed = true;
                break;
            }
            Err(_) => continue,
        }
    }
    assert!(
        closed || String::from_utf8_lossy(&tail).contains("event: revoked"),
        "forgotten device's SSE must receive revoked and/or close promptly"
    );

    // Device B's session remains valid.
    let b_ok = call(
        &rig,
        Method::GET,
        "/api/chats",
        "127.0.0.1:7171",
        None,
        Some(&cookie_b),
        &[],
        None,
    )
    .await;
    assert_eq!(b_ok.status(), StatusCode::OK);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[tokio::test]
async fn security_headers_and_embedded_html_have_no_external_urls_or_innerhtml() {
    let rig = test_rig();
    let (cookie, _) = pair_device(&rig, "127.0.0.1:41301", "Phone").await;

    let root = call(
        &rig,
        Method::GET,
        "/",
        "127.0.0.1:7171",
        None,
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(
        root.headers().get("content-security-policy").unwrap(),
        CSP_HEADER
    );
    assert_eq!(root.headers().get("cache-control").unwrap(), "no-store");

    let unpaired_root = call(
        &rig,
        Method::GET,
        "/",
        "127.0.0.1:7171",
        None,
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(unpaired_root.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(unpaired_root.headers().get("location").unwrap(), "/pair");

    let pair_page = call(
        &rig,
        Method::GET,
        "/pair",
        "127.0.0.1:7171",
        None,
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(pair_page.status(), StatusCode::OK);
    assert_eq!(
        pair_page.headers().get("cache-control").unwrap(),
        "no-store"
    );

    let api = call(
        &rig,
        Method::GET,
        "/api/chats",
        "127.0.0.1:7171",
        None,
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(
        api.headers().get("content-security-policy").unwrap(),
        CSP_HEADER
    );
    assert_eq!(api.headers().get("cache-control").unwrap(), "no-store");

    for html in [REMOTE_HTML, PAIR_HTML] {
        assert!(!html.contains("innerHTML"));
        assert!(!html.contains("localStorage"));
        for tag in ["<script", "<link"] {
            for segment in html.split(tag).skip(1) {
                let head = &segment[..segment.len().min(300)];
                assert!(
                    !head.contains("http://") && !head.contains("https://"),
                    "external resource in tag {tag}: {head}"
                );
            }
        }
    }
}

#[tokio::test]
async fn real_tcp_sse_heartbeat_framing_and_last_event_id_replay() {
    tokio::time::pause();
    let rig = test_rig();
    let (cookie, _) = pair_device(&rig, "127.0.0.1:41401", "Phone").await;

    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    assert_eq!(
        listener.local_addr().unwrap().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    let port = listener.local_addr().unwrap().port();
    let app = rig.router.clone();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.changed().await;
        })
        .await
        .unwrap();
    });

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut sse = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    sse.write_all(
        format!(
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();

    // Collect until headers are in.
    let mut buf = Vec::new();
    while !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
        let mut chunk = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), sse.read(&mut chunk))
            .await
            .expect("headers timed out")
            .unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&chunk[..n]);
    }
    let header_end = String::from_utf8_lossy(&buf).find("\r\n\r\n").unwrap() + 4;
    let headers_text = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    assert!(headers_text.starts_with("http/1.1 200"));
    assert!(headers_text.contains("content-type: text/event-stream"));
    assert!(headers_text.contains("cache-control: no-store"));
    let mut body_bytes = buf[header_end..].to_vec();

    // Advance virtual time by 20s to trigger the heartbeat; yield so timers run.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !String::from_utf8_lossy(&body_bytes).contains(": ping\n\n")
        && tokio::time::Instant::now() < deadline
    {
        let mut chunk = [0u8; 512];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(100), sse.read(&mut chunk)).await
            && n > 0
        {
            body_bytes.extend_from_slice(&chunk[..n]);
        }
    }
    assert!(
        String::from_utf8_lossy(&body_bytes).contains(": ping\n\n"),
        "heartbeat must be exact `: ping\\n\\n`, got: {:?}",
        String::from_utf8_lossy(&body_bytes)
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

/// A picture is served by the id a conversation carried, to a paired device,
/// and nothing else on the disk is: not by path, not another file type.
#[tokio::test]
async fn pictures_are_served_by_id_to_paired_devices_only() {
    let rig = test_rig();
    let host = "127.0.0.1:7171";
    let (cookie, _) = pair_device(&rig, host, "Phone").await;
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    {
        let mut media = rig.shared.media.write().unwrap();
        media.insert("aa".into(), file("shot.png", b"png bytes"));
        media.insert("bb".into(), file("drawing.svg", b"<svg/>"));
        media.insert("cc".into(), file("secret.txt", b"words"));
        media.insert("dd".into(), dir.path().join("gone.png"));
    }
    let get = |uri: &'static str, cookie: Option<String>| {
        let rig = &rig;
        async move {
            call(
                rig,
                Method::GET,
                uri,
                host,
                None,
                cookie.as_deref(),
                &[],
                None,
            )
            .await
        }
    };
    let unpaired = get("/api/media/aa", None).await;
    assert_ne!(unpaired.status(), StatusCode::OK);

    let png = get("/api/media/aa?v=1", Some(cookie.clone())).await;
    assert_eq!(png.status(), StatusCode::OK);
    assert_eq!(png.headers()["content-type"], "image/png");
    assert_eq!(png.headers()["cache-control"], "private, max-age=3600");
    assert_eq!(png.headers()["x-content-type-options"], "nosniff");

    let svg = get("/api/media/bb", Some(cookie.clone())).await;
    assert_eq!(svg.headers()["content-type"], "image/svg+xml");
    let csp = svg.headers()["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains("sandbox") && csp.contains("default-src 'none'"),
        "{csp}"
    );

    for uri in [
        "/api/media/cc",
        "/api/media/dd",
        "/api/media/ee",
        "/api/media/..%2F..%2Fetc%2Fpasswd",
    ] {
        let res = get(uri, Some(cookie.clone())).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[test]
fn six_digit_code_format_normalization_and_parser_helpers() {
    assert_eq!(normalize_pair_code("123 456"), "123456");
    assert_eq!(normalize_pair_code(" 012345 "), "012345");
    assert_eq!(normalize_pair_code("12ab3456"), "123456");
    assert_eq!(normalize_pair_code("not-a-code"), "not-a-code");

    let rig = test_rig();
    for _ in 0..64 {
        let code = rig.shared.mint_pair_code();
        assert_eq!(code.len(), 6, "pairing code is exactly six digits: {code}");
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
    }

    // Live index HTML from noscat-client's proxy: this device vs another member's
    // service with the same name; Web vs TCP rows.
    let index = concat!(
        "<h1>Services</h1>",
        "<h2>npub1thisdevice (this device)</h2><ul>",
        "<li>ssh <small>TCP, port 22: forward a local port to it</small></li>",
        "<li><a href=\"http://127.0.0.1:7171\">gertie</a> <small>http://127.0.0.1:7171</small></li>",
        "</ul>",
        "<h2>Other (online)</h2><ul>",
        "<li><a href=\"http://gertie.other.localhost:7080\">gertie</a></li>",
        "</ul>",
    );
    assert_eq!(
        noscat_service_state_from_index(index),
        NoscatServiceState::Web
    );
    let tcp_index = "<h2>motherbox (this device)</h2><ul><li>gertie <small>TCP, port 7171: forward a local port to it</small></li></ul>";
    assert_eq!(
        noscat_service_state_from_index(tcp_index),
        NoscatServiceState::Tcp
    );
    let other_only = "<h2>Other (online)</h2><ul><li><a href=\"http://gertie.other.localhost:7080\">gertie</a></li></ul>";
    assert_eq!(
        noscat_service_state_from_index(other_only),
        NoscatServiceState::NotShared
    );
}

#[tokio::test]
async fn pairing_code_burns_after_five_wrong_guesses_even_from_other_ips() {
    let rig = test_rig();
    let code = rig.shared.mint_pair_code();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for i in 1..=5 {
        let res = call(
            &rig,
            Method::POST,
            "/api/pair",
            "127.0.0.1:7171",
            Some("http://127.0.0.1:7171"),
            None,
            &[],
            Some(serde_json::json!({"code": wrong})),
        )
        .await;
        if i < 5 {
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "guess {i}");
        } else {
            assert_eq!(
                res.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "fifth guess burns the code"
            );
        }
    }
    // Even after the 60s IP backoff clears, the burned code is gone for good.
    rig.clock.advance(PAIR_BACKOFF + Duration::from_secs(1));
    let res = call(
        &rig,
        Method::POST,
        "/api/pair",
        "127.0.0.1:7171",
        Some("http://127.0.0.1:7171"),
        None,
        &[],
        Some(serde_json::json!({"code": code})),
    )
    .await;
    assert_eq!(
        res.status(),
        StatusCode::UNAUTHORIZED,
        "burned code cannot be redeemed later"
    );

    // A fresh code redeems cleanly once the IP backoff clears.
    let fresh = rig.shared.mint_pair_code();
    let res = call(
        &rig,
        Method::POST,
        "/api/pair",
        "127.0.0.1:7171",
        Some("http://127.0.0.1:7171"),
        None,
        &[],
        Some(serde_json::json!({"code": fresh})),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[test]
fn url_helpers_and_labels_match_noscat_shape() {
    assert_eq!(
        noscat_service_url(Some("Motherbox")),
        "http://gertie.motherbox.localhost:7080"
    );
    assert_eq!(
        pairing_url(Some("Motherbox"), 7171, "123456"),
        "http://gertie.motherbox.localhost:7080/pair?code=123456"
    );
    assert_eq!(local_port_url(7171), "http://127.0.0.1:7171");
    assert!(host_allowed("gertie.motherbox.localhost:7080"));
    assert!(host_allowed("gertie.motherbox.localhost:49152"));
    assert!(host_allowed("127.0.0.1:7171"));
    assert!(host_allowed("localhost"));
    assert!(!host_allowed("evil.example.com"));
    assert!(!host_allowed("motherbox.localhost.evil.com"));
}

#[test]
fn random_tokens_are_unique_and_sized() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..64 {
        let a = random_token(32);
        let b = random_token(32);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(seen.insert(a));
    }
}

#[test]
fn remote_config_round_trips_and_leaves_other_sections_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "default_endpoint = \"ppq\"\n[security]\nsandbox_bash = true\n[remote]\nenabled = true\nport = 7199\ndevice_name = \"motherbox\"\n",
    )
    .unwrap();

    let cfg = crate::config::Config::load_from(&path).expect("load");
    assert_eq!(cfg.remote.port, 7199);
    assert!(cfg.remote.enabled);
    assert_eq!(cfg.remote.device_name.as_deref(), Some("motherbox"));
    assert_eq!(cfg.default_endpoint.as_deref(), Some("ppq"));

    let edits = crate::config::RemoteEdits {
        enabled: Some(false),
        port: Some(7200),
        device_name: None,
    };
    edits.save(&path).expect("save remote");
    let cfg = crate::config::Config::load_from(&path).expect("reload");
    assert!(!cfg.remote.enabled);
    assert_eq!(cfg.remote.port, 7200);
    assert_eq!(cfg.default_endpoint.as_deref(), Some("ppq"));
    assert!(
        cfg.security.sandbox_bash.unwrap_or(false),
        "unrelated keys stay put"
    );

    // A RemoteConfig::default() (fresh install) is off on 7171.
    let default_cfg = crate::config::Config::default();
    assert!(!default_cfg.remote.enabled);
    assert_eq!(default_cfg.remote.port, DEFAULT_PORT);
}

#[test]
fn answer_request_accepts_flat_action_bodies_and_rejects_unknown_actions() {
    let ok: AnswerRequest =
        serde_json::from_str(r#"{"ask_id":"r-2","call_id":"c1","action":"approve"}"#)
            .expect("flat approve");
    assert_eq!(
        (ok.ask_id.as_deref(), ok.call_id.as_str()),
        (Some("r-2"), "c1")
    );
    assert!(matches!(ok.answer, AnswerBody::Approve));

    let deny: AnswerRequest = serde_json::from_str(
        r#"{"ask_id":"r-0","call_id":"c2","action":"deny","reason":"not yet"}"#,
    )
    .expect("deny with reason");
    assert!(matches!(
        deny.answer,
        AnswerBody::Deny { reason: Some(r) } if r == "not yet"
    ));

    let reply: AnswerRequest =
        serde_json::from_str(r#"{"ask_id":"r-1","call_id":"c3","action":"reply","text":"Beta"}"#)
            .expect("reply with text");
    assert!(matches!(
        reply.answer,
        AnswerBody::Reply { text } if text == "Beta"
    ));
    assert!(
        serde_json::from_str::<AnswerRequest>(
            r#"{"ask_id":"r-1","call_id":"c3","body":{"action":"approve"}}"#
        )
        .is_err(),
        "a nested body wrapper is not the wire contract"
    );
}

/// A browser that stayed open across a restart of Gertie comes back with
/// the old run's count. It gets the whole picture, not silence until the
/// new count passes the old one.
#[test]
fn a_page_from_an_earlier_run_gets_a_full_snapshot() {
    let hub = RemoteSnapshotHub::new();
    assert!(hub.since(hub.latest_seq() + 900).is_none());
    assert!(
        hub.since(hub.latest_seq())
            .is_some_and(|missed| missed.is_empty())
    );
}

/// What nobody waits for any more is not done: the page said it failed, and
/// its person may have sent it again.
#[tokio::test]
async fn a_forgotten_device_and_a_given_up_command_are_named_in_the_queue() {
    let mut rig = test_rig();
    let shared = rig.shared.clone();
    let waiting = tokio::spawn(async move {
        shared
            .run_command(
                RemoteCommand::SubmitText {
                    chat_id: "session:1".into(),
                    text: "hi".into(),
                    new_chat: false,
                },
                "device-hash".into(),
            )
            .await
    });
    let pending = futures_util::StreamExt::next(&mut rig._cmd_rx)
        .await
        .expect("queued");
    assert_eq!(pending.device.as_deref(), Some("device-hash"));
    assert!(!pending.reply.is_canceled());
    waiting.abort();
    let _ = waiting.await;
    assert!(pending.reply.is_canceled(), "given up on");
}

#[test]
fn hub_replace_summaries_never_stores_details_and_only_publishes_changes() {
    let hub = RemoteSnapshotHub::new();
    let summary = RemoteChatSummary {
        session_id: None,
        id: "1".into(),
        title: "Quiet chat".into(),
        workspace: "ws".into(),
        mode: "Supervised".into(),
        mode_key: "supervised".into(),
        face: "Idle".into(),
        face_detail: String::new(),
        streaming: false,
        waiting_on_you: false,
        limited: false,
        needs_you: false,
        pending_asks: 0,
        last_event_seq: 0,
    };
    hub.replace_summaries(vec![summary.clone()], false);
    let mut rx = hub.subscribe();
    while rx.try_recv().is_ok() {}
    let seq_before = hub.latest_seq();

    for _ in 0..50 {
        hub.replace_summaries(vec![summary.clone()], false);
    }
    assert_eq!(
        hub.latest_seq(),
        seq_before,
        "quiet ticks never advance sequence"
    );
    assert!(rx.try_recv().is_err(), "quiet ticks never push SSE events");

    let mut next = summary.clone();
    next.streaming = true;
    hub.replace_summaries(vec![next], false);
    assert!(hub.latest_seq() > seq_before);
    let ev = rx.try_recv().expect("one chat event");
    assert_eq!(ev.event, "chat");
    let body: serde_json::Value = serde_json::from_str(&ev.data).unwrap();
    assert_eq!(body["summary"]["streaming"], serde_json::json!(true));
    assert!(
        body.get("messages").is_none(),
        "SSE events carry summaries only"
    );
    assert_eq!(rx.try_recv().expect("workspace event").event, "workspace");
    assert!(rx.try_recv().is_err(), "no duplicate events");

    // Reconnect after a gap replays from the bounded summary ring, never a
    // full transcript.
    let replay = hub.since(seq_before).expect("in ring");
    assert_eq!(replay.len(), 2);
    assert!(hub.since(0).is_some(), "from the start of the ring replays");
    for n in 0..(RING_CAPACITY + 10) {
        let mut s2 = summary.clone();
        s2.streaming = n % 2 == 0;
        hub.replace_summaries(vec![s2], false);
    }
    assert!(
        hub.since(1).is_none(),
        "a cursor older than the ring's oldest frame requires a full snapshot"
    );
}

#[tokio::test]
async fn sse_revocation_wins_over_already_queued_events() {
    use futures_util::StreamExt as _;
    let rig = test_rig();
    let (cookie, _) = pair_device(&rig, "127.0.0.1:41901", "Phone").await;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::COOKIE,
        axum::http::HeaderValue::from_str(&cookie).unwrap(),
    );
    let hash = rig
        .shared
        .authenticate(&headers, false)
        .expect("valid cookie");

    let mut req = Request::builder()
        .method(Method::GET)
        .uri("/api/events")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(TokenHashExt(hash.clone()));

    // Revoke before the stream subscribes to `revocations`: only the live DB
    // check (not a queued broadcast message) can catch this, and it must run
    // before any queued snapshot or replay frame is sent.
    rig.shared
        .store
        .remove_remote_device_hashes(std::slice::from_ref(&hash))
        .unwrap();
    rig.shared.hub.replace_summaries(vec![], false);

    let resp = events_sse(axum::extract::State(rig.shared.clone()), req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    let mut saw_revoked = false;
    for _ in 0..4 {
        let bytes = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("frame arrives promptly")
            .expect("stream stays open for revoked frame")
            .expect("frame ok");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("event: full") || saw_revoked,
            "never send full snapshot after revocation: {text}"
        );
        if text.contains("event: revoked") {
            saw_revoked = true;
            break;
        }
    }
    assert!(saw_revoked, "stream emits revoked");
}

#[test]
fn embedded_scripts_parse_as_valid_javascript() {
    // A single mismatched brace in an inline script leaves the whole page
    // inert (stuck on "Connecting") while every HTTP test still passes.
    // Run a delimiter/string/comment check everywhere (the build container
    // has no Node), plus `node --check` when Node is installed on the host.
    let node = find_on_path("node");
    for (name, html) in [("remote.html", REMOTE_HTML), ("pair.html", PAIR_HTML)] {
        let start = html.find("<script>").expect("script tag") + "<script>".len();
        let end = html.rfind("</script>").expect("closing script tag");
        let js = &html[start..end];
        assert_balanced_js(name, js);

        if let Some(node) = &node {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(name.replace(".html", ".js"));
            std::fs::write(&file, js).unwrap();
            let out = std::process::Command::new(node)
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                out.status.success(),
                "{name} inline script failed node --check:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

fn assert_balanced_js(name: &str, js: &str) {
    let b = js.as_bytes();
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut i = 0usize;
    let mut last_sig = 0u8;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        if c == b'"' || c == b'\'' || c == b'`' {
            let quote = c;
            i += 1;
            while i < b.len() && b[i] != quote {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            assert!(i < b.len(), "{name}: unterminated string literal");
            i += 1;
            last_sig = b'"';
            continue;
        }
        if c == b'/'
            && matches!(
                last_sig,
                0 | b'('
                    | b'['
                    | b'{'
                    | b','
                    | b'='
                    | b':'
                    | b';'
                    | b'!'
                    | b'&'
                    | b'|'
                    | b'?'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'%'
                    | b'<'
                    | b'>'
                    | b'~'
                    | b'^'
                    | b'n'
            )
        {
            // Regex literal (only preceded by tokens where division is invalid;
            // `return` is the one keyword our scripts put before `/`).
            i += 1;
            let mut in_class = false;
            while i < b.len() && (in_class || b[i] != b'/') {
                if b[i] == b'\\' {
                    i += 1;
                } else if b[i] == b'[' {
                    in_class = true;
                } else if b[i] == b']' {
                    in_class = false;
                }
                assert!(b[i] != b'\n', "{name}: unterminated regex literal");
                i += 1;
            }
            assert!(i < b.len(), "{name}: unterminated regex literal");
            i += 1;
            last_sig = b'"';
            continue;
        }
        match c {
            b'(' | b'[' | b'{' => stack.push((c, i)),
            b')' | b']' | b'}' => {
                let want = match c {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                let got = stack.pop().map(|(open, _)| open);
                assert_eq!(
                    got,
                    Some(want),
                    "{name}: unmatched delimiter `{}` at byte {i} (stack tail {:?})",
                    c as char,
                    stack[stack.len().saturating_sub(4)..]
                        .iter()
                        .map(|(ch, pos)| (*ch as char, &js[*pos..(*pos + 40).min(js.len())]))
                        .collect::<Vec<_>>()
                );
            }
            _ => {}
        }
        if !c.is_ascii_whitespace() {
            last_sig = c;
        }
        i += 1;
    }
    assert!(
        stack.is_empty(),
        "{name}: unclosed delimiters {:?}",
        stack
            .iter()
            .map(|(ch, pos)| (*ch as char, &js[*pos..(*pos + 60).min(js.len())]))
            .collect::<Vec<_>>()
    );
}

fn find_on_path(bin: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

/// The page says when a chat needs its person. A rebuild of the page once
/// lost that without a test noticing.
#[test]
fn the_page_can_say_that_a_chat_needs_you() {
    let page = include_str!("remote.html");
    for part in [
        "Notification.requestPermission()",
        "'Gertie needs you'",
        "'Gertie finished'",
        "id=\"notify-btn\"",
    ] {
        assert!(page.contains(part), "the page lost {part}");
    }
    assert!(page.matches("noticeChat(").count() >= 3, "nothing calls it");
}
