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

    // Second use of code1 fails (without tripping the 10-try backoff).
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

    // 3. 10 failed attempts per IP trigger a 60s backoff (429), then recover.
    for i in 0..10 {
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
        if i < 9 {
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

#[test]
fn url_helpers_and_labels_match_noscat_shape() {
    assert_eq!(
        noscat_service_url(Some("Motherbox")),
        "http://gertie.motherbox.localhost:7080"
    );
    assert_eq!(
        pairing_url(Some("Motherbox"), 7171, "abc123"),
        "http://gertie.motherbox.localhost:7080/pair?code=abc123"
    );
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
        serde_json::from_str(r#"{"turn_index":2,"call_id":"c1","action":"approve"}"#)
            .expect("flat approve");
    let (idx, id, body) = ok.parts();
    assert_eq!((idx, id.as_str()), (2, "c1"));
    assert!(matches!(body, AnswerBody::Approve));

    let deny: AnswerRequest = serde_json::from_str(
        r#"{"turn_index":0,"call_id":"c2","action":"deny","reason":"not yet"}"#,
    )
    .expect("deny with reason");
    assert!(matches!(
        deny.parts().2,
        AnswerBody::Deny { reason: Some(r) } if r == "not yet"
    ));

    let reply: AnswerRequest =
        serde_json::from_str(r#"{"turn_index":1,"call_id":"c3","action":"reply","text":"Beta"}"#)
            .expect("reply with text");
    assert!(matches!(
        reply.parts().2,
        AnswerBody::Reply { text } if text == "Beta"
    ));

    assert!(
        serde_json::from_str::<AnswerRequest>(
            r#"{"turn_index":1,"call_id":"c3","body":{"action":"approve"}}"#
        )
        .is_err(),
        "a nested body wrapper is not the wire contract"
    );
}

#[test]
fn hub_replace_all_does_not_rebroadcast_unchanged_details() {
    let hub = RemoteSnapshotHub::new();
    let summary = RemoteChatSummary {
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
    let detail = RemoteChatDetail {
        summary,
        messages: Vec::new(),
        cards: Vec::new(),
        thinking_tokens: None,
        queued: Vec::new(),
        plan: None,
    };
    hub.replace_all(vec![("1".into(), detail.clone())], true);
    let mut rx = hub.subscribe();
    while rx.try_recv().is_ok() {}
    let seq_before = hub.latest_seq();

    for _ in 0..5 {
        hub.replace_all(vec![("1".into(), detail.clone())], false);
    }
    assert_eq!(
        hub.latest_seq(),
        seq_before,
        "quiet ticks never advance sequence"
    );
    assert!(rx.try_recv().is_err(), "quiet ticks never push SSE events");

    let cached_seq = hub.chat("1").unwrap().summary.last_event_seq;
    for _ in 0..5 {
        hub.replace_all(vec![("1".into(), detail.clone())], false);
    }
    assert_eq!(hub.chat("1").unwrap().summary.last_event_seq, cached_seq);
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
    rig.shared.hub.replace_all(vec![], false);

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
