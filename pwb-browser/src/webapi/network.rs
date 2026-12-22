//! Background network operations: `fetch` (ureq) and `WebSocket` (tungstenite).
//!
//! Page scripts can call the underlying bindings directly, so every rule on
//! what a page may send, and where, is enforced here and in
//! [`egress`](crate::webapi::egress), not in the JS wrappers.

use crate::webapi::egress::NetPolicy;
use crate::webapi::state::{
    next_op_id, AsyncEvent, FetchResponse, WebApiState, WsEvent, WsOutbound,
};
use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{HeaderValue, ORIGIN};
use tungstenite::stream::MaybeTlsStream;
use url::Url;

/// What scripts see for any network failure. Blocked address, unknown name
/// and unreachable host must look alike, or pages could probe the local
/// network; the detail goes to stderr.
const NETWORK_ERROR: &str = "NetworkError: request failed";

/// How long a WebSocket server may take to answer the handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum concurrent WebSocket connections for one page.
const MAX_WS_SOCKETS: usize = 16;
/// Maximum queued outbound messages per connection.
const MAX_WS_OUTBOUND: usize = 256;
/// Maximum queued async events for one page.
const MAX_ASYNC_EVENTS: usize = 512;

fn push_event(queue: &Mutex<VecDeque<AsyncEvent>>, event: AsyncEvent) {
    let mut q = queue.lock().unwrap();
    if q.len() >= MAX_ASYNC_EVENTS {
        q.pop_front();
    }
    q.push_back(event);
}

fn push_ws_event(
    queue: &Mutex<VecDeque<AsyncEvent>>,
    cancel: Option<&AtomicBool>,
    event: AsyncEvent,
) {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return;
    }
    push_event(queue, event);
}

/// Removes a connection's bookkeeping when its thread exits.
struct WsCleanup {
    id: u64,
    active: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
    outbound: Arc<Mutex<HashMap<u64, VecDeque<WsOutbound>>>>,
}

impl Drop for WsCleanup {
    fn drop(&mut self) {
        self.active.lock().unwrap().remove(&self.id);
        self.outbound.lock().unwrap().remove(&self.id);
    }
}

fn network_error(detail: impl std::fmt::Display) -> String {
    eprintln!("page network request failed: {detail}");
    NETWORK_ERROR.to_string()
}

/// Parse a page-supplied URL and require one of `schemes`.
fn parse_url(url: &str, schemes: [&str; 2]) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(network_error)?;
    if !schemes.contains(&parsed.scheme()) {
        return Err(network_error(format!(
            "only {} and {} URLs are allowed, not {}:",
            schemes[0],
            schemes[1],
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// Headers that belong to the browser; page-supplied values are dropped.
fn is_forbidden_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "host"
            | "origin"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "cookie"
            | "upgrade"
            | "te"
            | "trailer"
            | "expect"
    ) || name.starts_with("proxy-")
        || name.starts_with("sec-")
}

/// A header name must be an RFC 9110 token and a value printable ASCII or tab.
fn is_valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        && value
            .bytes()
            .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

/// Spawn the HTTP request on a background thread; the result is queued for the
/// main thread to resolve into the JS promise.
pub fn spawn_fetch(
    state: &WebApiState,
    id: u64,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    body: String,
) {
    let queue = state.async_queue.clone();
    let policy = state.net_policy.clone();
    std::thread::spawn(move || {
        let result = perform_fetch(&policy, &url, &method, &headers, &body);
        push_event(&queue, AsyncEvent::Fetch { id, result });
    });
}

/// How many redirects one `fetch` follows.
const MAX_REDIRECTS: usize = 5;

fn perform_fetch(
    policy: &NetPolicy,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: &str,
) -> Result<FetchResponse, String> {
    let mut target = parse_url(url, ["http", "https"])?;
    let mut method = method.to_ascii_uppercase();
    if !METHODS.contains(&method.as_str()) {
        return Err("TypeError: unsupported request method".to_string());
    }
    // One value per name, as sent: what is preflighted is what goes out.
    let mut sent: Vec<(String, String)> = Vec::new();
    for (k, v) in headers {
        if !is_valid_header(k, v) {
            return Err("TypeError: invalid request header".to_string());
        }
        if !is_forbidden_header(k) {
            sent.retain(|(name, _)| !name.eq_ignore_ascii_case(k));
            sent.push((k.clone(), v.clone()));
        }
    }
    let mut send_body = !matches!(method.as_str(), "GET" | "HEAD");
    let agent = policy.agent();
    let mut redirects = 0;
    let (resp, failed) = loop {
        #[cfg(not(feature = "permissive-cors"))]
        preflight(&agent, &target, &method, &sent)?;
        let mut req = agent.request_url(&method, &target);
        for (k, v) in &sent {
            req = req.set(k, v);
        }
        // A page is a local bundle with no web origin of its own.
        req = req.set("Origin", "null");
        let resp = if send_body {
            req.send_string(body)
        } else {
            req.call()
        };
        // 4xx/5xx reject the promise, but only tell the script the status if
        // the response is readable at all.
        let resp = match resp {
            Ok(resp) => resp,
            Err(ureq::Error::Status(_, resp)) => break (resp, true),
            Err(e) => return Err(network_error(e)),
        };
        let status = resp.status();
        let location = match status {
            301 | 302 | 303 | 307 | 308 => resp.header("location"),
            _ => None,
        };
        let Some(location) = location else {
            break (resp, false);
        };
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Err(network_error("too many redirects"));
        }
        let next = target.join(location).map_err(network_error)?;
        let next = parse_url(next.as_str(), ["http", "https"])?;
        let becomes_get = match status {
            303 => !matches!(method.as_str(), "GET" | "HEAD"),
            301 | 302 => method == "POST",
            _ => false,
        };
        if becomes_get {
            method = "GET".to_string();
            send_body = false;
            sent.retain(|(name, _)| !name.to_ascii_lowercase().starts_with("content-"));
        }
        if next.origin() != target.origin() {
            sent.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
        }
        target = next;
    };
    let status = resp.status();
    let status_text = resp.status_text().to_string();
    let out_headers = response_headers(&resp);
    // CORS is enforced unless the build explicitly opts out for local
    // development (`--features permissive-cors`).
    #[cfg(not(feature = "permissive-cors"))]
    cors_validate(&out_headers)?;
    if failed {
        return Err(format!("{url}: status code {status}"));
    }
    let body = resp.into_string().map_err(network_error)?.into_bytes();
    Ok(FetchResponse {
        status,
        status_text,
        headers: out_headers,
        body,
        url: url.to_string(),
    })
}

fn response_headers(resp: &ureq::Response) -> Vec<(String, String)> {
    resp.headers_names()
        .into_iter()
        .filter_map(|name| {
            let value = resp.header(&name)?.to_string();
            Some((name, value))
        })
        .collect()
}

/// Whether a request header may be sent cross-origin without asking first (the
/// Fetch standard's "CORS-safelisted request-header").
#[cfg(not(feature = "permissive-cors"))]
fn is_safelisted_header(name: &str, value: &str) -> bool {
    let unsafe_byte = |b: u8| (b < b' ' && b != b'\t') || b"\"():<>?@[\\]{}\x7f".contains(&b);
    if value.len() > 128 {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "accept" => !value.bytes().any(unsafe_byte),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            let essence = value.split(';').next().unwrap_or("").trim();
            !value.bytes().any(unsafe_byte)
                && [
                    "application/x-www-form-urlencoded",
                    "multipart/form-data",
                    "text/plain",
                ]
                .iter()
                .any(|allowed| essence.eq_ignore_ascii_case(allowed))
        }
        _ => false,
    }
}

/// Ask the server, with `OPTIONS`, before sending anything a plain form or
/// link could not: another method, or other headers. Redirects are not
/// followed here, and a redirected preflight fails.
#[cfg(not(feature = "permissive-cors"))]
fn preflight(
    agent: &ureq::Agent,
    target: &Url,
    method: &str,
    headers: &[(String, String)],
) -> Result<(), String> {
    let simple_method = matches!(method, "GET" | "HEAD" | "POST");
    let mut names: Vec<String> = headers
        .iter()
        .filter(|(k, v)| !is_safelisted_header(k, v))
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    names.sort();
    if simple_method && names.is_empty() {
        return Ok(());
    }
    let mut req = agent
        .request_url("OPTIONS", target)
        .set("Origin", "null")
        .set("Access-Control-Request-Method", method);
    if !names.is_empty() {
        req = req.set("Access-Control-Request-Headers", &names.join(","));
    }
    let blocked = |why: &str| Err(format!("CORS: preflight refused ({why})."));
    let resp = match req.call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(..)) => return blocked("error status"),
        Err(e) => return Err(network_error(e)),
    };
    if !(200..300).contains(&resp.status()) {
        return blocked("not a success status");
    }
    let granted = response_headers(&resp);
    cors_validate(&granted)?;
    let list = |header: &str| -> Vec<&str> {
        granted
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(header))
            .flat_map(|(_, v)| v.split(','))
            .map(str::trim)
            .collect()
    };
    let methods = list("access-control-allow-methods");
    if !simple_method && !methods.iter().any(|m| *m == method || *m == "*") {
        return blocked("method not allowed");
    }
    let allowed = list("access-control-allow-headers");
    let is_allowed = |name: &String| {
        allowed.iter().any(|h| h.eq_ignore_ascii_case(name))
            // The wildcard never covers credentials.
            || name != "authorization" && allowed.contains(&"*")
    };
    if !names.iter().all(is_allowed) {
        return blocked("header not allowed");
    }
    Ok(())
}

/// CORS check. A page is a local bundle, so every http(s) request is
/// cross-origin and must be blessed by the response's
/// `Access-Control-Allow-Origin: *` header. Build with
/// `--features permissive-cors` to disable the check during local development.
#[cfg(not(feature = "permissive-cors"))]
pub(super) fn cors_validate(headers: &[(String, String)]) -> Result<(), String> {
    let allowed = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("access-control-allow-origin"))
        .map(|(_, v)| v.trim() == "*")
        .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(
            "CORS: cross-origin fetch blocked (response lacks Access-Control-Allow-Origin: *)."
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

/// Open a WebSocket on a background thread. Events (open/message/error/close)
/// are queued into the session's async queue; the JS side receives them via
/// `__pwb_wsOnEvent`.
pub fn ws_open(state: &WebApiState, url: &str) -> u64 {
    let id = next_op_id();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut active = state.ws_cancel.lock().unwrap();
        if active.len() >= MAX_WS_SOCKETS {
            drop(active);
            push_event(
                &state.async_queue,
                AsyncEvent::Ws {
                    id,
                    event: WsEvent::Error("too many open WebSockets".to_string()),
                },
            );
            push_event(
                &state.async_queue,
                AsyncEvent::Ws {
                    id,
                    event: WsEvent::Close,
                },
            );
            return id;
        }
        active.insert(id, Arc::clone(&cancel));
    }
    state
        .ws_outbound
        .lock()
        .unwrap()
        .insert(id, VecDeque::new());
    let url = url.to_string();
    let queue = state.async_queue.clone();
    let outbound = state.ws_outbound.clone();
    let active = state.ws_cancel.clone();
    let policy = state.net_policy.clone();
    std::thread::spawn(move || {
        let _cleanup = WsCleanup {
            id,
            active: Arc::clone(&active),
            outbound: Arc::clone(&outbound),
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut ws = match ws_connect(&policy, &url) {
            Ok(ws) => ws,
            Err(e) => {
                push_ws_event(
                    &queue,
                    Some(&cancel),
                    AsyncEvent::Ws {
                        id,
                        event: WsEvent::Error(e),
                    },
                );
                push_ws_event(
                    &queue,
                    Some(&cancel),
                    AsyncEvent::Ws {
                        id,
                        event: WsEvent::Close,
                    },
                );
                return;
            }
        };
        // Poll the outbound queue while `read()` blocks on a short timeout so
        // `send()`/`close()` from the main thread are noticed promptly.
        set_read_timeout(ws.get_mut(), Duration::from_millis(50));
        push_ws_event(
            &queue,
            Some(&cancel),
            AsyncEvent::Ws {
                id,
                event: WsEvent::Open,
            },
        );
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = ws.close(None);
                break;
            }
            if drain_outbound(&outbound, &queue, &mut ws, id, Some(&cancel)) {
                break;
            }
            match ws.read() {
                Ok(tungstenite::Message::Text(t)) => {
                    push_ws_event(
                        &queue,
                        Some(&cancel),
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Message(t.to_string()),
                        },
                    );
                }
                Ok(tungstenite::Message::Binary(b)) => {
                    push_ws_event(
                        &queue,
                        Some(&cancel),
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Message(String::from_utf8_lossy(&b).to_string()),
                        },
                    );
                }
                Ok(tungstenite::Message::Close(_)) => {
                    push_ws_event(
                        &queue,
                        Some(&cancel),
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Close,
                        },
                    );
                    break;
                }
                Ok(tungstenite::Message::Ping(_)) | Ok(tungstenite::Message::Pong(_)) => {
                    // tungstenite answers pings automatically; nothing to do.
                }
                Ok(tungstenite::Message::Frame(_)) => {}
                Err(tungstenite::Error::Io(ref e))
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // Read timeout — loop again to check the outbound queue.
                }
                Err(e) => {
                    push_ws_event(
                        &queue,
                        Some(&cancel),
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Error(network_error(e)),
                        },
                    );
                    push_ws_event(
                        &queue,
                        Some(&cancel),
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Close,
                        },
                    );
                    break;
                }
            }
        }
    });
    id
}

/// Connect and perform the handshake. The socket is dialled here, through the
/// address policy, and handed to tungstenite, which therefore neither
/// resolves names nor follows redirects itself.
fn ws_connect(
    policy: &NetPolicy,
    url: &str,
) -> Result<tungstenite::WebSocket<MaybeTlsStream<TcpStream>>, String> {
    let mut target = parse_url(url, ["ws", "wss"])?;
    // Credentials in the URL would end up in the `Host` header.
    if !target.username().is_empty() || target.password().is_some() {
        return Err(network_error("WebSocket URL must not contain credentials"));
    }
    target.set_fragment(None);
    let (Some(host), Some(port)) = (target.host_str(), target.port_or_known_default()) else {
        return Err(network_error("WebSocket URL has no host"));
    };
    let mut request = target
        .as_str()
        .into_client_request()
        .map_err(network_error)?;
    request
        .headers_mut()
        .insert(ORIGIN, HeaderValue::from_static("null"));

    let stream = policy.dial(host, port).map_err(network_error)?;
    stream.set_nodelay(true).map_err(network_error)?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(network_error)?;
    stream
        .set_write_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(network_error)?;
    let socket = stream.try_clone().map_err(network_error)?;
    let (ws, _) = tungstenite::client_tls(request, stream).map_err(network_error)?;
    socket.set_write_timeout(None).map_err(network_error)?;
    Ok(ws)
}

/// Drain the connection's outbound queue; returns `true` when a `close()` was
/// requested (the reader loop should stop).
fn drain_outbound(
    outbound: &Mutex<HashMap<u64, VecDeque<WsOutbound>>>,
    queue: &Mutex<VecDeque<AsyncEvent>>,
    ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    id: u64,
    cancel: Option<&AtomicBool>,
) -> bool {
    let msgs: Vec<WsOutbound> = {
        let mut out = outbound.lock().unwrap();
        if let Some(q) = out.get_mut(&id) {
            q.drain(..).collect()
        } else {
            Vec::new()
        }
    };
    let mut closing = false;
    for msg in msgs {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
            break;
        }
        match msg {
            WsOutbound::Send(data) => {
                if let Err(e) = ws.send(tungstenite::Message::Text(data)) {
                    push_ws_event(
                        queue,
                        cancel,
                        AsyncEvent::Ws {
                            id,
                            event: WsEvent::Error(network_error(e)),
                        },
                    );
                }
            }
            WsOutbound::Close => {
                let _ = ws.close(None);
                closing = true;
            }
        }
    }
    if closing {
        // The close frame may or may not be echoed back as a read result;
        // report `close` ourselves so the JS side always sees it.
        push_ws_event(
            queue,
            cancel,
            AsyncEvent::Ws {
                id,
                event: WsEvent::Close,
            },
        );
    }
    closing
}

fn set_read_timeout(
    stream: &mut tungstenite::stream::MaybeTlsStream<std::net::TcpStream>,
    dur: Duration,
) {
    use tungstenite::stream::MaybeTlsStream;
    match stream {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(dur));
        }
        MaybeTlsStream::Rustls(s) => {
            let _ = s.sock.set_read_timeout(Some(dur));
        }
        // Other TLS backends (native-tls etc.) fall through; the read loop
        // still works, it just can't be woken for outbound sends as promptly.
        _ => {}
    }
}

/// Queue a `send()` for the connection's background thread.
pub fn ws_send(state: &WebApiState, id: u64, data: &str) {
    if !state.ws_cancel.lock().unwrap().contains_key(&id) {
        return;
    }
    let mut out = state.ws_outbound.lock().unwrap();
    let queue = out.entry(id).or_default();
    if queue.len() >= MAX_WS_OUTBOUND {
        queue.pop_front();
    }
    queue.push_back(WsOutbound::Send(data.to_string()));
}

/// Ask the connection's background thread to close the socket.
pub fn ws_close(state: &WebApiState, id: u64) {
    if !state.ws_cancel.lock().unwrap().contains_key(&id) {
        return;
    }
    let mut out = state.ws_outbound.lock().unwrap();
    let queue = out.entry(id).or_default();
    if queue.len() >= MAX_WS_OUTBOUND {
        queue.pop_front();
    }
    queue.push_back(WsOutbound::Close);
}

#[cfg(all(test, not(feature = "permissive-cors")))]
mod tests {
    use super::perform_fetch;
    use super::{drain_outbound, spawn_fetch, ws_close, ws_open, ws_send};
    use crate::webapi::egress::NetPolicy;
    use crate::webapi::state::{drain_async, AsyncEvent, WebApiState, WsEvent, WsOutbound};
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// The default policy plus the loopback fixture at `addr`.
    fn state_for(addr: std::net::SocketAddr) -> WebApiState {
        let mut state = WebApiState::new();
        state.net_policy = NetPolicy::exempting(&[addr]);
        state
    }

    fn get(addr: std::net::SocketAddr) -> Result<super::FetchResponse, String> {
        let policy = NetPolicy::exempting(&[addr]);
        perform_fetch(&policy, &format!("http://{addr}/data"), "GET", &[], "")
    }

    /// Serve one HTTP response and return the bound address.
    fn serve_once(extra_headers: &'static str) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let body = "ok";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                body.len(),
                extra_headers,
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        addr
    }

    /// Drain the session queue until `pred` sees the events it wants (or fail
    /// after a bounded wait), returning everything drained so far.
    fn wait_for_events(
        state: &WebApiState,
        mut pred: impl FnMut(&[AsyncEvent]) -> bool,
    ) -> Vec<AsyncEvent> {
        let mut log = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            log.extend(drain_async(state));
            if pred(&log) {
                return log;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for async events"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ws_events(events: &[AsyncEvent], id: u64) -> Vec<&WsEvent> {
        events
            .iter()
            .filter_map(|e| match e {
                AsyncEvent::Ws { id: i, event } if *i == id => Some(event),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn default_build_blocks_cross_origin_response_without_cors() {
        let addr = serve_once("");
        let error = match get(addr) {
            Ok(_) => panic!("a missing Access-Control-Allow-Origin must be rejected"),
            Err(error) => error,
        };
        assert!(error.starts_with("CORS:"), "got {error}");
    }

    #[test]
    fn default_build_allows_a_blessed_cross_origin_response() {
        let addr = serve_once("Access-Control-Allow-Origin: *\r\n");
        let response = get(addr).expect("ACAO:* allows the response");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"ok");
    }

    #[test]
    fn spawn_fetch_delivers_its_result_to_the_session_queue() {
        let addr = serve_once("Access-Control-Allow-Origin: *\r\n");
        let state = state_for(addr);
        spawn_fetch(
            &state,
            42,
            format!("http://{addr}/data"),
            "GET".to_string(),
            Vec::new(),
            String::new(),
        );
        let events = wait_for_events(&state, |ev| {
            ev.iter()
                .any(|e| matches!(e, AsyncEvent::Fetch { id: 42, .. }))
        });
        match &events[0] {
            AsyncEvent::Fetch { id, result } => {
                assert_eq!(*id, 42);
                let response = result.as_ref().expect("blessed response succeeds");
                assert_eq!(response.status, 200);
                assert_eq!(response.body, b"ok");
                assert_eq!(response.url, format!("http://{addr}/data"));
            }
            other => panic!(
                "expected a fetch event, got something else: {:?}",
                other as *const _
            ),
        }
    }

    #[test]
    fn ws_send_and_ws_close_queue_outbound_messages() {
        let state = WebApiState::new();
        state.ws_cancel.lock().unwrap().insert(
            5,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        ws_send(&state, 5, "hello");
        ws_close(&state, 5);
        let mut guard = state.ws_outbound.lock().unwrap();
        let queued = guard
            .get_mut(&5)
            .expect("outbound queue for the connection");
        assert_eq!(queued.len(), 2);
        assert!(matches!(&queued[0], WsOutbound::Send(data) if data == "hello"));
        assert!(matches!(queued[1], WsOutbound::Close));
        // A closed/unknown id is a no-op and never creates a queue entry.
        drop(guard);
        ws_send(&state, 99, "ignored");
        assert!(!state.ws_outbound.lock().unwrap().contains_key(&99));
        // Resetting the page closes all sockets and clears queued state.
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.ws_cancel.lock().unwrap().insert(6, cancel.clone());
        state.close_all_ws();
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(state.ws_outbound.lock().unwrap().is_empty());
        assert!(state.ws_cancel.lock().unwrap().is_empty());
    }

    /// A connected socket pair wrapped as raw websockets (no handshake): the
    /// outbound queue must flush to the wire and a close must stop the loop.
    #[test]
    fn drain_outbound_flushes_sends_and_reports_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        let mut ws = tungstenite::WebSocket::from_raw_socket(
            tungstenite::stream::MaybeTlsStream::Plain(client),
            tungstenite::protocol::Role::Client,
            None,
        );
        let mut peer_ws = tungstenite::WebSocket::from_raw_socket(
            peer,
            tungstenite::protocol::Role::Server,
            None,
        );

        let outbound = Mutex::new(HashMap::from([(
            7u64,
            VecDeque::from([WsOutbound::Send("hi".to_string())]),
        )]));
        let queue = Mutex::new(VecDeque::new());
        assert!(
            !drain_outbound(&outbound, &queue, &mut ws, 7, None),
            "a queued send does not stop the reader"
        );
        match peer_ws.read() {
            Ok(tungstenite::Message::Text(text)) => assert_eq!(text, "hi"),
            other => panic!("peer receives the queued frame, got {other:?}"),
        }

        // A close drains the remaining sends, reports `Close`, and stops the loop.
        outbound.lock().unwrap().insert(
            7,
            VecDeque::from([WsOutbound::Send("bye".to_string()), WsOutbound::Close]),
        );
        assert!(drain_outbound(&outbound, &queue, &mut ws, 7, None));
        match peer_ws.read() {
            Ok(tungstenite::Message::Text(text)) => assert_eq!(text, "bye"),
            other => panic!("remaining send flushes before close, got {other:?}"),
        }
        let events: Vec<AsyncEvent> = queue.lock().unwrap().drain(..).collect();
        assert!(
            events.iter().any(|e| matches!(
                e,
                AsyncEvent::Ws {
                    id: 7,
                    event: WsEvent::Close
                }
            )),
            "close is reported to the JS side"
        );
    }

    /// Connect failure: the JS side sees an error and then a close, never a
    /// hung promise.
    #[test]
    fn ws_open_reports_a_failed_connect_as_error_then_close() {
        // Bind and immediately release a port so nothing listens on it.
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let state = state_for(addr);
        let id = ws_open(&state, &format!("ws://{addr}/"));
        let events = wait_for_events(&state, |ev| {
            ev.iter()
                .any(|e| matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Close } if *i == id))
        });
        let seen = ws_events(&events, id);
        assert!(
            matches!(seen.first(), Some(WsEvent::Error(_))),
            "error comes first: {seen:?}"
        );
        assert!(
            matches!(seen.last(), Some(WsEvent::Close)),
            "close follows the error: {seen:?}"
        );
    }

    /// Full happy path: handshake, open event, send → server echo → message
    /// event, then close is delivered to both sides.
    #[test]
    fn ws_open_roundtrips_messages_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut server = match tungstenite::accept(stream) {
                Ok(server) => server,
                Err(error) => {
                    let _ = tx.send(format!("handshake failed: {error}"));
                    return;
                }
            };
            loop {
                match server.read() {
                    Ok(tungstenite::Message::Text(text)) => {
                        let _ = tx.send(format!("recv:{text}"));
                        let _ = server.send(tungstenite::Message::Text(format!("echo:{text}")));
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
            let _ = tx.send("done".to_string());
        });

        let state = state_for(addr);
        let id = ws_open(&state, &format!("ws://{addr}/"));
        let open_events = wait_for_events(&state, |ev| {
            ev.iter()
                .any(|e| matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Open } if *i == id))
        });
        assert!(
            open_events
                .iter()
                .any(|e| matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Open } if *i == id)),
            "open was reported"
        );

        ws_send(&state, id, "ping");
        wait_for_events(&state, |ev| {
            ev.iter().any(|e| {
                matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Message(m) } if *i == id && m == "echo:ping")
            })
        });

        ws_close(&state, id);
        let close_events = wait_for_events(&state, |ev| {
            ev.iter()
                .any(|e| matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Close } if *i == id))
        });
        assert!(
            close_events
                .iter()
                .any(|e| matches!(e, AsyncEvent::Ws { id: i, event: WsEvent::Close } if *i == id)),
            "close was reported"
        );

        // The server saw the client's frame and its close frame.
        let mut seen = Vec::new();
        while let Ok(msg) = rx.recv_timeout(Duration::from_secs(2)) {
            let done = msg == "done";
            seen.push(msg);
            if done {
                break;
            }
        }
        assert!(
            seen.iter().any(|m| m == "recv:ping"),
            "server received the send: {seen:?}"
        );
    }
}
