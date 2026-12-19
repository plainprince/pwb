//! QuickJS-NG JavaScript Runtime Integration & Custom `document` Bindings (`pwb-browser::js_runtime`).

mod async_ops;
mod core;
mod devtools;
mod dom_utils;
mod errors;
mod script;

pub use async_ops::{
    execute_event_handler, execute_event_handler_typed, log_console, poll_async_ops, pump_timers,
};
pub(crate) use core::reset_js_context;
pub use core::{DomHandle, JsError};
pub(crate) use dom_utils::reassign_ids;
pub(crate) use script::execute_devtools_script;
pub use script::{execute_script, execute_script_named};

#[cfg(test)]
mod tests;
