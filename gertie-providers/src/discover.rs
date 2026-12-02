//! Finding local models and the context window they run with (#68).
//!
//! Three things, all on request and all small:
//! - [`scan`]: the usual ports of local model servers on 127.0.0.1, and
//!   the models each lists. Nothing else is contacted, no key is sent.
//! - [`list_models`]: an endpoint's `/models`, with its key, to its own
//!   host only (redirects are never followed).
//! - [`detect_window`]: the context the server actually loaded the
//!   model with, where the server reports it. A model's advertised
//!   maximum is labeled as such and never used as the window.
//!
//! Everything a server returns is untrusted: bodies are capped, ids are
//! cleaned and capped, and nothing is followed anywhere.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The ports local servers listen on by default. A port proves nothing
/// about what answers it: the name is only ever shown as "the port X
/// uses by default".
pub const LOCAL_PORTS: [(u16, &str); 5] = [
    (11434, "Ollama"),
    (1234, "LM Studio"),
    (8080, "llama.cpp"),
    (8000, "vLLM"),
    (1337, "Atomic Chat"),
];

/// The most a response may be: a model list or a props object.
const BODY_CAP: u64 = 512 * 1024;
/// The most model ids one server's list contributes.
const MODELS_CAP: usize = 200;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const TIMEOUT: Duration = Duration::from_millis(1_500);

/// A server the scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// What to put in the endpoint's base url: `http://127.0.0.1:PORT/v1`.
    pub base_url: String,
    pub port: u16,
    /// Whose default port this is, for the label only.
    pub usual: &'static str,
    /// The server, when its own response says what it is.
    pub server: Option<&'static str>,
    /// The models it lists; empty when it has none loaded.
    pub models: Vec<String>,
}

/// The context window an endpoint runs with, as far as it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// The context the server loaded the model with: what a request
    /// can use. The only kind compaction runs on.
    Loaded(u64),
    /// The model's advertised maximum. Shown, never used: the server
    /// may well have loaded less.
    Advertised(u64),
    Unknown,
}

/// A client that only talks to the address it is given: no proxy (a
/// proxy would see the request), no redirects (a key or a scan could
/// be bounced elsewhere), short timeouts (a closed or stuck port costs
/// a moment, not a frozen form).
fn client() -> Option<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .build()
        .ok()
}

/// GETs (or POSTs, with a JSON body) one URL and reads at most
/// `BODY_CAP` of a successful answer as JSON.
fn fetch(
    client: &reqwest::blocking::Client,
    url: &str,
    key: Option<&str>,
    post: Option<serde_json::Value>,
) -> Option<(serde_json::Value, Option<String>)> {
    let mut request = match post {
        Some(body) => client.post(url).json(&body),
        None => client.get(url),
    };
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let server = response
        .headers()
        .get(reqwest::header::SERVER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut body = Vec::new();
    response.take(BODY_CAP).read_to_end(&mut body).ok()?;
    serde_json::from_slice(&body)
        .ok()
        .map(|value| (value, server))
}

/// A model id fit to show and save: printable, trimmed, capped.
fn clean(id: &str) -> Option<String> {
    let id: String = id.chars().filter(|c| !c.is_control()).take(200).collect();
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The ids in an OpenAI-style `/models` answer.
fn model_ids(value: &serde_json::Value) -> Vec<String> {
    let mut ids: Vec<String> = value["data"]
        .as_array()
        .map(|data| {
            data.iter()
                .filter_map(|model| model["id"].as_str().and_then(clean))
                .collect()
        })
        .unwrap_or_default();
    ids.dedup();
    ids.truncate(MODELS_CAP);
    ids
}

/// Which server answered, from what it said about itself: llama.cpp's
/// Server header and `owned_by`, vLLM's `owned_by`.
fn identify(value: &serde_json::Value, server_header: Option<&str>) -> Option<&'static str> {
    if server_header.is_some_and(|server| server.to_lowercase().contains("llama.cpp")) {
        return Some("llama.cpp");
    }
    let owners: Vec<&str> = value["data"]
        .as_array()
        .map(|data| {
            data.iter()
                .filter_map(|model| model["owned_by"].as_str())
                .collect()
        })
        .unwrap_or_default();
    if owners.contains(&"llamacpp") {
        Some("llama.cpp")
    } else if owners.contains(&"vllm") {
        Some("vLLM")
    } else {
        None
    }
}

/// Checks each usual port on 127.0.0.1, all at once, and returns the
/// ones that answered like a model server. Sends no key.
pub fn scan() -> Vec<Found> {
    scan_ports(&LOCAL_PORTS)
}

/// [`scan`] over the given ports (tests point it at fake servers).
pub fn scan_ports(ports: &[(u16, &'static str)]) -> Vec<Found> {
    let Some(client) = client() else {
        return Vec::new();
    };
    std::thread::scope(|scope| {
        let probes: Vec<_> = ports
            .iter()
            .map(|&(port, usual)| {
                let client = client.clone();
                scope.spawn(move || {
                    let base_url = format!("http://127.0.0.1:{port}/v1");
                    let (value, server) =
                        fetch(&client, &format!("{base_url}/models"), None, None)?;
                    // An answer without a data list is something else
                    // listening on the port.
                    value["data"].as_array()?;
                    Some(Found {
                        server: identify(&value, server.as_deref()),
                        models: model_ids(&value),
                        base_url,
                        port,
                        usual,
                    })
                })
            })
            .collect();
        probes
            .into_iter()
            .filter_map(|probe| probe.join().ok().flatten())
            .collect()
    })
}

/// The models an endpoint lists, asked with its key. The key goes to
/// that host and nowhere else: a redirect is an error, not a hop.
pub fn list_models(base_url: &str, key: Option<&str>) -> Result<Vec<String>, String> {
    let client = client().ok_or("could not start an HTTP client")?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let parsed = reqwest::Url::parse(&url).map_err(|error| format!("{url}: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{base_url} is not an http(s) address"));
    }
    let mut request = client.get(parsed);
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .map_err(|error| format!("no answer from {base_url}: {error}"))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(format!("{base_url} redirected; Gertie doesn't follow it"));
    }
    if !status.is_success() {
        return Err(format!("{base_url} answered {status}"));
    }
    let mut body = Vec::new();
    response
        .take(BODY_CAP)
        .read_to_end(&mut body)
        .map_err(|error| error.to_string())?;
    let value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| format!("{base_url} sent no model list"))?;
    Ok(model_ids(&value))
}

/// Whether automatic detection may ask this host: this machine or the
/// local network, where model servers run. A cloud API is never
/// probed for paths it doesn't have.
pub fn is_local(base_url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
    else {
        return false;
    };
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => host == "localhost" || host.ends_with(".local"),
    }
}

/// The window the server reports for `model`: the loaded context where
/// the server says it (llama.cpp's `/props`, Ollama's `/api/ps`, LM
/// Studio's `loaded_context_length`, vLLM's `max_model_len`), else an
/// advertised maximum, else unknown. Asks only `base_url`'s host.
pub fn detect_window(base_url: &str, model: &str, key: Option<&str>) -> Window {
    let Some(client) = client() else {
        return Window::Unknown;
    };
    let base = base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let mut advertised: Option<u64> = None;
    let number = |value: &serde_json::Value| value.as_u64().filter(|n| *n > 0);

    // The model list: vLLM's max_model_len is the length the engine
    // runs with; anyone's context_length is a model maximum.
    if let Some((value, _)) = fetch(&client, &format!("{base}/models"), key, None)
        && let Some(entry) = value["data"]
            .as_array()
            .and_then(|data| data.iter().find(|entry| entry["id"] == model))
    {
        if entry["owned_by"] == "vllm"
            && let Some(window) = number(&entry["max_model_len"])
        {
            return Window::Loaded(window);
        }
        advertised = advertised.or_else(|| number(&entry["context_length"]));
        advertised = advertised.or_else(|| number(&entry["meta"]["n_ctx_train"]));
    }
    // llama.cpp: the slot's context, what one request gets.
    if let Some((value, _)) = fetch(&client, &format!("{root}/props"), key, None)
        && let Some(window) = number(&value["default_generation_settings"]["n_ctx"])
            .or_else(|| number(&value["n_ctx"]))
    {
        return Window::Loaded(window);
    }
    // Ollama: the running model's context, then the model's maximum.
    if let Some((value, _)) = fetch(&client, &format!("{root}/api/ps"), key, None) {
        let same = |name: &str| {
            name == model
                || name.strip_suffix(":latest") == Some(model)
                || model.strip_suffix(":latest") == Some(name)
        };
        if let Some(window) = value["models"].as_array().and_then(|models| {
            models
                .iter()
                .find(|entry| {
                    entry["name"].as_str().is_some_and(same)
                        || entry["model"].as_str().is_some_and(same)
                })
                .and_then(|entry| number(&entry["context_length"]))
        }) {
            return Window::Loaded(window);
        }
        if let Some((shown, _)) = fetch(
            &client,
            &format!("{root}/api/show"),
            key,
            Some(serde_json::json!({ "model": model })),
        ) {
            advertised = advertised.or_else(|| {
                shown["model_info"].as_object().and_then(|info| {
                    info.iter()
                        .find(|(name, _)| name.ends_with(".context_length"))
                        .and_then(|(_, value)| number(value))
                })
            });
        }
    }
    // LM Studio: loaded_context_length while the model is loaded.
    if let Some((value, _)) = fetch(
        &client,
        &format!("{root}/api/v0/models/{}", url_segment(model)),
        key,
        None,
    ) {
        if let Some(window) = number(&value["loaded_context_length"]) {
            return Window::Loaded(window);
        }
        advertised = advertised.or_else(|| number(&value["max_context_length"]));
    }
    advertised.map_or(Window::Unknown, Window::Advertised)
}

/// A model id as one path segment.
fn url_segment(model: &str) -> String {
    model
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Detected windows for this run, by (base url, model). Never saved: a
/// different model or server is a different key, and a value older
/// than [`FRESH_FOR`] is checked again.
static DETECTED: Mutex<Option<Detections>> = Mutex::new(None);

/// (base url, model) → what was detected, and when.
type Detections = HashMap<(String, String), (Window, Instant)>;

/// How long a detection stands before the next turn checks again.
pub const FRESH_FOR: Duration = Duration::from_secs(300);

/// The last detection for this endpoint, if any, however old.
pub fn detected(base_url: &str, model: &str) -> Option<Window> {
    DETECTED
        .lock()
        .ok()?
        .as_ref()?
        .get(&(base_url.to_string(), model.to_string()))
        .map(|(window, _)| *window)
}

/// Whether this endpoint's detection is missing or stale.
pub fn needs_detection(base_url: &str, model: &str) -> bool {
    DETECTED.lock().ok().is_none_or(|guard| {
        guard
            .as_ref()
            .and_then(|map| map.get(&(base_url.to_string(), model.to_string())))
            .is_none_or(|(_, at)| at.elapsed() > FRESH_FOR)
    })
}

/// Detects and remembers this endpoint's window for the run.
pub fn detect_and_remember(base_url: &str, model: &str, key: Option<&str>) -> Window {
    let window = detect_window(base_url, model, key);
    remember(base_url, model, window);
    window
}

pub(crate) fn remember(base_url: &str, model: &str, window: Window) {
    if let Ok(mut guard) = DETECTED.lock() {
        guard.get_or_insert_with(HashMap::new).insert(
            (base_url.to_string(), model.to_string()),
            (window, Instant::now()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A server that answers each request by path, and records every
    /// request's head.
    struct Paths {
        port: u16,
        heads: Arc<Mutex<Vec<String>>>,
    }

    fn serve(routes: Vec<(&'static str, String)>) -> Paths {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { break };
                let mut buffer = [0u8; 8192];
                let read = socket.read(&mut buffer).unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..read]).to_string();
                seen.lock().unwrap().push(head.clone());
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let response = routes
                    .iter()
                    .find(|(route, _)| path == *route)
                    .map(|(_, response)| response.clone())
                    .unwrap_or_else(|| raw("404 Not Found", "", "{}"));
                let _ = socket.write_all(response.as_bytes());
            }
        });
        Paths { port, heads }
    }

    fn raw(status: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn ok(body: &str) -> String {
        raw("200 OK", "", body)
    }

    /// A port nothing listens on.
    fn closed_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn the_scan_finds_servers_their_models_and_sends_no_key() {
        let llama = serve(vec![(
            "/v1/models",
            raw(
                "200 OK",
                "server: llama.cpp\r\n",
                r#"{"object":"list","data":[{"id":"qwen3-8b","owned_by":"llamacpp"}]}"#,
            ),
        )]);
        let empty = serve(vec![("/v1/models", ok(r#"{"object":"list","data":[]}"#))]);
        let found = scan_ports(&[(llama.port, "llama.cpp"), (empty.port, "Ollama")]);

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].server, Some("llama.cpp"));
        assert_eq!(found[0].models, vec!["qwen3-8b".to_string()]);
        assert_eq!(
            found[0].base_url,
            format!("http://127.0.0.1:{}/v1", llama.port)
        );
        // A server with nothing loaded is still found, and unnamed:
        // its port alone proves nothing.
        assert_eq!(found[1].server, None);
        assert!(found[1].models.is_empty());
        for head in llama
            .heads
            .lock()
            .unwrap()
            .iter()
            .chain(empty.heads.lock().unwrap().iter())
        {
            assert!(!head.to_lowercase().contains("authorization"), "{head}");
        }
    }

    #[test]
    fn closed_slow_and_strange_ports_are_skipped_quickly() {
        // Slow: accepts, never answers.
        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_port = slow.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let held: Vec<_> = slow.incoming().take(2).collect();
            std::thread::sleep(Duration::from_secs(10));
            drop(held);
        });
        let garbage = serve(vec![("/v1/models", ok("<html>a router page</html>"))]);
        let not_models = serve(vec![("/v1/models", ok(r#"{"status":"ok"}"#))]);
        let huge = serve(vec![(
            "/v1/models",
            ok(&format!(
                r#"{{"data":[{{"id":"{}"}}]}}"#,
                "x".repeat(BODY_CAP as usize)
            )),
        )]);
        let started = Instant::now();
        let found = scan_ports(&[
            (closed_port(), "Ollama"),
            (slow_port, "vLLM"),
            (garbage.port, "LM Studio"),
            (not_models.port, "llama.cpp"),
            (huge.port, "Atomic Chat"),
        ]);
        assert!(found.is_empty(), "{found:?}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_redirect_is_never_followed_with_or_without_a_key() {
        let elsewhere = serve(vec![("/v1/models", ok(r#"{"data":[{"id":"m"}]}"#))]);
        let bouncer = serve(vec![(
            "/v1/models",
            raw(
                "302 Found",
                &format!(
                    "location: http://127.0.0.1:{}/v1/models\r\n",
                    elsewhere.port
                ),
                "",
            ),
        )]);
        assert!(scan_ports(&[(bouncer.port, "Ollama")]).is_empty());
        let listed = list_models(
            &format!("http://127.0.0.1:{}/v1", bouncer.port),
            Some("sk-secret"),
        );
        assert!(listed.unwrap_err().contains("redirected"));
        assert!(
            elsewhere.heads.lock().unwrap().is_empty(),
            "nothing reached the target"
        );
    }

    #[test]
    fn listing_models_sends_the_key_to_that_host() {
        let server = serve(vec![(
            "/v1/models",
            ok(r#"{"data":[{"id":"b"},{"id":"a\u0007"},{"id":""},{"id":42}]}"#),
        )]);
        let models = list_models(
            &format!("http://127.0.0.1:{}/v1/", server.port),
            Some("sk-1"),
        );
        assert_eq!(models.unwrap(), vec!["b".to_string(), "a".to_string()]);
        let heads = server.heads.lock().unwrap();
        assert!(
            heads[0]
                .to_lowercase()
                .contains("authorization: bearer sk-1")
        );
        assert!(list_models("file:///etc/passwd", None).is_err());
    }

    #[test]
    fn each_servers_loaded_window_is_detected() {
        let llama = serve(vec![(
            "/props",
            ok(r#"{"default_generation_settings":{"n_ctx":8192},"total_slots":1}"#),
        )]);
        assert_eq!(
            detect_window(&format!("http://127.0.0.1:{}/v1", llama.port), "m", None),
            Window::Loaded(8192)
        );
        let ollama = serve(vec![
            (
                "/api/ps",
                ok(
                    r#"{"models":[{"name":"llama3.1:latest","model":"llama3.1:latest","context_length":4096}]}"#,
                ),
            ),
            (
                "/api/show",
                ok(r#"{"model_info":{"llama.context_length":131072}}"#),
            ),
        ]);
        assert_eq!(
            detect_window(
                &format!("http://127.0.0.1:{}/v1", ollama.port),
                "llama3.1",
                None
            ),
            Window::Loaded(4096)
        );
        let lmstudio = serve(vec![(
            "/api/v0/models/qwen%2Fqwen3-8b",
            ok(
                r#"{"id":"qwen/qwen3-8b","state":"loaded","max_context_length":32768,"loaded_context_length":16384}"#,
            ),
        )]);
        assert_eq!(
            detect_window(
                &format!("http://127.0.0.1:{}/v1", lmstudio.port),
                "qwen/qwen3-8b",
                None
            ),
            Window::Loaded(16384)
        );
        let vllm = serve(vec![(
            "/v1/models",
            ok(r#"{"data":[{"id":"m","owned_by":"vllm","max_model_len":32768}]}"#),
        )]);
        assert_eq!(
            detect_window(&format!("http://127.0.0.1:{}/v1", vllm.port), "m", None),
            Window::Loaded(32768)
        );
    }

    /// A maximum alone is labeled, never loaded: Ollama's model info
    /// when the model isn't running, LM Studio's when it isn't loaded.
    #[test]
    fn an_advertised_maximum_is_never_the_loaded_window() {
        let ollama = serve(vec![
            ("/api/ps", ok(r#"{"models":[]}"#)),
            (
                "/api/show",
                ok(r#"{"model_info":{"qwen3.context_length":40960}}"#),
            ),
        ]);
        assert_eq!(
            detect_window(
                &format!("http://127.0.0.1:{}/v1", ollama.port),
                "qwen3",
                None
            ),
            Window::Advertised(40960)
        );
        let nothing = serve(vec![]);
        assert_eq!(
            detect_window(&format!("http://127.0.0.1:{}/v1", nothing.port), "m", None),
            Window::Unknown
        );
        assert_eq!(
            detect_window(&format!("http://127.0.0.1:{}/v1", closed_port()), "m", None),
            Window::Unknown
        );
    }

    #[test]
    fn only_local_hosts_are_detected_automatically() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:11434/v1",
            "http://192.168.1.20:8000/v1",
            "http://gpu-box.local:1234/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(is_local(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "https://openrouter.ai/api/v1",
            "not a url",
        ] {
            assert!(!is_local(url), "{url}");
        }
    }
}
