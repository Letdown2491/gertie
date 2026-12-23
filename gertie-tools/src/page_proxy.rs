//! The only way out for a mockup's browser (2.6.0 audit). The DevTools
//! gate sees the page's own requests, but not a preconnect, a worker's
//! socket, or a frame that runs in another process. So the browser is
//! told to use this proxy for everything, and what may be reached is
//! decided where the connection is made: the address checked is the
//! address dialed, so a name can't change its answer in between.
//!
//! It lives as long as one render, listens on this machine only, and
//! speaks the two forms a browser uses: `CONNECT host:port` and a
//! request with an absolute URL.

use crate::screenshot::Reach;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// The most of a request's head that is read.
const MAX_HEAD: usize = 64 * 1024;

/// Connections at once; a page asking for more waits its turn by
/// failing. Each is two threads.
const MAX_OPEN: usize = 128;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Longer than any render: a dead peer can't hold a thread for good.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct PageProxy {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl PageProxy {
    pub(crate) fn start(reach: Reach) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let open = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                if open.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN {
                    open.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let open = open.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, reach);
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Ok(Self { address, stop })
    }

    /// The flags that leave a browser no other way out: loopback goes
    /// through the proxy too, names are never looked up by the browser,
    /// and nothing speaks UDP around it.
    pub(crate) fn browser_flags(&self) -> [String; 6] {
        [
            format!("--proxy-server=http://{}", self.address),
            "--proxy-bypass-list=<-loopback>".into(),
            "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1".into(),
            // The flag was renamed, and a browser ignores the name it
            // doesn't know.
            "--webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
            "--disable-quic".into(),
        ]
    }
}

impl Drop for PageProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept, which then sees the flag.
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
    }
}

fn serve(mut browser: TcpStream, reach: Reach) -> std::io::Result<()> {
    browser.set_read_timeout(Some(IDLE_TIMEOUT))?;
    browser.set_write_timeout(Some(IDLE_TIMEOUT))?;
    let Some((head, rest)) = read_head(&mut browser)? else {
        return Ok(());
    };
    let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let Some(request) = Request::parse(&head) else {
        return browser.write_all(refused);
    };
    let Some(mut site) = dial(&request.host, request.port, reach) else {
        return browser.write_all(refused);
    };
    site.set_read_timeout(Some(IDLE_TIMEOUT))?;
    site.set_write_timeout(Some(IDLE_TIMEOUT))?;
    match request.forward {
        Some(head) => site.write_all(&head)?,
        None => browser.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?,
    }
    site.write_all(&rest)?;
    let (mut from_browser, mut to_site) = (browser.try_clone()?, site.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_browser, &mut to_site);
        let _ = to_site.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut site, &mut browser);
    // The site is done: the browser's side ends too, and the thread
    // reading it with it.
    let _ = browser.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// The request's head, and what came after it. None when the browser
/// hung up first or sent no end in time.
fn read_head(stream: &mut TcpStream) -> std::io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        // The end may straddle two reads.
        let from = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(at) = bytes[from..].windows(4).position(|end| end == b"\r\n\r\n") {
            let rest = bytes.split_off(from + at + 4);
            return Ok(Some((bytes, rest)));
        }
        if bytes.len() > MAX_HEAD {
            return Ok(None);
        }
    }
}

struct Request {
    host: String,
    port: u16,
    /// The head to send on, None for a tunnel.
    forward: Option<Vec<u8>>,
}

impl Request {
    fn parse(head: &[u8]) -> Option<Self> {
        let head = std::str::from_utf8(head).ok()?;
        let (line, headers) = head.split_once("\r\n")?;
        let mut words = line.split(' ');
        let (method, target) = (words.next()?, words.next()?);
        let tunnel = method == "CONNECT";
        let url = if tunnel {
            reqwest::Url::parse(&format!("https://{target}/"))
        } else {
            reqwest::Url::parse(target)
        }
        .ok()?;
        if !tunnel && url.scheme() != "http" {
            return None;
        }
        let forward = (!tunnel).then(|| {
            // One request a connection: the next may be for elsewhere,
            // and has to be checked again.
            let mut out = format!("{method} {}", url.path());
            if let Some(query) = url.query() {
                out.push_str(&format!("?{query}"));
            }
            out.push_str(" HTTP/1.1\r\n");
            for header in headers.split("\r\n").filter(|header| !header.is_empty()) {
                let name = header.split(':').next().unwrap_or("").trim();
                if !["connection", "proxy-connection", "keep-alive"]
                    .contains(&name.to_ascii_lowercase().as_str())
                {
                    out.push_str(header);
                    out.push_str("\r\n");
                }
            }
            out.push_str("Connection: close\r\n\r\n");
            out.into_bytes()
        });
        Some(Self {
            host: url.host_str()?.to_string(),
            port: url.port_or_known_default()?,
            forward,
        })
    }
}

/// Connects to `host` at an address the reach allows, None otherwise.
fn dial(host: &str, port: u16, reach: Reach) -> Option<TcpStream> {
    let Reach::Online { allow_private } = reach else {
        return None;
    };
    crate::web::checked_addresses(host, allow_private)
        .ok()?
        .into_iter()
        .find_map(|ip| TcpStream::connect_timeout(&SocketAddr::new(ip, port), DIAL_TIMEOUT).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: Reach = Reach::Online {
        allow_private: true,
    };

    /// A one-answer site, and what it was asked.
    fn site() -> (u16, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (head, _) = read_head(&mut stream).unwrap().unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .unwrap();
            String::from_utf8(head).unwrap()
        });
        (port, asked)
    }

    fn ask(proxy: &PageProxy, request: &str) -> String {
        let mut stream = TcpStream::connect(proxy.address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8(answer).unwrap()
    }

    #[test]
    fn it_forwards_requests_and_tunnels() {
        let proxy = PageProxy::start(PRIVATE).unwrap();
        let (port, asked) = site();
        let answer = ask(
            &proxy,
            &format!(
                "GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nHost: x\r\n\
                 Proxy-Connection: keep-alive\r\n\r\n"
            ),
        );
        assert!(answer.ends_with("hi"), "{answer}");
        assert_eq!(
            asked.join().unwrap(),
            "GET /a?b=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        );
        let (port, asked) = site();
        let answer = ask(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n"),
        );
        assert!(answer.starts_with("HTTP/1.1 200 Connection established"));
        assert!(answer.ends_with("hi"), "{answer}");
        assert!(asked.join().unwrap().starts_with("GET / "));
    }

    #[test]
    fn offline_reaches_nothing_and_online_nothing_private() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        for reach in [
            Reach::Offline,
            Reach::Online {
                allow_private: false,
            },
        ] {
            let proxy = PageProxy::start(reach).unwrap();
            for request in [
                format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\n\r\n"),
                format!("CONNECT localhost:{port} HTTP/1.1\r\n\r\n"),
                format!("CONNECT [::1]:{port} HTTP/1.1\r\n\r\n"),
                "GET ftp://1.1.1.1/ HTTP/1.1\r\n\r\n".into(),
                "nonsense\r\n\r\n".into(),
            ] {
                let answer = ask(&proxy, &request);
                assert!(answer.starts_with("HTTP/1.1 403"), "{request}: {answer}");
            }
        }
        assert!(listener.accept().is_err());
    }

    #[test]
    fn it_ends_with_its_render() {
        let proxy = PageProxy::start(PRIVATE).unwrap();
        let address = proxy.address;
        drop(proxy);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(address).is_ok() {
            assert!(std::time::Instant::now() < deadline, "still listening");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
