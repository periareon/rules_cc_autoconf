//! The unified diff the `diff_test` runner and the conformance tester print.
//!
//! The port of `autoconf.tests.diff_tester.diff`: what `difflib.unified_diff(..., lineterm="")`
//! renders, `a/<file1>` against `b/<file2>` with three lines of context.

use similar::{Algorithm, ChangeTag, DiffOp, capture_diff_slices, group_diff_ops};

/// Compare two files and return the diff: a unified diff with three lines of context,
/// `a/<file1>` against `b/<file2>` (`file1` and `file2` when no name is given), lines joined by
/// `\n` without a trailing one, empty when the files are the same.
///
/// NOTE(port): the Python uses `difflib`'s matcher; this uses Myers' algorithm, so the hunks
/// may align an ambiguous change differently, with the same header and line format.
pub fn diff(
    file1_content: &[&str],
    file2_content: &[&str],
    file1_name: Option<&str>,
    file2_name: Option<&str>,
) -> String {
    let file1_name = file1_name.unwrap_or("file1");
    let file2_name = file2_name.unwrap_or("file2");
    let ops = capture_diff_slices(Algorithm::Myers, file1_content, file2_content);
    let mut lines: Vec<String> = Vec::new();
    for group in group_diff_ops(ops, 3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        if lines.is_empty() {
            lines.push(format!("--- a/{file1_name}"));
            lines.push(format!("+++ b/{file2_name}"));
        }
        let file1_range = format_range_unified(first.old_range().start, last.old_range().end);
        let file2_range = format_range_unified(first.new_range().start, last.new_range().end);
        lines.push(format!("@@ -{file1_range} +{file2_range} @@"));
        for op in &group {
            push_changes(&mut lines, op, file1_content, file2_content);
        }
    }
    lines.join("\n")
}

/// The lines of one opcode: ` ` for equal, `-` for deleted, `+` for inserted.
fn push_changes(lines: &mut Vec<String>, op: &DiffOp, old: &[&str], new: &[&str]) {
    for change in op.iter_changes(old, new) {
        let prefix = match change.tag() {
            ChangeTag::Equal => ' ',
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
        };
        lines.push(format!("{prefix}{}", change.value()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diff_identical_is_empty() {
        assert_eq!(diff(&["a", "b"], &["a", "b"], None, None), "");
        assert_eq!(diff(&[], &[], None, None), "");
    }

    #[test]
    fn test_diff_format() {
        // What `difflib.unified_diff(..., lineterm="")` prints for the same input.
        let old = [
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        ];
        let new = [
            "one", "two", "THREE", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        ];
        let expected = "--- a/gnu/config.h\n+++ b/bazel/config.h\n\
             @@ -1,6 +1,6 @@\n one\n two\n-three\n+THREE\n four\n five\n six\n\
             @@ -8,3 +8,4 @@\n eight\n nine\n ten\n+eleven";
        assert_eq!(diff(&old, &new, Some("gnu/config.h"), Some("bazel/config.h")), expected);
    }

    #[test]
    fn test_diff_default_names_and_empty_side() {
        assert_eq!(
            diff(&[], &["x"], None, None),
            "--- a/file1\n+++ b/file2\n@@ -0,0 +1 @@\n+x"
        );
        assert_eq!(
            diff(&["x"], &[], None, None),
            "--- a/file1\n+++ b/file2\n@@ -1 +0,0 @@\n-x"
        );
    }
}
