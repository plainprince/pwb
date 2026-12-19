//! Where this process keeps what it persists: session, themes and page
//! `localStorage`. A private-mode start moves all of it under the private
//! profile, so nothing is shared with the public one.

use pwb_node::privacy::PrivacyMode;
use std::path::PathBuf;
use std::sync::OnceLock;

static PRIVATE_DATA: OnceLock<PathBuf> = OnceLock::new();

/// Keep this process's data under `data`, ignoring `PWB_DATA` and
/// `PWB_STORAGE_DIR`. Call it before anything is read; it cannot be undone.
pub fn use_private(data: PathBuf) {
    let _ = PRIVATE_DATA.set(data);
}

/// The explicit data directory: the private one, else `PWB_DATA`.
pub(crate) fn data_override() -> Option<PathBuf> {
    PRIVATE_DATA
        .get()
        .cloned()
        .or_else(|| std::env::var_os("PWB_DATA").map(PathBuf::from))
}

/// Where page `localStorage` files live.
pub(crate) fn storage_dir() -> PathBuf {
    PRIVATE_DATA
        .get()
        .cloned()
        .or_else(|| std::env::var_os("PWB_STORAGE_DIR").map(PathBuf::from))
        .or_else(|| pwb_core::paths::home_dir().map(|home| home.join(".pwb")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// How a remote lookup travels, for progress messages.
pub fn route_label(privacy: PrivacyMode) -> &'static str {
    match privacy {
        PrivacyMode::Onion => "onion",
        PrivacyMode::Direct => "direct",
        PrivacyMode::Gateway => "private gateway",
    }
}
