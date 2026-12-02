//! Which files of an output directory the converter owns, and how a conversion lands in one.
//!
//! A conversion is rendered into a staging directory and then placed into its destination: a
//! registry entry's `overlay/`, a `3rdparty/<name>` directory, or the project tree itself.
//! Hand-written files live there too, so the converter owns only the files it generated:
//!
//! - a file is the converter's when its head carries the mark (`@generated` and the name
//!   rules_cc_autoconf, both, so a project's own generated files are never taken for ours);
//! - a file in the way that is not the converter's and differs from what would be written
//!   stops the run before anything is written;
//! - after writing, the converter's files that this run did not produce are removed, and
//!   nothing else.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// The mark a generated file carries (spelled apart so this file does not carry the mark itself).
pub const MARK: &str = concat!("@", "generated");
/// The name that goes with the mark: a project's own generated files are not ours.
pub const OWNER: &str = "rules_cc_autoconf";
/// How many bytes of a file's head are searched for the mark.
const HEAD: usize = 4096;
/// Directories never entered when looking for the converter's files.
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", "__pycache__", ".convert-cache"];

/// The comment that carries the mark, by suffix: (opening, closing).
const COMMENT: &[(&str, (&str, &str))] = &[
    (".bazel", ("# ", "")),
    (".bzl", ("# ", "")),
    (".py", ("# ", "")),
    (".sh", ("# ", "")),
    (".txt", ("# ", "")),
    (".toml", ("# ", "")),
    (".yml", ("# ", "")),
    (".yaml", ("# ", "")),
    (".c", ("/* ", " */")),
    (".cc", ("/* ", " */")),
    (".cpp", ("/* ", " */")),
    (".h", ("/* ", " */")),
    (".hh", ("/* ", " */")),
    (".in", ("/* ", " */")),
    (".m4", ("dnl ", "")),
    (".ac", ("dnl ", "")),
];

/// Hand-written files stand where the conversion would write.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{}: these files are not the converter's and would be overwritten:\n{}\n\
     Hand-written files are kept where they are: move these aside, or delete them.",
    destination.display(),
    paths.iter().map(|p| format!("  {p}")).collect::<Vec<_>>().join("\n")
)]
pub struct Conflict {
    /// The directory the conversion was to land in.
    pub destination: PathBuf,
    /// The files in the way, relative to `destination`.
    pub paths: Vec<String>,
}

/// What placing a conversion can fail with: hand-written files in the way, or the file system.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Hand-written files stand where the conversion would write.
    #[error(transparent)]
    Conflict(#[from] Conflict),
    /// A file could not be read, written or removed (Python's `OSError`, with the path).
    #[error("{}: {source}", path.display())]
    Io {
        /// The file the operation was on.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

/// `result` with `path` attached to its I/O error.
fn at<T>(result: io::Result<T>, path: &Path) -> Result<T, Error> {
    result.map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// True when the file's head carries the converter's mark.
pub fn is_owned(path: &Path) -> bool {
    let mut head = Vec::with_capacity(HEAD);
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    if file.take(HEAD as u64).read_to_end(&mut head).is_err() {
        return false;
    }
    contains(&head, MARK.as_bytes()) && contains(&head, OWNER.as_bytes())
}

/// Whether `needle` occurs in `haystack` (bytes, like Python's `in` on `bytes`).
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|window| window == needle)
}

/// `text` with a one-line mark on top, in the comment syntax of `suffix` (after a `#!` line);
/// unchanged for a suffix whose comment syntax is not known.
pub fn marked(text: &str, suffix: &str, what: &str) -> String {
    let Some((_, (opening, closing))) = COMMENT.iter().find(|(known, _)| *known == suffix) else {
        return text.to_string();
    };
    let line = format!("{opening}{MARK}: {what}, by {OWNER} convert; do not edit.{closing}\n");
    if let Some(stripped) = text.strip_prefix("#!") {
        let (first, rest) = match stripped.split_once('\n') {
            Some((first, rest)) => (first, rest),
            None => (stripped, ""),
        };
        return format!("#!{first}\n{line}{rest}");
    }
    line + text
}

/// The converter's files under `root` (symlinked directories, VCS and Bazel output
/// directories not entered).
pub fn owned_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_owned(root, &mut out);
    out
}

/// One directory of `owned_files`' walk: the files of `directory` in name order, then its
/// subdirectories in name order (`os.walk` top-down, unreadable directories skipped).
fn walk_owned(directory: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut dirnames: Vec<String> = Vec::new();
    let mut filenames: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `os.walk` sorts entries into directories by following symlinks, as `is_dir` does.
        if entry.path().is_dir() {
            dirnames.push(name);
        } else {
            filenames.push(name);
        }
    }
    dirnames.retain(|d| {
        !SKIP_DIRS.contains(&d.as_str())
            && !d.starts_with("bazel-")
            && !fs::symlink_metadata(directory.join(d))
                .map(|m| m.is_symlink())
                .unwrap_or(false)
    });
    dirnames.sort();
    filenames.sort();
    for filename in filenames {
        let path = directory.join(filename);
        if path.is_file() && !is_symlink(&path) && is_owned(&path) {
            out.push(path);
        }
    }
    for dirname in dirnames {
        walk_owned(&directory.join(dirname), out);
    }
}

/// Whether `path` itself is a symlink.
fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).map(|m| m.is_symlink()).unwrap_or(false)
}

/// `path` relative to `root`, as a posix string (`Path.relative_to(root).as_posix()`).
fn relative_posix(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Every file under `root` (`Path.rglob("*")` with `is_file()`), symlinked directories not entered.
fn files_under(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            out.push(path);
        } else if path.is_dir() && !is_symlink(&path) {
            files_under(&path, out);
        }
    }
}

/// Place the files under `staging` into `destination`; returns (written, removed).
///
/// Fails with `Conflict`, before writing anything, when a file in the way is not the converter's
/// and differs from what would be written (an identical file is rewritten without a word).
/// The paths in `regenerated` are replaced whatever was there: MODULE.bazel, whose hand-written
/// `module()` entry the conversion read and kept.  Then the converter's files under
/// `destination` that `staging` does not hold are removed, with the directories that empties.
pub fn sync(staging: &Path, destination: &Path, regenerated: &[&str]) -> Result<(Vec<PathBuf>, Vec<PathBuf>), Error> {
    let mut found = Vec::new();
    files_under(staging, &mut found);
    let files: BTreeMap<String, PathBuf> = found.into_iter().map(|p| (relative_posix(&p, staging), p)).collect();
    let mut conflicts = Vec::new();
    for (rel, src) in &files {
        let target = destination.join(rel);
        if !regenerated.contains(&rel.as_str())
            && target.is_file()
            && !is_owned(&target)
            && !same_text(&target, &at(fs::read(src), src)?)?
        {
            conflicts.push(rel.clone());
        }
    }
    if !conflicts.is_empty() {
        return Err(Conflict {
            destination: destination.to_path_buf(),
            paths: conflicts,
        }
        .into());
    }
    let mut written = Vec::new();
    for (rel, src) in &files {
        let target = destination.join(rel);
        if let Some(parent) = target.parent() {
            at(fs::create_dir_all(parent), parent)?;
        }
        // `shutil.copyfile`: the bytes only, an existing target keeping its mode.
        at(fs::write(&target, at(fs::read(src), src)?), &target)?;
        written.push(target);
    }
    let mut removed = Vec::new();
    for path in owned_files(destination) {
        if files.contains_key(&relative_posix(&path, destination)) {
            continue;
        }
        at(fs::remove_file(&path), &path)?;
        let mut parent = path.parent().map(Path::to_path_buf);
        removed.push(path);
        while let Some(dir) = parent {
            if dir == destination || at(fs::read_dir(&dir), &dir)?.next().is_some() {
                break;
            }
            at(fs::remove_dir(&dir), &dir)?;
            parent = dir.parent().map(Path::to_path_buf);
        }
    }
    Ok((written, removed))
}

/// Whether the file holds `data`, line endings aside (a checkout on Windows may carry CRLF).
fn same_text(path: &Path, data: &[u8]) -> Result<bool, Error> {
    let held = at(fs::read(path), path)?;
    Ok(without_crlf(&held) == without_crlf(data))
}

/// `data` with every `\r\n` as `\n`.
fn without_crlf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

/// Write one generated file, under the same rule as `sync`: a hand-written file in the way
/// that differs is a `Conflict`.
pub fn place(target: &Path, text: &str) -> Result<PathBuf, Error> {
    let data = text.as_bytes();
    if target.is_file() && !is_owned(target) && !same_text(target, data)? {
        let destination = target.parent().unwrap_or(Path::new("")).to_path_buf();
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(Conflict {
            destination,
            paths: vec![name],
        }
        .into());
    }
    if let Some(parent) = target.parent() {
        at(fs::create_dir_all(parent), parent)?;
    }
    at(fs::write(target, data), target)?;
    Ok(target.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mark as a comment line, the form of a BUILD file's banner (`helpers.OURS`).
    const OURS: &str = "# @generated by rules_cc_autoconf convert; do not edit.\n";

    /// Write `text` to `path`, creating its directories (`helpers.write`).
    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// `p.relative_to(root).as_posix()` of each path, sorted.
    fn rel_sorted(paths: &[PathBuf], root: &Path) -> Vec<String> {
        let mut out: Vec<String> = paths.iter().map(|p| relative_posix(p, root)).collect();
        out.sort();
        out
    }

    fn conflict(error: Error) -> Conflict {
        match error {
            Error::Conflict(conflict) => conflict,
            other => panic!("expected a Conflict, got {other:?}"),
        }
    }

    #[test]
    fn test_mark() {
        // Ours is `@generated` and rules_cc_autoconf, both: a project's own generated files are not.
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        write(&tmp_path.join("ours.bzl"), &format!("{OURS}x = 1\n"));
        write(&tmp_path.join("theirs.c"), "/* @generated by protoc */\nint x;\n");
        write(&tmp_path.join("plain.bzl"), "x = 1\n");
        assert!(is_owned(&tmp_path.join("ours.bzl")));
        assert!(!is_owned(&tmp_path.join("theirs.c")));
        assert!(!is_owned(&tmp_path.join("plain.bzl")));
        assert!(!is_owned(&tmp_path.join("missing")));
        let marked_text = marked("#undef X\n", ".in", "autoheader's template");
        assert_eq!(
            marked_text,
            "/* @generated: autoheader's template, by rules_cc_autoconf convert; do not edit. */\n#undef X\n"
        );
        let text = marked("#!/bin/sh\necho\n", ".sh", "w");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "#!/bin/sh");
        assert!(lines[1].starts_with("# @generated: w, by rules_cc_autoconf"));
        assert_eq!(marked("data", ".bin", "w"), "data");
    }

    #[test]
    fn test_sync() {
        // Generated files are written, hand-written ones kept, an identical unmarked one rewritten,
        // the converter's stale files removed with the directory that empties; a hand-written file in
        // the way that differs stops the run before anything is written.
        let tmp = tempfile::tempdir().unwrap();
        let (staging, dest) = (tmp.path().join("staging"), tmp.path().join("dest"));
        write(&staging.join("BUILD.bazel"), &format!("{OURS}a = 1\n"));
        write(&staging.join("lib/BUILD.bazel"), &format!("{OURS}b = 1\n"));
        write(&staging.join("same.txt"), "same\n");
        write(&dest.join("tests/BUILD.bazel"), "cc_test(name = \"t\")\n");
        write(&dest.join("same.txt"), "same\n");
        write(&dest.join("old/BUILD.bazel"), &format!("{OURS}old\n"));
        write(&dest.join("gen/parser.c"), "/* @generated by bison */\n");
        write(&dest.join(".git/x"), OURS);
        let (written, removed) = sync(&staging, &dest, &[]).unwrap();
        assert_eq!(
            rel_sorted(&written, &dest),
            ["BUILD.bazel", "lib/BUILD.bazel", "same.txt"]
        );
        assert_eq!(
            removed.iter().map(|p| relative_posix(p, &dest)).collect::<Vec<_>>(),
            ["old/BUILD.bazel"]
        );
        assert!(!dest.join("old").exists());
        for kept in ["tests/BUILD.bazel", "gen/parser.c", ".git/x"] {
            assert!(dest.join(kept).is_file(), "{kept}");
        }
        write(&staging.join("tests/BUILD.bazel"), &format!("{OURS}generated tests\n"));
        write(&staging.join("BUILD.bazel"), &format!("{OURS}a = 2\n"));
        let caught = conflict(sync(&staging, &dest, &[]).unwrap_err());
        assert_eq!(caught.paths, ["tests/BUILD.bazel"]);
        assert!(
            caught
                .to_string()
                .contains("Hand-written files are kept where they are")
        );
        assert_eq!(
            fs::read_to_string(dest.join("BUILD.bazel")).unwrap(),
            format!("{OURS}a = 1\n")
        );
        // A regenerated file is replaced whatever stood there (MODULE.bazel, whose module()
        // entry the conversion read first).
        write(&dest.join("MODULE.bazel"), "module(name = \"x\")\n");
        write(
            &staging.join("MODULE.bazel"),
            &format!("{OURS}module(name = \"x\", version = \"1\")\n"),
        );
        fs::remove_file(staging.join("tests/BUILD.bazel")).unwrap();
        sync(&staging, &dest, &["MODULE.bazel"]).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("MODULE.bazel")).unwrap(),
            format!("{OURS}module(name = \"x\", version = \"1\")\n")
        );
    }

    #[test]
    fn test_place() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("3rdparty/foo/BUILD.foo.bazel");
        place(&target, &format!("{OURS}a = 1\n")).unwrap();
        place(&target, &format!("{OURS}a = 2\n")).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), format!("{OURS}a = 2\n"));
        fs::write(&target, "hand\n").unwrap();
        place(&target, "hand\n").unwrap(); // identical: no conflict
        conflict(place(&target, &format!("{OURS}a = 3\n")).unwrap_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "hand\n");
    }
}
