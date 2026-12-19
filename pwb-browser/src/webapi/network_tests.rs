//! Security tests for page networking. Everything here stays on loopback:
//! [`state_allowing`] exempts individual fixture sockets from the address
//! policy, and every other address is treated exactly as for a real page.

use crate::webapi::egress::NetPolicy;
use crate::webapi::state::{drain_async, AsyncEvent, FetchResponse, WebApiState, WsEvent};
use crate::webapi::{spawn_fetch, ws_open};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\nok";
const NO_CORS: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret";

fn state_allowing(allowed: &[SocketAddr]) -> WebApiState {
    let mut state = WebApiState::new();
    state.net_policy = NetPolicy::exempting(allowed);
    state
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// A loopback server that answers every connection with `response` and reports
/// the request head it saw (empty if the client sent nothing).
fn serve(response: impl Into<String>) -> (SocketAddr, Receiver<String>) {
    let response = response.into();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = tx.send(read_request(&mut stream));
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (addr, rx)
}

fn assert_untouched(seen: &Receiver<String>) {
    if let Ok(request) = seen.recv_timeout(Duration::from_millis(300)) {
        panic!("the server must not be contacted, but saw: {request:?}");
    }
}

fn fetch(
    state: &WebApiState,
    url: &str,
    method: &str,
    headers: &[(&str, &str)],
) -> Result<FetchResponse, String> {
    let headers = headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    spawn_fetch(
        state,
        1,
        url.to_string(),
        method.to_string(),
        headers,
        String::new(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for event in drain_async(state) {
            if let AsyncEvent::Fetch { result, .. } = event {
                return result;
            }
        }
        assert!(Instant::now() < deadline, "fetch never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fetch_error(state: &WebApiState, url: &str) -> String {
    match fetch(state, url, "GET", &[]) {
        Ok(response) => panic!(
            "{url} must fail, got {} {:?}",
            response.status,
            String::from_utf8_lossy(&response.body)
        ),
        Err(error) => error,
    }
}

/// Run a WebSocket until it opens or closes; `Ok` if it opened.
fn open_ws(state: &WebApiState, url: &str) -> Result<(), String> {
    let id = ws_open(state, url);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut error = String::new();
    loop {
        for event in drain_async(state) {
            match event {
                AsyncEvent::Ws { id: i, event } if i == id => match event {
                    WsEvent::Open => return Ok(()),
                    WsEvent::Error(e) => error = e,
                    WsEvent::Close => return Err(error),
                    WsEvent::Message(_) => {}
                },
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "websocket never settled");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn redirect_to(target: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

// F6 ------------------------------------------------------------------------

#[test]
#[cfg(not(feature = "permissive-cors"))]
fn url_without_double_slash_is_still_cors_checked() {
    let (addr, _seen) = serve(NO_CORS);
    let state = state_allowing(&[addr]);
    for url in [format!("http:{addr}/data"), format!("HTTP:/{addr}/data")] {
        let error = fetch_error(&state, &url);
        assert!(error.starts_with("CORS:"), "{url}: {error}");
    }
}

#[test]
fn fetch_accepts_only_http_and_websocket_only_ws() {
    let (addr, seen) = serve(OK);
    let state = state_allowing(&[addr]);
    for url in [
        format!("ws://{addr}/"),
        format!("ftp://{addr}/"),
        "file:///etc/hosts".to_string(),
        "data:text/plain,hi".to_string(),
        "/relative".to_string(),
    ] {
        fetch_error(&state, &url);
    }
    for url in [format!("http://{addr}/"), format!("https://{addr}/")] {
        assert!(open_ws(&state, &url).is_err(), "{url}");
    }
    assert_untouched(&seen);
}

// F7 ------------------------------------------------------------------------

#[test]
fn method_outside_the_allow_list_never_reaches_the_wire() {
    let (addr, seen) = serve(OK);
    let state = state_allowing(&[addr]);
    let url = format!("http://{addr}/");
    for method in [
        "GET /admin HTTP/1.1\r\nHost: internal\r\n\r\nGET",
        "GET\r\nX-Injected: 1",
        "CONNECT",
        "TRACE",
        "",
    ] {
        assert!(fetch(&state, &url, method, &[]).is_err(), "{method:?}");
    }
    assert_untouched(&seen);
}

#[test]
fn lower_case_standard_methods_still_work() {
    let grant = preflight_ok("Access-Control-Allow-Methods: DELETE\r\n");
    let (addr, seen) = serve_cors(grant, OK);
    let state = state_allowing(&[addr]);
    fetch(&state, &format!("http://{addr}/"), "delete", &[]).expect("DELETE");
    let request = requests(&seen).pop().unwrap();
    assert!(request.starts_with("DELETE / HTTP/1.1\r\n"), "{request}");
}

#[test]
fn forbidden_headers_are_dropped_and_origin_is_null() {
    let grant = preflight_ok("Access-Control-Allow-Headers: x-ok\r\n");
    let (addr, seen) = serve_cors(grant, OK);
    let state = state_allowing(&[addr]);
    let headers = [
        ("Host", "evil.example"),
        ("oRiGiN", "https://bank.example"),
        ("Content-Length", "999"),
        ("Transfer-Encoding", "chunked"),
        ("Connection", "upgrade"),
        ("Cookie", "session=1"),
        ("Upgrade", "h2c"),
        ("X-Ok", "yes"),
    ];
    fetch(&state, &format!("http://{addr}/"), "POST", &headers).expect("request succeeds");
    let request = requests(&seen).pop().unwrap();
    let request = request.to_ascii_lowercase();
    for forbidden in [
        "evil.example",
        "bank.example",
        "999",
        "chunked",
        "upgrade",
        "session=1",
    ] {
        assert!(!request.contains(forbidden), "{forbidden}: {request}");
    }
    assert!(request.contains("\r\nx-ok: yes\r\n"), "{request}");
    assert!(request.contains("\r\norigin: null\r\n"), "{request}");
}

#[test]
fn header_injection_is_rejected() {
    let (addr, seen) = serve(OK);
    let state = state_allowing(&[addr]);
    let url = format!("http://{addr}/");
    for header in [
        ("X-A", "1\r\nX-Injected: 1"),
        ("X-A\r\nX-Injected", "1"),
        ("X A", "1"),
    ] {
        assert!(fetch(&state, &url, "GET", &[header]).is_err(), "{header:?}");
    }
    assert_untouched(&seen);
}

// F8 ------------------------------------------------------------------------

#[test]
fn loopback_is_blocked_by_default_for_addresses_and_names() {
    let (addr, seen) = serve(OK);
    let state = WebApiState::new();
    let port = addr.port();
    for url in [
        format!("http://{addr}/"),
        format!("http://localhost:{port}/"),
        format!("http://2130706433:{port}/"),
        format!("http://[::ffff:127.0.0.1]:{port}/"),
    ] {
        fetch_error(&state, &url);
        assert!(open_ws(&state, &url.replacen("http", "ws", 1)).is_err());
    }
    assert_untouched(&seen);
}

#[test]
fn script_errors_do_not_say_why_the_network_failed() {
    let (addr, _seen) = serve(OK);
    let state = WebApiState::new();
    // A blocked target and a name that cannot resolve look the same.
    let blocked = fetch_error(&state, &format!("http://{addr}/"));
    let unresolved = fetch_error(&state, "http://nonexistent.invalid/");
    assert_eq!(blocked, unresolved);
    assert!(!blocked.contains("127.0.0.1"), "{blocked}");
    let ws_blocked = open_ws(&state, &format!("ws://{addr}/")).unwrap_err();
    let ws_unresolved = open_ws(&state, "ws://nonexistent.invalid/").unwrap_err();
    assert_eq!(ws_blocked, ws_unresolved);
}

#[test]
fn redirect_hops_are_checked() {
    let (inner, inner_seen) = serve(OK);
    let (outer, _outer_seen) = serve(redirect_to(&format!("http://{inner}/private")));
    let state = state_allowing(&[outer]);
    fetch_error(&state, &format!("http://{outer}/"));
    assert_untouched(&inner_seen);
}

#[test]
fn redirect_to_a_permitted_target_is_followed() {
    let (inner, _inner_seen) = serve(OK);
    let (outer, _outer_seen) = serve(redirect_to(&format!("http://{inner}/next")));
    let state = state_allowing(&[outer, inner]);
    let response = fetch(&state, &format!("http://{outer}/"), "GET", &[]).expect("followed");
    assert_eq!(response.body, b"ok");
}

#[test]
fn websocket_redirects_are_not_followed() {
    let (inner, inner_seen) = serve(OK);
    let (outer, _outer_seen) = serve(redirect_to(&format!("ws://{inner}/")));
    let state = state_allowing(&[outer]);
    assert!(open_ws(&state, &format!("ws://{outer}/")).is_err());
    assert_untouched(&inner_seen);
}

#[test]
fn websocket_sends_origin_null() {
    let (addr, seen) = serve(NO_CORS);
    let state = state_allowing(&[addr]);
    assert!(open_ws(&state, &format!("ws://{addr}/chat")).is_err());
    let request = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        request
            .to_ascii_lowercase()
            .contains("\r\norigin: null\r\n"),
        "{request}"
    );
}

// Preflight ------------------------------------------------------------------

fn preflight_ok(extra: &str) -> String {
    format!("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n{extra}\r\n")
}

/// Like [`serve`], answering `OPTIONS` with `preflight` and the rest with `response`.
fn serve_cors(preflight: String, response: impl Into<String>) -> (SocketAddr, Receiver<String>) {
    let response = response.into();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let head = read_request(&mut stream);
            let reply = if head.starts_with("OPTIONS ") {
                &preflight
            } else {
                &response
            };
            let _ = tx.send(head);
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (addr, rx)
}

fn requests(seen: &Receiver<String>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(request) = seen.recv_timeout(Duration::from_millis(300)) {
        out.push(request);
    }
    out
}

fn methods(seen: &Receiver<String>) -> Vec<String> {
    requests(seen)
        .iter()
        .map(|r| r.split(' ').next().unwrap_or("").to_string())
        .collect()
}

#[test]
#[cfg(not(feature = "permissive-cors"))]
fn non_simple_requests_need_a_granting_preflight() {
    let cases: [(&str, &[(&str, &str)]); 5] = [
        ("PUT", &[]),
        ("DELETE", &[]),
        ("GET", &[("X-Token", "1")]),
        ("POST", &[("Content-Type", "application/json")]),
        ("GET", &[("Authorization", "Basic eA==")]),
    ];
    for (method, headers) in cases {
        // No grant: only the preflight is sent.
        let (addr, seen) = serve_cors(preflight_ok(""), OK);
        let state = state_allowing(&[addr]);
        let url = format!("http://{addr}/");
        assert!(
            fetch(&state, &url, method, headers).is_err(),
            "{method} {headers:?}"
        );
        let got = methods(&seen);
        let simple_method = matches!(method, "GET" | "POST");
        assert_eq!(got, ["OPTIONS"], "{method} {headers:?} {simple_method}");
    }
    // `*` does not cover Authorization.
    let grant =
        preflight_ok("Access-Control-Allow-Methods: *\r\nAccess-Control-Allow-Headers: *\r\n");
    let (addr, seen) = serve_cors(grant, OK);
    let state = state_allowing(&[addr]);
    let url = format!("http://{addr}/");
    assert!(fetch(&state, &url, "GET", &[("Authorization", "x")]).is_err());
    assert_eq!(methods(&seen), ["OPTIONS"]);
}

#[test]
#[cfg(not(feature = "permissive-cors"))]
fn a_granted_preflight_lets_the_request_through() {
    let grant = preflight_ok(
        "Access-Control-Allow-Methods: PUT, PATCH\r\nAccess-Control-Allow-Headers: x-token, Content-Type, authorization\r\n",
    );
    let (addr, seen) = serve_cors(grant, OK);
    let state = state_allowing(&[addr]);
    let headers = [
        ("X-Token", "1"),
        ("Content-Type", "application/json"),
        ("Authorization", "x"),
    ];
    fetch(&state, &format!("http://{addr}/"), "PUT", &headers).expect("allowed");
    let got = requests(&seen);
    assert_eq!(got.len(), 2, "{got:?}");
    let preflight = got[0].to_ascii_lowercase();
    for line in [
        "options / ",
        "\r\norigin: null\r\n",
        "\r\naccess-control-request-method: put\r\n",
        "\r\naccess-control-request-headers: authorization,content-type,x-token\r\n",
    ] {
        assert!(preflight.contains(line), "{line}: {preflight}");
    }
    assert!(!preflight.contains("\r\nx-token:"), "{preflight}");
}

#[test]
fn simple_requests_are_not_preflighted() {
    let (addr, seen) = serve(OK);
    let state = state_allowing(&[addr]);
    let url = format!("http://{addr}/");
    for (method, headers) in [
        ("GET", &[("Accept", "text/html")][..]),
        ("HEAD", &[][..]),
        ("POST", &[("Content-Type", "text/plain;charset=UTF-8")][..]),
    ] {
        fetch(&state, &url, method, headers).expect(method);
        assert_eq!(methods(&seen), [method]);
    }
}

#[test]
#[cfg(not(feature = "permissive-cors"))]
fn redirect_targets_are_preflighted_too() {
    let grant = preflight_ok("Access-Control-Allow-Headers: x-token\r\n");
    let (inner, inner_seen) = serve_cors(preflight_ok(""), OK);
    let redirect =
        redirect_to(&format!("http://{inner}/next")).replace("302 Found", "307 Temporary Redirect");
    let (outer, _outer_seen) = serve_cors(grant.clone(), redirect.clone());
    let state = state_allowing(&[outer, inner]);
    assert!(fetch(
        &state,
        &format!("http://{outer}/"),
        "GET",
        &[("X-Token", "1")]
    )
    .is_err());
    assert_eq!(methods(&inner_seen), ["OPTIONS"]);

    let (inner, inner_seen) = serve_cors(grant.clone(), OK);
    let redirect = redirect.replace("302", "307");
    let redirect = redirect_to(&format!("http://{inner}/next")).replace(
        "302 Found",
        redirect
            .split("\r\n")
            .next()
            .unwrap()
            .trim_start_matches("HTTP/1.1 "),
    );
    let (outer, _outer_seen) = serve_cors(grant, redirect);
    let state = state_allowing(&[outer, inner]);
    fetch(
        &state,
        &format!("http://{outer}/"),
        "GET",
        &[("X-Token", "1")],
    )
    .expect("followed");
    assert_eq!(methods(&inner_seen), ["OPTIONS", "GET"]);
}

#[test]
fn a_redirect_that_turns_post_into_get_drops_the_body_headers() {
    let (inner, inner_seen) = serve(OK);
    let (outer, _outer_seen) = serve(redirect_to(&format!("http://{inner}/next")));
    let state = state_allowing(&[outer, inner]);
    fetch(
        &state,
        &format!("http://{outer}/"),
        "POST",
        &[("Content-Type", "text/plain")],
    )
    .expect("followed");
    let got = requests(&inner_seen);
    assert!(got[0].starts_with("GET /next"), "{got:?}");
    assert!(
        !got[0].to_ascii_lowercase().contains("content-type"),
        "{got:?}"
    );
}
