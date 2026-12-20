//! Who may reach the local filesystem (`pwb-browser::local_path`).
//!
//! Page content is untrusted: links, `__pwb_navigate`, image sources and
//! saved assets must not turn a page from the network into a filesystem (or,
//! on Windows, SMB) access. Only the user (command line, address bar) and
//! pages loaded from a local file may name paths.
//!
//! The same origin decides who may act as the user (see
//! [`Origin::is_browser_page`]): it records where the page's bytes came from,
//! never anything the page says about itself.
//!
//! An admitted path is always rewritten to `file.pwb/<path>`, so history
//! entries are unambiguous and nothing else ever falls back to the disk.

use pwb_core::system::SystemUrl;
use std::cell::Cell;
use std::path::Path;

/// Who asked for a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Typed into the address bar or given on the command line.
    User,
    /// A page loaded from a local file.
    LocalPage,
    /// The browser's bookmarks/history list, whose entries were admitted
    /// before they were recorded.
    ListPage,
    /// A page the browser built itself: the `*.plain` system pages and the
    /// shipped `webpages/`. It has no more file access than a remote page.
    BuiltinPage,
    /// Anything else: pages from the network and generated status pages.
    RemotePage,
}

impl Origin {
    /// Whether the page is the browser's own, and so may dial peers, post as
    /// the user, spend credits, and change settings.
    pub fn is_browser_page(self) -> bool {
        matches!(self, Origin::BuiltinPage | Origin::ListPage)
    }
}

thread_local! {
    static PAGE_LOCAL_FILES: Cell<bool> = const { Cell::new(false) };
}

/// Set whether the page on screen (rendered on this thread) may show local
/// image files. Off by default.
pub fn set_page_local_files(allowed: bool) {
    PAGE_LOCAL_FILES.with(|flag| flag.set(allowed));
}

/// See [`set_page_local_files`].
pub fn page_local_files() -> bool {
    PAGE_LOCAL_FILES.with(Cell::get)
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Whether a page-supplied path stays on an ordinary local drive. Rejects UNC
/// (`\\host\share`, `//host/share`, mixed separators), device and verbatim
/// prefixes (`\\?\`, `\\.\`, `\??\`), and drive-relative paths (`C:file`).
pub fn is_safe_local_path(path: &str) -> bool {
    let mut chars = path.chars();
    let (first, second) = (chars.next(), chars.next());
    if first.is_none() || path.contains('\0') {
        return false;
    }
    if first.is_some_and(is_separator) && second.is_some_and(is_separator) {
        return false;
    }
    if path.split(is_separator).any(|part| part == "??") {
        return false;
    }
    let rest = if has_drive(path) {
        if !path[2..].starts_with(is_separator) {
            return false;
        }
        &path[2..]
    } else {
        path
    };
    !(cfg!(windows) && rest.contains(':'))
}

/// The path named by an explicit file URL (`file.pwb/<path>` or `file://…`).
pub fn explicit_file_path(url: &str) -> Option<&str> {
    let url = url.trim().trim_start_matches("plain://");
    if let Some(path) = url.strip_prefix("file.pwb/") {
        return Some(path);
    }
    let path = url.strip_prefix("file://")?;
    // `file:///C:/x` names `C:/x`.
    match path.strip_prefix('/') {
        Some(rest) if has_drive(rest) => Some(rest),
        _ => Some(path),
    }
}

/// Whether `url` is written like a filesystem path.
fn looks_like_path(url: &str) -> bool {
    url.starts_with(is_separator)
        || has_drive(url)
        || ["./", ".\\", "../", "..\\"]
            .iter()
            .any(|prefix| url.starts_with(prefix))
        || Path::new(url).is_absolute()
}

fn is_pwb_file_name(url: &str) -> bool {
    Path::new(url)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pwb"))
}

/// Decide whether `origin` may open `url`, returning the URL to load, or
/// `None` when it is refused. `is_registered` reports whether a name is a
/// known domain (domains win over files of the same name).
///
/// With `private` true (private mode) even the user may open only ordinary
/// local drive paths: a UNC, device or verbatim path would make the OS send
/// packets outside the proxy.
pub fn admit(
    url: &str,
    origin: Origin,
    private: bool,
    is_registered: impl Fn(&str) -> bool,
) -> Option<String> {
    let url = url.trim();
    if url.starts_with("data:") {
        return Some(url.to_string());
    }
    let clean = url.trim_start_matches("plain://");
    let explicit = explicit_file_path(url);
    let path = explicit.or_else(|| looks_like_path(clean).then_some(clean));
    if let Some(path) = path {
        let allowed = match origin {
            Origin::User => !private || is_safe_local_path(path),
            Origin::LocalPage => is_safe_local_path(path),
            Origin::ListPage => explicit.is_some() && (!private || is_safe_local_path(path)),
            Origin::BuiltinPage | Origin::RemotePage => false,
        };
        return allowed.then(|| format!("file.pwb/{path}"));
    }
    // A relative `site.pwb` that is not a known name is a file.
    let may_open = match origin {
        Origin::User => !private || is_safe_local_path(clean),
        Origin::LocalPage => is_safe_local_path(clean),
        Origin::ListPage | Origin::BuiltinPage | Origin::RemotePage => false,
    };
    // The user may also name any other file by a relative path (`dir/a.bin`).
    let names_file =
        is_pwb_file_name(clean) || origin == Origin::User && clean.contains(is_separator);
    if may_open
        && names_file
        && SystemUrl::parse(clean).is_none()
        && !clean.starts_with("content.pwb/")
        && !is_registered(clean)
        && Path::new(clean).is_file()
    {
        return Some(format!("file.pwb/{clean}"));
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOTE_FORMS: &[&str] = &[
        r"\\h\s\x",
        "//h/s/x",
        r"\/h\s",
        r"/\h/s",
        r"\\?\UNC\h\s",
        r"\\?\C:\x",
        r"\\.\pipe\x",
        r"\??\UNC\h\s",
        "/??/UNC/h/s",
        "C:x",
        "C:..\\x",
    ];

    #[test]
    fn unsafe_path_forms_are_rejected() {
        for path in REMOTE_FORMS {
            assert!(!is_safe_local_path(path), "{path} must be rejected");
        }
        let four = explicit_file_path("file:////h/s").unwrap();
        assert!(!is_safe_local_path(four));
        for path in [
            r"C:\dir\x.png",
            "C:/dir/x.png",
            "/tmp/x.png",
            "img/x.png",
            r"..\x.png",
            "x.png",
        ] {
            assert!(is_safe_local_path(path), "{path} must be accepted");
        }
        assert_eq!(explicit_file_path("file:///C:/x"), Some("C:/x"));
    }

    #[test]
    fn remote_pages_cannot_name_paths() {
        let none = |_: &str| false;
        for url in REMOTE_FORMS.iter().copied().chain([
            "file.pwb/x.pwb",
            "plain://file.pwb/x.pwb",
            "file:///C:/x",
            "file:////h/s",
            "/etc/passwd",
            "./x",
            r"..\x",
            r"C:\x.pwb",
        ]) {
            assert_eq!(admit(url, Origin::RemotePage, false, none), None, "{url}");
        }
        for url in ["welcome.plain", "club.non", "search.plain?q=a/b"] {
            assert_eq!(
                admit(url, Origin::RemotePage, false, none).as_deref(),
                Some(url),
                "{url}"
            );
        }
    }

    #[test]
    fn users_and_local_pages_keep_their_paths() {
        let none = |_: &str| false;
        assert_eq!(
            admit("./x.pwb", Origin::User, false, none).as_deref(),
            Some("file.pwb/./x.pwb")
        );
        assert_eq!(
            admit("file.pwb/x.pwb", Origin::LocalPage, false, none).as_deref(),
            Some("file.pwb/x.pwb")
        );
        assert_eq!(admit(r"\\h\s\x.pwb", Origin::LocalPage, false, none), None);
        assert_eq!(admit("file:////h/s", Origin::LocalPage, false, none), None);
        assert_eq!(admit("./x", Origin::ListPage, false, none), None);
        // `Cargo.toml` exists but is not a `.pwb`; it stays as written.
        assert_eq!(
            admit("Cargo.toml", Origin::User, false, none).as_deref(),
            Some("Cargo.toml")
        );
    }

    #[test]
    fn private_mode_refuses_network_and_device_paths_even_for_the_user() {
        let none = |_: &str| false;
        for url in [
            r"\\h\s\x.pwb",
            "//h/s/x.pwb",
            r"\\?\UNC\h\s\x.pwb",
            r"\\?\C:\x.pwb",
            r"\\.\pipe\x",
            r"\??\UNC\h\s",
            "file:////h/s/x.pwb",
            "file.pwb/\\\\h\\\\s",
            "C:x",
        ] {
            assert_eq!(admit(url, Origin::User, true, none), None, "{url}");
        }
        for url in [
            "./x.pwb",
            r"C:\dir\x.pwb",
            "C:/dir/x.pwb",
            "/tmp/x.pwb",
            "file.pwb/local/x.pwb",
        ] {
            assert!(
                admit(url, Origin::User, true, none).is_some(),
                "{url} must stay open in private mode"
            );
        }
        // Outside private mode a user-typed UNC path still opens (by design).
        assert_eq!(
            admit(r"\\h\s\x.pwb", Origin::User, false, none).as_deref(),
            Some(r"file.pwb/\\h\s\x.pwb")
        );
    }

    #[test]
    fn private_mode_list_entries_reject_network_paths() {
        let none = |_: &str| false;
        assert_eq!(
            admit(r"file.pwb/\\h\s\x.pwb", Origin::ListPage, true, none),
            None
        );
        assert_eq!(
            admit("file:////h/s/x.pwb", Origin::ListPage, true, none),
            None
        );
        assert!(admit("file.pwb/local/x.pwb", Origin::ListPage, true, none).is_some());
        assert!(admit("file:////h/s/x.pwb", Origin::ListPage, false, none).is_some());
    }

    #[test]
    fn users_keep_relative_paths_without_a_leading_dot() {
        // Tests run in the crate directory.
        let none = |_: &str| false;
        assert_eq!(
            admit("src/lib.rs", Origin::User, false, none).as_deref(),
            Some("file.pwb/src/lib.rs")
        );
        for url in ["src/nope.bin", "search.plain?q=src/lib.rs"] {
            assert_eq!(admit(url, Origin::User, false, none).as_deref(), Some(url));
        }
        assert_eq!(
            admit("src/lib.rs", Origin::RemotePage, false, none).as_deref(),
            Some("src/lib.rs")
        );
    }
}
