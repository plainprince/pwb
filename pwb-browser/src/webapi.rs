//! Web API support (`pwb-browser::webapi`).
//!
//! Backing machinery for the browser JS APIs:
//! - `fetch` — HTTP on a background thread (ureq); the result is queued and
//!   resolved into the JS promise on the main thread by
//!   [`crate::js_runtime::poll_async_ops`]. CORS is enforced by default (see
//!   [`cors_validate`]); build with `--features permissive-cors` to opt out for
//!   local development. Both it and `WebSocket` may only reach public
//!   addresses (see `egress`).
//! - `WebSocket` — one background thread per connection (tungstenite); inbound
//!   events are queued like fetch, outbound messages are pushed through a
//!   shared per-connection queue the thread drains.
//! - `setTimeout`/`setInterval` — a main-thread timer registry pumped by
//!   [`crate::js_runtime::pump_timers`] (the callbacks are `Persistent`
//!   JS functions, so they survive across `execute_script` calls).
//! - `localStorage`/`sessionStorage` — JSON maps; `localStorage` persists to a
//!   per-bundle file.
//! - `alert`/`confirm`/`prompt` — native dialogs on macOS (NSAlert), console
//!   fallbacks elsewhere.
//! - `crypto`/`btoa`/`atob`/`performance.now` — random bytes, UUIDs, base64,
//!   and a monotonic millisecond clock.

pub(crate) mod egress;
mod network;
mod platform;
mod state;
mod storage;
mod timers;

#[cfg(test)]
mod network_tests;

#[cfg(test)]
mod tests;

/// The two places a page connection is made, under the default page policy.
/// Exposed only for `tests/private_latch.rs`: the private-mode latch is
/// process-wide, so it needs a test binary of its own, and page scripts only
/// ever see a generic network error.
#[doc(hidden)]
pub mod probe {
    use std::{io, net::TcpStream};

    /// The HTTP client `fetch` and its preflight use.
    pub fn agent() -> ureq::Agent {
        super::egress::NetPolicy::default().agent()
    }

    /// The connection a `WebSocket` is opened over.
    pub fn dial(host: &str, port: u16) -> io::Result<TcpStream> {
        super::egress::NetPolicy::default().dial(host, port)
    }
}

pub use network::{spawn_fetch, ws_close, ws_open, ws_send};
pub use platform::{
    atob, btoa, performance_now, random_bytes, random_uuid, show_alert, show_confirm, show_prompt,
};
pub use state::{
    add_detached, drain_async, next_free_id, next_op_id, put_detached, take_detached, AsyncEvent,
    FetchResponse, WebApiState, WsEvent,
};
pub use storage::storage_op;
pub use timers::{
    clear_timer, next_timer_deadline, pop_due_timers, register_timer, reschedule_timer,
};
