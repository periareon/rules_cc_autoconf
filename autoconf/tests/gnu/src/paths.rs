//! Absolute, lexically normalized paths.
//!
//! The converter never canonicalizes a path: symlinks are left alone and the spelling the user
//! gave is kept, made absolute against the working directory and normalized by collapsing `.`
//! and `..` lexically.  That keeps generated banners and reports stable across machines and
//! avoids the verbatim `\\?\` prefix `fs::canonicalize` adds on Windows.

use std::path::{Component, Path, PathBuf};

/// `path` made absolute against the working directory and normalized lexically: `.` segments
/// dropped, `..` segments collapsed against their parent (never past the root or a prefix).
pub fn absolute(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Only a normal segment is popped; `..` at the root stays where it is, as
                // `os.path.normpath` leaves it.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_dots_without_touching_the_file_system() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolute(Path::new("a/./b/../c")), cwd.join("a").join("c"));
        assert_eq!(absolute(&cwd.join("x/../..")), cwd.parent().unwrap());
        let root = cwd.ancestors().last().unwrap().to_path_buf();
        assert_eq!(absolute(&root.join("..")), root);
    }
}
