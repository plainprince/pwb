//! Keep authored file references inside the site directory.

use std::path::{Path, PathBuf};

/// A relative reference that cannot climb or jump out: no leading separator
/// (absolute and UNC forms), no `:` (drives, schemes, streams), no `..`.
pub(crate) fn is_relative_inside(src: &str) -> bool {
    !src.is_empty()
        && !src.starts_with(['/', '\\'])
        && !src.contains([':', '\0'])
        && !src
            .split(['/', '\\'])
            .any(|part| part.trim_end_matches([' ', '.']).is_empty() && part.starts_with(".."))
}

/// `dir/src`, if `src` names an existing file inside `dir`.
pub(crate) fn within(dir: &Path, src: &str) -> Option<PathBuf> {
    // Lexical check first, so a rejected path is never touched.
    if !is_relative_inside(src) {
        return None;
    }
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let path = dir.join(src);
    // Resolve symlinks and junctions too.
    let inside = path
        .canonicalize()
        .ok()?
        .starts_with(dir.canonicalize().ok()?);
    inside.then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_outside_the_site_are_rejected() {
        for src in [
            "",
            "..",
            "../x",
            r"..\x",
            "a/../../x",
            "/etc/passwd",
            r"\\h\s\x",
            "//h/s/x",
            r"\/h/s",
            r"\\?\UNC\h\s",
            r"\??\UNC\h\s",
            "file:////h/s",
            "C:x",
            r"C:\x",
        ] {
            assert!(!is_relative_inside(src), "{src:?}");
        }
        for src in [
            "app.pjs",
            "./app.pjs",
            "lib/a.pjs",
            r"lib\a.pjs",
            "a..b.pjs",
        ] {
            assert!(is_relative_inside(src), "{src:?}");
        }
    }
}
