//! A header recipe's sed program as `autoconf_hdr` substitutions.
//!
//! gnulib assembles `assert.h` from two files: `assert.in.h` through the usual placeholder sed,
//! then `verify.h` through a sed that cuts out its `verify` / `assume` half and renames what is
//! left (`_GL_VERIFY` to `_GL_STATIC_ASSERT`), which is how a one-argument `_Static_assert`
//! reaches compilers predating C23, gcc < 9 among them.  An `autoconf_hdr` has exact-text
//! `substitutions`, applied one after another in key order, and no sed.  This module runs the sed
//! program over the file at conversion time and derives a substitution set that reproduces its
//! output, a deleted range fenced off with `#if 0` / `#endif` rather than removed, and checks
//! that it does.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::{Captures, Regex};

static EXPRESSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-e\s+'([^']*)'").expect("the expression pattern is valid"));
// Python's `$` also matches before a final newline: `\n?\z` keeps that.
static SUBST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^s\|(.*)\|(.*)\|(g?)\n?\z").expect("the substitution pattern is valid"));
static RANGE_DELETE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/([^/]*)/,/([^/]*)/d\n?\z").expect("the range delete pattern is valid"));
static COMMENT_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*/\*.*\*/\s*\z").expect("the comment line pattern is valid"));
static BACKREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\(\d)").expect("the backreference pattern is valid"));
const ROUNDS: usize = 4;

/// `s|PATTERN|REPLACEMENT|g`.
#[derive(Debug, Clone)]
pub struct Subst {
    /// The basic regular expression, as Python's.
    pub pattern: Regex,
    /// The replacement, `\1` as `\g<1>`.
    pub replacement: String,
    /// The `g` flag.
    pub everywhere: bool,
}

impl PartialEq for Subst {
    fn eq(&self, other: &Self) -> bool {
        self.pattern.as_str() == other.pattern.as_str()
            && self.replacement == other.replacement
            && self.everywhere == other.everywhere
    }
}

impl Eq for Subst {}

/// `/START/,/END/d`: the lines from one matching START through the next matching END.
#[derive(Debug, Clone)]
pub struct RangeDelete {
    /// Where a deleted range opens.
    pub start: Regex,
    /// Where it closes.
    pub end: Regex,
}

impl PartialEq for RangeDelete {
    fn eq(&self, other: &Self) -> bool {
        self.start.as_str() == other.start.as_str() && self.end.as_str() == other.end.as_str()
    }
}

impl Eq for RangeDelete {}

/// One sed command the module knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A substitution.
    Subst(Subst),
    /// A range deletion.
    RangeDelete(RangeDelete),
}

/// The `-e '...'` expressions of a sed invocation, in order; None when one is not a
/// substitution or a range deletion.
pub fn parse(program: &str) -> Option<Vec<Command>> {
    let mut commands = Vec::new();
    for found in EXPRESSION_RE.captures_iter(program) {
        let expression = &found[1];
        if let Some(subst) = SUBST_RE.captures(expression) {
            commands.push(Command::Subst(Subst {
                pattern: basic_regex(&subst[1])?,
                replacement: replacement(&subst[2]),
                everywhere: &subst[3] == "g",
            }));
        } else {
            let delete = RANGE_DELETE_RE.captures(expression)?;
            commands.push(Command::RangeDelete(RangeDelete {
                start: basic_regex(&delete[1])?,
                end: basic_regex(&delete[2])?,
            }));
        }
    }
    Some(commands)
}

/// A POSIX basic regular expression as Python's: `\(` `\)` group and `\{` `\}` repeat,
/// while bare `(` `)` `{` `}` `+` `?` `|` are literal.
fn basic_regex(pattern: &str) -> Option<Regex> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if "(){}".contains(n) {
                out.push(n);
            } else {
                out.push('\\');
                out.push(n);
            }
            i += 2;
            continue;
        }
        if "(){}+?|".contains(c) {
            out.push('\\');
        }
        out.push(c);
        i += 1;
    }
    // NOTE(port): Python raises `re.error` for a pattern it cannot compile; the port refuses
    // the program instead.  The regex crate also reads `\<` and `\>` as word boundaries where
    // Python reads literal brackets.
    Regex::new(&out).ok()
}

/// sed's `\1` and `&` as Python's `\g<1>` and `\g<0>`.
fn replacement(text: &str) -> String {
    let text = text.replace("\\&", "\0");
    let text = BACKREF_RE.replace_all(&text, |m: &Captures| format!("\\g<{}>", &m[1]));
    text.replace('&', "\\g<0>").replace('\0', "&")
}

/// Python's `Match.expand`: `\g<N>`, `\N` and the string escapes over `template`.
fn expand(caps: &Captures, template: &str) -> String {
    let group = |name: &str| -> &str {
        let found = match name.parse::<usize>() {
            Ok(index) => caps.get(index),
            Err(_) => caps.name(name),
        };
        found.map_or("", |m| m.as_str())
    };
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = chars[i + 1];
        i += 2;
        match n {
            'g' if chars.get(i) == Some(&'<') => {
                let close = chars[i..].iter().position(|c| *c == '>');
                match close {
                    Some(at) => {
                        let name: String = chars[i + 1..i + at].iter().collect();
                        out.push_str(group(&name));
                        i += at + 1;
                    }
                    None => {
                        // NOTE(port): Python raises `re.error` on an unterminated group name.
                        out.push_str("\\g");
                    }
                }
            }
            '0'..='9' => {
                let mut digits = n.to_string();
                if n != '0' && matches!(chars.get(i), Some(d) if d.is_ascii_digit()) {
                    digits.push(chars[i]);
                    i += 1;
                }
                out.push_str(group(&digits));
            }
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\u{07}'),
            'b' => out.push('\u{08}'),
            'f' => out.push('\u{0c}'),
            'v' => out.push('\u{0b}'),
            '\\' => out.push('\\'),
            // NOTE(port): Python raises `re.error` for an unknown letter escape and keeps any
            // other escaped character with its backslash; the port keeps both.
            _ => {
                out.push('\\');
                out.push(n);
            }
        }
    }
    out
}

/// The program's output, one entry per input line, None where a line is deleted.  `seen`
/// collects each text a substitution matched and what it became.
pub fn run(commands: &[Command], text: &str, mut seen: Option<&mut IndexMap<String, String>>) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = Vec::new();
    let mut deleting = false;
    for line in text.split('\n') {
        if deleting {
            out.push(None);
            if commands
                .iter()
                .any(|c| matches!(c, Command::RangeDelete(d) if d.end.is_match(line)))
            {
                deleting = false;
            }
            continue;
        }
        let mut kept: Option<String> = Some(line.to_string());
        for command in commands {
            let Some(current) = kept.as_deref() else {
                break;
            };
            match command {
                Command::RangeDelete(delete) => {
                    if delete.start.is_match(current) {
                        // sed looks for the end pattern from the next line on.
                        kept = None;
                        deleting = true;
                    }
                }
                Command::Subst(subst) => {
                    let mut record = |m: &Captures| -> String {
                        let expanded = expand(m, &subst.replacement);
                        if let Some(seen) = seen.as_deref_mut() {
                            seen.entry(m[0].to_string()).or_insert_with(|| expanded.clone());
                        }
                        expanded
                    };
                    let limit = if subst.everywhere { 0 } else { 1 };
                    kept = Some(subst.pattern.replacen(current, limit, &mut record).into_owned());
                }
            }
        }
        out.push(kept);
    }
    out
}

/// A line that is one `/* ... */` comment.
pub fn is_comment_line(line: &str) -> bool {
    COMMENT_LINE_RE.is_match(line)
}

fn fence(line: &str, opening: bool) -> String {
    let keyword = if opening { "#if 0" } else { "#endif" };
    let body = line.trim();
    if is_comment_line(body) {
        format!("{keyword} {body}")
    } else {
        format!("{keyword} /* {body} */")
    }
}

/// As the resolver applies them: in key order, each over the whole text.
fn apply(substitutions: &BTreeMap<String, String>, text: &str) -> String {
    let mut text = text.to_string();
    for (key, value) in substitutions {
        text = text.replace(key.as_str(), value);
    }
    text
}

/// Exact-text substitutions whose application in key order yields `run`'s output over
/// `text`, with each deleted range left in place between `#if 0` and `#endif` lines.  The
/// substitutions matched during the run come first; where applying them in key order gives a
/// different line (a rename whose result a later rename matches again), that whole line is a
/// key of its own.  None when no such set is found.
pub fn substitutions(commands: &[Command], text: &str) -> Option<BTreeMap<String, String>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut seen: IndexMap<String, String> = IndexMap::new();
    let expected = run(commands, text, Some(&mut seen));
    if seen.values().any(|value| value.contains('\n')) {
        return None;
    }
    let mut pairs: BTreeMap<String, String> = seen
        .iter()
        .filter(|(key, value)| key != value)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut fences: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if expected[at].is_none() {
            let mut end = at;
            while end + 1 < lines.len() && expected[end + 1].is_none() {
                end += 1;
            }
            fences.push((at, end));
            pairs.insert(lines[at].to_string(), fence(lines[at], true));
            pairs.insert(lines[end].to_string(), fence(lines[end], false));
            at = end + 1;
        } else {
            at += 1;
        }
    }
    if fences.iter().any(|(start, end)| start == end) {
        return None; // a one-line range cannot be both ends of a fence
    }
    for _ in 0..ROUNDS {
        let applied = apply(&pairs, text);
        let got: Vec<&str> = applied.split('\n').collect();
        if got.len() != lines.len() {
            return None;
        }
        let wrong: Vec<usize> = (0..lines.len())
            .filter(|&at| match &expected[at] {
                Some(want) => want != got[at] && !lines[at].is_empty(),
                None => false,
            })
            .collect();
        let bad_fences = fences
            .iter()
            .any(|&(start, end)| got[start] != fence(lines[start], true) || got[end] != fence(lines[end], false));
        if wrong.is_empty() && !bad_fences {
            return Some(pairs);
        }
        if bad_fences {
            return None;
        }
        for at in wrong {
            let want = expected[at].clone().expect("a wrong line is one the run kept");
            pairs.insert(lines[at].to_string(), want);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // The shape of gnulib's verify.h, cut down: a guard, a block that is live only once copied
    // into assert.h, and the `verify` / `assume` half between the omit markers.
    const VERIFY_H: &str = "#ifndef _GL_VERIFY_H
#define _GL_VERIFY_H

#define _GL_VERIFY(R, DIAGNOSTIC, ...) _gl_verify_type (R)
#ifdef _GL_STATIC_ASSERT_H
# define _Static_assert(...) _GL_VERIFY (__VA_ARGS__, \"static assertion failed\", -)
#endif

/* @assert.h omit start@  */
#define verify(R) _GL_VERIFY (R, \"verify (\" #R \")\", -)
/* @assert.h omit end@  */

#endif
";
    const PROGRAM: &str = "sed -e '/@assert.h omit start@/,/@assert.h omit end@/d' -e 's|_gl_verify|_gl_static_assert|g' \
                           -e 's|_GL_VERIFY|_GL_STATIC_ASSERT|g' -e 's|_GL\\(_STATIC_ASSERT_H\\)|_GL_M4\\1|g'";

    fn pairs(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn kept(out: &[Option<String>]) -> Vec<&str> {
        out.iter().filter_map(|line| line.as_deref()).collect()
    }

    #[test]
    fn test_parse() {
        let commands = parse(PROGRAM).unwrap();
        let kinds: Vec<&str> = commands
            .iter()
            .map(|c| match c {
                Command::Subst(_) => "Subst",
                Command::RangeDelete(_) => "RangeDelete",
            })
            .collect();
        assert_eq!(kinds, ["RangeDelete", "Subst", "Subst", "Subst"]);
        let Some(Command::Subst(last)) = commands.last() else {
            panic!("the last command is a substitution");
        };
        assert_eq!(last.pattern.as_str(), "_GL(_STATIC_ASSERT_H)");
        assert_eq!(last.replacement, "_GL_M4\\g<1>");
        assert!(last.everywhere);
        // A command this module does not know (a single-line delete, `y`, `p`) refuses the program.
        assert_eq!(parse("sed -e '/x/d'"), None);
        assert_eq!(parse("sed -e 'y/abc/xyz/'"), None);
        assert_eq!(
            parse("sed -n -e 's|a|b|'"),
            Some(vec![Command::Subst(Subst {
                pattern: Regex::new("a").unwrap(),
                replacement: "b".to_string(),
                everywhere: false,
            })])
        );
    }

    #[test]
    fn test_basic_regex_and_replacement() {
        assert_eq!(basic_regex("a(b)").unwrap().as_str(), "a\\(b\\)");
        assert_eq!(basic_regex("a\\(b\\)+").unwrap().as_str(), "a(b)\\+");
        assert_eq!(basic_regex("x\\{2\\}").unwrap().as_str(), "x{2}");
        assert_eq!(replacement("\\1&\\&"), "\\g<1>\\g<0>&");
    }

    /// The emulation deletes the range inclusive of both marker lines and applies the
    /// renames in order, so the renamed guard is renamed again by the later command.
    #[test]
    fn test_run_matches_sed() {
        let commands = parse(PROGRAM).unwrap();
        let out = run(&commands, VERIFY_H, None);
        assert_eq!(out[8..11], [None, None, None]);
        assert_eq!(
            kept(&out).join("\n"),
            "#ifndef _GL_M4_STATIC_ASSERT_H
#define _GL_M4_STATIC_ASSERT_H

#define _GL_STATIC_ASSERT(R, DIAGNOSTIC, ...) _gl_static_assert_type (R)
#ifdef _GL_M4_STATIC_ASSERT_H
# define _Static_assert(...) _GL_STATIC_ASSERT (__VA_ARGS__, \"static assertion failed\", -)
#endif


#endif
"
        );
    }

    /// The matched texts become substitutions; the guard lines, whose rename the later
    /// command renames again (something key-ordered exact replacement cannot do), are keys of
    /// their own; the deleted range is fenced with `#if 0`.
    #[test]
    fn test_substitutions_reproduce_sed() {
        let commands = parse(PROGRAM).unwrap();
        let found = substitutions(&commands, VERIFY_H).unwrap();
        assert_eq!(
            found,
            pairs(&[
                ("#define _GL_VERIFY_H", "#define _GL_M4_STATIC_ASSERT_H"),
                ("#ifndef _GL_VERIFY_H", "#ifndef _GL_M4_STATIC_ASSERT_H"),
                ("/* @assert.h omit end@  */", "#endif /* @assert.h omit end@  */"),
                ("/* @assert.h omit start@  */", "#if 0 /* @assert.h omit start@  */"),
                ("_GL_STATIC_ASSERT_H", "_GL_M4_STATIC_ASSERT_H"),
                ("_GL_VERIFY", "_GL_STATIC_ASSERT"),
                ("_gl_verify", "_gl_static_assert"),
            ])
        );
        let rendered = apply(&found, VERIFY_H);
        // Everything outside the fence is sed's output; the fence holds the deleted half.
        let out = run(&commands, VERIFY_H, None);
        let expected = kept(&out);
        let got: Vec<&str> = rendered.split('\n').collect();
        assert_eq!(got[8], "#if 0 /* @assert.h omit start@  */");
        assert_eq!(got[10], "#endif /* @assert.h omit end@  */");
        assert_eq!([&got[..8], &got[11..]].concat(), expected);
        // Older gnulib: the renames alone, no range and no second rename of the guard.
        let simple = parse("sed -e 's|_gl_verify|_gl_static_assert|g' -e 's|_GL_VERIFY|_GL_STATIC_ASSERT|g'").unwrap();
        assert_eq!(
            substitutions(&simple, VERIFY_H),
            Some(pairs(&[
                ("_GL_VERIFY", "_GL_STATIC_ASSERT"),
                ("_gl_verify", "_gl_static_assert")
            ]))
        );
    }

    /// A range that opens on the last line (sed looks for its end from the next line on, so it
    /// is one line) has no fence; renames whose results overlap (so no whole-line key settles
    /// them) are given up.
    #[test]
    fn test_substitutions_refused() {
        let at_end = parse("sed -e '/omit end/,/never/d'").unwrap();
        assert_eq!(substitutions(&at_end, &VERIFY_H.replace("\n#endif\n", "\n")), None);
        // From the start marker to the end of the file when the end pattern never matches.
        assert_eq!(
            run(&at_end, "a\nomit end\nb\nc\n", None),
            [Some("a".to_string()), None, None, None, None]
        );
        // The second rename matches the first's result, so key order (`X_H` before `_GL_VERIFY`)
        // misses it; the whole-line key `_GL_VERIFY_H` sorts after `_GL_VERIFY`, which has
        // consumed it by then.  (In verify.h the guard lines start with `#` and sort first.)
        let chained = parse("sed -e 's|_GL_VERIFY|X|g' -e 's|X_H|Y|g'").unwrap();
        assert_eq!(substitutions(&chained, "_GL_VERIFY_H\n"), None);
        assert_eq!(
            substitutions(&chained, "#ifndef _GL_VERIFY_H\n"),
            Some(pairs(&[
                ("#ifndef _GL_VERIFY_H", "#ifndef Y"),
                ("X_H", "Y"),
                ("_GL_VERIFY", "X")
            ]))
        );
        assert_eq!(substitutions(&[], "x\n"), Some(BTreeMap::new()));
    }
}
