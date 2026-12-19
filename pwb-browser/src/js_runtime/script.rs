//! The `execute_script` entry point and all QuickJS `document`/`pwb` bindings.

mod bindings;
mod execute;
mod webapis;
mod wrapper;

pub(crate) use execute::execute_devtools_script;
pub use execute::{execute_script, execute_script_named};
