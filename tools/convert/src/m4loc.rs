//! Locate macro calls in m4 source files.
//!
//! autom4te reports only where an `AC_DEFUN` was *defined*; the calls inside a
//! body are attributed to the top-level configure.ac line.  To comment the
//! emitted Starlark with `m4/foo.m4:NN` the converter searches the DEFUN's
//! source span for the call text instead.  Matches are heuristic (the first
//! occurrence after the previous match) and are marked approximate.

use std::rc::Rc;

use regex::Regex;

/// A range of lines of an m4 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// First line, 1-based, inclusive.
    pub start: usize,
    /// Last line, 1-based, inclusive.
    pub end: usize,
}

impl Span {
    /// A span from `start` through `end`.
    pub fn new(start: usize, end: usize) -> Self {
        Span { start, end }
    }
}

/// One m4 file's text with call-location helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M4Source {
    /// The file's lines, `\r\n` folded to `\n`, split on `\n` (so a trailing newline leaves
    /// an empty last line, as Python's `split` does).
    pub lines: Vec<String>,
}

impl M4Source {
    /// The source over `text`.
    pub fn new(text: &str) -> Self {
        M4Source {
            lines: text.replace("\r\n", "\n").split('\n').map(str::to_string).collect(),
        }
    }

    /// The lines of the `AC_DEFUN(...)` call that starts on `start_line`.
    pub fn defun_span(&self, start_line: usize) -> Span {
        self.call_span(start_line, 0)
    }

    /// The lines of the call that starts at byte `column` of `start_line`: what precedes it on
    /// the line (an enclosing argument's `[`) is not counted.
    pub fn call_span(&self, start_line: usize, column: usize) -> Span {
        let mut depth_paren: i64 = 0;
        let mut depth_quote: i64 = 0;
        let mut started = false;
        for number in start_line..=self.lines.len() {
            // NOTE(port): Python indexes `lines[number - 1]`, which for a `start_line` of 0
            // wraps to the last line; a span never starts there, so a missing line ends the scan.
            let Some(line) = number.checked_sub(1).and_then(|at| self.lines.get(at)) else {
                break;
            };
            let line = if number == start_line {
                line.get(column..).unwrap_or("")
            } else {
                line.as_str()
            };
            for char in line.chars() {
                if char == '[' {
                    depth_quote += 1;
                } else if char == ']' {
                    depth_quote = (depth_quote - 1).max(0);
                } else if depth_quote == 0 && char == '(' {
                    depth_paren += 1;
                    started = true;
                } else if depth_quote == 0 && char == ')' {
                    depth_paren -= 1;
                    if started && depth_paren == 0 {
                        return Span::new(start_line, number);
                    }
                }
            }
        }
        Span::new(start_line, self.lines.len())
    }
}

/// The `AC_TRY_*` spelling whose expansion calls each `AC_*_IFELSE` macro: the name the source
/// may carry where the trace reports the `*_IFELSE` one.
const OBSOLETE_PROBE_SPELLINGS: &[(&str, &str)] = &[
    ("AC_COMPILE_IFELSE", "AC_TRY_COMPILE"),
    ("AC_LINK_IFELSE", "AC_TRY_LINK"),
    ("AC_RUN_IFELSE", "AC_TRY_RUN"),
    ("AC_PREPROC_IFELSE", "AC_TRY_CPP"),
];

/// The macros that wrap a probe's program, as each opens.
const PROGRAM_WRAPPERS: &[&str] = &["AC_LANG_PROGRAM(", "AC_LANG_SOURCE("];

/// `text` without whitespace, quotes and commas: what a program reads the same as whether it
/// is written as one `AC_LANG_PROGRAM` argument or as the arguments of an `AC_TRY_*` call.
fn squeezed(text: &str) -> String {
    text.chars()
        .filter(|char| !char.is_whitespace() && !matches!(char, '[' | ']' | ','))
        .collect()
}

/// The program of a probe's first argument, squeezed: the `AC_LANG_*(...)` wrapper dropped.
/// `None` when nothing distinctive remains.
fn program_needle(first_arg: &str) -> Option<String> {
    let text = first_arg.trim();
    let inner = PROGRAM_WRAPPERS
        .iter()
        .find_map(|wrapper| text.strip_prefix(wrapper)?.strip_suffix(')'))
        .unwrap_or(text);
    let needle = squeezed(inner);
    (needle.len() >= 8).then_some(needle)
}

impl M4Source {
    /// The lines of the `macro_name(...)` probe call in `span` (under that name or its obsolete
    /// `AC_TRY_*` spelling) whose text holds the program of `first_arg`.  `None` for a macro
    /// that is not a probe, and when no call holds the program.
    pub fn find_probe(&self, span: &Span, macro_name: &str, first_arg: &str) -> Option<Span> {
        let (_, obsolete) = OBSOLETE_PROBE_SPELLINGS.iter().find(|(name, _)| *name == macro_name)?;
        let needle = program_needle(first_arg)?;
        let pattern = Regex::new(&format!(
            r"\b(?:{}|{})\b",
            regex::escape(macro_name),
            regex::escape(obsolete)
        ))
        .expect("escaped macro names between word boundaries are a valid pattern");
        (span.start..=span.end.min(self.lines.len())).find_map(|number| {
            let line = self.lines.get(number.checked_sub(1)?)?;
            pattern.find_iter(line).find_map(|found| {
                let call = self.call_span(number, found.start());
                let text = self.lines[number - 1..call.end.min(self.lines.len())].join("\n");
                // The program is the call's first argument, so an enclosing call that holds
                // this one in a later argument does not match.
                let args = squeezed(text.get(found.end()..)?);
                let args = args.strip_prefix('(')?;
                let program = PROGRAM_WRAPPERS
                    .iter()
                    .find_map(|wrapper| args.strip_prefix(wrapper))
                    .unwrap_or(args);
                program.starts_with(&needle).then_some(call)
            })
        })
    }
}

/// Find successive macro calls inside one DEFUN span, in order.
#[derive(Debug, Clone)]
pub struct CallLocator {
    /// The file searched.
    pub source: Rc<M4Source>,
    /// The DEFUN's lines.
    pub span: Span,
    /// The line the next search starts at.
    pub cursor: usize,
}

impl CallLocator {
    /// A locator over `span` of `source`, its cursor at the span's first line.
    pub fn new(source: Rc<M4Source>, span: Span) -> Self {
        let cursor = span.start;
        CallLocator { source, span, cursor }
    }

    /// The line of the next `macro(` (whose first argument starts like
    /// `first_arg`, if given) at or after the cursor.
    pub fn find(&mut self, macro_name: &str, first_arg: Option<&str>) -> Option<usize> {
        if macro_name.is_empty() {
            return None;
        }
        let pattern = Regex::new(&format!(r"\b{}\b", regex::escape(macro_name)))
            .expect("an escaped macro name between word boundaries is a valid pattern");
        let probe: String = first_arg
            .unwrap_or("")
            .trim()
            .split('\n')
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(24)
            .collect();
        for number in self.cursor..=self.span.end {
            // NOTE(port): Python raises IndexError past the last line; a span never reaches
            // there, so the scan ends instead.
            let Some(line) = number.checked_sub(1).and_then(|at| self.source.lines.get(at)) else {
                break;
            };
            if !pattern.is_match(line) {
                continue;
            }
            if !probe.is_empty() {
                let stop = (number + 2).min(self.span.end).min(self.source.lines.len());
                let window = self.source.lines[number - 1..stop.max(number - 1)].join("\n");
                let after = window.split_once(macro_name).map(|(_, rest)| rest).unwrap_or("");
                if !after.contains(probe.as_str()) {
                    continue;
                }
            }
            self.cursor = number;
            return Some(number);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Python module has no test file; these cover the behaviour `translate` relies on.
    const M4: &str = "# comment\nAC_DEFUN([FOO_BAR],\n[AC_REQUIRE([AC_PROG_CC])\nAC_CHECK_HEADERS([foo.h\n  bar.h])\nAC_CHECK_HEADERS([baz.h])\n])\nAC_DEFUN([OTHER], [x])\n";

    #[test]
    fn defun_span_closes_at_the_matching_paren() {
        let source = M4Source::new(M4);
        assert_eq!(source.defun_span(2), Span::new(2, 7));
        assert_eq!(source.defun_span(8), Span::new(8, 8));
        // An unclosed DEFUN runs to the end of the file.
        let open = M4Source::new("AC_DEFUN([X],\n[y\n");
        assert_eq!(open.defun_span(1), Span::new(1, 3));
        // Quoted parens do not count.
        let quoted = M4Source::new("AC_DEFUN([X], [a)b\n])\n");
        assert_eq!(quoted.defun_span(1), Span::new(1, 2));
    }

    #[test]
    fn find_advances_the_cursor_and_matches_the_first_argument() {
        let source = Rc::new(M4Source::new(M4));
        let span = source.defun_span(2);
        let mut locator = CallLocator::new(Rc::clone(&source), span);
        assert_eq!(locator.find("", None), None);
        // The window spans three lines, so `baz.h` on line 6 is seen from the call on line 4.
        assert_eq!(locator.find("AC_CHECK_HEADERS", Some("baz.h")), Some(4));
        // The cursor is inclusive: the same line matches again.
        assert_eq!(locator.find("AC_CHECK_HEADERS", Some("foo.h")), Some(4));
        let mut fresh = CallLocator::new(Rc::clone(&source), source.defun_span(2));
        assert_eq!(fresh.find("AC_CHECK_HEADERS", Some("  foo.h\n bar.h  ")), Some(4));
        assert_eq!(fresh.find("AC_CHECK_HEADERS", None), Some(4));
        // A word boundary: `AC_PROG_CC` is not `AC_PROG_CC_C99`, and `OTHER` is outside the span.
        assert_eq!(fresh.find("AC_PROG_CC_C99", None), None);
        assert_eq!(fresh.find("OTHER", None), None);
        assert_eq!(fresh.find("AC_REQUIRE", Some("AC_PROG_CC")), None);
        fresh.cursor = 6;
        assert_eq!(fresh.find("AC_CHECK_HEADERS", Some("foo.h")), None);
        assert_eq!(fresh.find("AC_CHECK_HEADERS", Some("baz.h")), Some(6));
    }

    #[test]
    fn find_probe_matches_the_program_not_the_first_call() {
        let source = M4Source::new(
            "AC_COMPILE_IFELSE([AC_LANG_PROGRAM([[\n#include <pthread.h>\n]], [[\nreturn (1);\n]])],\n[a=1], [a=0])\nAC_TRY_COMPILE([\n#include <netdb.h>],\n[struct addrinfo a; return (0);],\n[b=1], [b=0])\nAC_TRY_RUN([\nint main(void) { return (0); }], [c=1])\n",
        );
        let span = Span::new(1, source.lines.len());
        let first = "AC_LANG_PROGRAM([[\n#include <pthread.h>\n]], [[\nreturn (1);\n]])";
        let second = "AC_LANG_PROGRAM([[\n#include <netdb.h>]], [[struct addrinfo a; return (0);]])";
        assert_eq!(
            source.find_probe(&span, "AC_COMPILE_IFELSE", first),
            Some(Span::new(1, 6))
        );
        // The trace names the macro `AC_TRY_COMPILE` expands to; the source spells the old one.
        assert_eq!(
            source.find_probe(&span, "AC_COMPILE_IFELSE", second),
            Some(Span::new(7, 10))
        );
        assert_eq!(
            source.find_probe(
                &span,
                "AC_RUN_IFELSE",
                "AC_LANG_SOURCE([[\nint main(void) { return (0); }]])"
            ),
            Some(Span::new(11, 12))
        );
        // A call that is itself an argument: the `[` before it is not part of the call.
        let nested = M4Source::new(
            "AC_TRY_LINK([#include <a.h>], [return a();], [x=1],\n[AC_TRY_LINK([#include <b.h>],\n[return b();], [x=2])])\ntail\n",
        );
        let whole = Span::new(1, nested.lines.len());
        assert_eq!(
            nested.find_probe(
                &whole,
                "AC_LINK_IFELSE",
                "AC_LANG_PROGRAM([[#include <b.h>]], [[return b();]])"
            ),
            Some(Span::new(2, 3))
        );
        // A program no call holds, a macro that is not a probe, and a span that ends early.
        assert_eq!(
            source.find_probe(&span, "AC_COMPILE_IFELSE", "AC_LANG_PROGRAM([[#include <x.h>]], [[]])"),
            None
        );
        assert_eq!(source.find_probe(&span, "AC_CHECK_HEADERS", second), None);
        assert_eq!(source.find_probe(&Span::new(1, 6), "AC_COMPILE_IFELSE", second), None);
    }

    #[test]
    fn crlf_is_folded() {
        let source = M4Source::new("a\r\nb\r\n");
        assert_eq!(source.lines, vec!["a", "b", ""]);
    }
}
