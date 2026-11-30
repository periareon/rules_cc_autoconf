//! The second rendering of a project-mode package: the BUILD text `emit` renders, as the
//! generated `autoconf.bzl` and the hand-written `BUILD.bazel` that loads it.
//!
//! `autoconf.bzl` holds the package's targets as the body of one macro, `configure()`, with the
//! constants several rules share at the top level and `visibility("private")`, so only its own
//! package loads it.  It is made from the BUILD text after buildifier formatted that as a BUILD
//! file (one argument per line, the lists it sorts sorted), so the statements read as they would
//! in a BUILD file.  `BUILD.bazel` is written once, as a stub that calls the macro, and then
//! belongs to the maintainer: a rule it declares with a generated target's name replaces that
//! target (`emit::omit_replaced`).

use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::emit::{
    CHECKS_FILE, INDENT, LOAD_FILES, LOAD_LINE_RE, NAMESPACES, load_statement, merge_loads, quote, split_loads,
};
use crate::starlark::{self, Constant, Expr, ExprKind, Module, Node, StmtKind, SyntaxError};

/// The macro `autoconf.bzl` defines: the package's generated targets, called from its
/// BUILD.bazel, named as the script it stands for.
pub const MACRO: &str = "configure";
/// The macro's name before `configure`: a BUILD.bazel that still calls it gets an alias
/// (`to_bzl(former_alias=True)`), so a regeneration never breaks a hand-written file.
pub const FORMER_MACRO: &str = "autoconf_targets";
/// A BUILD text's call of the macro, by either name.
pub static MACRO_CALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?m)^({MACRO}|{FORMER_MACRO})\(")).expect("a valid pattern"));
/// The generated file of a project-mode package, beside the hand-written BUILD.bazel that loads
/// it.
pub const BZL_NAME: &str = "autoconf.bzl";
/// The hand-written file: written once as a stub, never regenerated.
pub const BUILD_NAME: &str = "BUILD.bazel";
/// The repository of the rules, as a generated module names it.
pub const RULES_REPO: &str = "@rules_cc_autoconf";

/// What a BUILD file calls by a bare name that a .bzl file has as well; any other bare callee a
/// BUILD file has without a `load()` is a member of `native` in a .bzl file.
const STARLARK_BUILTINS: [&str; 32] = [
    "load",
    "visibility",
    "select",
    "fail",
    "print",
    "len",
    "str",
    "int",
    "bool",
    "float",
    "list",
    "dict",
    "tuple",
    "range",
    "sorted",
    "reversed",
    "enumerate",
    "zip",
    "min",
    "max",
    "any",
    "all",
    "hasattr",
    "getattr",
    "dir",
    "repr",
    "type",
    "hash",
    "struct",
    "depset",
    "Label",
    "provider",
];
static DOCSTRING_RE: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r#"(?s)\A("""|''')(.*?)\1[ \t]*\n?"#).expect("a valid pattern"));
static INNER_ASSIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^{INDENT}([A-Z][A-Z0-9_]*) = ")).expect("a valid pattern"));
const STUB_COMMENT: &str = "# The targets of configure.ac and the Makefile.am files, declared by the generated\n\
                            # autoconf.bzl beside this file; this file is hand-written and kept as it is.  A target\n\
                            # added below is the module's own; one named like a generated target replaces it at the\n\
                            # next conversion.";
const SUMMARY: &str = "The targets configure.ac and the Makefile.am files describe, in the package that calls this.";

/// What `to_bzl` and `assigned_names` raise: the parser's `SyntaxError`, or a `ValueError` of
/// the chunk rewriting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The text does not parse.
    #[error("{0}")]
    Syntax(#[from] SyntaxError),
    /// A statement's lines are not shaped as rendered.
    #[error("{0}")]
    Value(String),
}

/// The names the `load()` statements of a parsed BUILD text bind.
fn loaded_symbols(module: &Module) -> IndexSet<String> {
    let mut out = IndexSet::new();
    for node in &module.body {
        if let StmtKind::Load { args, .. } = &node.kind {
            out.extend(args.iter().map(|(local, _)| local.clone()));
        }
    }
    out
}

/// A call of a bare name no `load()` binds and Starlark has no builtin for: a member of `native`
/// in a .bzl file.
fn is_native_call(node: &Expr, loaded: &IndexSet<String>) -> bool {
    match &node.kind {
        ExprKind::Call { func, .. } => match &func.kind {
            ExprKind::Name(name) => !loaded.contains(name) && !STARLARK_BUILTINS.contains(&name.as_str()),
            _ => false,
        },
        _ => false,
    }
}

/// Python's `str.splitlines()`: the lines without their terminators, which are `\n`, `\r`,
/// `\r\n` and the other Unicode line boundaries.
fn splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                lines.push(std::mem::take(&mut current));
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// `render_each`'s comprehension statement as a `for` loop: inside a function a bare
/// comprehension is an expression without effect (buildifier's `no-effect`).  A loop variable
/// the body does not read gets the `_` prefix (`unused-variable`).
fn comprehension_as_loop(chunk: Vec<String>) -> Result<Vec<String>, Error> {
    let open_at = chunk
        .iter()
        .position(|line| line == "[")
        .ok_or_else(|| Error::Value("'[' is not in list".to_string()))?;
    let for_prefix = format!("{INDENT}for ");
    if chunk.last().map(String::as_str) != Some("]")
        || !chunk
            .get(chunk.len().wrapping_sub(2))
            .is_some_and(|line| line.starts_with(&for_prefix))
    {
        return Ok(chunk);
    }
    let body: Vec<String> = chunk[open_at + 1..chunk.len() - 2].to_vec();
    let clause = &chunk[chunk.len() - 2].trim()["for ".len()..];
    let (target, source) = clause.split_once(" in ").unwrap_or((clause, ""));
    let body_text = body.join("\n");
    let variables: Vec<String> = target
        .split(',')
        .map(str::trim)
        .map(|v| {
            let read = Regex::new(&format!(r"\b{}\b", regex::escape(v))).expect("a valid pattern");
            if read.is_match(&body_text) {
                v.to_string()
            } else {
                format!("_{v}")
            }
        })
        .collect();
    let mut out: Vec<String> = chunk[..open_at].to_vec();
    out.push(format!("for {} in {source}:", variables.join(", ")));
    out.extend(body);
    Ok(out)
}

/// The macro's statements without a constant no other statement reads (gawk's BISON_HDRS once
/// BUILD.bazel declares the program that read it): an unused variable in a function, which
/// buildifier flags; at the top level it would be loadable and is kept.
fn without_unread_constants(mut chunks: Vec<Vec<String>>) -> Vec<Vec<String>> {
    loop {
        let mut names: IndexMap<String, usize> = IndexMap::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let first = chunk.iter().find(|line| !line.trim_start().starts_with('#'));
            if let Some(m) = first.and_then(|line| INNER_ASSIGN_RE.captures(line)) {
                names.insert(m[1].to_string(), i);
            }
        }
        let unread: Vec<usize> = names
            .iter()
            .filter(|(name, i)| {
                let read = Regex::new(&format!(r"\b{name}\b")).expect("a valid pattern");
                !chunks
                    .iter()
                    .enumerate()
                    .any(|(j, c)| j != **i && read.is_match(&c.join("\n")))
            })
            .map(|(_, i)| *i)
            .collect();
        if unread.is_empty() {
            return chunks;
        }
        chunks = chunks
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !unread.contains(i))
            .map(|(_, c)| c)
            .collect();
    }
}

/// The chunks of `text` as Python's `textwrap.TextWrapper._split` makes them with
/// `break_on_hyphens`: whitespace runs, words, and hyphenated words split after their hyphens.
static WORDSEP_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    let ws = r"[\t\n\x0b\x0c\r ]";
    let nws = r"[^\t\n\x0b\x0c\r ]";
    let wp = r#"[\w!"'&.,?]"#;
    let lt = r"[^\d\W]";
    let pattern = format!(
        "({ws}+|(?<={wp})-{{2,}}(?=\\w)|{nws}+?(?:-(?:(?<={lt}{{2}}-)|(?<={lt}-{lt}-))(?={lt}-?{lt})|(?={ws}|\\z)|(?<={wp})(?=-{{2,}}\\w)))"
    );
    fancy_regex::Regex::new(&pattern).expect("a valid pattern")
});

/// Python's `textwrap.wrap(text, width)` with the default options: tabs expanded, whitespace
/// replaced by spaces, words split on hyphens, long words broken, whitespace dropped at line
/// ends.
fn textwrap_wrap(text: &str, width: usize) -> Vec<String> {
    // _munge_whitespace: expandtabs(8), then every whitespace character a space.
    let mut munged = String::new();
    let mut column = 0;
    for c in text.chars() {
        match c {
            '\t' => {
                let pad = 8 - column % 8;
                munged.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            '\n' | '\r' => {
                munged.push(' ');
                column = 0;
            }
            '\x0b' | '\x0c' | ' ' => {
                munged.push(' ');
                column += 1;
            }
            c => {
                munged.push(c);
                column += 1;
            }
        }
    }
    // _split: `re.split` with the one capturing group, the empty pieces dropped.
    let mut chunks: Vec<String> = Vec::new();
    let mut previous = 0;
    for m in WORDSEP_RE.find_iter(&munged).flatten() {
        chunks.push(munged[previous..m.start()].to_string());
        chunks.push(m.as_str().to_string());
        previous = m.end();
    }
    chunks.push(munged[previous..].to_string());
    chunks.retain(|c| !c.is_empty());
    // _wrap_chunks.
    let len = |s: &str| s.chars().count();
    let mut lines: Vec<String> = Vec::new();
    chunks.reverse();
    while !chunks.is_empty() {
        let mut cur_line: Vec<String> = Vec::new();
        let mut cur_len = 0;
        if chunks.last().is_some_and(|c| c.trim().is_empty()) && !lines.is_empty() {
            chunks.pop();
        }
        while let Some(chunk) = chunks.last() {
            let l = len(chunk);
            if cur_len + l <= width {
                cur_len += l;
                cur_line.push(chunks.pop().expect("the chunk was just seen"));
            } else {
                break;
            }
        }
        if let Some(chunk) = chunks.last()
            && len(chunk) > width
        {
            // _handle_long_word with break_long_words and break_on_hyphens.
            let space_left = if width < 1 { 1 } else { width - cur_len };
            let chars: Vec<char> = chunk.chars().collect();
            let mut end = space_left;
            if chars.len() > space_left {
                let hyphen = chars[..space_left].iter().rposition(|c| *c == '-');
                if let Some(hyphen) = hyphen
                    && hyphen > 0
                    && chars[..hyphen].iter().any(|c| *c != '-')
                {
                    end = hyphen + 1;
                }
            }
            cur_line.push(chars[..end].iter().collect());
            let rest: String = chars[end..].iter().collect();
            if let Some(last) = chunks.last_mut() {
                *last = rest;
            }
            // (The Python recounts `cur_len` here; nothing reads it again without `max_lines`.)
        }
        if cur_line.last().is_some_and(|c| c.trim().is_empty()) {
            cur_line.pop();
        }
        if !cur_line.is_empty() {
            lines.push(cur_line.concat());
        }
    }
    lines
}

/// A rendered (and buildifier-formatted) BUILD text as the package's `autoconf.bzl`: the
/// docstring and the `load()`s stay at the top, `visibility("private")` follows, a constant stays
/// at the top level unless it calls `glob()` or reads one that moved, and everything else goes
/// into the `configure()` macro: indented, `native.` on what a BUILD file calls without a load, a
/// comprehension statement written as a `for` loop.  Lines that continue a multi-line string keep
/// their column.  `replaced` names the generated targets left out for BUILD.bazel's own; the
/// macro's docstring says so.  `former_alias` adds `autoconf_targets = configure` for a
/// BUILD.bazel that still calls the macro by its former name.
pub fn to_bzl(text: &str, replaced: &[String], former_alias: bool) -> Result<String, Error> {
    let mut lines = splitlines(text);
    let module = starlark::parse(text)?;
    let loaded = loaded_symbols(&module);
    // Right to left on each line, so the earlier columns hold.
    let mut native_calls: Vec<&Expr> = starlark::walk_module(&module)
        .into_iter()
        .filter_map(|node| match node {
            Node::Expr(expr) if is_native_call(expr, &loaded) => Some(expr),
            _ => None,
        })
        .collect();
    native_calls.sort_by_key(|call| std::cmp::Reverse((call.pos.lineno, call.pos.col_offset)));
    for native_call in native_calls {
        let line = lines
            .get_mut(native_call.pos.lineno - 1)
            .expect("the parser's line numbers index the text's lines");
        let (head, tail) = line.split_at(native_call.pos.col_offset);
        *line = format!("{head}native.{tail}");
    }
    let continued: IndexSet<usize> = starlark::walk_module(&module)
        .into_iter()
        .filter_map(|node| match node {
            Node::Expr(Expr {
                pos,
                kind: ExprKind::Constant(Constant::Str(_)),
            }) if pos.end_lineno > pos.lineno => Some(pos.lineno + 1..=pos.end_lineno),
            _ => None,
        })
        .flatten()
        .collect();
    let mut docstring: Vec<String> = Vec::new();
    let mut loads: Vec<String> = Vec::new();
    let mut top: Vec<Vec<String>> = Vec::new();
    let mut inner: Vec<Vec<String>> = Vec::new();
    let mut moved: IndexSet<String> = IndexSet::new();
    let mut previous_end = 0;
    for (index, node) in module.body.iter().enumerate() {
        // The comment lines above a statement belong to it.
        let mut chunk_start = previous_end + 1;
        previous_end = node.pos.end_lineno;
        let lo = (chunk_start - 1).min(lines.len());
        let hi = previous_end.min(lines.len()).max(lo);
        let mut chunk: Vec<String> = lines[lo..hi].to_vec();
        while chunk.first().is_some_and(|line| line.trim().is_empty()) {
            chunk.remove(0);
            chunk_start += 1;
        }
        let call = match &node.kind {
            StmtKind::Expr(expr) => Some(expr),
            _ => None,
        };
        if index == 0
            && let Some(Expr {
                kind: ExprKind::Constant(Constant::Str(_)),
                ..
            }) = call
        {
            docstring = chunk;
            continue;
        }
        if let StmtKind::Load { .. } = &node.kind {
            loads.extend(chunk);
            continue;
        }
        if let StmtKind::Assign { targets, value } = &node.kind
            && let [target] = targets.as_slice()
            && let ExprKind::Name(target_name) = &target.kind
        {
            let reads: IndexSet<&str> = starlark::walk_expr(value)
                .into_iter()
                .filter_map(Expr::as_name)
                .collect();
            if !reads.iter().any(|name| moved.contains(*name))
                && !starlark::walk_expr(value)
                    .into_iter()
                    .any(|n| is_native_call(n, &loaded))
            {
                top.push(chunk);
                continue;
            }
            moved.insert(target_name.clone());
        }
        if let Some(Expr {
            kind: ExprKind::ListComp(_),
            ..
        }) = call
        {
            chunk = comprehension_as_loop(chunk)?;
        }
        if chunk.iter().any(|line| line.starts_with("native.package(")) {
            // Allowed in a macro; buildifier advises against it in .bzl files in general.
            chunk.insert(0, "# buildifier: disable=native-package".to_string());
        }
        inner.push(
            chunk
                .into_iter()
                .enumerate()
                .map(|(i, line)| {
                    if line.is_empty() || continued.contains(&(chunk_start + i)) {
                        line
                    } else {
                        format!("{INDENT}{line}")
                    }
                })
                .collect(),
        );
    }
    let inner = without_unread_constants(inner);
    // buildifier's function-docstring-header: a one-line summary first.
    let mut doc = vec![format!("{INDENT}\"\"\"{SUMMARY}\"\"\"")];
    if !replaced.is_empty() {
        let left_out = textwrap_wrap(
            &format!("Left out, since BUILD.bazel declares them: {}.", replaced.join(", ")),
            95,
        );
        doc = vec![format!("{INDENT}\"\"\"{SUMMARY}"), String::new()];
        doc.extend(left_out.iter().map(|line| format!("{INDENT}{line}")));
        doc.push(format!("{INDENT}\"\"\""));
    }
    let mut out: Vec<String> = Vec::new();
    if !docstring.is_empty() {
        out.extend(docstring);
        out.push(String::new());
    }
    if !loads.is_empty() {
        out.extend(loads);
        out.push(String::new());
    }
    out.push("visibility(\"private\")".to_string());
    out.push(String::new());
    for chunk in top {
        out.extend(chunk);
        out.push(String::new());
    }
    out.push("# buildifier: disable=unnamed-macro".to_string());
    out.push(format!("def {MACRO}():"));
    out.extend(doc);
    let mut body: Vec<String> = inner
        .into_iter()
        .flat_map(|chunk| std::iter::once(String::new()).chain(chunk))
        .collect();
    if body.is_empty() {
        body = vec![String::new(), format!("{INDENT}pass")];
    }
    if former_alias {
        body.push(String::new());
        body.push(format!(
            "# The macro's former name, which BUILD.bazel still calls; load `{MACRO}` instead."
        ));
        body.push(format!("{FORMER_MACRO} = {MACRO}"));
    }
    out.extend(body);
    Ok(format!("{}\n", out.join("\n")))
}

/// The names an `autoconf.bzl` assigns at the top level (loadable by BUILD.bazel) and inside the
/// macro (not).
pub fn assigned_names(bzl_text: &str) -> Result<(IndexSet<String>, IndexSet<String>), Error> {
    let module = starlark::parse(bzl_text)?;
    let assigned = |stmt: &starlark::Stmt| -> Vec<String> {
        match &stmt.kind {
            StmtKind::Assign { targets, .. } => {
                targets.iter().filter_map(|t| t.as_name().map(str::to_string)).collect()
            }
            _ => Vec::new(),
        }
    };
    let top: IndexSet<String> = module.body.iter().flat_map(assigned).collect();
    let inner: IndexSet<String> = module
        .body
        .iter()
        .filter(|f| matches!(f.kind, StmtKind::FunctionDef { .. }))
        .flat_map(|f| starlark::walk([Node::Stmt(f)]))
        .filter_map(|node| match node {
            Node::Stmt(stmt) => Some(assigned(stmt)),
            Node::Expr(_) => None,
        })
        .flatten()
        .collect();
    Ok((top, inner))
}

static IDENTIFIER_RE: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"(?<![\w.])([A-Za-z_][A-Za-z0-9_]*)").expect("a valid pattern"));

/// Every name a BUILD text reads: the rules it calls, the namespaces it reads
/// (`checks.AC_DEFINE`), the constants it uses (`NO_WARNINGS`).  A text the parser cannot parse
/// falls back to its identifiers, an over-approximation.
pub fn names_used(text: &str) -> IndexSet<String> {
    match starlark::parse(text) {
        Ok(module) => starlark::walk_module(&module)
            .into_iter()
            .filter_map(|node| match node {
                Node::Expr(expr) => expr.as_name().map(str::to_string),
                Node::Stmt(_) => None,
            })
            .collect(),
        Err(_) => IDENTIFIER_RE
            .captures_iter(text)
            .flatten()
            .filter_map(|m| m.get(1).map(|g| g.as_str().to_string()))
            .collect(),
    }
}

/// The `load()` statements a hand-written BUILD text needs for the names it uses without loading
/// them: from `autoconf.bzl`'s loads first, then from the table of known rules for what the
/// generated file no longer loads because BUILD.bazel took over its only user (make's
/// cc_binary).  For the layout before `autoconf.bzl`, which let the hand text lean on the
/// generated file's loads.
pub fn loads_needed(hand_text: &str, bzl_text: &str) -> Vec<String> {
    let hand_loaded = starlark::parse(hand_text)
        .map(|module| loaded_symbols(&module))
        .unwrap_or_default();
    let mut needed: IndexSet<String> = names_used(hand_text)
        .into_iter()
        .filter(|name| !hand_loaded.contains(name) && !STARLARK_BUILTINS.contains(&name.as_str()))
        .collect();
    let mut out: Vec<String> = Vec::new();
    for statement in split_loads(bzl_text).0 {
        let Some(m) = LOAD_LINE_RE.captures(statement.trim()) else {
            continue;
        };
        let mut entries: IndexMap<String, String> = IndexMap::new();
        for s in m[2].split(',') {
            let name = if s.contains('=') {
                s.split('=').next().unwrap_or_default().trim().to_string()
            } else {
                s.trim().trim_matches('"').to_string()
            };
            entries.insert(name, s.trim().to_string());
        }
        let wanted: Vec<&str> = entries
            .iter()
            .filter(|(name, _)| needed.contains(*name))
            .map(|(_, entry)| entry.as_str())
            .collect();
        if !wanted.is_empty() {
            out.push(format!("load({}, {})", &m[1], wanted.join(", ")));
            needed.retain(|name| !entries.contains_key(name));
        }
    }
    let known: IndexMap<&str, &str> = LOAD_FILES
        .into_iter()
        .chain(NAMESPACES.into_iter().map(|name| (name, CHECKS_FILE)))
        .collect();
    let mut missing: Vec<&String> = needed.iter().filter(|name| known.contains_key(name.as_str())).collect();
    missing.sort();
    out.extend(
        missing
            .into_iter()
            .map(|name| load_statement(known[name.as_str()], &[quote(name)], RULES_REPO)),
    );
    merge_loads(&out)
}

/// The hand-written BUILD.bazel of a generated package as the converter writes it once: a
/// docstring the hand text opens with, the `load()`s (the hand text's, `loads`, and
/// `autoconf.bzl`'s macro with the top-level constants `symbols` the hand text reads), the macro
/// call under its comment unless the text has one, then the hand text as given.  `hand_text` is
/// empty for the plain stub.
pub fn build_file(hand_text: &str, symbols: &[String], loads: &[String]) -> String {
    let (hand_loads, body) = split_loads(hand_text);
    let mut body = body.trim_matches('\n').to_string();
    let mut docstring = String::new();
    if let Ok(Some(m)) = DOCSTRING_RE.find(&body) {
        docstring = m.as_str().trim_end_matches('\n').to_string();
        body = body[m.end()..].trim_matches('\n').to_string();
    }
    let mut ours: IndexSet<&str> = IndexSet::from([MACRO]);
    ours.extend(symbols.iter().map(String::as_str));
    let mut ours: Vec<&str> = ours.into_iter().collect();
    ours.sort_unstable();
    let ours_symbols: Vec<String> = ours.iter().map(|s| quote(s)).collect();
    let ours = load_statement(&format!(":{BZL_NAME}"), &ours_symbols, "");
    let mut parts: Vec<String> = Vec::new();
    if !docstring.is_empty() {
        parts.push(docstring);
    }
    let mut all_loads: Vec<String> = hand_loads;
    all_loads.extend(loads.iter().cloned());
    all_loads.push(ours);
    parts.push(merge_loads(&all_loads).join("\n"));
    if !MACRO_CALL_RE.is_match(&body) {
        parts.push(format!("{STUB_COMMENT}\n{MACRO}()"));
    }
    if !body.is_empty() {
        parts.push(body);
    }
    format!("{}\n", parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_TEXT: &str = r#""""gzip 1.15's targets.

@generated by rules_cc_autoconf
"""

load("@bazel_skylib//rules:common_settings.bzl", "bool_flag")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc_autoconf//autoconf:autoconf.bzl", "autoconf")

exports_files(["COPYING"])

NO_WARNINGS = select({
    "@rules_cc//cc/compiler:msvc-cl": ["/w"],
    "//conditions:default": ["-w"],
})

COPTS = NO_WARNINGS + ["-DX"]

# The optional parts.
BOOL_OPTIONS = {
    "nls": True,
}

[
    bool_flag(
        name = name,
        build_setting_default = default,
        visibility = ["//visibility:public"],
    )
    for name, default in BOOL_OPTIONS.items()
]

[
    config_setting(
        name = name + "_enabled",
        flag_values = {":" + name: "True"},
    )
    for name, default in BOOL_OPTIONS.items()
]

package(default_package_metadata = [":package_metadata"])

SRC_HDRS = glob(["src/*.h"])

ALL_HDRS = SRC_HDRS + ["x.h"]

# Read by a target BUILD.bazel replaced.
UNREAD_HDRS = glob(["unread/*.h"])

# The configured header.
autoconf(
    name = "autoconf",
    checks = [],
    out = "config.h",
)

cc_library(
    name = "gzip",
    srcs = ["gzip.c"] + ALL_HDRS,
    copts = COPTS,
    deps = [":autoconf"],
)

genrule(
    name = "version_h",
    outs = ["version.h"],
    cmd = """\
echo a
  echo b > $@""",
)

alias(
    name = "z",
    actual = ":gzip",
)
"#;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn set(items: &[&str]) -> IndexSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn index(text: &str, needle: &str) -> usize {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {text:?}"))
    }

    #[test]
    fn test_to_bzl() {
        // A BUILD text as autoconf.bzl: docstring and loads on top, then `visibility("private")`;
        // the constants free of glob() stay at the top level (loadable by BUILD.bazel), the
        // others move into the macro with whatever reads them; bare natives get `native.`;
        // comprehension statements become `for` loops with unread loop variables underscored; a
        // multi-line string keeps its columns; the replaced targets are named in the macro's
        // docstring.
        let text = to_bzl(BUILD_TEXT, &strings(&["gzip"]), false).unwrap();
        let (head, body) = text.split_once("def configure():\n").unwrap();
        assert!(head.starts_with("\"\"\"gzip 1.15's targets.\n\n@generated by rules_cc_autoconf\n\"\"\"\n\nload("));
        assert!(index(head, "@rules_cc_autoconf//autoconf:autoconf.bzl") < index(head, "visibility(\"private\")"));
        assert!(head.contains("\nNO_WARNINGS = select({\n"));
        assert!(head.contains("\nCOPTS = NO_WARNINGS + [\"-DX\"]\n"));
        assert!(head.contains("\n# The optional parts.\nBOOL_OPTIONS = {\n"));
        assert!(head.trim_end().ends_with("# buildifier: disable=unnamed-macro"));
        assert!(!head.contains("SRC_HDRS") && !head.contains("ALL_HDRS"));
        assert!(body.starts_with(concat!(
            "    \"\"\"The targets configure.ac and the Makefile.am files describe, in the package that calls ",
            "this.\n\n    Left out, since BUILD.bazel declares them: gzip.\n    \"\"\"\n"
        )));
        assert!(body.contains("    native.exports_files([\"COPYING\"])\n"));
        assert!(
            body.contains(
                "    for name, default in BOOL_OPTIONS.items():\n        bool_flag(\n            name = name,"
            )
        );
        assert!(body.contains("    for name, _default in BOOL_OPTIONS.items():\n        native.config_setting(\n"));
        assert!(body.contains("    SRC_HDRS = native.glob([\"src/*.h\"])\n\n    ALL_HDRS = SRC_HDRS + [\"x.h\"]\n"));
        assert!(!text.contains("UNREAD_HDRS")); // read by nothing left in the macro: an unused variable
        assert!(body.contains("    # buildifier: disable=native-package\n    native.package(default_package_metadata"));
        assert!(body.contains("    # The configured header.\n    autoconf(\n        name = \"autoconf\",\n"));
        assert!(body.contains(
            "    native.genrule(\n        name = \"version_h\",\n        outs = [\"version.h\"],\n        cmd = \"\"\"\\\necho a\n  echo b > $@\"\"\",\n    )"
        ));
        assert!(
            body.trim_end()
                .ends_with("    native.alias(\n        name = \"z\",\n        actual = \":gzip\",\n    )")
        );
        assert!(!text.contains("native.select"));
        let (top, inner) = assigned_names(&text).unwrap();
        assert_eq!(top, set(&["NO_WARNINGS", "COPTS", "BOOL_OPTIONS"]));
        assert_eq!(inner, set(&["SRC_HDRS", "ALL_HDRS"]));
        assert!(
            to_bzl("load(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")\n", &[], false)
                .unwrap()
                .ends_with(concat!(
                    "def configure():\n    \"\"\"The targets configure.ac and the Makefile.am files describe, in the package ",
                    "that calls this.\"\"\"\n\n    pass\n"
                ))
        );
    }

    #[test]
    fn test_build_file() {
        // The hand-written BUILD.bazel as first written: the stub alone, or an additive file of
        // the earlier layout moved in, its docstring first, its loads merged with the
        // autoconf.bzl load (which names the top-level constants the text reads), the macro call
        // once.
        let stub = build_file("", &[], &[]);
        assert!(stub.starts_with("load(\":autoconf.bzl\", \"configure\")\n\n# The targets of configure.ac"));
        assert!(stub.trim_end().ends_with("configure()"));
        let additions = r#""""Hand-written additions:
the tests."""

load("@rules_shell//shell:sh_test.bzl", "sh_test")
load(
    "@bazel_skylib//rules:diff_test.bzl",
    "diff_test",
)
load("@rules_cc//cc:cc_binary.bzl", "cc_binary")

# The smoke test.
sh_test(
    name = "smoke",
    srcs = ["smoke.sh"],
    data = [":gzip"],
)

cc_binary(
    name = "gzip",
    srcs = ["gzip.c"],
    copts = NO_WARNINGS,
)
"#;
        let text = build_file(additions, &strings(&["NO_WARNINGS"]), &[]);
        assert!(text.starts_with(
            "\"\"\"Hand-written additions:\nthe tests.\"\"\"\n\nload(\":autoconf.bzl\", \"NO_WARNINGS\", \"configure\")\n"
        ));
        assert!(text.contains(concat!(
            "load(\n    \"@bazel_skylib//rules:diff_test.bzl\",\n    \"diff_test\",\n)\nload(\"@rules_cc//cc:cc_binary.bzl\", \"cc_binary\")\n",
            "load(\"@rules_shell//shell:sh_test.bzl\", \"sh_test\")\n\n# The targets of configure.ac"
        )));
        assert!(index(&text, "configure()\n") < index(&text, "# The smoke test.\nsh_test("));
        assert_eq!(text.matches("configure()").count(), 1);
        assert!(text.trim_end().ends_with(')'));
        // A BUILD.bazel that already calls the macro, with an additive file appended: one call.
        let merged = build_file(&format!("{stub}\n{additions}"), &[], &[]);
        assert_eq!(merged.matches("configure()").count(), 1);
        assert_eq!(merged.matches("load(").count(), 4);
        // The loads the hand text leaned on the generated file for, from autoconf.bzl's.
        let bzl_text = concat!(
            "load(\"@rules_cc//cc:cc_binary.bzl\", \"cc_binary\")\nload(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")\n",
            "load(\"@rules_cc_autoconf//autoconf:checks.bzl\", \"checks\", \"macros\")\n"
        );
        let hand = concat!(
            "autoconf_hdr(name = \"h\", checks = [checks.AC_DEFINE(\"X\", 1)])\ncc_library(name = \"l\", srcs = glob([\"*.c\"]))\n",
            "cc_test(name = \"t\")\nbool_flag(name = \"f\")\n"
        );
        // cc_library and checks from autoconf.bzl's loads; autoconf_hdr and bool_flag, which it
        // no longer loads (BUILD.bazel took their only users), from the known rules; cc_test
        // unknown.
        assert_eq!(
            loads_needed(hand, bzl_text),
            strings(&[
                "load(\"@bazel_skylib//rules:common_settings.bzl\", \"bool_flag\")",
                "load(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")",
                "load(\"@rules_cc_autoconf//autoconf:autoconf_hdr.bzl\", \"autoconf_hdr\")",
                "load(\"@rules_cc_autoconf//autoconf:checks.bzl\", \"checks\")",
            ])
        );
        assert!(build_file(hand, &[], &loads_needed(hand, bzl_text)).starts_with(concat!(
            "load(\":autoconf.bzl\", \"configure\")\nload(\"@bazel_skylib//rules:common_settings.bzl\", \"bool_flag\")\n",
            "load(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")\n",
            "load(\"@rules_cc_autoconf//autoconf:autoconf_hdr.bzl\", \"autoconf_hdr\")\n",
            "load(\"@rules_cc_autoconf//autoconf:checks.bzl\", \"checks\")\n"
        )));
    }

    #[test]
    fn test_former_macro_name_keeps_working() {
        // A BUILD.bazel that still calls `autoconf_targets()`: `to_bzl(former_alias=True)`
        // aliases the former name to `configure`, and `build_file` adds no second call for it.
        let build = "load(\"@rules_cc_autoconf//autoconf:autoconf.bzl\", \"autoconf\")\n\nautoconf(name = \"x\")\n";
        let text = to_bzl(build, &[], false).unwrap();
        assert!(!text.contains("autoconf_targets"));
        let aliased = to_bzl(build, &[], true).unwrap();
        assert!(aliased.trim_end().ends_with("autoconf_targets = configure"));
        assert!(index(&aliased, "def configure():") < index(&aliased, "autoconf_targets = configure"));
        let hand = "load(\":autoconf.bzl\", \"autoconf_targets\")\n\nautoconf_targets()\n";
        assert!(!build_file(hand, &[], &[]).contains("configure()"));
        assert!(MACRO_CALL_RE.is_match(hand));
    }

    #[test]
    fn test_names_used() {
        // The names a hand text reads: rules called, namespaces read, constants used; comments
        // and strings do not count, and a text the parser rejects falls back to its identifiers.
        let text = "# NO_WARNINGS is mentioned here only.\ncc_library(name = \"l\", copts = COPTS, srcs = [\"NOT_A_NAME.c\"], deps = select({\":a\": [\":b\"]}))\nchecks.AC_DEFINE(\"X\", 1)\n";
        assert_eq!(names_used(text), set(&["cc_library", "COPTS", "select", "checks"]));
        let fallback = names_used("foo(name = x,)\nif BAR:\n");
        assert!(set(&["foo", "BAR"]).is_subset(&fallback));
    }

    #[test]
    fn textwrap_matches_python() {
        // `textwrap.wrap(text, 95)` as Python 3.12 renders these (the replaced-names sentence).
        let names: Vec<String> = (0..12).map(|i| format!("libfoo-bar_{i}")).collect();
        let text = format!("Left out, since BUILD.bazel declares them: {}.", names.join(", "));
        assert_eq!(
            textwrap_wrap(&text, 95),
            strings(&[
                "Left out, since BUILD.bazel declares them: libfoo-bar_0, libfoo-bar_1, libfoo-bar_2, libfoo-",
                "bar_3, libfoo-bar_4, libfoo-bar_5, libfoo-bar_6, libfoo-bar_7, libfoo-bar_8, libfoo-bar_9,",
                "libfoo-bar_10, libfoo-bar_11.",
            ])
        );
        let long = "x".repeat(120);
        assert_eq!(
            textwrap_wrap(&format!("Left out: {long}."), 95),
            strings(&[
                &format!("Left out: {}", "x".repeat(85)),
                &format!("{}.", "x".repeat(35)),
            ])
        );
        assert_eq!(
            textwrap_wrap("a--b c-d-e ab-cd 1-2 foo-- --bar", 10),
            strings(&["a--b c-d-e", "ab-cd 1-2", "foo--", "--bar"])
        );
    }
}
