//! Private mode sets a process-wide latch. After it, page `fetch`, its CORS
//! preflight and `WebSocket` must refuse before connecting anywhere.
//!
//! This binary holds one test on purpose: the latch cannot be undone.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use pwb_browser::webapi::{self, probe, AsyncEvent, WebApiState, WsEvent};
use pwb_core::net::egress;

const LATCHED: &str = "not allowed in private mode";

/// Wait for `count` events from the page's background requests.
fn events(state: &WebApiState, count: usize) -> Vec<AsyncEvent> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    while seen.len() < count && Instant::now() < deadline {
        seen.extend(webapi::drain_async(state));
        std::thread::sleep(Duration::from_millis(10));
    }
    seen
}

fn request_error(method: &str, url: &str) -> String {
    match probe::agent().request(method, url).call() {
        Ok(response) => panic!("{method} {url} answered {}", response.status()),
        Err(error) => error.to_string(),
    }
}

#[test]
fn page_networking_refuses_under_the_latch_and_nothing_connects() {
    let canary = TcpListener::bind("127.0.0.1:0").unwrap();
    canary.set_nonblocking(true).unwrap();
    let port = canary.local_addr().unwrap().port();
    let http = format!("http://127.0.0.1:{port}/");

    // Before the latch a loopback target is refused too, by the address
    // rules. The messages differ, so what follows really is the latch.
    let before = probe::dial("127.0.0.1", port).unwrap_err().to_string();
    assert!(before.contains("pages may not connect"), "{before}");

    egress::forbid_direct();

    for host in ["127.0.0.1", "localhost", "[::1]"] {
        let error = probe::dial(host, port).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(LATCHED), "{host}: {error}");
    }
    // `OPTIONS` is the preflight.
    for method in ["GET", "OPTIONS", "PUT"] {
        let error = request_error(method, &http);
        assert!(error.contains(LATCHED), "{method}: {error}");
    }

    // The same through the calls page scripts reach.
    let state = WebApiState::new();
    webapi::spawn_fetch(&state, 1, http.clone(), "GET".into(), vec![], String::new());
    // A custom method and header make this one preflight first.
    let preflighted = vec![("x-probe".to_string(), "1".to_string())];
    webapi::spawn_fetch(&state, 2, http, "PUT".into(), preflighted, "x".into());
    let socket = webapi::ws_open(&state, &format!("ws://127.0.0.1:{port}/"));

    let seen = events(&state, 4);
    assert_eq!(seen.len(), 4, "both fetches, then socket error and close");
    let (mut failed_fetches, mut socket_failed, mut socket_closed) = (0, false, false);
    for event in seen {
        match event {
            AsyncEvent::Fetch { result, .. } => {
                assert!(result.is_err());
                failed_fetches += 1;
            }
            AsyncEvent::Ws { id, event } => {
                assert_eq!(id, socket);
                match event {
                    WsEvent::Error(_) => socket_failed = true,
                    WsEvent::Close => socket_closed = true,
                    WsEvent::Open | WsEvent::Message(_) => panic!("the socket opened"),
                }
            }
        }
    }
    assert_eq!(failed_fetches, 2);
    assert!(socket_failed && socket_closed);

    let connected = canary.accept();
    assert!(
        matches!(&connected, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "something connected: {connected:?}"
    );
}
