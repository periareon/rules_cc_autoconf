//! Small helpers for m4 argument text as it appears in marker payloads.
//!
//! Marker arguments are the macro's arguments after one level of m4 quoting
//! was removed (what the macro itself sees in `$1`, `$2`, ...).  Action
//! arguments therefore still contain macro calls such as
//! `AC_DEFINE([HAVE_X], [1])` and nested quoting such as `[[#include <x.h>]]`.

use std::sync::LazyLock;

use fancy_regex::{Captures as FancyCaptures, Regex as FancyRegex};
use indexmap::IndexSet;
use regex::Regex;

use crate::markers::MARKER_TAG;

static NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*").expect("the pattern is a literal"));
/// `dnl` as a word of a line (not `dnlfoo`).
static DNL_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\s)dnl(\s|$)").expect("the pattern is a literal"));

/// Strip one level of `[...]` quoting if the whole text is one quoted string.
pub fn unquote(text: &str) -> String {
    let stripped = text.trim();
    if stripped.len() >= 2 && stripped.starts_with('[') && stripped.ends_with(']') {
        let mut depth: i64 = 0;
        for (index, byte) in stripped.bytes().enumerate() {
            if byte == b'[' {
                depth += 1;
            } else if byte == b']' {
                depth -= 1;
                if depth == 0 && index != stripped.len() - 1 {
                    return stripped.to_string(); // `[a] b [c]`: not a single quoted string
                }
            }
        }
        return stripped[1..stripped.len() - 1].to_string();
    }
    stripped.to_string()
}

/// Split macro argument text on top-level commas, honouring `[]` and `()`.
///
/// Leading whitespace of each argument is dropped as m4 does; a single
/// empty argument list yields `[]`.
pub fn split_args(text: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut depth_q: usize = 0;
    let mut depth_p: usize = 0;
    let mut current = String::new();
    for char in text.chars() {
        if char == '[' {
            depth_q += 1;
        } else if char == ']' {
            depth_q = depth_q.saturating_sub(1);
        } else if depth_q == 0 && char == '(' {
            depth_p += 1;
        } else if depth_q == 0 && char == ')' {
            depth_p = depth_p.saturating_sub(1);
        } else if depth_q == 0 && depth_p == 0 && char == ',' {
            args.push(current.trim_start().to_string());
            current = String::new();
            continue;
        }
        current.push(char);
    }
    args.push(current.trim_start().to_string());
    if args.len() == 1 && args[0].trim().is_empty() {
        return Vec::new();
    }
    args
}

/// The index of the `)` matching the `(` at `open_index`, `()` inside `[...]` quoting not
/// counted (quote depth clamped at 0, as `split_args` does); None when the call is not closed.
pub fn call_end(text: &str, open_index: usize) -> Option<usize> {
    let mut depth: i64 = 0;
    let mut depth_q: usize = 0;
    for (index, byte) in text.bytes().enumerate().skip(open_index) {
        if byte == b'[' {
            depth_q += 1;
        } else if byte == b']' {
            depth_q = depth_q.saturating_sub(1);
        } else if depth_q == 0 && byte == b'(' {
            depth += 1;
        } else if depth_q == 0 && byte == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// A macro call found in argument text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The macro's name.
    pub name: String,
    /// The arguments with one level of quoting removed, as m4 would pass them.
    pub args: Vec<String>,
}

/// `NAME(args)` (or bare `NAME`) if `text` is exactly one macro call.
///
/// Trailing whitespace and `dnl` comments are tolerated; anything else
/// (two calls, shell around the call) yields None.
pub fn parse_call(text: &str) -> Option<Call> {
    let stripped = text.trim();
    let captures = NAME_RE.captures(stripped)?;
    let name = captures[1].to_string();
    let rest = &stripped[captures.get(0).expect("group 0 always matches").end()..];
    if rest.is_empty() {
        return Some(Call { name, args: Vec::new() });
    }
    if !rest.starts_with('(') {
        return None;
    }
    let end = call_end(rest, 0)?;
    let tail = rest[end + 1..].trim();
    if !tail.is_empty() && !tail.starts_with("dnl") {
        return None;
    }
    Some(Call {
        name,
        args: split_args(&rest[1..end]).iter().map(|a| unquote(a)).collect(),
    })
}

/// The macro calls `text` consists of, when it is nothing but calls (mpfr's
/// `AC_DEFINE([MPFR_WANT_FLOAT128], [2]) AC_DEFINE([mpfr_float128], [__float128])` as one
/// action), separated by whitespace or `dnl` comments; None for anything else.
pub fn parse_calls(text: &str) -> Option<Vec<Call>> {
    let mut calls: Vec<Call> = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let captures = NAME_RE.captures(rest)?;
        let name = captures[1].to_string();
        rest = &rest[captures.get(0).expect("group 0 always matches").end()..];
        if !rest.starts_with('(') {
            if rest.chars().next().is_some_and(|c| !c.is_whitespace()) {
                return None;
            }
            calls.push(Call { name, args: Vec::new() });
            continue;
        }
        let end = call_end(rest, 0)?;
        calls.push(Call {
            name,
            args: split_args(&rest[1..end]).iter().map(|a| unquote(a)).collect(),
        });
        rest = rest[end + 1..].trim();
        while rest.starts_with("dnl") {
            rest = match rest.find('\n') {
                None => "",
                Some(newline) => rest[newline + 1..].trim(),
            };
        }
    }
    if calls.is_empty() { None } else { Some(calls) }
}

/// Whitespace-separated words of a (literal) m4 list argument.
///
/// A backslash-newline continuation inside an unquoted list reaches the
/// macro as a `\` word; it is not a name.  A `dnl` and the rest of its line
/// is an m4 comment (flex's `AC_CHECK_FUNCS([dup2 dnl\nmemset dnl ...])`),
/// which m4 drops when the list is expanded.
pub fn words(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| {
            if DNL_WORD_RE.is_match(line) {
                line.split("dnl").next().expect("split yields at least one piece")
            } else {
                line
            }
        })
        .collect();
    lines
        .join(" ")
        .split_whitespace()
        .filter(|word| !word.trim_matches('\\').is_empty())
        .map(str::to_string)
        .collect()
}

/// One level of m4 quoting removed, as m4 does when it expands the text once more: the
/// outermost `[...]` pairs go, nested brackets stay (shell globs written `[[0-9]]` in the m4
/// become `[0-9]`).  For an option's action arguments, which the expansion recorded one level
/// short of what configure runs (gmp's `case $enableval in [yes|no|[02468]]) ;;`).
pub fn unquote_level(text: &str) -> String {
    let mut out = String::new();
    let mut depth: usize = 0;
    for char in text.chars() {
        if char == '[' {
            if depth > 0 {
                out.push(char);
            }
            depth += 1;
        } else if char == ']' && depth > 0 {
            depth -= 1;
            if depth > 0 {
                out.push(char);
            }
        } else {
            out.push(char);
        }
    }
    out
}

/// True when a list argument has no shell or m4 expansion in it.
pub fn is_literal_list(text: &str) -> bool {
    !text.contains('$') && !text.contains('`') && !text.contains('(')
}

/// The two parts of an `AC_LANG_PROGRAM` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LangProgram {
    /// The text before `main`.
    pub prologue: String,
    /// The body of `main`.
    pub body: String,
}

/// The two parts of an `AC_LANG_PROGRAM([prologue], [body])` argument.
pub fn lang_program(text: &str) -> Option<LangProgram> {
    let call = parse_call(text)?;
    if call.name != "AC_LANG_PROGRAM" {
        return None;
    }
    // The arguments are usually written `[[...]]`: one level goes when the
    // call is parsed, the other when AC_LANG_PROGRAM itself expands them.
    let mut args: Vec<String> = call.args.iter().map(|a| unquote(a)).collect();
    args.push(String::new());
    args.push(String::new());
    Some(LangProgram {
        prologue: args[0].clone(),
        body: args[1].clone(),
    })
}

/// The program of an `AC_LANG_SOURCE([program])` argument.
pub fn lang_source(text: &str) -> Option<String> {
    let call = parse_call(text)?;
    if call.name != "AC_LANG_SOURCE" {
        return None;
    }
    Some(call.args.first().map(|a| unquote(a)).unwrap_or_default())
}

/// The non-empty lines of an includes argument, stripped: its `#include` directives and
/// whatever else the project put there (declarations, conditionals).
pub fn includes_lines(text: &str) -> Vec<String> {
    text.replace('\r', "")
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

static CHANGEQUOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*changequote\([^)]*\)dnl[ \t]*\n?").expect("the pattern is a literal"));
static DNL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bdnl\b[^\n]*").expect("the pattern is a literal"));

/// Drop the m4-level noise raw argument text can carry: `changequote(...)dnl`
/// lines (used to put `[...]` globs in shell) and `dnl` comments.
pub fn strip_m4(text: &str) -> String {
    DNL_RE
        .replace_all(&CHANGEQUOTE_RE.replace_all(text, ""), "")
        .into_owned()
}

static M4SH_CALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bAS_(IF|CASE|VAR_SET|VAR_IF)\(").expect("the pattern is a literal"));

/// `AS_IF` and `AS_CASE` in action text spelled as the shell they expand to, their
/// arguments one level unquoted and rewritten in turn: `AS_IF([c1], [a1], [c2], [a2], [else])`
/// becomes `if c1; then a1 elif c2; then a2 else else fi`, `AS_CASE([w], [p1], [a1], ...,
/// [default])` becomes `case w in p1) a1 ;; ... *) default ;; esac`.  The macro calls inside
/// the arms stay as they are (placeholders, or calls `neutralize_macros` deals with), so an
/// option's actions written in m4sh (make's `--with-customs`, `AS_IF([test "$enableval" = yes],
/// [AC_DEFINE(...)])`) put their calls under the right shell condition.
pub fn m4sh_to_shell(text: &str) -> String {
    let mut out = String::new();
    let mut position = 0;
    loop {
        let Some(captures) = M4SH_CALL_RE.captures_at(text, position) else {
            out.push_str(&text[position..]);
            return out;
        };
        let whole = captures.get(0).expect("group 0 always matches");
        let Some(end) = call_end(text, whole.end() - 1) else {
            out.push_str(&text[position..]);
            return out;
        };
        let args: Vec<String> = split_args(&text[whole.end()..end])
            .iter()
            .map(|a| m4sh_to_shell(&unquote_level(a)))
            .collect();
        out.push_str(&text[position..whole.start()]);
        out.push_str(&match &captures[1] {
            "IF" => as_if(&args),
            "CASE" => as_case(&args),
            "VAR_SET" => as_var_set(&args),
            _ => as_var_if(&args),
        });
        position = end + 1;
    }
}

fn as_if(args: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut index = 0;
    while index + 1 < args.len() {
        let keyword = if parts.is_empty() { "if" } else { "elif" };
        let condition = match args[index].trim() {
            "" => ":",
            condition => condition,
        };
        parts.push(format!("{keyword} {condition}; then\n{}\n:\n", args[index + 1]));
        index += 2;
    }
    if parts.is_empty() {
        return args.first().cloned().unwrap_or_default();
    }
    if index < args.len() {
        parts.push(format!("else\n{}\n:\n", args[index]));
    }
    format!("\n{}fi\n", parts.concat())
}

/// `AS_VAR_SET([name], [value])`: `name=value` (quoted when the value has spaces).
fn as_var_set(args: &[String]) -> String {
    let name = args.first().map(|a| a.trim()).unwrap_or("");
    let value = args.get(1).map(|a| a.trim()).unwrap_or("");
    if name.is_empty() {
        return String::new();
    }
    if value.chars().any(char::is_whitespace) {
        format!("{name}=\"{value}\"")
    } else {
        format!("{name}={value}")
    }
}

/// `AS_VAR_IF([name], [value], [if-equal], [if-not])`: `if test "x$name" = xvalue; then ... fi`.
fn as_var_if(args: &[String]) -> String {
    let name = args.first().map(|a| a.trim()).unwrap_or("");
    let value = args.get(1).map(|a| a.trim()).unwrap_or("");
    if name.is_empty() {
        return String::new();
    }
    let mut if_args = vec![format!("test \"x${name}\" = x{value}")];
    if_args.extend(args.iter().skip(2).take(2).cloned());
    as_if(&if_args)
}

fn as_case(args: &[String]) -> String {
    let Some(word) = args.first() else {
        return String::new();
    };
    let mut lines = vec![format!("\ncase {} in", word.trim())];
    let mut index = 1;
    while index + 1 < args.len() {
        lines.push(format!("{}) {}\n:\n;;", args[index].trim(), args[index + 1]));
        index += 2;
    }
    if index < args.len() {
        lines.push(format!("*) {}\n:\n;;", args[index]));
    }
    lines.push("esac\n".to_string());
    lines.join("\n")
}

static MACRO_CALL_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"\b(_?(?:AC|AS|AM|AH|AU|gl|gt|m4)_[A-Za-z0-9_]*)\(").expect("the pattern is a literal")
});

/// Replace macro calls left in shell text (`AC_MSG_ERROR([...])`) by `:`.
///
/// Used on action arguments that are re-parsed as shell: the calls are not
/// shell and would derail the parser; their effect is not modeled anyway.
/// `placeholders` are (macro name, placeholder) pairs in expansion order, the
/// calls the text's node expanded to: a call whose name is the next pair's
/// becomes its placeholder instead, so the analysis sees it under the shell's
/// condition (gawk's `AC_DEFINE(NO_LINT)` under `test "$enableval" = no`).
/// The list is consumed in place, so one list serves consecutive texts.
pub fn neutralize_macros(text: &str, placeholders: Option<&mut Vec<(String, String)>>) -> String {
    let mut own: Vec<(String, String)> = Vec::new();
    let pending: &mut Vec<(String, String)> = placeholders.unwrap_or(&mut own);
    let mut text = text.to_string();
    // A macro called bare, without parentheses (make's `CF_NETLIBS` inside --with-customs' action):
    // the next pending placeholder when it is that call's.
    if !pending.is_empty() {
        text = UNEXPANDED_BARE_RE
            .replace_all(&text, |captures: &regex::Captures| {
                if pending.first().is_some_and(|(name, _)| name == &captures[2]) {
                    format!("{}{}", &captures[1], pending.remove(0).1)
                } else {
                    captures[0].to_string()
                }
            })
            .into_owned();
    }
    // The calls the placeholders stand for may be the project's own macros (mpfr's
    // MPFR_PARSE_DIRECTORY ahead of an AC_DEFINE): matched by name, whatever the prefix.
    let call_re: FancyRegex = if pending.is_empty() {
        MACRO_CALL_RE.clone()
    } else {
        let mut names: Vec<String> = pending
            .iter()
            .map(|(name, _)| fancy_regex::escape(name).into_owned())
            .collect::<IndexSet<_>>()
            .into_iter()
            .collect();
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        FancyRegex::new(&format!(
            r"(?:\b(_?(?:AC|AS|AM|AH|AU|gl|gt|m4)_[A-Za-z0-9_]*)|(?<![\w$@])({}))\(",
            names.join("|")
        ))
        .expect("escaped names make a valid pattern")
    };

    let replace = |captures: &FancyCaptures<str>, _end: usize| -> Option<String> {
        let name = captures.get(1).or_else(|| captures.get(2)).map_or("", |m| m.as_str());
        let at = pending.iter().position(|(pending_name, _)| pending_name == name);
        if let Some(at) = at {
            return Some(pending.remove(at).1);
        }
        Some(format!(": {name}")) // `:` ignores its arguments; no comment, `;;` may follow
    };

    replace_calls(&text, &call_re, replace)
}

/// `text` with every call `call_re` matches (the name and its `(`) replaced, arguments and
/// closing `)` included, by `replace(match, end)`, `end` the index of the `)` (of the `(` when
/// the call is not closed); a call `replace` declines (None) stays, and the scan resumes after
/// the match.
fn replace_calls(
    text: &str,
    call_re: &FancyRegex,
    mut replace: impl FnMut(&FancyCaptures<str>, usize) -> Option<String>,
) -> String {
    let mut out = String::new();
    let mut position = 0;
    loop {
        let Ok(Some(captures)) = call_re.captures_from_pos(text, position) else {
            out.push_str(&text[position..]);
            return out;
        };
        let whole = captures.get(0).expect("group 0 always matches");
        let end = call_end(text, whole.end() - 1).unwrap_or(whole.end() - 1);
        let Some(replacement) = replace(&captures, end) else {
            out.push_str(&text[position..whole.end()]);
            position = whole.end();
            continue;
        };
        out.push_str(&text[position..whole.start()]);
        out.push_str(&replacement);
        position = end + 1;
    }
}

/// A macro name is upper case by convention (PKG_CHECK_MODULES, AX_FOO, CF_NETLIBS, MPFR_X): a
/// mixed-case word with a parenthesis (`EVP_DecryptInit(`, `OPENSSL_init_ssl(` in a C snippet) is
/// not one.
static UNEXPANDED_CALL_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?<![A-Za-z0-9_$@.\-])([A-Z][A-Z0-9]*_[A-Z0-9_]*)(\()").expect("the pattern is a literal")
});
static UNEXPANDED_BARE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)([A-Z][A-Z0-9]*_[A-Z0-9_]*)[ \t]*$").expect("the pattern is a literal"));
/// Autoconf's and m4sh's own: never "undefined"; a call of one left in the shell is one the
/// expansion did not attribute (a call in a shell comment, an unbracketed call in a case arm).
const BUILTIN_PREFIXES: [&str; 11] = [
    "AC_", "AS_", "AM_", "AH_", "AU_", "AT_", "m4_", "_AC_", "_AS_", "_AM_", "_m4_",
];

/// Whether `name` is one of autoconf's or m4sh's own macros.
fn is_builtin(name: &str) -> bool {
    BUILTIN_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether position `at` of `text` lies in a shell comment: a `#` earlier on its line, at
/// the line's start or after whitespace, outside quotes, on a line that is not a marker.
fn in_shell_comment(text: &str, at: usize) -> bool {
    let start = text[..at].rfind('\n').map_or(0, |index| index + 1);
    let line = &text[start..at];
    if line.trim_start().starts_with(MARKER_TAG) {
        return false;
    }
    let mut quoted = false;
    let bytes = line.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'"' || *byte == b'\'' {
            quoted = !quoted;
        } else if *byte == b'#' && !quoted && (index == 0 || bytes[index - 1] == b' ' || bytes[index - 1] == b'\t') {
            return true;
        }
    }
    false
}

/// Replace calls of macros that were never defined by `:`.
///
/// A macro no m4 file defines (an autoconf-archive AX_* macro, pkg-config's
/// PKG_CHECK_MODULES, a macro directory the project did not declare) stays
/// as literal text in configure; as shell it is a syntax error that would
/// hide the condition of everything after it.  Returns the shell with each
/// such call (and each bare `PA_PROG_CC` line) replaced, the names, and apart
/// from them the autoconf builtins met this way (calls the expansion did not
/// attribute, which are not missing macros).  A call inside a shell comment
/// is left as it is: m4 expanded it, the shell never saw it.
pub fn neutralize_unexpanded(text: &str) -> (String, Vec<String>, Vec<String>) {
    let mut names: Vec<String> = Vec::new();
    let mut builtins: Vec<String> = Vec::new();

    let joined = replace_calls(
        text,
        &UNEXPANDED_CALL_RE,
        |captures: &FancyCaptures<str>, _end: usize| {
            let whole = captures.get(0).expect("group 0 always matches");
            let name = &captures[1];
            if in_shell_comment(text, whole.start()) {
                return None;
            }
            let bucket = if is_builtin(name) { &mut builtins } else { &mut names };
            if !bucket.iter().any(|known| known == name) {
                bucket.push(name.to_string());
            }
            Some(format!(": {name}"))
        },
    );

    let replaced = UNEXPANDED_BARE_RE.replace_all(&joined, |captures: &regex::Captures| {
        let name = &captures[2];
        let bucket = if is_builtin(name) { &mut builtins } else { &mut names };
        if !bucket.iter().any(|known| known == name) {
            bucket.push(name.to_string());
        }
        format!("{}: {name}", &captures[1])
    });

    (replaced.into_owned(), names, builtins)
}

/// Resolve the quadrigraphs autoconf authors use inside quoted C code.
pub fn quadrigraphs(text: &str) -> String {
    text.replace("@<:@", "[")
        .replace("@:>@", "]")
        .replace("@S|@", "$")
        .replace("@%:@", "#")
        .replace("@{:@", "(")
        .replace("@:}@", ")")
        .replace("@&t@", "")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Argument splitting, quoting and call parsing.

    #[test]
    fn test_split_args_respects_quotes_and_parens() {
        let cases: [(&str, Vec<&str>); 4] = [
            ("[a, b], [c]", vec!["[a, b]", "[c]"]),
            ("x, m4_if(a, b), [[d, e]]", vec!["x", "m4_if(a, b)", "[[d, e]]"]),
            ("", vec![]),
            ("a,,b", vec!["a", "", "b"]),
        ];
        for (text, expected) in cases {
            assert_eq!(split_args(text), expected, "{text:?}");
        }
    }

    #[test]
    fn test_unquote() {
        let cases = [
            ("[stdio.h]", "stdio.h"),
            ("[[#include <x.h>]]", "[#include <x.h>]"),
            ("[a] b [c]", "[a] b [c]"),
            ("  plain ", "plain"),
        ];
        for (text, expected) in cases {
            assert_eq!(unquote(text), expected, "{text:?}");
        }
    }

    #[test]
    fn test_parse_call() {
        let call = parse_call("AC_DEFINE([HAVE_X], [1], [Have X.])").unwrap();
        assert_eq!(call.name, "AC_DEFINE");
        assert_eq!(call.args, ["HAVE_X", "1", "Have X."]);
        let bare = parse_call("AC_PROG_CC").unwrap();
        assert_eq!(bare.args, Vec::<String>::new());
        assert_eq!(parse_call("x=yes"), None);
        assert_eq!(parse_call("AC_DEFINE([A]) AC_DEFINE([B])"), None);
        assert!(parse_call("AC_DEFINE([A])dnl").is_some());
    }

    #[test]
    fn test_parse_calls() {
        let calls = parse_calls("AC_DEFINE([A], [2])\n  AC_DEFINE([B]) dnl trailing\n AC_PROG_CC").unwrap();
        let summary: Vec<(&str, Vec<&str>)> = calls
            .iter()
            .map(|c| (c.name.as_str(), c.args.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            summary,
            [
                ("AC_DEFINE", vec!["A", "2"]),
                ("AC_DEFINE", vec!["B"]),
                ("AC_PROG_CC", vec![])
            ]
        );
        assert_eq!(parse_calls("AC_DEFINE([A]) x=yes"), None);
        assert_eq!(parse_calls("x=yes"), None);
        assert_eq!(parse_calls(""), None);
    }

    #[test]
    fn test_lang_program() {
        let program = lang_program("AC_LANG_PROGRAM([[#include <stdlib.h>\n  int x;]], [[return x;]])").unwrap();
        assert_eq!(program.prologue, "#include <stdlib.h>\n  int x;");
        assert_eq!(program.body, "return x;");
        assert_eq!(lang_program("AC_LANG_SOURCE([[int main(void) {}]])"), None);
        assert_eq!(
            lang_source("AC_LANG_SOURCE([[int main(void) {}]])").as_deref(),
            Some("int main(void) {}")
        );
    }

    #[test]
    fn test_lists_and_includes() {
        assert_eq!(words(" a.h\n b.h "), ["a.h", "b.h"]);
        assert!(is_literal_list("a b"));
        assert!(!is_literal_list("$gl_headers"));
        assert_eq!(
            includes_lines("#include <a.h>\n  #include <b.h>\n"),
            ["#include <a.h>", "#include <b.h>"]
        );
    }

    #[test]
    fn test_quadrigraphs() {
        assert_eq!(quadrigraphs("a@<:@2@:>@ @S|@x @%:@"), "a[2] $x #");
    }

    #[test]
    fn test_words_drop_line_continuations() {
        // `AC_CHECK_FUNCS(fnmatch memmove \\<newline> strpbrk)`: the backslash
        // reaches the macro as a word of its own.
        assert_eq!(
            words("fnmatch memmove \\\n\t\tstrpbrk"),
            ["fnmatch", "memmove", "strpbrk"]
        );
        assert_eq!(words("a \\ b"), ["a", "b"]);
    }

    #[test]
    fn test_neutralize_unexpanded() {
        let shell = concat!(
            "AX_COMPILE_CHECK_RETTYPE(major, 0,\n[#include <x.h>])\nPA_CROSS_COMPILE\n",
            "PKG_CHECK_MODULES([CATCH2], [catch2],, [AC_LANG_PUSH([C++])])\nFOO_BAR=1\n__RCCAC_NODE_5__\n"
        );
        let (text, names, _builtins) = neutralize_unexpanded(shell);
        assert_eq!(
            text,
            ": AX_COMPILE_CHECK_RETTYPE\n: PA_CROSS_COMPILE\n: PKG_CHECK_MODULES\nFOO_BAR=1\n__RCCAC_NODE_5__\n"
        );
        assert_eq!(
            names,
            ["AX_COMPILE_CHECK_RETTYPE", "PKG_CHECK_MODULES", "PA_CROSS_COMPILE"]
        );
        assert_eq!(
            neutralize_unexpanded("x=$(expr 1)\n"),
            ("x=$(expr 1)\n".to_string(), Vec::<String>::new(), Vec::<String>::new())
        );
    }

    // Unexpanded macros left in the shell.

    /// A macro nothing defines is reported; an autoconf builtin left in the shell is not a
    /// missing macro; a call in a shell comment stays; a mixed-case C call is not a macro.
    #[test]
    fn test_undefined_builtins_and_comments() {
        let (text, names, builtins) = neutralize_unexpanded(concat!(
            "#  AC_DEFINE(DEBUG)\nPKG_CHECK_MODULES([X], [y])\ncase $x in\n  yes) AC_CHECK_FUNCS(foo) ;;\nesac\n",
            "echo 'EVP_DecryptInit(ctx)'\nif test x = x; then # AX_FOO(bar)\n  :\nfi\n"
        ));
        assert_eq!(names, ["PKG_CHECK_MODULES"]);
        assert_eq!(builtins, ["AC_CHECK_FUNCS"]);
        assert!(text.contains("#  AC_DEFINE(DEBUG)"));
        assert!(text.contains("# AX_FOO(bar)"));
        assert!(text.contains(": PKG_CHECK_MODULES"));
        assert!(text.contains("EVP_DecryptInit(ctx)"));
    }

    // M4sh variable forms.

    /// nasm's PA_HAVE_FUNC: `AS_VAR_SET([cache],[yes])` is `cache=yes`; `AS_VAR_IF([cache],[yes],[a],[b])`
    /// tests the variable.
    #[test]
    fn test_as_var_set_and_as_var_if() {
        assert_eq!(m4sh_to_shell("AS_VAR_SET([cache],[yes])"), "cache=yes");
        assert_eq!(m4sh_to_shell("AS_VAR_SET([x],[a b])"), "x=\"a b\"");
        let shell = m4sh_to_shell("AS_VAR_IF([cache],[yes],[AC_DEFINE([HAVE_X], 1)],[:])");
        assert!(shell.contains("if test \"x$cache\" = xyes; then"));
        assert!(shell.contains("AC_DEFINE([HAVE_X], 1)"));
        assert!(shell.contains("else"));
    }
}
