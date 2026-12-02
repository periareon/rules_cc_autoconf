//! Compare pinned gnulib m4 files against upstream HEAD and generate a rebase report.
//!
//! The port of `rebase.py`: every `//gnulib/m4/*/BUILD.bazel` names the gnulib commit and m4
//! file it was ported from in its docstring URL; this clones gnulib (bare, blobless), diffs each
//! pinned file against `master` and writes the diffs that are more than a copyright year bump
//! to a markdown report.  Usage: `bazel run //gnulib/tools/rebase:rebase_rs -- [--workspace DIR]
//! [--report-path FILE]`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use clap::Parser;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use thiserror::Error;

/// The repository the bare clone comes from.
pub const GITHUB_REPO_URL: &str = "https://github.com/coreutils/gnulib.git";

/// The docstring URL of a port: the commit and the m4 path inside gnulib.
static BLOB_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://github\.com/coreutils/gnulib/blob/([a-f0-9]{40})/(.+)").expect("the pattern is valid")
});

/// A changed line that is only a copyright notice (the year range moves every January).
static COPYRIGHT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[-+]dnl Copyright (?:\(C\) )?[\d,\- ]+ Free Software Foundation[,.]").expect("the pattern is valid")
});

/// The description `--help` shows (argparse's `description`).
const DESCRIPTION: &str = "Compare pinned gnulib m4 files against upstream HEAD and generate a diff report.";

/// What stops a run: the Python let the exception propagate, the binary prints it and exits 1.
#[derive(Debug, Error)]
pub enum RebaseError {
    /// `subprocess.CalledProcessError`: a git command failed (its stderr follows, which the
    /// Python captured and never showed).
    #[error("Command {command} returned non-zero exit status {status}.{stderr}")]
    Git {
        /// The argv, in Python's list repr.
        command: String,
        /// The exit status, or `signal N` when the process died of a signal.
        status: String,
        /// Git's stderr, each line indented, empty when it printed nothing.
        stderr: String,
    },
    /// `git` could not be started.
    #[error("git: {0}")]
    Spawn(io::Error),
    /// A file could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
    /// `Path.relative_to` raised: the BUILD file is not under the workspace.
    #[error("{path} is not in the subpath of {workspace}")]
    NotRelative {
        /// The BUILD file.
        path: PathBuf,
        /// The workspace root.
        workspace: PathBuf,
    },
}

// -- Local git operations on a bare clone -------------------------------------

/// Blobless bare clone: fetches commits and trees but downloads blobs on demand.
pub fn clone_bare(tmpdir: &Path) -> Result<PathBuf, RebaseError> {
    let repo_dir = tmpdir.join("gnulib.git");
    eprintln!("Cloning gnulib (bare, blobless)...");
    let argv = [
        "clone",
        "--bare",
        "--filter=blob:none",
        GITHUB_REPO_URL,
        &path_str(&repo_dir),
    ];
    run_git(&argv)?;
    eprintln!("Clone complete.");
    Ok(repo_dir)
}

/// `_git(repo_dir, *args)`: stdout of `git --git-dir <repo_dir> <args>` as text.
fn git(repo_dir: &Path, args: &[&str]) -> Result<String, RebaseError> {
    let repo = path_str(repo_dir);
    let mut argv = vec!["--git-dir", repo.as_str()];
    argv.extend_from_slice(args);
    run_git(&argv)
}

/// `subprocess.run(["git", *argv], capture_output=True, text=True, check=True).stdout`.
fn run_git(argv: &[&str]) -> Result<String, RebaseError> {
    let output = Command::new("git").args(argv).output().map_err(RebaseError::Spawn)?;
    if !output.status.success() {
        let status = match output.status.code() {
            Some(code) => code.to_string(),
            // NOTE(port): Python says `died with <Signals.SIGKILL: 9>`; the signal number is
            // what is portable here.
            None => "signal".to_string(),
        };
        let stderr = universal_newlines(&output.stderr);
        let stderr = if stderr.trim().is_empty() {
            String::new()
        } else {
            stderr.trim_end().lines().fold(String::new(), |mut text, line| {
                let _ = write!(text, "\n  {line}");
                text
            })
        };
        return Err(RebaseError::Git {
            command: python_list(argv),
            status,
            stderr,
        });
    }
    Ok(universal_newlines(&output.stdout))
}

/// The commit `refs/heads/master` points at.
pub fn get_master_head(repo_dir: &Path) -> Result<String, RebaseError> {
    Ok(git(repo_dir, &["rev-parse", "refs/heads/master"])?.trim().to_string())
}

/// Return set of paths (e.g. 'm4/fopen.m4') that differ between two commits.
pub fn get_changed_m4_files(repo_dir: &Path, old: &str, new: &str) -> Result<IndexSet<String>, RebaseError> {
    let output = git(
        repo_dir,
        &["diff", "--name-only", &format!("{old}..{new}"), "--", "m4/"],
    )?;
    if output.trim().is_empty() {
        return Ok(IndexSet::new());
    }
    Ok(splitlines(output.trim()).into_iter().map(str::to_string).collect())
}

/// Return file contents at the given ref, or None if the path doesn't exist.
pub fn get_file_at(repo_dir: &Path, git_ref: &str, path: &str) -> Result<Option<String>, RebaseError> {
    match git(repo_dir, &["show", &format!("{git_ref}:{path}")]) {
        Ok(text) => Ok(Some(text)),
        Err(RebaseError::Git { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

// -- BUILD.bazel parsing ------------------------------------------------------

/// `sorted((workspace / "gnulib" / "m4").glob("*/BUILD.bazel"))`: the ports' BUILD files.
pub fn find_build_files(workspace: &Path) -> Result<Vec<PathBuf>, RebaseError> {
    let m4_dir = workspace.join("gnulib/m4");
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(&m4_dir) {
        Ok(entries) => entries,
        // glob over a missing directory matches nothing.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(source) => return Err(RebaseError::Io { path: m4_dir, source }),
    };
    for entry in entries {
        let entry = entry.map_err(|source| RebaseError::Io {
            path: m4_dir.clone(),
            source,
        })?;
        // `*` does not match names starting with a dot.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let build_file = entry.path().join("BUILD.bazel");
        if build_file.exists() {
            found.push(build_file);
        }
    }
    found.sort();
    Ok(found)
}

/// Extract (commit_hash, m4_path) from the docstring URL, or None.
pub fn parse_url(build_file: &Path) -> Result<Option<(String, String)>, RebaseError> {
    let text = read_text(build_file)?;
    Ok(parse_url_text(&text))
}

/// `parse_url` on the text of the BUILD file.
fn parse_url_text(text: &str) -> Option<(String, String)> {
    BLOB_URL_RE.captures(text).map(|m| (m[1].to_string(), m[2].to_string()))
}

/// Return the Bazel package label, e.g. //gnulib/m4/fopen.
pub fn bazel_label(build_file: &Path, workspace: &Path) -> Result<String, RebaseError> {
    let package = build_file.parent().unwrap_or(build_file);
    let rel = package.strip_prefix(workspace).map_err(|_| RebaseError::NotRelative {
        path: package.to_path_buf(),
        workspace: workspace.to_path_buf(),
    })?;
    // NOTE(port): the Python formats the relative `Path`, which on Windows would print
    // backslashes; a label always has forward slashes.
    let parts: Vec<String> = rel
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(format!("//{}", parts.join("/")))
}

// -- Diff computation ---------------------------------------------------------

/// True if every added/removed line in the diff is a copyright notice.
fn is_copyright_only(diff_lines: &[String]) -> bool {
    for line in diff_lines {
        if line.starts_with("---") || line.starts_with("+++") {
            continue;
        }
        if (line.starts_with('-') || line.starts_with('+')) && !COPYRIGHT_RE.is_match(line) {
            return false;
        }
    }
    true
}

/// Return a unified diff string, or None if files are identical / copyright-only.
pub fn compute_diff(old_content: &str, new_content: &str, m4_path: &str) -> Option<String> {
    let old_lines = splitlines_keepends(old_content);
    let new_lines = splitlines_keepends(new_content);
    let diff = unified_diff(&old_lines, &new_lines, &format!("a/{m4_path}"), &format!("b/{m4_path}"));
    if diff.is_empty() {
        return None;
    }
    if is_copyright_only(&diff) {
        return None;
    }
    Some(diff.concat())
}

/// `difflib.unified_diff(a, b, fromfile, tofile)` over lines that keep their line ends: the
/// lines it yields, each header with a `\n` and each content line as it is in its file.
fn unified_diff(old: &[&str], new: &[&str], fromfile: &str, tofile: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for group in SequenceMatcher::new(old, new).get_grouped_opcodes(3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        if lines.is_empty() {
            lines.push(format!("--- {fromfile}\n"));
            lines.push(format!("+++ {tofile}\n"));
        }
        let file1_range = format_range_unified(first.i1, last.i2);
        let file2_range = format_range_unified(first.j1, last.j2);
        lines.push(format!("@@ -{file1_range} +{file2_range} @@\n"));
        for code in &group {
            if code.tag == Tag::Equal {
                lines.extend(old[code.i1..code.i2].iter().map(|line| format!(" {line}")));
                continue;
            }
            if matches!(code.tag, Tag::Replace | Tag::Delete) {
                lines.extend(old[code.i1..code.i2].iter().map(|line| format!("-{line}")));
            }
            if matches!(code.tag, Tag::Replace | Tag::Insert) {
                lines.extend(new[code.j1..code.j2].iter().map(|line| format!("+{line}")));
            }
        }
    }
    lines
}

/// The tag of a `SequenceMatcher` opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    /// `a[i1:i2]` should be replaced by `b[j1:j2]`.
    Replace,
    /// `a[i1:i2]` should be deleted.
    Delete,
    /// `b[j1:j2]` should be inserted at `a[i1:i1]`.
    Insert,
    /// `a[i1:i2] == b[j1:j2]`.
    Equal,
}

/// One `get_opcodes` tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Opcode {
    /// What to do with the two ranges.
    tag: Tag,
    /// The start of the range in `a`.
    i1: usize,
    /// The end of the range in `a`.
    i2: usize,
    /// The start of the range in `b`.
    j1: usize,
    /// The end of the range in `b`.
    j2: usize,
}

/// `difflib.SequenceMatcher(None, a, b)`: the matcher `unified_diff` uses, ported so the hunks
/// are the ones the Python picks when an alignment is ambiguous.  No junk predicate, and the
/// autojunk rule: in a `b` of 200 lines or more, a line that occurs more than `len(b) // 100 + 1`
/// times is "popular" and never anchors a match (it still extends one).
struct SequenceMatcher<'a> {
    /// The old lines.
    a: &'a [&'a str],
    /// The new lines.
    b: &'a [&'a str],
    /// Each line of `b` to the indices it occurs at, popular lines removed.
    b2j: IndexMap<&'a str, Vec<usize>>,
}

/// A matching block: `a[i..i + size] == b[j..j + size]`.
type Match = (usize, usize, usize);

impl<'a> SequenceMatcher<'a> {
    /// `SequenceMatcher(None, a, b)` (`autojunk=True`).
    fn new(a: &'a [&'a str], b: &'a [&'a str]) -> Self {
        let mut b2j: IndexMap<&str, Vec<usize>> = IndexMap::new();
        for (i, elt) in b.iter().enumerate() {
            b2j.entry(*elt).or_default().push(i);
        }
        let n = b.len();
        if n >= 200 {
            let ntest = n / 100 + 1;
            b2j.retain(|_, indices| indices.len() <= ntest);
        }
        Self { a, b, b2j }
    }

    /// `find_longest_match(alo, ahi, blo, bhi)`: the longest matching block in `a[alo:ahi]` and
    /// `b[blo:bhi]`, the earliest in `a` then in `b` among equals, extended over popular lines.
    fn find_longest_match(&self, alo: usize, ahi: usize, blo: usize, bhi: usize) -> Match {
        let (a, b) = (self.a, self.b);
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, line) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            for &j in self.b2j.get(line).map_or(&[][..], Vec::as_slice) {
                // a[i] matches b[j]
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = if j == 0 {
                    0
                } else {
                    j2len.get(&(j - 1)).copied().unwrap_or(0)
                } + 1;
                newj2len.insert(j, k);
                if k > bestsize {
                    besti = i + 1 - k;
                    bestj = j + 1 - k;
                    bestsize = k;
                }
            }
            j2len = newj2len;
        }

        // Extend the best by matching elements on each end (with no junk, every element is
        // "non-junk", and the junk passes of the Python do nothing).
        while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
            besti -= 1;
            bestj -= 1;
            bestsize += 1;
        }
        while besti + bestsize < ahi && bestj + bestsize < bhi && a[besti + bestsize] == b[bestj + bestsize] {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    /// `get_matching_blocks()`: the non-adjacent matching blocks in order, then the `(la, lb, 0)`
    /// sentinel.
    fn get_matching_blocks(&self) -> Vec<Match> {
        let (la, lb) = (self.a.len(), self.b.len());
        let mut queue = vec![(0, la, 0, lb)];
        let mut matching_blocks: Vec<Match> = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                matching_blocks.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        matching_blocks.sort_unstable();

        let (mut i1, mut j1, mut k1) = (0, 0, 0);
        let mut non_adjacent: Vec<Match> = Vec::new();
        for (i2, j2, k2) in matching_blocks {
            if i1 + k1 == i2 && j1 + k1 == j2 {
                k1 += k2;
            } else {
                if k1 > 0 {
                    non_adjacent.push((i1, j1, k1));
                }
                (i1, j1, k1) = (i2, j2, k2);
            }
        }
        if k1 > 0 {
            non_adjacent.push((i1, j1, k1));
        }
        non_adjacent.push((la, lb, 0));
        non_adjacent
    }

    /// `get_opcodes()`: how to turn `a` into `b`.
    fn get_opcodes(&self) -> Vec<Opcode> {
        let (mut i, mut j) = (0, 0);
        let mut answer = Vec::new();
        for (ai, bj, size) in self.get_matching_blocks() {
            let tag = if i < ai && j < bj {
                Some(Tag::Replace)
            } else if i < ai {
                Some(Tag::Delete)
            } else if j < bj {
                Some(Tag::Insert)
            } else {
                None
            };
            if let Some(tag) = tag {
                answer.push(Opcode {
                    tag,
                    i1: i,
                    i2: ai,
                    j1: j,
                    j2: bj,
                });
            }
            i = ai + size;
            j = bj + size;
            if size > 0 {
                answer.push(Opcode {
                    tag: Tag::Equal,
                    i1: ai,
                    i2: i,
                    j1: bj,
                    j2: j,
                });
            }
        }
        answer
    }

    /// `get_grouped_opcodes(n)`: the opcodes in groups with up to `n` lines of context, split
    /// where an equal run is longer than `2n`; nothing when the sequences are equal.
    fn get_grouped_opcodes(&self, n: usize) -> Vec<Vec<Opcode>> {
        let mut codes = self.get_opcodes();
        if codes.is_empty() {
            codes.push(Opcode {
                tag: Tag::Equal,
                i1: 0,
                i2: 1,
                j1: 0,
                j2: 1,
            });
        }
        // Fixup leading and trailing groups if they show no changes.
        if let Some(first) = codes.first_mut()
            && first.tag == Tag::Equal
        {
            first.i1 = first.i1.max(first.i2.saturating_sub(n));
            first.j1 = first.j1.max(first.j2.saturating_sub(n));
        }
        if let Some(last) = codes.last_mut()
            && last.tag == Tag::Equal
        {
            last.i2 = last.i2.min(last.i1 + n);
            last.j2 = last.j2.min(last.j1 + n);
        }

        let nn = n + n;
        let mut groups = Vec::new();
        let mut group: Vec<Opcode> = Vec::new();
        for code in codes {
            let Opcode {
                tag,
                mut i1,
                i2,
                mut j1,
                j2,
            } = code;
            // End the current group and start a new one whenever there is a large range with
            // no changes.
            if tag == Tag::Equal && i2 - i1 > nn {
                group.push(Opcode {
                    tag,
                    i1,
                    i2: i2.min(i1 + n),
                    j1,
                    j2: j2.min(j1 + n),
                });
                groups.push(std::mem::take(&mut group));
                i1 = i1.max(i2 - n);
                j1 = j1.max(j2 - n);
            }
            group.push(Opcode { tag, i1, i2, j1, j2 });
        }
        if !group.is_empty() && !(group.len() == 1 && group[0].tag == Tag::Equal) {
            groups.push(group);
        }
        groups
    }
}

/// difflib's `_format_range_unified`: `start,length` with the 1-based start, the length
/// omitted when it is one and the start one less when it is zero.
fn format_range_unified(start: usize, stop: usize) -> String {
    let mut beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        beginning -= 1;
    }
    format!("{beginning},{length}")
}

// -- Report generation --------------------------------------------------------

/// The markdown report: the diffs by label, then the unchanged and the skipped ports.
pub fn build_report(
    old_hash: &str,
    new_hash: &str,
    diffs: &IndexMap<String, String>,
    unchanged: &[String],
    skipped: &IndexMap<String, String>,
) -> String {
    let mut text = String::new();
    text.push_str("# Rebase Report\n");
    let _ = write!(text, "\nPinned: `{old_hash}` -> Master HEAD: `{new_hash}`\n");

    if diffs.is_empty() {
        text.push_str("\nNo upstream m4 files changed.\n");
    } else {
        let _ = write!(text, "\n{} file(s) changed upstream.\n", diffs.len());
        for label in sorted(diffs.keys()) {
            let diff = &diffs[label];
            let _ = write!(text, "\n## `{label}`\n");
            text.push_str("\n```diff\n");
            text.push_str(diff);
            if !diff.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("```\n");
        }
    }

    if !unchanged.is_empty() {
        let _ = write!(text, "\n## Unchanged ({} file(s))\n\n", unchanged.len());
        for label in sorted(unchanged.iter()) {
            let _ = writeln!(text, "- `{label}`");
        }
    }

    if !skipped.is_empty() {
        text.push_str("\n## Skipped\n");
        for label in sorted(skipped.keys()) {
            let _ = write!(text, "\n- `{label}`: {}\n", skipped[label]);
        }
    }

    text
}

// -- Python helpers -----------------------------------------------------------

/// `sorted(strings)`: Python orders by code point, which is the byte order of UTF-8.
fn sorted<'a>(items: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let mut items: Vec<&String> = items.collect();
    items.sort();
    items
}

/// `str.splitlines()`: the line boundaries are more than `\n`.
fn splitlines(text: &str) -> Vec<&str> {
    splitlines_keepends(text)
        .into_iter()
        .map(|line| line.trim_end_matches(is_line_boundary))
        .collect()
}

/// `str.splitlines(keepends=True)`: each line with the boundary that ends it (`\r\n` is one).
fn splitlines_keepends(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_line_boundary(c) {
            continue;
        }
        let mut end = index + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
            chars.next();
            end += 1;
        }
        out.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The characters `str.splitlines` breaks at.
fn is_line_boundary(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Text mode with universal newlines (`text=True`, `Path.read_text()`): `\r\n` and a lone `\r`
/// both read as `\n`.
///
/// NOTE(port): the Python decodes strictly and raises on bytes that are not UTF-8; the port
/// replaces them so a stray byte in one m4 file does not stop the whole report.
fn universal_newlines(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n").replace('\r', "\n")
}

/// `Path.read_text()`.
fn read_text(path: &Path) -> Result<String, RebaseError> {
    let bytes = std::fs::read(path).map_err(|source| RebaseError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(universal_newlines(&bytes))
}

/// `str(Path(p))`: repeated separators collapse, `.` components go (a bare `.` stays), nothing
/// else is touched.
fn path_str(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            Component::RootDir => out.push('/'),
            other => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&other.as_os_str().to_string_lossy());
            }
        }
    }
    if out.is_empty() { ".".to_string() } else { out }
}

/// `repr(list_of_str)` for a command line: `['git', '--git-dir', ...]`.
fn python_list(items: &[&str]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| {
            if item.contains('\'') && !item.contains('"') {
                format!("\"{item}\"")
            } else {
                format!("'{}'", item.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        })
        .collect();
    format!("['git', {}]", quoted.join(", "))
}

// -- Main ---------------------------------------------------------------------

/// The command line.
#[derive(Debug, Parser)]
#[command(name = "rebase", about = DESCRIPTION, long_about = DESCRIPTION)]
struct Cli {
    /// `--report-path`.
    #[arg(long, help = "Path for the markdown report (default: <workspace>/rebase_report.md).")]
    report_path: Option<PathBuf>,
    /// `--workspace`.  The Python detects the default from its own location; the binary takes
    /// the checkout `bazel run` was started from (`BUILD_WORKSPACE_DIRECTORY`), else the
    /// working directory.
    #[arg(long, help = "Workspace root (default: auto-detected from script location).")]
    workspace: Option<PathBuf>,
}

/// The run: the clone, the diffs, the report.
fn run(cli: &Cli) -> Result<(), RebaseError> {
    let workspace: PathBuf = match &cli.workspace {
        Some(workspace) => workspace.clone(),
        None => match std::env::var_os("BUILD_WORKSPACE_DIRECTORY").filter(|root| !root.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => PathBuf::from("."),
        },
    };
    let report_path: PathBuf = cli
        .report_path
        .clone()
        .unwrap_or_else(|| workspace.join("rebase_report.md"));

    println!("Workspace: {}", path_str(&workspace));

    let tmpdir = tempfile::tempdir().map_err(|source| RebaseError::Io {
        path: std::env::temp_dir(),
        source,
    })?;
    let repo_dir = clone_bare(tmpdir.path())?;

    let new_hash = get_master_head(&repo_dir)?;
    eprintln!("Master HEAD: {new_hash}");

    let build_files = find_build_files(&workspace)?;
    eprintln!("Found {} BUILD.bazel files.", build_files.len());

    let mut by_hash: IndexMap<String, Vec<(PathBuf, String)>> = IndexMap::new();
    let mut no_url: Vec<PathBuf> = Vec::new();
    for bf in &build_files {
        match parse_url(bf)? {
            None => no_url.push(bf.clone()),
            Some((commit, m4_path)) => by_hash.entry(commit).or_default().push((bf.clone(), m4_path)),
        }
    }

    if !no_url.is_empty() {
        eprintln!("WARNING: {} file(s) have no URL comment, skipped:", no_url.len());
        for bf in &no_url {
            let rel = bf.strip_prefix(&workspace).unwrap_or(bf);
            eprintln!("  {}", path_str(rel));
        }
    }

    let mut diffs: IndexMap<String, String> = IndexMap::new();
    let mut skipped: IndexMap<String, String> = IndexMap::new();
    let mut unchanged: Vec<String> = Vec::new();
    let short_new = &new_hash[..new_hash.len().min(12)];

    for (old_hash, entries) in &by_hash {
        let short_old = &old_hash[..old_hash.len().min(12)];
        if *old_hash == new_hash {
            eprintln!("Hash {short_old} already at master HEAD, nothing to do.");
            for (bf, _) in entries {
                unchanged.push(bazel_label(bf, &workspace)?);
            }
            continue;
        }

        eprintln!("Diffing {short_old}..{short_new} in m4/...");
        let changed_paths = get_changed_m4_files(&repo_dir, old_hash, &new_hash)?;
        eprintln!("  {} m4 file(s) changed upstream.", changed_paths.len());

        for (bf, m4_path) in entries {
            let label = bazel_label(bf, &workspace)?;

            if !changed_paths.contains(m4_path) {
                unchanged.push(label);
                continue;
            }

            let old_content = get_file_at(&repo_dir, old_hash, m4_path)?;
            let new_content = get_file_at(&repo_dir, &new_hash, m4_path)?;

            match (old_content, new_content) {
                (None, None) => {
                    eprintln!("  SKIP {label}: missing at both commits");
                    skipped.insert(label, "file does not exist at either commit".to_string());
                }
                (None, Some(_)) => {
                    eprintln!("  SKIP {label}: new file");
                    skipped.insert(label, format!("new file at {short_new}"));
                }
                (Some(_), None) => {
                    eprintln!("  SKIP {label}: deleted upstream");
                    skipped.insert(label, format!("deleted at {short_new}"));
                }
                (Some(old_content), Some(new_content)) => match compute_diff(&old_content, &new_content, m4_path) {
                    None => unchanged.push(label),
                    Some(diff_text) => {
                        eprintln!("  CHANGED {label}");
                        diffs.insert(label, diff_text);
                    }
                },
            }
        }
    }

    // NOTE(port): `max` over a set; on a tie the Python's pick depends on the set's hash order,
    // the port takes the hash first seen in the BUILD files (`max_by_key` keeps the last of
    // equal keys, hence the reverse).
    let primary_old = by_hash
        .iter()
        .rev()
        .max_by_key(|(_, entries)| entries.len())
        .map_or("unknown", |(hash, _)| hash.as_str());

    for bf in &no_url {
        skipped.insert(bazel_label(bf, &workspace)?, "no URL comment in docstring".to_string());
    }

    let report = build_report(primary_old, &new_hash, &diffs, &unchanged, &skipped);

    std::fs::write(&report_path, report).map_err(|source| RebaseError::Io {
        path: report_path.clone(),
        source,
    })?;
    eprintln!("\nReport written to {}", path_str(&report_path));

    eprintln!(
        "\nSummary: {} unchanged, {} changed, {} skipped.",
        unchanged.len(),
        diffs.len(),
        skipped.len()
    );
    Ok(())
}

fn main() {
    // NOTE(port): clap's usage and help text, not argparse's; the exit status matches (0 for
    // --help, 2 for a bad command line).
    let cli = Cli::parse();
    if let Err(error) = run(&cli) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "dnl Copyright (C) 2020-2024 Free Software Foundation, Inc.\ndnl a\ndnl b\ndnl c\nAC_DEFUN([gl_X],\n[\n  \
                       one\n  two\n  three\n])\n";
    const NEW: &str = "dnl Copyright (C) 2020-2025 Free Software Foundation, Inc.\ndnl a\ndnl b\ndnl c\nAC_DEFUN([gl_X],\n[\n  \
                       one\n  two changed\n  three\n  four\n])\n";

    #[test]
    fn compute_diff_identical_is_none() {
        assert_eq!(compute_diff(OLD, OLD, "m4/x.m4"), None);
    }

    #[test]
    fn compute_diff_copyright_only_is_none() {
        assert_eq!(compute_diff(OLD, &OLD.replace("2024", "2025"), "m4/x.m4"), None);
    }

    #[test]
    fn compute_diff_unified() {
        assert_eq!(
            compute_diff(OLD, NEW, "m4/x.m4").as_deref(),
            Some(
                "--- a/m4/x.m4\n+++ b/m4/x.m4\n@@ -1,10 +1,11 @@\n-dnl Copyright (C) 2020-2024 Free Software Foundation, \
                 Inc.\n+dnl Copyright (C) 2020-2025 Free Software Foundation, Inc.\n dnl a\n dnl b\n dnl c\n \
                 AC_DEFUN([gl_X],\n [\n   one\n-  two\n+  two changed\n   three\n+  four\n ])\n"
            )
        );
    }

    #[test]
    fn compute_diff_keeps_missing_final_newline() {
        assert_eq!(
            compute_diff("a\nb\nc", "a\nb\nd", "m4/y.m4").as_deref(),
            Some("--- a/m4/y.m4\n+++ b/m4/y.m4\n@@ -1,3 +1,3 @@\n a\n b\n-c+d")
        );
        assert_eq!(
            compute_diff("a\nb\nc\n", "a\nb\nc\nd", "m4/y.m4").as_deref(),
            Some("--- a/m4/y.m4\n+++ b/m4/y.m4\n@@ -1,3 +1,4 @@\n a\n b\n c\n+d")
        );
    }

    #[test]
    fn compute_diff_splits_like_python() {
        assert_eq!(
            compute_diff("a\r\nb\x0cc\n", "a\nb\nc\n", "m4/z.m4").as_deref(),
            Some("--- a/m4/z.m4\n+++ b/m4/z.m4\n@@ -1,3 +1,3 @@\n-a\r\n-b\x0c+a\n+b\n c\n")
        );
    }

    #[test]
    fn compute_diff_matches_difflib_on_ambiguous_alignment() {
        // A Myers diff anchors the new block on the second `{`; difflib's matcher on the first.
        let old =
            "A\nB\nC\n  {\n  x = 1;\n  if (x)\n    return 1;\n  }\n  {\n  y = 2;\n  if (y)\n    return 1;\n  }\nZ\n";
        let new = "A\nB\nC\n  {\n  x = 1;\n  if (x)\n    return 1;\n  }\n  {\n  w = 3;\n  if (w)\n    return 1;\n  }\n  {\n  y = \
                   2;\n  if (y)\n    return 1;\n  }\nZ\n";
        assert_eq!(
            compute_diff(old, new, "m4/amb.m4").as_deref(),
            Some(
                "--- a/m4/amb.m4\n+++ b/m4/amb.m4\n@@ -7,6 +7,11 @@\n     return 1;\n   }\n   {\n+  w = 3;\n+  if (w)\n+    \
                 return 1;\n+  }\n+  {\n   y = 2;\n   if (y)\n     return 1;\n"
            )
        );
    }

    #[test]
    fn compute_diff_matches_difflib_hunks_and_edges() {
        let old: String = (0..20).map(|i| format!("{i}\n")).collect();
        let new = format!("s\n{}e\n", (1..19).map(|i| format!("{i}\n")).collect::<String>());
        assert_eq!(
            compute_diff(&old, &new, "m4/ends.m4").as_deref(),
            Some(
                "--- a/m4/ends.m4\n+++ b/m4/ends.m4\n@@ -1,4 +1,4 @@\n-0\n+s\n 1\n 2\n 3\n@@ -17,4 +17,4 @@\n 16\n 17\n \
                 18\n-19\n+e\n"
            )
        );
        assert_eq!(
            compute_diff("a\nb\n", "c\nd\n", "m4/all.m4").as_deref(),
            Some("--- a/m4/all.m4\n+++ b/m4/all.m4\n@@ -1,2 +1,2 @@\n-a\n-b\n+c\n+d\n")
        );
        assert_eq!(
            compute_diff("", "c\nd\n", "m4/new.m4").as_deref(),
            Some("--- a/m4/new.m4\n+++ b/m4/new.m4\n@@ -0,0 +1,2 @@\n+c\n+d\n")
        );
        assert_eq!(
            compute_diff("a\n", "", "m4/gone.m4").as_deref(),
            Some("--- a/m4/gone.m4\n+++ b/m4/gone.m4\n@@ -1 +0,0 @@\n-a\n")
        );
    }

    #[test]
    fn compute_diff_autojunk_popular_lines_in_a_long_file() {
        // 210 lines, `rep` four times (more than 210 // 100 + 1): it never anchors a match.
        let old: Vec<String> = (0..210)
            .map(|i| {
                if i % 50 == 0 {
                    "rep\n".to_string()
                } else {
                    format!("u{i}\n")
                }
            })
            .collect();
        let mut new = old.clone();
        new[5] = "changed\n".to_string();
        new.remove(60);
        assert_eq!(
            compute_diff(&old.concat(), &new.concat(), "m4/rep.m4").as_deref(),
            Some(
                "--- a/m4/rep.m4\n+++ b/m4/rep.m4\n@@ -3,7 +3,7 @@\n u2\n u3\n u4\n-u5\n+changed\n u6\n u7\n u8\n@@ -58,7 \
                 +58,6 @@\n u57\n u58\n u59\n-u60\n u61\n u62\n u63\n"
            )
        );
    }

    #[test]
    fn compute_diff_autojunk_every_line_popular() {
        // 240 lines cycling through five values: every line is popular, `b2j` is empty and the
        // matcher only extends from the front, so difflib emits one hunk that removes the old
        // tail and adds the new one after the three context lines (the shape its output has).
        let old: Vec<String> = (0..240).map(|i| format!("l{}\n", i % 5)).collect();
        let mut new = old.clone();
        new[10] = "new\n".to_string();
        new.drain(100..103);
        new.splice(200..200, ["ins1\n".to_string(), "ins2\n".to_string()]);
        let mut expected = "--- a/m4/pop.m4\n+++ b/m4/pop.m4\n@@ -8,233 +8,232 @@\n l2\n l3\n l4\n".to_string();
        expected.extend(old[10..].iter().map(|line| format!("-{line}")));
        expected.extend(new[10..].iter().map(|line| format!("+{line}")));
        assert_eq!(compute_diff(&old.concat(), &new.concat(), "m4/pop.m4"), Some(expected));
    }

    #[test]
    fn is_copyright_only_cases() {
        let lines = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_copyright_only(&lines(&[
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -1 +1 @@\n",
            "-dnl Copyright (C) 2020-2024 Free Software Foundation, Inc.\n",
            "+dnl Copyright (C) 2020-2025 Free Software Foundation, Inc.\n",
        ])));
        assert!(is_copyright_only(&lines(&[
            "-dnl Copyright 2020, 2024 Free Software Foundation.\n",
            "+dnl Copyright 2020, 2025 Free Software Foundation.\n",
            " ctx\n",
        ])));
        assert!(!is_copyright_only(&lines(&[
            "-dnl Copyright (C) 2020-2024 Free Software Foundation, Inc.\n",
            "+dnl Copyright (C) 2020-2025 Free Software Foundation, Inc.\n",
            "+foo\n",
        ])));
        assert!(!is_copyright_only(&lines(&[
            "-dnl Copyright (C) 2020-2024 Free Software Foundation\n"
        ])));
        assert!(is_copyright_only(&[]));
    }

    #[test]
    fn build_report_full() {
        let diffs: IndexMap<String, String> = [
            ("//gnulib/m4/b", "--- a/m4/b.m4\n+++ b/m4/b.m4\n@@ -1 +1 @@\n-x\n+y"),
            ("//gnulib/m4/a", "--- a/m4/a.m4\n+++ b/m4/a.m4\n@@ -1 +1 @@\n-x\n+y\n"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let unchanged = vec!["//gnulib/m4/z".to_string(), "//gnulib/m4/c".to_string()];
        let skipped: IndexMap<String, String> = [
            ("//gnulib/m4/n", "new file at fedcba987654"),
            ("//gnulib/m4/d", "deleted at fedcba987654"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            build_report("0123456789abcdef", "fedcba9876543210", &diffs, &unchanged, &skipped),
            "# Rebase Report\n\nPinned: `0123456789abcdef` -> Master HEAD: `fedcba9876543210`\n\n2 file(s) changed \
             upstream.\n\n## `//gnulib/m4/a`\n\n```diff\n--- a/m4/a.m4\n+++ b/m4/a.m4\n@@ -1 +1 @@\n-x\n+y\n```\n\n## \
             `//gnulib/m4/b`\n\n```diff\n--- a/m4/b.m4\n+++ b/m4/b.m4\n@@ -1 +1 @@\n-x\n+y\n```\n\n## Unchanged (2 \
             file(s))\n\n- `//gnulib/m4/c`\n- `//gnulib/m4/z`\n\n## Skipped\n\n- `//gnulib/m4/d`: deleted at \
             fedcba987654\n\n- `//gnulib/m4/n`: new file at fedcba987654\n"
        );
    }

    #[test]
    fn build_report_empty() {
        assert_eq!(
            build_report("unknown", "fedcba9876543210", &IndexMap::new(), &[], &IndexMap::new()),
            "# Rebase Report\n\nPinned: `unknown` -> Master HEAD: `fedcba9876543210`\n\nNo upstream m4 files changed.\n"
        );
        let skipped: IndexMap<String, String> =
            IndexMap::from([("//b".to_string(), "no URL comment in docstring".to_string())]);
        assert_eq!(
            build_report("x", "y", &IndexMap::new(), &["//a".to_string()], &skipped),
            "# Rebase Report\n\nPinned: `x` -> Master HEAD: `y`\n\nNo upstream m4 files changed.\n\n## Unchanged (1 \
             file(s))\n\n- `//a`\n\n## Skipped\n\n- `//b`: no URL comment in docstring\n"
        );
    }

    #[test]
    fn parse_url_text_cases() {
        assert_eq!(
            parse_url_text(
                "\"\"\"https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/fopen.m4\n\n\
                 gl_FUNC"
            ),
            Some((
                "1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0".to_string(),
                "m4/fopen.m4".to_string()
            ))
        );
        // `.+` runs to the end of the line, as in the Python.
        assert_eq!(
            parse_url_text(
                "see https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/sub/fopen.m4 \
                 and more"
            ),
            Some((
                "1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0".to_string(),
                "m4/sub/fopen.m4 and more".to_string()
            ))
        );
        assert_eq!(
            parse_url_text("https://github.com/coreutils/gnulib/blob/1039a5f2/m4/fopen.m4"),
            None
        );
    }

    #[test]
    fn parse_url_and_find_build_files_on_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        for (name, body) in [
            (
                "fopen",
                "\"\"\"https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/fopen.m4\n\"\"\"\n",
            ),
            ("errno_h", "\"\"\"no url\"\"\"\n"),
        ] {
            let package = ws.join("gnulib/m4").join(name);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("BUILD.bazel"), body).unwrap();
        }
        std::fs::create_dir_all(ws.join("gnulib/m4/.hidden")).unwrap();
        std::fs::write(ws.join("gnulib/m4/.hidden/BUILD.bazel"), "").unwrap();
        std::fs::create_dir_all(ws.join("gnulib/m4/nobuild")).unwrap();
        let files = find_build_files(ws).unwrap();
        assert_eq!(
            files,
            vec![
                ws.join("gnulib/m4/errno_h/BUILD.bazel"),
                ws.join("gnulib/m4/fopen/BUILD.bazel")
            ]
        );
        assert_eq!(parse_url(&files[0]).unwrap(), None);
        assert_eq!(
            parse_url(&files[1]).unwrap(),
            Some((
                "1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0".to_string(),
                "m4/fopen.m4".to_string()
            ))
        );
        assert_eq!(bazel_label(&files[1], ws).unwrap(), "//gnulib/m4/fopen");
        assert!(find_build_files(&ws.join("missing")).unwrap().is_empty());
    }

    #[test]
    fn bazel_label_cases() {
        assert_eq!(
            bazel_label(Path::new("/ws/gnulib/m4/fopen/BUILD.bazel"), Path::new("/ws")).unwrap(),
            "//gnulib/m4/fopen"
        );
        assert_eq!(
            bazel_label(Path::new("ws/./gnulib/m4/fopen/BUILD.bazel"), Path::new("ws")).unwrap(),
            "//gnulib/m4/fopen"
        );
        assert!(bazel_label(Path::new("/other/gnulib/m4/fopen/BUILD.bazel"), Path::new("/ws")).is_err());
    }

    #[test]
    fn splitlines_like_python() {
        assert_eq!(
            splitlines_keepends("a\r\nb\x0cc\nd"),
            vec!["a\r\n", "b\x0c", "c\n", "d"]
        );
        assert_eq!(splitlines_keepends("\n\n"), vec!["\n", "\n"]);
        assert!(splitlines_keepends("").is_empty());
        assert_eq!(splitlines("m4/a.m4\nm4/b.m4\r\n"), vec!["m4/a.m4", "m4/b.m4"]);
    }

    #[test]
    fn python_path_and_text_helpers() {
        assert_eq!(path_str(Path::new("./foo//bar/")), "foo/bar");
        assert_eq!(path_str(Path::new(".")), ".");
        assert_eq!(path_str(Path::new("/a/./b/../c")), "/a/b/../c");
        assert_eq!(path_str(Path::new("")), ".");
        assert_eq!(universal_newlines(b"a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(
            python_list(&["--git-dir", "/tmp/x", "show", "it's"]),
            "['git', '--git-dir', '/tmp/x', 'show', \"it's\"]"
        );
    }
}
