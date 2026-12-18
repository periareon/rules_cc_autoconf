//! What the configure body's checks produce and what the ports already provide: duplicate
//! results, confdefs.h, the registry libraries configure asks for.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::common::{dict_of_lists, list_literal};
use crate::dataflow::{self as df, Cond};
use crate::decisions as dec;
use crate::index::PortIndex;
use crate::ir::{
    AttrValue, Call, CheckItem, DEFAULT_ARM, Dep, PLATFORM_FAMILIES, Package, Raw, Statement, Target, select_family,
    strings,
};
use crate::libraries as registry_libraries;
use crate::lower::OptionTable;
use crate::makefiles::option_switch;
use crate::starlark::python_repr;
use crate::translate::{ProjectState, basename, check_key, clone, condition_names, provided_names, slug};

const LIST_CHECKS: [&str; 5] = [
    "macros.AC_CHECK_HEADERS",
    "macros.AC_CHECK_FUNCS",
    "macros.AC_CHECK_DECLS",
    "macros.AC_CHECK_TYPES",
    "macros.AC_CHECK_MEMBERS",
];
// The define-less single check that keeps a list subject's cache variable.
const SINGULAR_OF: [(&str, &str); 5] = [
    ("macros.AC_CHECK_HEADERS", "checks.AC_CHECK_HEADER"),
    ("macros.AC_CHECK_FUNCS", "checks.AC_CHECK_FUNC"),
    ("macros.AC_CHECK_DECLS", "checks.AC_CHECK_DECL"),
    ("macros.AC_CHECK_TYPES", "checks.AC_CHECK_TYPE"),
    ("macros.AC_CHECK_MEMBERS", "checks.AC_CHECK_MEMBER"),
];

// The single checks a script re-runs for one cache variable, which
// `rename_repeated_probes` folds or renames; a library check's cache variable
// names the library and the function (bash's termcap search).
const REPEATABLE_PROBES: [&str; 6] = [
    "checks.AC_CHECK_HEADER",
    "checks.AC_CHECK_FUNC",
    "checks.AC_CHECK_DECL",
    "checks.AC_CHECK_TYPE",
    "checks.AC_CHECK_MEMBER",
    "checks.AC_CHECK_LIB",
];

// Checks that compile a program and so see configure's confdefs.h: in the
// rules a probe sees an earlier define only when it lists it in
// `compile_defines`, and only results of *dependencies* are available.
const COMPILING_CHECKS: [&str; 12] = [
    "checks.AC_TRY_COMPILE",
    "checks.AC_TRY_LINK",
    "checks.AC_CHECK_HEADER",
    "checks.AC_CHECK_FUNC",
    "checks.AC_CHECK_DECL",
    "checks.AC_CHECK_TYPE",
    "checks.AC_CHECK_MEMBER",
    "macros.AC_CHECK_HEADERS",
    "macros.AC_CHECK_FUNCS",
    "macros.AC_CHECK_DECLS",
    "macros.AC_CHECK_TYPES",
    "macros.AC_CHECK_MEMBERS",
];
// Where the feature-test macros of AC_USE_SYSTEM_EXTENSIONS change the
// answer: what a header declares.  Header existence and function linkage
// do not depend on them, and those checks stay identical to the ports'
// (the toolchain cache then shares the result instead of seeing a duplicate).
const DECLARATION_CHECKS: [&str; 8] = [
    "checks.AC_TRY_COMPILE",
    "checks.AC_TRY_LINK",
    "checks.AC_CHECK_DECL",
    "checks.AC_CHECK_TYPE",
    "checks.AC_CHECK_MEMBER",
    "macros.AC_CHECK_DECLS",
    "macros.AC_CHECK_TYPES",
    "macros.AC_CHECK_MEMBERS",
];
/// What the ports of the two macros every configure.ac starts with define: listed on each
/// probe the way confdefs.h carries them in configure.
pub const SYSTEM_EXTENSIONS_PORTS: [&str; 2] = ["autoconf/macros/AC_USE_SYSTEM_EXTENSIONS", "gnulib/m4/extensions"];
/// The defines of the system extensions ports, in the order the `SYSTEM_EXTENSIONS` list spells them.
pub const SYSTEM_EXTENSION_DEFINES: [&str; 11] = [
    "_ALL_SOURCE",
    "_COSMO_SOURCE",
    "_DARWIN_C_SOURCE",
    "_GNU_SOURCE",
    "_HPUX_ALT_XOPEN_SOCKET_API",
    "_NETBSD_SOURCE",
    "_OPENBSD_SOURCE",
    "_POSIX_PTHREAD_SEMANTICS",
    "_TANDEM_SOURCE",
    "__EXTENSIONS__",
    "__STDC_WANT_MATH_SPEC_FUNCS__",
];
/// The port of AC_CHECK_INCLUDES_DEFAULT.
pub const INCLUDES_DEFAULT_PORT: &str = "autoconf/macros/AC_CHECK_INCLUDES_DEFAULT";
/// The defines the includes-default port produces, which a probe's program may test.
pub const INCLUDES_DEFAULT_DEFINES: [&str; 11] = [
    "STDC_HEADERS",
    "HAVE_SYS_TYPES_H",
    "HAVE_SYS_STAT_H",
    "HAVE_STRINGS_H",
    "HAVE_INTTYPES_H",
    "HAVE_STDINT_H",
    "HAVE_UNISTD_H",
    "HAVE_STDIO_H",
    "HAVE_STDLIB_H",
    "HAVE_STRING_H",
    "HAVE_WCHAR_H",
];
static IDENTIFIER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z_][A-Za-z0-9_]*\b").expect("a valid pattern"));

const DEFINE_FNS: [&str; 2] = ["checks.AC_DEFINE", "checks.AC_DEFINE_UNQUOTED"];

/// The define-less single check of a plural macro, when `fn_name` is one.
fn singular_of(fn_name: &str) -> Option<&'static str> {
    SINGULAR_OF
        .iter()
        .find(|(plural, _)| *plural == fn_name)
        .map(|(_, singular)| *singular)
}

/// Whether `fn_name` is one of the define-less single checks (`_SINGULAR_OF.values()`).
fn is_singular(fn_name: &str) -> bool {
    SINGULAR_OF.iter().any(|(_, singular)| *singular == fn_name)
}

// -- Python's value rules over the IR -----------------------------------------------------

/// Python's `str()` of an attribute value: a string as is, the literals as Python spells them,
/// the dataclasses by their `repr()`.
fn py_str(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr()` of an attribute value: literals as Python spells them, the dataclasses as
/// `Name(field=value, ...)`.
fn py_repr(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => python_repr(text),
        AttrValue::Int(number) => number.to_string(),
        AttrValue::Bool(flag) => py_bool(*flag),
        AttrValue::None => "None".to_string(),
        AttrValue::Call(call) => call_repr(call),
        AttrValue::Raw(raw) => format!("Raw(text={})", python_repr(&raw.text)),
        AttrValue::List(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        AttrValue::Dict(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(key), py_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The dataclass `repr()` of an `ir.Call`.
fn call_repr(call: &Call) -> String {
    format!(
        "Call(fn={}, args={}, kwargs={}, comments=[{}], returns_list={}, from_decision={})",
        python_repr(&call.fn_name),
        py_repr(&AttrValue::List(call.args.clone())),
        py_repr(&AttrValue::Dict(call.kwargs.clone())),
        call.comments
            .iter()
            .map(|c| python_repr(c))
            .collect::<Vec<_>>()
            .join(", "),
        py_bool(call.returns_list),
        py_bool(call.from_decision)
    )
}

fn py_bool(flag: bool) -> String {
    if flag { "True" } else { "False" }.to_string()
}

/// Python's truth of an attribute value (`if item.kwargs.get("requires")`).
fn py_truthy(value: Option<&AttrValue>) -> bool {
    match value {
        None | Some(AttrValue::None) => false,
        Some(AttrValue::Str(text)) => !text.is_empty(),
        Some(AttrValue::Int(number)) => *number != 0,
        Some(AttrValue::Bool(flag)) => *flag,
        Some(AttrValue::Call(_)) | Some(AttrValue::Raw(_)) => true,
        Some(AttrValue::List(items)) => !items.is_empty(),
        Some(AttrValue::Dict(items)) => !items.is_empty(),
    }
}

/// `repr(sorted(kwargs.items()))`: the keyword set and its values, for comparing two calls.
fn kwargs_repr(kwargs: &IndexMap<String, AttrValue>) -> String {
    let mut pairs: Vec<(&String, &AttrValue)> = kwargs.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    format!(
        "[{}]",
        pairs
            .iter()
            .map(|(key, value)| format!("({}, {})", python_repr(key), py_repr(value)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `repr(sorted((k, str(v)) for k, v in kwargs.items()))`, the keyword part of a probe's key.
fn kwargs_str_repr(kwargs: &IndexMap<String, AttrValue>) -> String {
    let mut pairs: Vec<(&String, &AttrValue)> = kwargs.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    format!(
        "[{}]",
        pairs
            .iter()
            .map(|(key, value)| format!("({}, {})", python_repr(key), python_repr(&py_str(value))))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Python's `str.splitlines()`: every line break character, `\r\n` as one, no trailing empty line.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&text[start..at]);
        let mut end = at + c.len_utf8();
        if c == '\r' && text[end..].starts_with('\n') {
            chars.next();
            end += 1;
        }
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `ir.strings`, raising as the Python does on a value that is not a list.
fn string_items(value: Option<&AttrValue>) -> Vec<String> {
    strings(value).unwrap_or_else(|error| panic!("{error}"))
}

/// Python's `list.remove`: drop the first item equal to `item`, returning where it was.
fn remove_first_equal(items: &mut Vec<CheckItem>, item: &CheckItem) -> Option<usize> {
    let at = items.iter().position(|other| other == item)?;
    items.remove(at);
    Some(at)
}

/// One check list of a target: the unconditional checks or a `select()` arm's.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ListKey {
    /// `target.checks`.
    Checks,
    /// `target.selects[family][label]`.
    Arm(String, String),
}

/// `[target.checks] + target.arm_lists`, as keys.
fn list_keys(target: &Target) -> Vec<ListKey> {
    std::iter::once(ListKey::Checks).chain(arm_keys(target)).collect()
}

/// `target.arm_lists`, as keys.
fn arm_keys(target: &Target) -> Vec<ListKey> {
    target
        .selects
        .iter()
        .flat_map(|(family, arms)| arms.keys().map(|label| ListKey::Arm(family.clone(), label.clone())))
        .collect()
}

/// The list `key` names, mutably.
fn list_mut<'a>(target: &'a mut Target, key: &ListKey) -> &'a mut Vec<CheckItem> {
    match key {
        ListKey::Checks => &mut target.checks,
        ListKey::Arm(family, label) => target
            .selects
            .get_mut(family)
            .and_then(|arms| arms.get_mut(label))
            .expect("the key was read from this target"),
    }
}

/// The list `key` names.
fn list_ref<'a>(target: &'a Target, key: &ListKey) -> &'a Vec<CheckItem> {
    match key {
        ListKey::Checks => &target.checks,
        ListKey::Arm(family, label) => target
            .selects
            .get(family)
            .and_then(|arms| arms.get(label))
            .expect("the key was read from this target"),
    }
}

/// The calls among `items`.
fn calls_of(items: &[CheckItem]) -> impl Iterator<Item = &Call> {
    items.iter().filter_map(CheckItem::as_call)
}

// -- what the checks produce ---------------------------------------------------------------

/// Every result name the checks of `targets` produce, select() arms included.
pub fn all_provided_names<'a>(targets: impl IntoIterator<Item = &'a Target>) -> IndexSet<String> {
    let mut out = IndexSet::new();
    for target in targets {
        for items in std::iter::once(&target.checks).chain(target.arm_lists()) {
            for call in calls_of(items) {
                out.extend(provided_names(call));
            }
        }
    }
    out
}

/// The file a target's checks come from, for the report (configure.ac unless the target says).
fn loc_file(target: &Target) -> String {
    target
        .loc
        .as_ref()
        .map(|loc| loc.file.clone())
        .unwrap_or_else(|| "configure.ac".to_string())
}

static LINK_TOKEN_RE: LazyLock<FancyRegex> =
    LazyLock::new(|| FancyRegex::new(r"(?<![\w./-])-l([A-Za-z0-9_+.-]+)\b").expect("a valid pattern"));
static INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"#\s*include\s*[<"]([A-Za-z0-9_./-]+\.h)[>"]"#).expect("a valid pattern"));
// The headers that name a registry library (a probe that includes one links it) are the
// table's `[headers]`: `registry_libraries::headers()`.

/// The labels of the registry libraries whose `-l` flag the shell `text` spells.
pub fn linked_registry_labels(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for caps in LINK_TOKEN_RE.captures_iter(text).flatten() {
        if let Some(library) = registry_libraries::known(&caps[1])
            && !out.contains(&library.label)
        {
            out.push(library.label);
        }
    }
    out
}

/// The library a registry label names, as an `-l` flag would: `@libxml2//:xml2` is `xml2`,
/// the shorthand `@readline` is `readline`.
pub fn label_library(label: &str) -> &str {
    match label.rsplit_once(':') {
        Some((_, target)) => target,
        None => label.trim_start_matches('@'),
    }
}

static LIBS_SAVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^(\w+)="?\$\{?LIBS\}?"?;?$"#).expect("a valid pattern"));
static LIBS_RESTORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^LIBS="?\$\{?(\w+)\}?"?;?$"#).expect("a valid pattern"));
static LIBS_APPEND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^LIBS=(.*\$\{?LIBS\b.*)$"#).expect("a valid pattern"));
static VARIABLE_READ_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{?(\w+)").expect("a valid pattern"));

/// The variables the shell `text` appends to `LIBS` for good (`LIBS="$LIBS $X_LIBS"`): not
/// the ones a probe borrows between `save_LIBS="$LIBS"` and `LIBS="$save_LIBS"` (grub's
/// FreeType test), which the restore takes back out.
pub fn appended_to_libs(text: &str) -> IndexSet<String> {
    kept_appends(text, &LIBS_SAVE_RE, &LIBS_RESTORE_RE, &LIBS_APPEND_RE)
        .iter()
        .flat_map(|value| VARIABLE_READ_RE.captures_iter(value))
        .filter(|read| &read[1] != "LIBS")
        .map(|read| read[1].to_string())
        .collect()
}

static CPPFLAGS_SAVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^(\w+)="?\$\{?CPPFLAGS\}?"?;?$"#).expect("a valid pattern"));
static CPPFLAGS_RESTORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^CPPFLAGS="?\$\{?(\w+)\}?"?;?$"#).expect("a valid pattern"));
static CPPFLAGS_APPEND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^CPPFLAGS=(.*\$\{?CPPFLAGS\b.*)$"#).expect("a valid pattern"));
static DEFINE_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-[DU][A-Za-z_]\w*(=[\w.+-]*)?$").expect("a valid pattern"));

/// The literal `-D` / `-U` words the shell `text` appends to `CPPFLAGS` for good
/// (`CPPFLAGS="$CPPFLAGS -D_GNU_SOURCE"`): every later probe compiles with them.  Not the ones
/// a probe borrows between a save and its restore, and not a word the shell computes.
pub fn appended_defines(text: &str) -> IndexSet<String> {
    kept_appends(text, &CPPFLAGS_SAVE_RE, &CPPFLAGS_RESTORE_RE, &CPPFLAGS_APPEND_RE)
        .iter()
        .flat_map(|value| define_words(value))
        .collect()
}

/// The literal `-D` / `-U` words of one shell value (`"$CPPFLAGS -D_XPG4_2 -D__EXTENSIONS__"`).
pub fn define_words(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .map(|word| word.trim_matches(|c| c == '"' || c == '\'' || c == ';'))
        .filter(|word| DEFINE_WORD_RE.is_match(word))
        .map(str::to_string)
        .collect()
}

static NODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__RCCAC_NODE_(\d+)__").expect("a valid pattern"));

/// The calls of the shell `text` that run with something appended to `LIBS`: placeholder id ->
/// the values appended before it and not taken back yet (BIND's `LIBS="$DST_OPENSSL_LIBS $LIBS"`
/// ahead of `AC_CHECK_FUNCS(EVP_sha256 ...)`, restored from `saved_libs` after the last probe).
pub fn linked_while(text: &str) -> IndexMap<u64, Vec<String>> {
    let mut saved: IndexMap<String, usize> = IndexMap::new();
    let mut appended: Vec<(String, IndexMap<String, usize>)> = Vec::new();
    let mut out: IndexMap<u64, Vec<String>> = IndexMap::new();
    for (at, line) in text.lines().map(str::trim).enumerate() {
        if let Some(captures) = LIBS_SAVE_RE.captures(line) {
            saved.insert(captures[1].to_string(), at);
        } else if let Some(captures) = LIBS_RESTORE_RE.captures(line) {
            let latest = saved.get(&captures[1]).copied();
            appended.retain(|(_, before)| latest.is_none() || before.get(&captures[1]).copied() != latest);
        } else if let Some(captures) = LIBS_APPEND_RE.captures(line) {
            appended.push((captures[1].to_string(), saved.clone()));
        }
        if appended.is_empty() {
            continue;
        }
        for captures in NODE_RE.captures_iter(line) {
            if let Ok(id) = captures[1].parse::<u64>() {
                out.insert(id, appended.iter().map(|(value, _)| value.clone()).collect());
            }
        }
    }
    out
}

/// The variables a shell value reads (`"$DST_OPENSSL_LIBS $LIBS"`).
pub fn variable_reads(value: &str) -> Vec<String> {
    VARIABLE_READ_RE
        .captures_iter(value)
        .map(|read| read[1].to_string())
        .collect()
}

/// The headers a probe's program includes.
pub fn included_headers(program: &str) -> Vec<String> {
    INCLUDE_RE
        .captures_iter(program)
        .map(|include| include[1].to_string())
        .collect()
}

/// The values the shell `text` appends to a variable for good: the right-hand sides `append`
/// captures, less the ones between a `save` of the variable and the `restore` from it.
fn kept_appends(text: &str, save: &Regex, restore: &Regex, append: &Regex) -> Vec<String> {
    // save variable -> the line of its latest `save=$LIBS`
    let mut saved: IndexMap<String, usize> = IndexMap::new();
    // (the value appended, the saves that were there before it)
    let mut appended: Vec<(String, IndexMap<String, usize>)> = Vec::new();
    for (at, line) in text.lines().map(str::trim).enumerate() {
        if let Some(captures) = save.captures(line) {
            saved.insert(captures[1].to_string(), at);
        } else if let Some(captures) = restore.captures(line) {
            // Only a save taken before the append, and not taken again since, undoes it.
            let latest = saved.get(&captures[1]).copied();
            appended.retain(|(_, before)| latest.is_none() || before.get(&captures[1]).copied() != latest);
        } else if let Some(captures) = append.captures(line) {
            appended.push((captures[1].to_string(), saved.clone()));
        }
    }
    appended.into_iter().map(|(value, _)| value).collect()
}

/// Whether the shell `text` reads the variable `name` (`$X_LIBS`, `${X_LIBS}`).
pub fn reads_variable(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = &text[..at];
        let after = text[at + name.len()..].chars().next();
        (before.ends_with('$') || before.ends_with("${")) && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// `cond` with `test -n "$X_LIBS"` read as the condition X's PKG_CHECK_MODULES was found
/// under (`pkg_conditions`, `df::substitute_package_libs`).
pub fn package_libs(state: &ProjectState, cond: &Cond) -> Cond {
    df::substitute_package_libs(cond, &|variable| state.pkg_conditions.get(variable).cloned())
}

/// The one option whose `--without-x` (or `--disable-x`) keeps the shell from linking the
/// library `label` by hand: every assignment that spells its `-l` flag is out of reach with
/// the option given as `no` (`state.library_assignments`), whatever the script's other tests
/// say.  None when no option does, or more than one.
pub fn library_assignment_option(state: &ProjectState, label: &str) -> Option<String> {
    let conds = state.library_assignments.get(label)?;
    let whole = package_libs(state, &df::disj(conds.iter().cloned()));
    let mut gating = df::option_names(&whole).into_iter().filter(|name| {
        state.flags.contains_key(name) && df::substitute_option(&whole, name, Some("no")) == Cond::FALSE
    });
    let name = gating.next()?;
    gating.next().is_none().then_some(name)
}

/// An option that gates a library the shell links by hand (`library_assignment_option`) and
/// links it when it is not given (BIND's `--with-readline`, `auto` by default) is on by
/// default: its flag's off state is `--without-x`, the one invocation that leaves the library
/// out.  Returns the notes of the options turned on.
pub fn library_option_defaults(state: &mut ProjectState) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let labels: Vec<String> = state.library_assignments.keys().cloned().collect();
    for label in labels {
        let Some(name) = library_assignment_option(state, &label) else {
            continue;
        };
        if state.flags[&name].default {
            continue;
        }
        let mut not_given = df::disj(state.library_assignments[&label].iter().cloned());
        for option in df::option_names(&not_given) {
            not_given = df::substitute_option(&not_given, &option, None);
        }
        if not_given == Cond::FALSE {
            continue; // off unless asked for: the flag's on state is `--with-x`
        }
        let switch = option_switch(state, &name);
        state
            .flags
            .get_mut(&name)
            .expect("the option was read from the flags")
            .default = true;
        notes.push(format!(
            "{switch}: on by default, from the shell linking {label} unless the option is given as `no`"
        ));
    }
    notes
}

/// Registry libraries the configure script links by hand: `LIBS="-lgmp $LIBS"` in its own
/// shell (mpfr's MPFR_CHECK_LIB) or a probe that includes the library's header.  Recorded as
/// AC_CHECK_LIB would be: the module a bazel_dep, the target a dep of everything the project
/// links.
pub fn registry_libraries_in_configure(
    sources: &IndexMap<String, String>,
    selected: &IndexSet<String>,
    state: &mut ProjectState,
    decisions: &mut dec::Decisions,
    scope: &str,
) -> Result<Vec<String>, dec::DecisionError> {
    let mut notes: Vec<String> = Vec::new();
    let mut files: Vec<(&String, &String)> = sources.iter().collect();
    files.sort();
    for (file, text) in files {
        if !selected.contains(file) && !selected.contains(&basename(file)) {
            continue;
        }
        let mut found: IndexMap<String, String> = IndexMap::new();
        for line in py_splitlines(text) {
            let stripped = line.trim();
            if stripped.starts_with("dnl") {
                continue;
            }
            // A `#` line is an m4 comment, except the `#include` of a probe's program.
            if !stripped.starts_with('#') {
                for caps in LINK_TOKEN_RE.captures_iter(line).flatten() {
                    let name = &caps[1];
                    if registry_libraries::known(name).is_some() {
                        found.entry(name.to_string()).or_insert_with(|| format!("-l{name}"));
                    }
                }
            }
            for caps in INCLUDE_RE.captures_iter(line) {
                let header = &caps[1];
                if let Some(name) = registry_libraries::headers().get(header) {
                    found
                        .entry(name.clone())
                        .or_insert_with(|| format!("#include <{header}>"));
                }
            }
        }
        let mut found: Vec<(String, String)> = found.into_iter().collect();
        found.sort();
        for (name, how) in found {
            if state.configure_libs.contains_key(&name) {
                continue;
            }
            // `library:<package>:<name>` IGNORE: the project is built without the
            // library (gawk's extensions without MPFR, as the BCR module), as a
            // configure run on a host that lacks it.
            let decision = decisions.optional(&format!("library:{scope}:{name}"), "library")?;
            if decision.is_some_and(|decision| decision.ignore()) {
                notes.push(format!(
                    "{file}: {how}: left out (library:{scope}:{name} is IGNORE); the project builds \
                     as on a host without the library"
                ));
                continue;
            }
            let Some(library) = registry_libraries::known(&name) else {
                // A header whose library the table does not list: no module to declare.
                notes.push(format!(
                    "{file}: {how}: no registry module is known for {name}; left out"
                ));
                continue;
            };
            state
                .external_modules
                .insert(library.module.clone(), library.version.clone());
            state.configure_libs.insert(name.clone(), library.label.clone());
            notes.push(format!(
                "{file}: {how}: the registry module {} ({}) is declared in \
                 MODULE.bazel, probed through the main target's cc_deps and linked by the project's targets",
                library.module, library.label
            ));
        }
    }
    Ok(notes)
}

/// `_LINK_FLAG_RE`: `-l<name>` as a link flag in a probe's text.
fn link_flag_re(name: &str) -> FancyRegex {
    FancyRegex::new(&format!(r"(?<![\w-])-l{}\b", fancy_regex::escape(name))).expect("an escaped name in a pattern")
}

/// Whether a check compiles or links against the registry library `name`: a library check
/// naming it, a header check for one of its headers, or a probe whose program includes one.
fn needs_library(item: &Call, name: &str, headers: &IndexSet<String>) -> bool {
    let flat: Vec<String> = item
        .args
        .iter()
        .flat_map(|arg| match arg {
            AttrValue::List(items) => items.iter().map(py_str).collect::<Vec<_>>(),
            other => vec![py_str(other)],
        })
        .collect();
    if item.fn_name == "checks.AC_CHECK_LIB" || item.fn_name == "checks.AC_HAVE_LIBRARY" {
        return !flat.is_empty() && (flat[0] == name || flat[0] == format!("lib{name}"));
    }
    if item.fn_name == "checks.AC_SEARCH_LIBS" {
        return flat.iter().skip(1).any(|f| f == name);
    }
    if headers.iter().any(|h| flat.contains(h)) {
        return true;
    }
    // tcpdump's AC_CHECK_FUNCS(pcap_findalldevs ...) after AC_LBL_LIBPCAP put -lpcap in LIBS: a
    // function or declaration named with the library's prefix links against it.
    if [
        "checks.AC_CHECK_FUNC",
        "macros.AC_CHECK_FUNCS",
        "checks.AC_CHECK_DECL",
        "macros.AC_CHECK_DECLS",
    ]
    .contains(&item.fn_name.as_str())
        && flat
            .iter()
            .any(|f| f.to_lowercase().starts_with(&format!("{}_", name.to_lowercase())))
    {
        return true;
    }
    let text = format!(
        "{}\n{}",
        probe_text(item),
        item.kwargs
            .values()
            .filter(|v| matches!(v, AttrValue::Str(_) | AttrValue::List(_)))
            .map(py_str)
            .collect::<Vec<_>>()
            .join("\n")
    );
    headers.iter().any(|h| {
        Regex::new(&format!(r#"[<"]{}[>"]"#, regex::escape(h)))
            .expect("an escaped header in a pattern")
            .is_match(&text)
    }) || link_flag_re(name).is_match(&text).unwrap_or(false)
}

/// The checks that need a registry library, each library's in an `autoconf` target of its
/// own with the library as its one `cc_deps` entry; the other targets stay toolchain-only, so
/// their results do not depend on the dependency graph and are shared across modules.
///
/// A library's checks found in body `k` of the chain (`autoconf_1`, ..., `autoconf`) go to
/// `autoconf_<lib>` (a second body's to `autoconf_<lib>_<k>`), which depends on the bodies
/// before `k` as those checks did; body `k` and the bodies after it depend on it, so
/// `requires` and `compile_defines` still reach its results.  A check under a select() arm
/// (libssh2's openssl probe under `--with-crypto=openssl`) moves to the same arm of the
/// library target; a check against two libraries at once (`-lssl -lcrypto`) gets both as
/// `cc_deps`.
///
/// A library of `configure_libs` that only ever gets probed under one configure option's arm
/// (gawk's `-lmpfr -lgmp`, linked by the one probe `--enable-mpfr` runs) is found only there:
/// `state.library_arms` records the arm, and the Makefile targets depend on the library in
/// that arm (`automake._link_items`) instead of unconditionally.
pub fn library_check_targets(
    main: &mut Target,
    segments: &mut [Target],
    state: &mut ProjectState,
    notes: &mut Vec<String>,
) -> Vec<Target> {
    let mut libraries: IndexMap<String, String> = state.configure_libs.clone();
    let mut pkg_labels: Vec<&String> = state.pkg_cc_deps.iter().collect();
    pkg_labels.sort(); // pkg-config libraries: by their target name
    for label in pkg_labels {
        let key = match label.rsplit_once(':') {
            Some((_, target)) => target.to_string(),
            None => label
                .trim_start_matches('@')
                .split('/')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        libraries.entry(key).or_insert_with(|| label.clone());
    }
    if libraries.is_empty() {
        return Vec::new();
    }
    let known_headers = registry_libraries::headers();
    let headers_of: IndexMap<String, IndexSet<String>> = libraries
        .keys()
        .map(|name| {
            (
                name.clone(),
                // With what the script checks while the library is in LIBS: those checks link it.
                known_headers
                    .iter()
                    .filter(|(_, lib)| *lib == name)
                    .map(|(h, _)| h.clone())
                    .chain(state.library_symbols.get(name).into_iter().flatten().cloned())
                    .collect(),
            )
        })
        .collect();
    let port_deps: Vec<Dep> = main
        .deps
        .iter()
        .filter(|d| !d.label.starts_with(":autoconf_"))
        .cloned()
        .collect();
    let main_suffix = main.deps_suffix.clone();
    let mut bodies: Vec<&mut Target> = segments.iter_mut().chain(std::iter::once(main)).collect();
    let mut out: Vec<Target> = Vec::new();
    let mut probed_unconditionally: IndexSet<String> = IndexSet::new(); // labels a check outside every select() needs
    let mut probed_in_arms: IndexMap<String, IndexSet<String>> = IndexMap::new(); // label -> the arm labels of the checks that need it

    /// The checks of `items` that need library `name`, with the ones they require (readline's
    /// AC_CHECK_LIB([termcap]) runs under `!ac_cv_func_tgetent`, a result of the same list: the
    /// list comes to depend on the library target, so what the taken checks require of it moves
    /// along, where the list still sees it).  Returned as positions in `items`, in the order taken.
    fn take(items: &[CheckItem], name: &str, headers: &IndexSet<String>) -> Vec<usize> {
        let mut taken: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.as_call().is_some_and(|call| needs_library(call, name, headers)))
            .map(|(at, _)| at)
            .collect();
        let mut moved = !taken.is_empty();
        while moved {
            moved = false;
            let needed: IndexSet<String> = taken
                .iter()
                .filter_map(|&at| items[at].as_call())
                .flat_map(required_names)
                .collect();
            for (at, item) in items.iter().enumerate() {
                if let Some(call) = item.as_call()
                    && !taken.contains(&at)
                    && provided_names(call).iter().any(|n| needed.contains(n))
                {
                    taken.push(at);
                    moved = true;
                }
            }
        }
        taken
    }

    /// `items` without the positions `taken`.
    fn without(items: &mut Vec<CheckItem>, taken: &[usize]) {
        let kept: Vec<CheckItem> = items
            .drain(..)
            .enumerate()
            .filter(|(at, _)| !taken.contains(at))
            .map(|(_, item)| item)
            .collect();
        *items = kept;
    }

    let mut sorted_libraries: Vec<(String, String)> = libraries.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    sorted_libraries.sort();
    for (name, _label) in &sorted_libraries {
        let mut first = true;
        for k in 0..bodies.len() {
            let body = &mut *bodies[k];
            let taken_at = take(&body.checks, name, &headers_of[name]);
            let mut arm_taken: Vec<((String, String), Vec<usize>)> = Vec::new();
            for (family, arms) in &body.selects {
                for (arm_label, items) in arms {
                    let picked = take(items, name, &headers_of[name]);
                    if !picked.is_empty() {
                        arm_taken.push(((family.clone(), arm_label.clone()), picked));
                    }
                }
            }
            if taken_at.is_empty() && arm_taken.is_empty() {
                continue;
            }
            let taken: Vec<Call> = taken_at
                .iter()
                .filter_map(|&at| body.checks[at].as_call().cloned())
                .collect();
            without(&mut body.checks, &taken_at);
            let mut arm_picked: Vec<((String, String), Vec<Call>)> = Vec::new();
            for ((family, arm_label), picked_at) in &arm_taken {
                let items = body
                    .selects
                    .get_mut(family)
                    .and_then(|arms| arms.get_mut(arm_label))
                    .expect("the arm was read from this body");
                let picked: Vec<Call> = picked_at
                    .iter()
                    .filter_map(|&at| items[at].as_call().cloned())
                    .collect();
                without(items, picked_at);
                arm_picked.push(((family.clone(), arm_label.clone()), picked));
            }
            let target_name = if first {
                format!("autoconf_{}", slug(name))
            } else {
                format!("autoconf_{}_{}", slug(name), k + 1)
            };
            first = false;
            let mut target = Target::new(&target_name);
            target.checks = taken.iter().cloned().map(CheckItem::Call).collect();
            target.visibility = "//visibility:private".to_string();
            for ((family, arm_label), picked) in &arm_picked {
                target
                    .arm(arm_label, Some(family))
                    .extend(picked.iter().cloned().map(CheckItem::Call));
                target.arm(DEFAULT_ARM, Some(family));
            }
            // The option variables the taken checks require (`rccac_option_openssl==yes`) are set
            // in the body's select() arms: they move along, arm by arm, and the body reads them
            // back through its dependency on this target.
            let provided: IndexSet<String> = taken
                .iter()
                .chain(arm_picked.iter().flat_map(|(_, picked)| picked.iter()))
                .flat_map(provided_names)
                .collect();
            let wanted: IndexSet<String> = taken
                .iter()
                .chain(arm_picked.iter().flat_map(|(_, picked)| picked.iter()))
                .flat_map(required_names)
                .filter(|name| !provided.contains(name))
                .collect();
            for (family, arms) in body.selects.iter_mut() {
                for (arm_label, items) in arms.iter_mut() {
                    let moved_at: Vec<usize> = items
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| {
                            item.as_call().is_some_and(|call| {
                                call.fn_name == "checks.M4_VARIABLE"
                                    && provided_names(call).iter().any(|name| wanted.contains(name))
                            })
                        })
                        .map(|(at, _)| at)
                        .collect();
                    if moved_at.is_empty() {
                        continue;
                    }
                    let moved: Vec<CheckItem> = moved_at.iter().map(|&at| items[at].clone()).collect();
                    without(items, &moved_at);
                    target.arm(arm_label, Some(family)).extend(moved);
                }
            }
            let everything: Vec<&Call> = taken
                .iter()
                .chain(arm_picked.iter().flat_map(|(_, picked)| picked.iter()))
                .collect();
            let needed_labels: Vec<String> = libraries
                .iter()
                .filter(|(lib, _)| everything.iter().any(|i| needs_library(i, lib, &headers_of[*lib])))
                .map(|(_, lbl)| lbl.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            // A check that requires an option's variable runs where the option allows: the
            // library is the option's business, as the shell that links it says.
            let option_prefix = crate::lower::option_variable("");
            for (lib, lbl) in &libraries {
                if taken.iter().any(|i| {
                    needs_library(i, lib, &headers_of[lib])
                        && !required_names(i).iter().any(|name| name.starts_with(&option_prefix))
                }) {
                    probed_unconditionally.insert(lbl.clone());
                }
                for ((_family, arm_label), picked) in &arm_picked {
                    if picked.iter().any(|i| needs_library(i, lib, &headers_of[lib])) {
                        probed_in_arms.entry(lbl.clone()).or_default().insert(arm_label.clone());
                    }
                }
            }
            target
                .attrs
                .insert("cc_deps".to_string(), AttrValue::from(needed_labels.clone()));
            target.deps = port_deps
                .iter()
                .cloned()
                .chain((1..=k).map(|i| Dep::new(format!(":autoconf_{i}"))))
                // A library target before this one that took an option variable this one reads.
                .chain(
                    out.iter()
                        .filter(|earlier| {
                            earlier
                                .selects
                                .values()
                                .flat_map(|arms| arms.values())
                                .flatten()
                                .filter_map(CheckItem::as_call)
                                .any(|call| provided_names(call).iter().any(|name| wanted.contains(name)))
                        })
                        .map(|earlier| Dep::new(format!(":{}", earlier.name))),
                )
                .collect();
            target.deps_suffix = main_suffix.clone();
            target.comments.push(format!(
                "configure.ac: the checks that compile or link against {} ({name}); the other targets stay toolchain-only.",
                needed_labels.join(", ")
            ));
            out.push(target);
            // Body k's remaining checks and every later body may `requires` these results.
            for later in bodies[k..].iter_mut() {
                later.add_dep(&format!(":{target_name}"), Some(&format!("the {name} checks")));
            }
            let where_ = if arm_picked.is_empty() {
                String::new()
            } else {
                let count: usize = arm_picked.iter().map(|(_, picked)| picked.len()).sum();
                let mut labels: Vec<&String> = arm_picked.iter().map(|((_, label), _)| label).collect();
                labels.sort();
                format!(
                    " ({count} under the {} arm)",
                    labels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", ")
                )
            };
            notes.push(format!(
                "{name}: {} check(s) probe against {} in {target_name}{where_}; the main target has no cc_deps",
                everything.len(),
                needed_labels.join(", ")
            ));
        }
    }
    let mut configure_libs: Vec<(String, String)> = state
        .configure_libs
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    configure_libs.sort();
    for (lib, label) in configure_libs {
        let arms = probed_in_arms.get(&label).cloned().unwrap_or_default();
        if !probed_unconditionally.contains(&label)
            && arms.is_empty()
            && state
                .library_assignments
                .get(&label)
                .is_some_and(|conds| conds.iter().all(|cond| package_libs(state, cond) == Cond::FALSE))
        {
            // No check probes it and no path of the script reaches the shell that links it (an
            // option the build does not offer): not a dependency.
            state.configure_libs.shift_remove(&lib);
            let repository = label.split("//").next().unwrap_or_default().to_string();
            let shared = state
                .configure_libs
                .values()
                .chain(state.pkg_cc_deps.iter())
                .any(|other| other.split("//").next() == Some(repository.as_str()));
            if !shared {
                state.external_modules.shift_remove(repository.trim_start_matches('@'));
            }
            notes.push(format!(
                "-l{lib}: linked only by shell no configure run of this build reaches; {label} is left out"
            ));
            continue;
        }
        if !probed_unconditionally.contains(&label)
            && arms.is_empty()
            && let Some(option) = library_assignment_option(state, &label)
        {
            // No check probes it: the shell links it by hand, under an option.  Every value of
            // the option that reaches the linking shell is an arm (`--with-x=auto` beside
            // `--with-x`), spelled `L1,L2`.
            let enabled = OptionTable::label(state, &option, "yes");
            let whole = package_libs(state, &df::disj(state.library_assignments[&label].iter().cloned()));
            let mut arms = vec![enabled.clone()];
            for (setting, (flag, value)) in &state.option_settings {
                if *flag == option
                    && *setting != enabled
                    && df::substitute_option(&whole, &option, Some(value.as_str())) != Cond::FALSE
                {
                    arms.push(setting.clone());
                }
            }
            arms.sort();
            let arm = arms.join(",");
            state.library_arms.insert(label.clone(), arm.clone());
            notes.push(format!(
                "-l{lib}: linked by the script's own shell, which {} given as `no` keeps out; the targets \
                 that link {label} depend on it in the {arm} arm",
                option_switch(state, &option)
            ));
            continue;
        }
        if probed_unconditionally.contains(&label) || arms.len() != 1 {
            continue;
        }
        let arm = arms[0].clone();
        // One configure option's arm only: a platform arm would make the library a host's
        // business, and a negated conditional (`!L1,L2`) is no single arm to link it in.
        if arm == DEFAULT_ARM || arm.starts_with('!') || PLATFORM_FAMILIES.contains(&select_family(&arm).as_str()) {
            continue;
        }
        state.library_arms.insert(label.clone(), arm.clone());
        notes.push(format!(
            "-l{lib}: probed only under the {arm} arm; the targets that link {label} depend on it in \
             that arm, as configure finds it there"
        ));
    }
    // The library targets' cc_deps follow: a library only probed in an arm is a cc_dep in that
    // arm, so the option off keeps the module out of the graph (the checks are in the arm too).
    for target in &mut out {
        let labels = string_items(target.attrs.get("cc_deps"));
        let unconditional: Vec<String> = labels
            .iter()
            .filter(|lbl| !state.library_arms.contains_key(*lbl))
            .cloned()
            .collect();
        let mut by_arm: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for lbl in &labels {
            if let Some(arm) = state.library_arms.get(lbl) {
                by_arm.entry(arm.clone()).or_default().push(lbl.clone());
            }
        }
        if !by_arm.is_empty() {
            let selects: Vec<String> = by_arm
                .iter()
                .map(|(arm, arm_labels)| {
                    let mut arms: IndexMap<String, Vec<String>> = arm
                        .split(',')
                        .map(|label| (label.to_string(), arm_labels.clone()))
                        .collect();
                    arms.insert(DEFAULT_ARM.to_string(), Vec::new());
                    format!("select({})", dict_of_lists(&arms, "    "))
                })
                .collect();
            let mut parts: Vec<String> = Vec::new();
            if !unconditional.is_empty() {
                parts.push(list_literal(&unconditional, "    "));
            }
            parts.extend(selects);
            target
                .attrs
                .insert("cc_deps".to_string(), AttrValue::Raw(Raw::new(parts.join(" + "))));
        }
    }
    out
}

/// One producer per substitution: a constant `AC_SUBST(NAME, v)` emitted on the branch where
/// a probe does not run (mpc's `MPC_HAVE_COMPLEX_H=0` when complex.h is missing) next to the
/// probe's own conditional `AC_SUBST(NAME, condition = <probe>, if_true, if_false)`.  The probe
/// requires what that branch negates, so its condition is false there and `if_false` already
/// applies: when `v` equals `if_false`, the constant is dropped.
pub fn merge_outer_substs(target: &mut Target) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for key in list_keys(target) {
        let items = list_mut(target, &key);
        let mut conditional: IndexMap<String, Call> = IndexMap::new();
        for call in calls_of(items) {
            if call.fn_name == "checks.AC_SUBST" && !call.args.is_empty() && call.kwargs.contains_key("condition") {
                conditional.insert(py_repr(&call.args[0]), call.clone());
            }
        }
        for item in items.clone() {
            let CheckItem::Call(call) = &item else {
                continue;
            };
            if !(call.fn_name == "checks.AC_SUBST"
                && call.args.len() == 2
                && conditional.contains_key(&py_repr(&call.args[0]))
                && !call.kwargs.contains_key("condition"))
            {
                continue;
            }
            let probe = &conditional[&py_repr(&call.args[0])];
            let requires = string_items(call.kwargs.get("requires"));
            let negated: IndexSet<String> = requires
                .iter()
                .filter_map(|r| r.strip_prefix('!'))
                .map(str::to_string)
                .collect();
            let mut probe_requires: IndexSet<String> = IndexSet::new();
            let condition = probe.kwargs.get("condition");
            for other in calls_of(items) {
                if other.kwargs.get("name") == condition {
                    probe_requires = string_items(other.kwargs.get("requires")).into_iter().collect();
                }
            }
            let if_false = probe.kwargs.get("if_false").map_or_else(|| "None".to_string(), py_str);
            if !negated.is_empty() && negated.is_subset(&probe_requires) && py_str(&call.args[1]) == if_false {
                remove_first_equal(items, &item);
                notes.push(format!(
                    "configure.ac: AC_SUBST({}) on the branch without the probe is the \
                     probe's own if_false; one producer kept",
                    py_str(&call.args[0])
                ));
            }
        }
    }
    notes
}

/// One call per plural macro and keyword set in each check list: the `macros.AC_CHECK_FUNCS`
/// (`_HEADERS`, `_DECLS`, `_TYPES`, `_MEMBERS`) calls of a target with the same `includes`,
/// `compile_defines`, `requires` and the rest merge into the first of them, their names appended
/// in order; a call that carries anything different keeps its own group.  Within one target no
/// check depends on another's result (the body was split where one would), so the order of the
/// names does not matter.  Returns the number of calls merged away.
pub fn merge_list_checks<'a>(targets: impl IntoIterator<Item = &'a mut Target>) -> usize {
    let mut merged = 0;
    for target in targets {
        for key in list_keys(target) {
            let items = list_mut(target, &key);
            let mut first: IndexMap<(String, String), usize> = IndexMap::new(); // the head call's position in `kept`
            let mut kept: Vec<CheckItem> = Vec::new();
            for item in items.drain(..) {
                if let CheckItem::Call(call) = &item
                    && LIST_CHECKS.contains(&call.fn_name.as_str())
                    && matches!(call.args.first(), Some(AttrValue::List(_)))
                {
                    let key = (call.fn_name.clone(), kwargs_repr(&call.kwargs));
                    if let Some(&at) = first.get(&key) {
                        let head = kept[at].as_call_mut().expect("the head is a call");
                        let names = head.args[0].as_list_mut().expect("the head's first argument is a list");
                        let new_names: Vec<AttrValue> = call.args[0]
                            .as_list()
                            .expect("checked above")
                            .iter()
                            .filter(|n| !names.contains(n))
                            .cloned()
                            .collect();
                        names.extend(new_names);
                        let new_comments: Vec<String> = call
                            .comments
                            .iter()
                            .filter(|c| !head.comments.contains(c))
                            .cloned()
                            .collect();
                        head.comments.extend(new_comments);
                        merged += 1;
                        continue;
                    }
                    first.insert(key, kept.len());
                }
                kept.push(item);
            }
            *items = kept;
        }
    }
    merged
}

/// gnulib.mk conditions over a cache variable the ports spell with a leading underscore (bison's
/// gl_cv_lib_readline is the readline port's _gl_cv_lib_readline): the expressions are respelled.
pub fn underscore_twins(package: &mut Package, state: &mut ProjectState, index: Option<&PortIndex>) -> Vec<String> {
    let Some(index) = index else {
        return Vec::new();
    };
    let mut provided = index.provided();
    for port in &index.ports {
        provided.extend(port.cache.iter().cloned());
    }
    let mut twins: IndexMap<String, String> = IndexMap::new();
    for expr in state.src_condition_exprs.values() {
        for n in condition_names(expr) {
            if !provided.contains(&n) && provided.contains(&format!("_{n}")) {
                twins.entry(n.clone()).or_insert_with(|| format!("_{n}"));
            }
        }
    }
    if twins.is_empty() {
        return Vec::new();
    }
    let pattern = Regex::new(&format!(
        r"\b({})\b",
        twins.keys().map(|n| regex::escape(n)).collect::<Vec<_>>().join("|")
    ))
    .expect("escaped identifiers in a pattern");
    let respell = |text: &str| -> String {
        pattern
            .replace_all(text, |caps: &regex::Captures| twins[&caps[1]].clone())
            .into_owned()
    };
    for expr in state.src_condition_exprs.values_mut() {
        *expr = respell(expr);
    }
    for item in &mut package.after {
        if let Statement::Assign(assign) = item
            && assign.name.ends_with("SRC_CONDITIONS")
            && let AttrValue::Dict(values) = &mut assign.value
        {
            for value in values.values_mut() {
                if let AttrValue::Str(text) = value {
                    *text = respell(text);
                }
            }
        }
    }
    let mut sorted_twins: Vec<(&String, &String)> = twins.iter().collect();
    sorted_twins.sort();
    sorted_twins
        .into_iter()
        .map(|(n, t)| format!("{n}: spelled {t} by the port that provides it; the gnulib.mk conditions use that name"))
        .collect()
}

/// The targets of `package` other than `package.targets[main_index]`, then that one: the
/// Python's `[t for t in package.targets if t is not main] + [main]`.
fn others_then_main(package: &Package, main_index: usize) -> Vec<&Target> {
    package
        .targets
        .iter()
        .enumerate()
        .filter(|(at, _)| *at != main_index)
        .map(|(_, target)| target)
        .chain(std::iter::once(&package.targets[main_index]))
        .collect()
}

/// The result names the project's targets and the ports produce (see
/// `ProjectState.produced_results`).  `main` is `package.targets[main_index]`.
pub fn produced_results(
    package: &Package,
    main_index: usize,
    state: &ProjectState,
    index: Option<&PortIndex>,
) -> IndexSet<String> {
    let targets = others_then_main(package, main_index);
    let labels: Vec<String> = state
        .gnulib_packages
        .values()
        .chain(state.gnulib_defaults.values())
        .cloned()
        .collect();
    let mut out: IndexSet<String> = port_provided(&targets, index, &labels).variables.into_keys().collect();
    out.extend(all_provided_names(targets.iter().copied()));
    if let Some(index) = index {
        out.extend(index.provided());
        for port in &index.ports {
            out.extend(port.cache.iter().cloned());
        }
    }
    out
}

/// A gnulib.mk condition over a result none of the project's modules provides, but another
/// port does: the project's gnulib snapshot computed it in a macro the ports since moved it out
/// of (bison's gl_ERROR once recorded `ac_cv_lib_error_at_line`; the error_h port does now).
/// That port joins GNULIB_M4_DEPS, with a note; two candidates are a note only.  `main` is
/// `package.targets[main_index]`.
pub fn condition_providers(
    package: &mut Package,
    main_index: usize,
    state: &mut ProjectState,
    index: Option<&PortIndex>,
) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let Some(index) = index else {
        return notes;
    };
    if state.src_condition_exprs.is_empty() {
        return notes;
    }
    let labels: Vec<String> = state
        .gnulib_packages
        .values()
        .chain(state.gnulib_defaults.values())
        .cloned()
        .collect();
    let provided: IndexSet<String> = {
        let targets = others_then_main(package, main_index);
        let mut provided: IndexSet<String> = port_provided(&targets, Some(index), &labels)
            .variables
            .into_keys()
            .collect();
        provided.extend(all_provided_names(targets.iter().copied()));
        provided
    };
    let names: BTreeSet<String> = state
        .src_condition_exprs
        .values()
        .flat_map(|expr| condition_names(expr))
        .filter(|n| !provided.contains(n))
        .collect();
    for name in names {
        let candidates: Vec<_> = index
            .providers_of(&name)
            .into_iter()
            .filter(|p| p.package.starts_with("gnulib/m4/"))
            .collect();
        if candidates.len() == 1 && !state.gnulib_packages.contains_key(&candidates[0].package) {
            let port = candidates[0];
            let label = format!("@rules_cc_autoconf{}", port.label(None));
            state.gnulib_packages.insert(port.package.clone(), label.clone());
            let assign = package.before.iter_mut().find_map(|s| match s {
                Statement::Assign(assign) if assign.name == "GNULIB_M4_DEPS" => Some(assign),
                _ => None,
            });
            match assign {
                Some(assign) => {
                    let mut labels: BTreeSet<String> = string_items(Some(&assign.value)).into_iter().collect();
                    labels.insert(label.clone());
                    assign.value = AttrValue::from(labels.into_iter().collect::<Vec<String>>());
                }
                None => package.targets[main_index].add_dep(&label, Some(&format!("{name} for gnulib.mk"))),
            }
            notes.push(format!(
                "gnulib.mk reads {name}, which none of the project's gnulib modules provides; \
                 {} does (the project's gnulib snapshot computed it elsewhere): added to \
                 GNULIB_M4_DEPS",
                port.label(None)
            ));
        } else if candidates.len() > 1 {
            notes.push(format!(
                "gnulib.mk reads {name}, which none of the project's gnulib modules provides; \
                 {} do: add the right one to the deps",
                candidates.iter().map(|p| p.label(None)).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    notes
}

/// What the port dependencies of some targets provide, each name with the label of the
/// dependency that provides it (the first one found, through the ports' own deps).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PortProvided {
    /// The defines of the direct dependencies, and the ones their own deps always produce.
    pub defines: IndexMap<String, String>,
    /// The substitutions, through the ports' own deps too.
    pub substs: IndexMap<String, String>,
    /// The cache variables the direct dependencies' probes record.
    pub caches: IndexMap<String, String>,
    /// The M4 variables and the defaults (substs, variables and defines read beneath the results),
    /// with the defines over them: GL_GENERATE_X_H is spelled either way in the ports.
    pub variables: IndexMap<String, String>,
}

/// The defines and the substitutions the port dependencies of `targets`
/// (and `extra_labels`: the gnulib modules, appended through a list
/// variable) provide, each with the dependency's label.  The two are kept
/// apart: the rules do (string_h substs HAVE_DECL_MEMEQ for its template
/// while configure.ac defines it).  `caches` are the cache variables the
/// direct dependencies' probes record instead (`ac_cv_type_gid_t` of
/// AC_TYPE_UID_T), which a project probe of the same subject would produce
/// a second time.
pub fn port_provided(targets: &[&Target], index: Option<&PortIndex>, extra_labels: &[String]) -> PortProvided {
    let mut out = PortProvided::default();
    let Some(index) = index else {
        return out;
    };
    let labels: Vec<String> = targets
        .iter()
        .flat_map(|target| {
            target
                .deps
                .iter()
                .chain(target.default_deps.iter())
                .map(|d| d.label.clone())
        })
        .chain(extra_labels.iter().cloned())
        .collect();
    let mut seen: IndexSet<String> = IndexSet::new();
    let mut queue: VecDeque<(String, String, bool)> = labels
        .iter()
        .filter_map(|label| {
            let (_, after) = label.split_once("//")?;
            let package = after.split(':').next().unwrap_or_default().to_string();
            Some((package, label.clone(), true))
        })
        .collect();
    fn sorted(names: &IndexSet<String>) -> Vec<&String> {
        let mut out: Vec<&String> = names.iter().collect();
        out.sort();
        out
    }
    while let Some((package_name, label, direct)) = queue.pop_front() {
        // the ports' own deps too: wint_t comes in through wctype_h
        let Some(&at) = index.by_package.get(&package_name) else {
            continue;
        };
        if seen.contains(&package_name) {
            continue;
        }
        let port = &index.ports[at];
        seen.insert(package_name.clone());
        // A package's defines count as a whole only when it is depended on
        // directly: dirfd reaches dirent_h for its gl_DIRENT_DIR target alone,
        // not the gl_DIRENT_H that defines HAVE_DIRENT_H.  Past the direct
        // deps the targets are followed one by one, below.  Dropping a define
        // that is not there breaks a compile; a duplicate that stays is an
        // analysis error a `define:` decision ends.
        if direct {
            for name in sorted(&port.defines) {
                out.defines.entry(name.clone()).or_insert_with(|| label.clone());
            }
            for name in sorted(&port.cache) {
                out.caches.entry(name.clone()).or_insert_with(|| label.clone());
            }
        }
        for name in sorted(&port.substs) {
            out.substs.entry(name.clone()).or_insert_with(|| label.clone());
        }
        for name in sorted(&port.variables) {
            out.variables.entry(name.clone()).or_insert_with(|| label.clone());
        }
        // A port's defaults are read beneath the results: a condition may read
        // them, a local result of the name overrides them (no duplicate).
        let defaults: BTreeSet<&String> = port
            .default_substs
            .iter()
            .chain(port.default_variables.iter())
            .chain(port.default_defines.iter())
            .collect();
        for name in defaults {
            out.variables.entry(name.clone()).or_insert_with(|| label.clone());
        }
        for dep in sorted(&port.deps) {
            let through = if *dep != package_name {
                format!("{label} (through {dep})")
            } else {
                label.clone()
            };
            queue.push_back((dep.clone(), through, false));
        }
    }
    // What the ports' own deps always define: bash reaches HAVE_INTMAX_T of
    // //gnulib/m4/intmax_t through the printf ports.
    for (name, through) in index.reachable_defines(&labels) {
        out.defines.entry(name).or_insert(through);
    }
    for (name, label) in out.defines.clone() {
        out.variables.insert(name, label); // GL_GENERATE_X_H is spelled either way in the ports
    }
    out
}

/// The defines and the substs one check produces (cache variables aside).
fn local_provided(item: &Call) -> (IndexSet<String>, IndexSet<String>) {
    if item.fn_name == "checks.AC_SUBST" {
        let substs: IndexSet<String> = item.args.first().map(py_str).into_iter().collect();
        return (IndexSet::new(), substs);
    }
    let defines: IndexSet<String> = provided_names(item)
        .into_iter()
        .filter(|n| !n.starts_with("ac_cv_") && !n.starts_with("gl_cv_"))
        .collect();
    (defines, IndexSet::new())
}

/// A define call named `name` somewhere in `others + [main]`: the target (`others.len()` is
/// `main`), the list and the position.
fn defines_named(main: &Target, others: &[Target], name: &str) -> Vec<(usize, ListKey, usize)> {
    let mut out = Vec::new();
    for (target_at, target) in others.iter().chain(std::iter::once(main)).enumerate() {
        for key in list_keys(target) {
            for (at, item) in list_ref(target, &key).iter().enumerate() {
                if let Some(call) = item.as_call()
                    && DEFINE_FNS.contains(&call.fn_name.as_str())
                    && !call.args.is_empty()
                    && py_str(&call.args[0]) == name
                {
                    out.push((target_at, key.clone(), at));
                }
            }
        }
    }
    out
}

/// The call at a position `defines_named` found.
fn call_at<'a>(main: &'a Target, others: &'a [Target], at: &(usize, ListKey, usize)) -> &'a Call {
    let target = if at.0 < others.len() { &others[at.0] } else { main };
    list_ref(target, &at.1)[at.2]
        .as_call()
        .expect("the position names a call")
}

/// The call at a position `defines_named` found, mutably.
fn call_at_mut<'a>(main: &'a mut Target, others: &'a mut [Target], at: &(usize, ListKey, usize)) -> &'a mut Call {
    let target = if at.0 < others.len() { &mut others[at.0] } else { main };
    list_mut(target, &at.1)[at.2]
        .as_call_mut()
        .expect("the position names a call")
}

/// configure.ac's `AC_CHECK_FUNCS([lstat])` next to a project macro that
/// defines HAVE_LSTAT itself: configure defines it twice, consistently; the
/// rules reject two producers.  The plain list entry goes, the macro's
/// probe (which knows more) stays.  Likewise a check whose define (or
/// subst) a port dependency already provides: the port's probe stays
/// (`AC_CHECK_FUNCS([fchown])` next to gl_FUNC_CHOWN, which checks fchown
/// itself).
pub fn drop_duplicate_defines(
    main: &mut Target,
    others: &mut [Target],
    index: Option<&PortIndex>,
    extra_labels: &[String],
    decisions: Option<&mut dec::Decisions>,
) -> Result<Vec<String>, dec::DecisionError> {
    let ported = {
        let targets: Vec<&Target> = others.iter().chain(std::iter::once(&*main)).collect();
        port_provided(&targets, index, extra_labels)
    };
    let mut produced: IndexMap<String, String> = IndexMap::new();
    for target in others.iter().chain(std::iter::once(&*main)) {
        for items in std::iter::once(&target.checks).chain(target.arm_lists()) {
            for call in calls_of(items) {
                if !LIST_CHECKS.contains(&call.fn_name.as_str()) {
                    for name in provided_names(call) {
                        produced.entry(name).or_insert_with(|| target.name.clone());
                    }
                }
            }
        }
    }
    let mut notes: Vec<String> = Vec::new();
    notes.extend(merge_duplicate_defines(main, decisions)?);
    {
        let mut all: Vec<&mut Target> = others.iter_mut().chain(std::iter::once(&mut *main)).collect();
        notes.extend(drop_arm_constant_duplicates(&mut all));
    }
    for target in others.iter_mut().chain(std::iter::once(&mut *main)) {
        let file = loc_file(target);
        for key in list_keys(target) {
            let items = list_mut(target, &key);
            for item in items.clone() {
                let CheckItem::Call(call) = &item else {
                    continue;
                };
                if LIST_CHECKS.contains(&call.fn_name.as_str()) {
                    continue;
                }
                let (defines, substs) = local_provided(call);
                let mut taken: IndexMap<String, String> = defines
                    .iter()
                    .filter_map(|n| ported.defines.get(n).map(|label| (n.clone(), label.clone())))
                    .collect();
                taken.extend(
                    substs
                        .iter()
                        .filter_map(|n| ported.substs.get(n).map(|label| (n.clone(), label.clone()))),
                );
                if !taken.is_empty() {
                    remove_first_equal(items, &item);
                    let labels: BTreeSet<&String> = taken.values().collect();
                    let names: BTreeSet<&String> = taken.keys().collect();
                    notes.push(format!(
                        "{file}: {} left out: {} already provides {} (configure produces it twice, consistently)",
                        check_key(call),
                        labels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", "),
                        names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                    continue;
                }
                // `AC_CHECK_TYPE(gid_t, int)` beside AC_TYPE_UID_T: the port's probe records
                // ac_cv_type_gid_t already, and the rules reject a second producer of a result
                // unless the two checks are the same text, which a project's own (its
                // compile_defines, its includes) rarely is.
                if is_singular(&call.fn_name) && !call.kwargs.contains_key("define") {
                    let recorded: IndexMap<String, String> = provided_names(call)
                        .iter()
                        .filter_map(|n| ported.caches.get(n).map(|label| (n.clone(), label.clone())))
                        .collect();
                    if !recorded.is_empty() {
                        remove_first_equal(items, &item);
                        let labels: BTreeSet<&String> = recorded.values().collect();
                        let names: BTreeSet<&String> = recorded.keys().collect();
                        notes.push(format!(
                            "{file}: {} left out: {} already records {} (configure probes it twice, consistently)",
                            check_key(call),
                            labels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", "),
                            names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")
                        ));
                    }
                }
            }
        }
    }
    for key in list_keys(main) {
        for item in list_ref(main, &key).clone() {
            let CheckItem::Call(call) = &item else {
                continue;
            };
            if !LIST_CHECKS.contains(&call.fn_name.as_str()) || call.args.is_empty() {
                continue;
            }
            let mut kept: Vec<(String, Option<String>)> = Vec::new();
            let mut dropped: Vec<(String, Option<String>)> = Vec::new();
            for subject in string_items(call.args.first()) {
                let names = provided_names(&Call::new(&call.fn_name).arg(vec![AttrValue::from(subject.as_str())]));
                // NOTE(port): the Python reads `names` as a set, in hash order; a subject whose
                // cache variable and define have different owners picks one at random there.
                let owner: Option<String> = names
                    .iter()
                    .find(|n| produced.contains_key(*n) || ported.defines.contains_key(*n))
                    .map(|n| {
                        produced
                            .get(n)
                            .filter(|o| !o.is_empty())
                            .or_else(|| ported.defines.get(n))
                            .cloned()
                            .unwrap_or_default()
                    });
                if owner.as_deref().is_some_and(|o| !o.is_empty()) {
                    dropped.push((subject, owner));
                } else {
                    kept.push((subject, owner));
                }
            }
            if dropped.is_empty() {
                continue;
            }
            let singular = singular_of(&call.fn_name).expect("a list check has a singular form");
            let carried: IndexMap<String, AttrValue> = call
                .kwargs
                .iter()
                .filter(|(k, _)| ["includes", "compile_defines", "language", "copts", "requires"].contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let head = list_ref(main, &key)
                .iter()
                .position(|other| *other == item)
                .expect("the item is in its list");
            let mut at = head;
            let short = call.fn_name.split('.').nth(1).unwrap_or_default().to_string();
            for (subject, owner) in &dropped {
                let owner = owner.as_deref().unwrap_or_default();
                let singular_call = Call::new(singular).arg(subject.as_str());
                if provided_names(&singular_call)
                    .iter()
                    .any(|n| ported.caches.contains_key(n))
                {
                    // The port records the cache variable too: nothing is left to keep.
                    notes.push(format!(
                        "configure.ac: {short}([{subject}]) left out: {owner} already \
                         defines the result and records its cache variable (configure defines it twice, \
                         consistently)"
                    ));
                    continue;
                }
                notes.push(format!(
                    "configure.ac: {short}([{subject}]) left out: {owner} already \
                     defines the result (configure defines it twice, consistently); its cache variable \
                     stays as a define-less check"
                ));
                // bash's BASH_FUNC_LSTAT defines HAVE_LSTAT only on its fallback path, when
                // `AC_CHECK_FUNCS([lstat])` failed and a link test then succeeded: the list
                // entry's define was the one that held where lstat exists.  The project's
                // conditional define takes the list entry's success as another way to hold.
                // (Read from the targets as they are now: the merges above may have removed
                // a define since `produced` was collected.)
                let cache = provided_names(&singular_call)
                    .into_iter()
                    .find(|n| n.starts_with("ac_cv_") || n.starts_with("gl_cv_"));
                let mut define_names: Vec<String> =
                    local_provided(&Call::new(&call.fn_name).arg(vec![AttrValue::from(subject.as_str())]))
                        .0
                        .into_iter()
                        .collect();
                define_names.sort();
                for name in define_names {
                    let own = defines_named(main, others, &name);
                    let all_conditional = own
                        .iter()
                        .all(|pos| !string_items(call_at(main, others, pos).kwargs.get("requires")).is_empty());
                    if let Some(cache) = &cache
                        && !own.is_empty()
                        && all_conditional
                    {
                        widen_requires(call_at_mut(main, others, &own[0]), std::slice::from_ref(cache));
                        notes.push(format!(
                            "configure.ac: {name}: {owner}'s define held only on its own path; \
                             now also where {cache} holds, as the list entry's define did"
                        ));
                    }
                }
                // gnulib.mk conditions read `ac_cv_func_memrchr` even where the
                // port defines HAVE_MEMRCHR without it: the probe stays, defining nothing.
                at += 1;
                let mut check = Call::new(singular).arg(subject.as_str());
                check.kwargs = carried.clone();
                list_mut(main, &key).insert(at, CheckItem::Call(check));
            }
            let items = list_mut(main, &key);
            if !kept.is_empty() {
                let live = items[head].as_call_mut().expect("the head is the list check");
                live.args[0] = AttrValue::strings(kept.iter().map(|(subject, _)| subject.clone()));
            } else {
                remove_first_equal(items, &item);
            }
        }
    }
    Ok(notes)
}

/// The C text a check compiles: its program and its includes.
fn probe_text(call: &Call) -> String {
    let mut parts: Vec<String> = Vec::new();
    for value in [call.kwargs.get("code"), call.kwargs.get("includes")] {
        match value {
            Some(AttrValue::Str(text)) => parts.push(text.clone()),
            Some(AttrValue::List(items)) => parts.extend(items.iter().map(py_str)),
            Some(AttrValue::Call(inner)) => {
                for arg in &inner.args {
                    match arg {
                        AttrValue::List(items) => parts.extend(items.iter().map(py_str)),
                        other => parts.push(py_str(other)),
                    }
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Give every compiling check of the configure.ac target the defines it
/// could see in confdefs.h, and split the target where a probe needs one of
/// the target's own earlier results.
///
/// In the rules only dependency results reach a probe, and only the ones
/// its `compile_defines` names.  Defines known to come from the system
/// extensions and includes-default ports are listed from a table, and
/// `port_defines` are the ones the port dependencies produce on every
/// platform (through their own deps too: bash reaches `HAVE_SYS_TIME_H`
/// through stat-time).  A define the target itself produced earlier closes
/// a segment: the checks so far become `autoconf_N`, which the rest depends
/// on.  Returns the earlier segments and whether the extensions list is used.
pub fn confdefs(main: &mut Target, port_defines: &IndexSet<String>) -> (Vec<Target>, bool) {
    let labels: IndexSet<String> = main.deps.iter().map(|d| d.label.clone()).collect();
    let extensions = labels
        .iter()
        .any(|label| SYSTEM_EXTENSIONS_PORTS.iter().any(|port| label.ends_with(port)));
    let mut dep_defines: IndexSet<String> = if labels.iter().any(|l| l.ends_with(INCLUDES_DEFAULT_PORT)) {
        INCLUDES_DEFAULT_DEFINES.iter().map(|d| d.to_string()).collect()
    } else {
        IndexSet::new()
    };
    dep_defines.extend(port_defines.iter().cloned());
    let mut segments: Vec<Vec<CheckItem>> = vec![Vec::new()];
    let mut produced: Vec<IndexSet<String>> = vec![IndexSet::new()]; // per segment
    // What a select() arm or a later check produces is not visible to an earlier segment: a check
    // reading it (make's FILE_TIMESTAMP_HI_RES define, conditioned on a select()-decided probe)
    // goes to the last segment, the one target that sees every result.
    let arm_names: IndexSet<String> = main
        .arm_lists()
        .into_iter()
        .flat_map(|items| calls_of(items))
        .flat_map(provided_names)
        .collect();
    let mut first_producer: IndexMap<String, usize> = IndexMap::new();
    for (position, call) in main
        .checks
        .iter()
        .enumerate()
        .filter_map(|(p, i)| i.as_call().map(|c| (p, c)))
    {
        for produced_name in provided_names(call) {
            first_producer.entry(produced_name).or_insert(position);
        }
    }
    let mut deferred: Vec<CheckItem> = Vec::new();
    let checks = std::mem::take(&mut main.checks);
    for (position, mut item) in checks.into_iter().enumerate() {
        if let CheckItem::Call(call) = &item {
            let seen: IndexSet<String> = produced.iter().flatten().cloned().collect();
            let reads = required_names(call);
            if reads.iter().any(|n| {
                (arm_names.contains(n) && !seen.contains(n)) || first_producer.get(n).is_some_and(|&p| p > position)
            }) {
                deferred.push(item);
                continue;
            }
        }
        if let CheckItem::Call(call) = &mut item
            && COMPILING_CHECKS.contains(&call.fn_name.as_str())
        {
            let names: IndexSet<String> = IDENTIFIER_RE
                .find_iter(&probe_text(call))
                .map(|m| m.as_str().to_string())
                .collect();
            let union_but_last = |produced: &Vec<IndexSet<String>>| -> IndexSet<String> {
                produced[..produced.len() - 1].iter().flatten().cloned().collect()
            };
            let mut earlier: IndexSet<String> = if produced.len() > 1 {
                union_but_last(&produced)
            } else {
                IndexSet::new()
            };
            let last = produced.last().expect("one segment at least");
            if names.iter().any(|n| last.contains(n)) {
                segments.push(Vec::new());
                produced.push(IndexSet::new());
                earlier = union_but_last(&produced);
            }
            let with_extensions = extensions
                && (DECLARATION_CHECKS.contains(&call.fn_name.as_str())
                    || names.iter().any(|n| SYSTEM_EXTENSION_DEFINES.contains(&n.as_str())));
            // The extensions port's own defines are in the SYSTEM_EXTENSIONS list already.
            let mut local: Vec<String> = names
                .iter()
                .filter(|n| earlier.contains(*n) || dep_defines.contains(*n))
                .filter(|n| !(with_extensions && SYSTEM_EXTENSION_DEFINES.contains(&n.as_str())))
                .cloned()
                .collect();
            local.sort();
            if with_extensions && !local.is_empty() {
                call.kwargs.insert(
                    "compile_defines".to_string(),
                    AttrValue::Raw(Raw::new(format!(
                        "SYSTEM_EXTENSIONS + {}",
                        list_literal(&local, "            ")
                    ))),
                );
            } else if with_extensions {
                call.kwargs.insert(
                    "compile_defines".to_string(),
                    AttrValue::Raw(Raw::new("SYSTEM_EXTENSIONS")),
                );
            } else if !local.is_empty() {
                call.kwargs
                    .insert("compile_defines".to_string(), AttrValue::from(local));
            }
        }
        let provided = item.as_call().map(provided_names);
        segments.last_mut().expect("one segment at least").push(item);
        if let Some(provided) = provided {
            produced.last_mut().expect("one segment at least").extend(provided);
        }
    }
    segments.last_mut().expect("one segment at least").extend(deferred);
    if segments.len() == 1 {
        main.checks = segments.pop().expect("one segment");
        return (Vec::new(), extensions);
    }
    let count = segments.len();
    let last = segments.pop().expect("more than one segment");
    let mut earlier_targets: Vec<Target> = Vec::new();
    for (index, checks) in segments.into_iter().enumerate() {
        let index = index + 1;
        let mut target = Target::new(format!("autoconf_{index}"));
        target.checks = checks;
        target.visibility = "//visibility:private".to_string();
        target.comments.push(format!(
            "configure.ac, part {index}: the checks before a probe that compiles against \
             one of their results (`compile_defines` reaches dependencies only)."
        ));
        target.deps = main
            .deps
            .iter()
            .cloned()
            .chain((1..index).map(|i| Dep::new(format!(":autoconf_{i}"))))
            .collect();
        target.deps_suffix = main.deps_suffix.clone();
        earlier_targets.push(target);
    }
    main.checks = last;
    for index in 1..count {
        main.add_dep(
            &format!(":autoconf_{index}"),
            Some(&format!("configure.ac, part {index}")),
        );
    }
    (earlier_targets, extensions)
}

static REQUIRES_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("a valid pattern"));

/// The result names a check's `requires` and `condition` read.
fn required_names(item: &Call) -> IndexSet<String> {
    let mut texts = string_items(item.kwargs.get("requires"));
    if let Some(condition) = item.kwargs.get("condition") {
        texts.push(py_str(condition));
    }
    texts
        .iter()
        .flat_map(|text| REQUIRES_NAME_RE.find_iter(text).map(|m| m.as_str().to_string()))
        .collect()
}

/// libpcap probes `ether_hostton`'s declaration in five headers in a row, each
/// `AC_CHECK_DECL` after an `unset ac_cv_have_decl_ether_hostton` and a `!= yes` test of the
/// previous answer: the same cache variable, re-probed.  The rules want one producer per
/// name, so the later probes get `name = <cache>_<n>` and run only when the previous one
/// failed (the chain's `!= yes`), and what follows reads the latest name, as the shell did.
///
/// bash's BASH_TYPE_BITS16_T is the other shape: the same `AC_CHECK_TYPE(bits16_t, ...)` in
/// each branch of an `if`/`elif`/`else` over sizeof results, so the probe repeats with other
/// `requires` and nothing else different.  The rules compare `requires` too (a check is its
/// whole definition), so the repeats fold into the first, which then runs where any of the
/// branches would have.
pub fn rename_repeated_probes(target: &mut Target) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for key in list_keys(target) {
        let items = list_mut(target, &key);
        let mut latest: IndexMap<String, String> = IndexMap::new(); // base cache variable -> the name its latest probe carries
        let mut seen: IndexMap<String, (usize, String, usize)> = IndexMap::new(); // base -> (count, first probe's key, first probe)
        let mut folded: Vec<usize> = Vec::new(); // repeats merged into their first probe, to drop from `items`
        for at in 0..items.len() {
            let Some(item) = items[at].as_call_mut() else {
                continue;
            };
            // References read the latest probe of a renamed variable.
            for attr in ["requires", "condition"] {
                match item.kwargs.get(attr) {
                    Some(AttrValue::List(values)) => {
                        let rewritten: Vec<String> = values.iter().map(|v| rename_in(&py_str(v), &latest)).collect();
                        let unique: IndexSet<String> = rewritten.into_iter().collect(); // a duplicate entry says nothing twice
                        item.kwargs.insert(attr.to_string(), AttrValue::strings(unique));
                    }
                    Some(AttrValue::Str(value)) => {
                        let renamed = rename_in(value, &latest);
                        item.kwargs.insert(attr.to_string(), AttrValue::Str(renamed));
                    }
                    _ => {}
                }
            }
            if !REPEATABLE_PROBES.contains(&item.fn_name.as_str()) || item.kwargs.contains_key("name") {
                continue;
            }
            let Some(base) = provided_names(item)
                .into_iter()
                .find(|n| n.starts_with("ac_cv_") || n.starts_with("gl_cv_"))
            else {
                continue;
            };
            let mut others: IndexMap<String, AttrValue> = item.kwargs.clone();
            others.shift_remove("requires");
            let key = kwargs_repr(&others);
            let Some((count, first_key, first_at)) = seen.get(&base).cloned() else {
                seen.insert(base, (1, key, at));
                continue;
            };
            if key == first_key {
                // The same probe again under another condition: one producer, run where
                // either branch would have run it.
                let other = string_items(item.kwargs.get("requires"));
                let note = format!(
                    "{}: the same probe repeated under another condition; folded into \
                     the first, whose `requires` now covers both",
                    check_key(item)
                );
                let first = items[first_at].as_call_mut().expect("the first probe is a call");
                widen_requires(first, &other);
                folded.push(at);
                notes.push(note);
                continue;
            }
            let count = count + 1;
            seen.insert(base.clone(), (count, first_key, first_at));
            let previous = latest.get(&base).cloned().unwrap_or_else(|| base.clone());
            let name = format!("{base}_{count}");
            item.kwargs.insert("name".to_string(), AttrValue::Str(name.clone()));
            let mut requires = string_items(item.kwargs.get("requires"));
            if !requires.contains(&format!("!{previous}")) {
                requires.push(format!("!{previous}"));
            }
            item.kwargs.insert("requires".to_string(), AttrValue::from(requires));
            latest.insert(base, name.clone());
            notes.push(format!(
                "{}: probed again with other includes; named {name}, run when {previous} \
                 failed (the chain's `!= yes` test), and read by the checks after it",
                check_key(item)
            ));
        }
        if !folded.is_empty() {
            let kept: Vec<CheckItem> = items
                .drain(..)
                .enumerate()
                .filter(|(at, _)| !folded.contains(at))
                .map(|(_, item)| item)
                .collect();
            *items = kept;
        }
    }
    notes
}

/// `first` runs where its own `requires` held or where `other` (a repeat's) would: the
/// conjunctions joined by `||`; a repeat without a condition makes the probe unconditional.
fn widen_requires(first: &mut Call, other: &[String]) {
    let own = string_items(first.kwargs.get("requires"));
    if own == other {
        return; // the same check twice (bash's termcap probe, once per arm of its shell): one is enough
    }
    if own.is_empty() || other.is_empty() {
        first.kwargs.shift_remove("requires");
        return;
    }
    let joined = if own.len() == 1 && own[0].starts_with('(') && own[0].contains(") || (") {
        format!("{} || ({})", own[0], other.join(" && "))
    } else {
        format!("({}) || ({})", own.join(" && "), other.join(" && "))
    };
    first
        .kwargs
        .insert("requires".to_string(), AttrValue::from(vec![joined]));
}

/// `text` with every renamed cache variable replaced by its latest name.
fn rename_in(text: &str, latest: &IndexMap<String, String>) -> String {
    let mut text = text.to_string();
    for (base, name) in latest {
        let pattern = FancyRegex::new(&format!(
            r"(?<![A-Za-z0-9_]){}(?![A-Za-z0-9_])",
            fancy_regex::escape(base)
        ))
        .expect("an escaped name in a pattern");
        text = pattern.replace_all(&text, fancy_regex::NoExpand(name)).into_owned();
    }
    text
}

/// A check placed unconditionally whose `requires` names a result only a select() arm
/// produces (gawk's HAVE_ADDR_NO_RANDOMIZE, whose probe sits in the `:pma_linux` arm) would
/// fail the build in the other arms, where the result does not exist.  It moves into the arms
/// that produce the result.
pub fn sink_into_producing_arms(target: &mut Target) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let unconditional: IndexSet<String> = calls_of(&target.checks).flat_map(provided_names).collect();
    let mut producers: IndexMap<String, IndexMap<String, IndexSet<String>>> = IndexMap::new(); // name -> family -> labels
    for (family, arms) in &target.selects {
        for (label, items) in arms {
            for call in calls_of(items) {
                for name in provided_names(call) {
                    if !unconditional.contains(&name) {
                        producers
                            .entry(name)
                            .or_default()
                            .entry(family.clone())
                            .or_default()
                            .insert(label.clone());
                    }
                }
            }
        }
    }
    for item in target.checks.clone() {
        let CheckItem::Call(call) = &item else {
            continue;
        };
        // `requires` and a subst's `condition` alike (make's `-linet` LIBS word, conditioned on
        // the inet probe that runs only under --with-customs).
        let needed: BTreeSet<String> = required_names(call)
            .into_iter()
            .filter(|n| producers.contains_key(n))
            .collect();
        if needed.is_empty() {
            continue;
        }
        let families: IndexSet<&String> = needed.iter().flat_map(|n| producers[n].keys()).collect();
        if families.len() != 1 {
            continue; // two select() dimensions: not expressible; left as it is
        }
        let family = families[0].clone();
        let mut labels: Option<BTreeSet<String>> = None;
        for n in &needed {
            let arm_labels: BTreeSet<String> = producers[n][&family].iter().cloned().collect();
            labels = Some(match labels {
                None => arm_labels,
                Some(so_far) => so_far.intersection(&arm_labels).cloned().collect(),
            });
        }
        let labels = labels.unwrap_or_default();
        if labels.is_empty() {
            continue;
        }
        remove_first_equal(&mut target.checks, &item);
        for label in &labels {
            target.arm(label, Some(&family)).push(CheckItem::Call(clone(call)));
        }
        target.arm(DEFAULT_ARM, Some(&family));
        notes.push(format!(
            "configure.ac: {} requires {}, produced only in the {} arm; placed there",
            check_key(call),
            needed.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", "),
            labels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    notes
}

/// The value a `checks.AC_DEFINE` / `AC_DEFINE_UNQUOTED` call defines its name to (1 when unsaid).
fn define_value(item: &Call) -> String {
    if item.args.len() > 1 {
        return py_str(&item.args[1]);
    }
    item.kwargs.get("value").map_or_else(|| "1".to_string(), py_str)
}

/// make's `AS_CASE([$host], [*-*-mingw32], [AC_DEFINE([HAVE_DOS_PATHS])])` beside
/// `AS_IF([test "$PATH_SEPARATOR" = ';'], [AC_DEFINE([HAVE_DOS_PATHS])])`: a platform
/// arm's constant and a probe's conditional define of the same name and value.  configure
/// writes the define once either way; the rules take one producer.  The probe's define
/// stays (it decides on every platform), the arm's constant goes.
fn drop_arm_constant_duplicates(targets: &mut [&mut Target]) -> Vec<String> {
    let mut conditional: IndexMap<(String, String), String> = IndexMap::new();
    for target in targets.iter() {
        for call in calls_of(&target.checks) {
            if DEFINE_FNS.contains(&call.fn_name.as_str())
                && !call.args.is_empty()
                && py_truthy(call.kwargs.get("requires"))
            {
                conditional
                    .entry((py_str(&call.args[0]), define_value(call)))
                    .or_insert_with(|| target.name.clone());
            }
        }
    }
    let mut notes: Vec<String> = Vec::new();
    for target in targets.iter_mut() {
        let file = loc_file(target);
        let target_name = target.name.clone();
        for key in arm_keys(target) {
            let items = list_mut(target, &key);
            for item in items.clone() {
                let CheckItem::Call(call) = &item else {
                    continue;
                };
                if !DEFINE_FNS.contains(&call.fn_name.as_str())
                    || call.args.is_empty()
                    || call.kwargs.contains_key("requires")
                    || call.kwargs.contains_key("condition")
                {
                    continue;
                }
                let Some(owner) = conditional.get(&(py_str(&call.args[0]), define_value(call))) else {
                    continue;
                };
                remove_first_equal(items, &item);
                notes.push(format!(
                    "{file}: {} is defined by a \
                     platform arm of {target_name} and by a probe of {owner}, to the same value (configure \
                     defines it once either way); the arm's constant is left out",
                    py_str(&call.args[0])
                ));
            }
        }
    }
    notes
}

/// After `list.remove` took position `removed`: the live positions of the snapshot's items.
fn retire(live: &mut [Option<usize>], removed: usize) {
    for position in live.iter_mut() {
        *position = match *position {
            Some(p) if p == removed => None,
            Some(p) if p > removed => Some(p - 1),
            other => other,
        };
    }
}

/// The defines (and substitutions) of `checks` spelled identically on two paths, merged into
/// the first, which is then required under either condition.
fn merge_identical_defines(checks: &mut Vec<CheckItem>, notes: &mut Vec<String>) {
    let snapshot = checks.clone();
    let mut live: Vec<Option<usize>> = (0..snapshot.len()).map(Some).collect();
    let mut seen: IndexMap<(String, Vec<String>, String), usize> = IndexMap::new(); // -> the first's snapshot position
    for (at, item) in snapshot.iter().enumerate() {
        let CheckItem::Call(call) = item else {
            continue;
        };
        if !(DEFINE_FNS.contains(&call.fn_name.as_str()) || call.fn_name == "checks.AC_SUBST") {
            continue;
        }
        // `AC_DEFINE(HAVE_X)` is `AC_DEFINE(HAVE_X, 1)`.
        let mut args: Vec<String> = call.args.iter().map(py_str).collect();
        if DEFINE_FNS.contains(&call.fn_name.as_str()) && args.len() == 1 {
            args.push("1".to_string());
        }
        let key = (
            call.fn_name.clone(),
            args,
            call.kwargs.get("condition").map_or_else(|| "None".to_string(), py_str),
        );
        let Some(&first_at) = seen.get(&key) else {
            seen.insert(key, at);
            continue;
        };
        // NOTE(port): the Python keeps the first's object; when an identical repeat removed it
        // from the list (`list.remove` takes the first equal item), it widens a detached call
        // that nothing reads any more.
        if let Some(position) = live[first_at] {
            let first = checks[position].as_call_mut().expect("the first producer is a call");
            widen_requires(first, &string_items(call.kwargs.get("requires")));
        }
        if let Some(removed) = remove_first_equal(checks, item) {
            retire(&mut live, removed);
        }
        notes.push(format!(
            "configure.ac: {} is defined on two paths; merged into one define",
            py_str(&call.args[0])
        ));
    }
}

/// `AC_DEFINE([HAVE_X])` reached on two paths of configure.ac: one define,
/// required under either condition (configure writes it twice, identically).
/// The same for a substitution (libtool looks OBJDUMP up twice).
pub fn merge_duplicate_defines(
    target: &mut Target,
    mut decisions: Option<&mut dec::Decisions>,
) -> Result<Vec<String>, dec::DecisionError> {
    let mut notes: Vec<String> = Vec::new();
    merge_identical_defines(&mut target.checks, &mut notes);
    // The arms of a select() hold their own copies (BIND's HAVE_SIGWAIT from libc, else from
    // libpthread, inside `case $host`): merged the same way, arm by arm.
    for arm in target.arm_lists_mut() {
        merge_identical_defines(arm, &mut notes);
    }
    // One name, other values on other paths (bash's `AC_CHECK_TYPE(bits64_t, char *)` where a
    // pointer is 8 bytes, `(bits64_t, double)` where it is not): the rules take one producer
    // per define, so the first path's define stays, which is wrong wherever another path's
    // condition holds.  The value there is a `define:<NAME>` decision (a value, or a select()
    // of values), asked for here and pinned in the config header over the check's result.
    let mut first_by_name: IndexMap<String, Call> = IndexMap::new();
    let mut other_paths: IndexMap<String, Vec<(Call, Call)>> = IndexMap::new(); // name -> (first define, a dropped one)
    for item in target.checks.clone() {
        let CheckItem::Call(call) = &item else {
            continue;
        };
        if !DEFINE_FNS.contains(&call.fn_name.as_str()) || call.args.is_empty() {
            continue;
        }
        let name = py_str(&call.args[0]);
        let Some(first) = first_by_name.get(&name) else {
            first_by_name.insert(name, call.clone());
            continue;
        };
        if string_items(first.kwargs.get("requires")).is_empty() || string_items(call.kwargs.get("requires")).is_empty()
        {
            continue; // an unconditional producer beside a conditional one is reported by the rules as is
        }
        remove_first_equal(&mut target.checks, &item);
        let first = first.clone();
        notes.push(format!(
            "configure.ac: {name} is defined as {} on another path \
             ({}); left out, the first path's define \
             ({} under {}) stays: the rules \
             take one producer per define, so `define:{name}` says what the other paths' platforms get",
            define_value(call),
            string_items(call.kwargs.get("requires")).join(" && "),
            define_value(&first),
            string_items(first.kwargs.get("requires")).join(" && ")
        ));
        other_paths.entry(name).or_default().push((first, call.clone()));
    }
    for (name, pairs) in &other_paths {
        let Some(decisions) = decisions.as_deref_mut() else {
            continue;
        };
        let first = &pairs[0].0;
        let mut paths = vec![format!(
            "{} under {}",
            define_value(first),
            string_items(first.kwargs.get("requires")).join(" && ")
        )];
        paths.extend(pairs.iter().map(|(_, dropped)| {
            format!(
                "{} under {}",
                define_value(dropped),
                string_items(dropped.kwargs.get("requires")).join(" && ")
            )
        }));
        decisions.resolve(&dec::Request {
            key: format!("define:{name}"),
            kind: "define".to_string(),
            where_: format!("{}: configure.ac", target.name),
            summary: format!(
                "configure defines {name} to another value on another path, and the rules take one \
                 producer per define: only the first path's define is emitted; pin the value the other \
                 paths' platforms get (a value, or a select() of values)"
            ),
            context: IndexMap::from([("paths".to_string(), dec::ContextValue::from(paths))]),
        })?;
    }
    // A probe's own define spelled out again by the script (bash's BASH_CHECK_LIB_SOCKET:
    // `AC_CHECK_LIB(socket, getpeername, bash_cv_have_socklib=yes, ...)` whose explicit
    // action keeps autoconf from defining HAVE_LIBSOCKET, then `AC_DEFINE(HAVE_LIBSOCKET)` by
    // hand when it was found): the rules' library check always defines HAVE_LIB<LIB>, so the
    // explicit define would be a second producer of what the probe already says.  Only a
    // conditional define of the probe's value (1) is the same statement; another value, or an
    // unconditional define, says more and is left for the rules to report.
    let mut probe_defines: IndexMap<String, Call> = IndexMap::new();
    for call in calls_of(&target.checks) {
        if !DEFINE_FNS.contains(&call.fn_name.as_str()) && !LIST_CHECKS.contains(&call.fn_name.as_str()) {
            for name in local_provided(call).0 {
                probe_defines.entry(name).or_insert_with(|| call.clone());
            }
        }
    }
    for item in target.checks.clone() {
        let CheckItem::Call(call) = &item else {
            continue;
        };
        if !DEFINE_FNS.contains(&call.fn_name.as_str()) || call.args.is_empty() {
            continue;
        }
        let name = py_str(&call.args[0]);
        let Some(probe) = probe_defines.get(&name) else {
            continue;
        };
        if define_value(call) != "1" || string_items(call.kwargs.get("requires")).is_empty() {
            continue;
        }
        remove_first_equal(&mut target.checks, &item);
        notes.push(format!(
            "configure.ac: AC_DEFINE({name}) left out: {} defines it when it succeeds \
             (configure defines it once either way; the rules take one producer per define)",
            check_key(probe)
        ));
    }
    // The same probe twice, or two probes producing one define
    // (tcl's AC_CHECK_LIB([inet], [main]) and AC_CHECK_LIB([inet], [strncasecmp]) both
    // define HAVE_LIBINET): configure defines it once either way; the first stays.
    static NOT_IDENTIFIER_CHAR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_]").expect("a valid pattern"));
    let mut seen_defines: IndexSet<String> = IndexSet::new();
    let mut seen_calls: IndexSet<String> = IndexSet::new();
    for item in target.checks.clone() {
        let CheckItem::Call(call) = &item else {
            continue;
        };
        if [
            "checks.AC_DEFINE",
            "checks.AC_DEFINE_UNQUOTED",
            "checks.AC_SUBST",
            "checks.M4_VARIABLE",
        ]
        .contains(&call.fn_name.as_str())
            || LIST_CHECKS.contains(&call.fn_name.as_str())
        {
            continue;
        }
        let defines = local_provided(call).0;
        let call_key = format!("{}{}", check_key(call), kwargs_str_repr(&call.kwargs));
        if seen_calls.contains(&call_key) {
            remove_first_equal(&mut target.checks, &item);
            notes.push(format!("configure.ac: {} appears twice; one probe", check_key(call)));
            continue;
        }
        seen_calls.insert(call_key);
        let taken: BTreeSet<String> = defines.iter().filter(|d| seen_defines.contains(*d)).cloned().collect();
        if !taken.is_empty() {
            // gawk's AC_CHECK_LIB(socket, getaddrinfo) and AC_CHECK_LIB(socket, connect): both
            // define HAVE_LIBSOCKET, but a later check requires the second's cache variable
            // (`ac_cv_func_connect || ac_cv_lib_socket_connect`).  That check stays, its define
            // renamed out of the way (no template entry reads the new name).
            let caches: Vec<String> = provided_names(call)
                .into_iter()
                .filter(|n| n.starts_with("ac_cv_") || n.starts_with("gl_cv_"))
                .collect();
            let self_at = target.checks.iter().position(|other| *other == item);
            let mentions = |c: &str, other: &Call| other.kwargs.values().any(|v| py_str(v).contains(c));
            let referenced: BTreeSet<String> = caches
                .into_iter()
                .filter(|c| {
                    target
                        .checks
                        .iter()
                        .enumerate()
                        .filter(|(at, _)| Some(*at) != self_at)
                        .filter_map(|(_, other)| other.as_call())
                        .any(|other| mentions(c, other))
                        || target
                            .arm_lists()
                            .into_iter()
                            .flat_map(|items| calls_of(items))
                            .any(|other| mentions(c, other))
                })
                .collect();
            if call.fn_name == "checks.AC_CHECK_LIB" && !referenced.is_empty() && call.args.len() >= 2 {
                let renamed = format!(
                    "{}_{}",
                    taken.first().expect("taken is not empty"),
                    NOT_IDENTIFIER_CHAR_RE
                        .replace_all(&py_str(&call.args[1]), "_")
                        .to_uppercase()
                );
                let taken_text = taken.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ");
                let referenced_text = referenced.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ");
                let live = target.checks[self_at.expect("the item is in its list")]
                    .as_call_mut()
                    .expect("the item is a call");
                live.kwargs
                    .insert("define".to_string(), AttrValue::Str(renamed.clone()));
                live.comments.push(format!(
                    "{taken_text} is already produced by an earlier probe; \
                     this check stays for {referenced_text}, its define renamed"
                ));
                notes.push(format!(
                    "configure.ac: {} would produce {taken_text} a second \
                     time; kept for the checks requiring {referenced_text}, with its \
                     define renamed {renamed}",
                    check_key(call)
                ));
                seen_defines.insert(renamed);
                continue;
            }
            remove_first_equal(&mut target.checks, &item);
            notes.push(format!(
                "configure.ac: {} left out: {} is already produced \
                 by an earlier probe of this target (configure defines it once either way)",
                check_key(call),
                taken.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ")
            ));
            continue;
        }
        seen_defines.extend(defines);
    }
    // Two unconditional substitutions of one name with different values
    // (libpcap's BISON_BYACC): the later assignment is what configure keeps.
    let mut last_unconditional: IndexMap<String, Call> = IndexMap::new();
    for item in target.checks.clone() {
        let CheckItem::Call(call) = &item else {
            continue;
        };
        if call.fn_name == "checks.AC_SUBST"
            && call.args.len() == 2
            && !py_truthy(call.kwargs.get("requires"))
            && !call.kwargs.contains_key("condition")
        {
            let name = py_str(&call.args[0]);
            if let Some(earlier) = last_unconditional.get(&name) {
                let earlier = earlier.clone();
                remove_first_equal(&mut target.checks, &CheckItem::Call(earlier.clone()));
                notes.push(format!(
                    "configure.ac: {name} is substituted twice ({}, then \
                     {}); the later value stands, as in configure",
                    py_repr(&earlier.args[1]),
                    py_repr(&call.args[1])
                ));
            }
            last_unconditional.insert(name, call.clone());
        }
    }
    // `X=true` under a condition, `X=false` under its negation (bison's
    // C_COMPILER_POSIXLY_CORRECT): one subst with if_true / if_false.
    let mut by_name: IndexMap<(String, String), Vec<usize>> = IndexMap::new();
    for (at, call) in target
        .checks
        .iter()
        .enumerate()
        .filter_map(|(p, i)| i.as_call().map(|c| (p, c)))
    {
        if (call.fn_name == "checks.AC_SUBST" || call.fn_name == "checks.AC_DEFINE")
            && call.args.len() == 2
            && string_items(call.kwargs.get("requires")).len() == 1
            && !call.kwargs.contains_key("condition")
        {
            by_name
                .entry((call.fn_name.clone(), py_str(&call.args[0])))
                .or_default()
                .push(at);
        }
    }
    let mut removed: Vec<usize> = Vec::new(); // positions as `by_name` recorded them
    let current = |original: usize, removed: &[usize]| original - removed.iter().filter(|&&r| r < original).count();
    for ((fn_name, name), positions) in &by_name {
        if positions.len() != 2 {
            continue;
        }
        let (first_at, second_at) = (positions[0], positions[1]);
        let requires_of = |at: usize, checks: &[CheckItem]| -> String {
            let call = checks[at].as_call().expect("a recorded position names a call");
            string_items(call.kwargs.get("requires"))
                .into_iter()
                .next()
                .expect("one requires entry")
        };
        let c1 = requires_of(current(first_at, &removed), &target.checks);
        let c2 = requires_of(current(second_at, &removed), &target.checks);
        if c2 != format!("!{c1}") && c1 != format!("!{c2}") {
            continue;
        }
        let (positive_at, negative_at, condition) = if c2 == format!("!{c1}") {
            (first_at, second_at, c1)
        } else {
            (second_at, first_at, c2)
        };
        let negative = target.checks[current(negative_at, &removed)].clone();
        let if_false = negative.as_call().expect("a call").args[1].clone();
        let positive = target.checks[current(positive_at, &removed)]
            .as_call_mut()
            .expect("a recorded position names a call");
        positive.kwargs.shift_remove("requires");
        let existing = positive.kwargs.get("condition").cloned();
        let condition = match existing {
            Some(value) if py_truthy(Some(&value)) => value,
            _ => AttrValue::Str(condition),
        };
        positive.kwargs.insert("condition".to_string(), condition);
        positive.kwargs.insert("if_true".to_string(), positive.args[1].clone());
        positive.kwargs.insert("if_false".to_string(), if_false);
        positive.args = vec![positive.args[0].clone()];
        if remove_first_equal(&mut target.checks, &negative).is_some() {
            removed.push(negative_at);
        }
        notes.push(format!(
            "configure.ac: {name} is set on both branches of a condition; one conditional {}",
            fn_name.split('.').nth(1).unwrap_or_default()
        ));
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_library_linked_by_hand_follows_its_option() {
        // BIND: `--with-readline` (`auto` when not given) guards `or_readline="-lreadline"`;
        // `-lcrypto` is spelled under `--with-openssl` and again under `--with-gssapi`.
        let flag = |macro_: &str, option: &str| crate::translate::FlagInfo {
            macro_: macro_.to_string(),
            option: option.to_string(),
            help: String::new(),
            default: false,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        };
        let given = |name: &str| Cond::Flag { name: name.to_string() };
        let value = |name: &str, value: &str| Cond::FlagValue {
            name: name.to_string(),
            value: value.to_string(),
        };
        let unless_no = |name: &str| df::neg(df::conj([given(name), value(name, "no")]));
        let mut state = <ProjectState as Default>::default();
        for name in ["readline", "openssl", "gssapi", "foo"] {
            state.flags.insert(name.to_string(), flag("AC_ARG_WITH", name));
        }
        state.library_assignments = IndexMap::from([
            (
                "@readline//:readline".to_string(),
                vec![df::conj([unless_no("readline"), Cond::unknown("for readline")])],
            ),
            (
                "@openssl//:crypto".to_string(),
                vec![unless_no("openssl"), value("gssapi", "yes")],
            ),
            // Off unless asked for: `--with-foo` links it, the option not given does not.
            ("@foo//:foo".to_string(), vec![value("foo", "yes")]),
        ]);
        assert_eq!(
            library_assignment_option(&state, "@readline//:readline").as_deref(),
            Some("readline")
        );
        assert_eq!(library_assignment_option(&state, "@openssl//:crypto"), None);
        assert_eq!(library_assignment_option(&state, "@foo//:foo").as_deref(), Some("foo"));
        assert_eq!(library_assignment_option(&state, "@other//:other"), None);
        assert_eq!(
            library_option_defaults(&mut state),
            [
                "--with-readline: on by default, from the shell linking @readline//:readline unless the option is \
              given as `no`"
            ]
        );
        assert!(state.flags["readline"].default);
        assert!(!state.flags["foo"].default && !state.flags["openssl"].default);
        // Settled: a second pass has nothing to say.
        assert!(library_option_defaults(&mut state).is_empty());
    }
    use crate::decisions::{DecisionValue, Decisions, Word};

    /// The checks of a target or arm, which the test expects to be Calls only (no Raw).
    fn calls(items: &[CheckItem]) -> Vec<&Call> {
        let found: Vec<&Call> = items.iter().filter_map(CheckItem::as_call).collect();
        assert_eq!(found.len(), items.len(), "{items:?}");
        found
    }

    /// An attribute value the test expects to be a Raw expression (a `select()`, a constant).
    fn as_raw(value: &AttrValue) -> &Raw {
        value.as_raw().unwrap_or_else(|| panic!("{value:?}"))
    }

    /// `Call(fn, args, kwargs)`.
    fn call(fn_name: &str, args: Vec<AttrValue>, kwargs: Vec<(&str, AttrValue)>) -> Call {
        let mut out = Call::new(fn_name);
        out.args = args;
        out.kwargs = kwargs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        out
    }

    /// A plural check: `Call(fn, [[names]], kwargs, returns_list=True, comments=comments)`.
    fn plural(fn_name: &str, names: &[&str], kwargs: Vec<(&str, AttrValue)>, comments: &[&str]) -> Call {
        let mut out = call(fn_name, vec![AttrValue::from(names.to_vec())], kwargs);
        out.returns_list = true;
        out.comments = comments.iter().map(|c| c.to_string()).collect();
        out
    }

    fn list(items: &[&str]) -> AttrValue {
        AttrValue::from(items.to_vec())
    }

    fn first_args(checks: &[&Call]) -> Vec<(String, AttrValue)> {
        checks.iter().map(|c| (c.fn_name.clone(), c.args[0].clone())).collect()
    }

    fn labels(deps: &[Dep]) -> Vec<&str> {
        deps.iter().map(|d| d.label.as_str()).collect()
    }

    // Merging plural list checks.

    #[test]
    fn test_same_keywords_merge_into_the_first() {
        // Plural calls with the same keywords join the first; a different keyword set, another
        // macro, or a select() arm is its own group; names are not repeated.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            plural("macros.AC_CHECK_FUNCS", &["a", "b"], vec![], &["one"]).into(),
            call("checks.AC_DEFINE", vec!["X".into(), 1.into()], vec![]).into(),
            plural("macros.AC_CHECK_FUNCS", &["b", "c"], vec![], &["two"]).into(),
            plural(
                "macros.AC_CHECK_FUNCS",
                &["d"],
                vec![("compile_defines", Raw::new("SYSTEM_EXTENSIONS").into())],
                &[],
            )
            .into(),
            plural("macros.AC_CHECK_HEADERS", &["h.h"], vec![], &[]).into(),
            plural(
                "macros.AC_CHECK_FUNCS",
                &["e"],
                vec![("compile_defines", Raw::new("SYSTEM_EXTENSIONS").into())],
                &[],
            )
            .into(),
            plural(
                "macros.AC_CHECK_FUNCS",
                &["f"],
                vec![("requires", list(&["ac_cv_x"]))],
                &[],
            )
            .into(),
        ];
        target.selects = IndexMap::from([(
            "os".to_string(),
            IndexMap::from([(
                "@platforms//os:linux".to_string(),
                vec![
                    plural("macros.AC_CHECK_FUNCS", &["g"], vec![], &[]).into(),
                    plural("macros.AC_CHECK_FUNCS", &["h"], vec![], &[]).into(),
                ],
            )]),
        )]);
        assert_eq!(merge_list_checks([&mut target]), 3);
        let checks = calls(&target.checks);
        assert_eq!(
            first_args(&checks),
            vec![
                ("macros.AC_CHECK_FUNCS".to_string(), list(&["a", "b", "c"])),
                ("checks.AC_DEFINE".to_string(), "X".into()),
                ("macros.AC_CHECK_FUNCS".to_string(), list(&["d", "e"])),
                ("macros.AC_CHECK_HEADERS".to_string(), list(&["h.h"])),
                ("macros.AC_CHECK_FUNCS".to_string(), list(&["f"])),
            ]
        );
        assert_eq!(checks[0].comments, vec!["one", "two"]);
        assert_eq!(
            calls(&target.selects["os"]["@platforms//os:linux"])[0].args[0],
            list(&["g", "h"])
        );
    }

    // Merging outer AC_SUBST constants into the probe's own if_false.

    #[test]
    fn test_outer_constant_equal_to_if_false_is_dropped() {
        // The `MPC_HAVE_COMPLEX_H=0` of the branch without complex.h is the probe's own if_false:
        // the probe requires the header, so where the header is missing its condition is false.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call("checks.AC_CHECK_HEADER", vec!["complex.h".into()], vec![]).into(),
            call(
                "checks.AC_TRY_LINK",
                vec![],
                vec![
                    ("name", "autoconf_probe_mpc_54".into()),
                    ("code", "int main(void) { return 0; }".into()),
                    ("requires", list(&["ac_cv_header_complex_h"])),
                ],
            )
            .into(),
            call(
                "checks.AC_SUBST",
                vec!["MPC_HAVE_COMPLEX_H".into()],
                vec![
                    ("condition", "autoconf_probe_mpc_54".into()),
                    ("if_true", 1.into()),
                    ("if_false", 0.into()),
                ],
            )
            .into(),
            call(
                "checks.AC_SUBST",
                vec!["MPC_HAVE_COMPLEX_H".into(), 0.into()],
                vec![("requires", list(&["!ac_cv_header_complex_h"]))],
            )
            .into(),
            call(
                "checks.AC_SUBST",
                vec!["OTHER".into(), 0.into()],
                vec![("requires", list(&["!ac_cv_header_complex_h"]))],
            )
            .into(),
        ];
        let notes = merge_outer_substs(&mut target);
        let checks = calls(&target.checks);
        let kinds: Vec<(String, AttrValue)> = checks
            .iter()
            .map(|c| {
                (
                    c.fn_name.clone(),
                    c.args
                        .first()
                        .cloned()
                        .unwrap_or_else(|| c.kwargs.get("name").cloned().unwrap_or_default()),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("checks.AC_CHECK_HEADER".to_string(), "complex.h".into()),
                ("checks.AC_TRY_LINK".to_string(), "autoconf_probe_mpc_54".into()),
                ("checks.AC_SUBST".to_string(), "MPC_HAVE_COMPLEX_H".into()),
                ("checks.AC_SUBST".to_string(), "OTHER".into()),
            ]
        );
        assert!(checks[2].kwargs.contains_key("condition"));
        assert_eq!(notes.len(), 1);
    }

    // Repeated probes of one cache variable.

    #[test]
    fn test_same_probe_under_other_conditions_folds_into_the_first() {
        // bash's BASH_TYPE_BITS16_T: AC_CHECK_TYPE(bits16_t) once per sizeof branch.  One probe
        // stays, its `requires` the disjunction of the branches; the defines after it are untouched.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_CHECK_TYPE",
                vec!["bits16_t".into()],
                vec![("requires", list(&["ac_cv_sizeof_short==2"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["bits16_t".into(), "short".into()],
                vec![("requires", list(&["!ac_cv_type_bits16_t", "ac_cv_sizeof_short==2"]))],
            )
            .into(),
            call(
                "checks.AC_CHECK_TYPE",
                vec!["bits16_t".into()],
                vec![("requires", list(&["!ac_cv_sizeof_short==2", "ac_cv_sizeof_char==2"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["bits16_t".into(), "char".into()],
                vec![("requires", list(&["!ac_cv_type_bits16_t", "ac_cv_sizeof_char==2"]))],
            )
            .into(),
            call(
                "checks.AC_CHECK_TYPE",
                vec!["bits16_t".into()],
                vec![("requires", list(&["!ac_cv_sizeof_short==2 && !ac_cv_sizeof_char==2"]))],
            )
            .into(),
        ];
        let notes = rename_repeated_probes(&mut target);
        let checks = calls(&target.checks);
        assert_eq!(
            checks.iter().map(|c| c.fn_name.as_str()).collect::<Vec<_>>(),
            vec!["checks.AC_CHECK_TYPE", "checks.AC_DEFINE", "checks.AC_DEFINE"]
        );
        let either = concat!(
            "(ac_cv_sizeof_short==2) || (!ac_cv_sizeof_short==2 && ac_cv_sizeof_char==2)",
            " || (!ac_cv_sizeof_short==2 && !ac_cv_sizeof_char==2)"
        );
        assert_eq!(checks[0].kwargs["requires"], list(&[either]));
        assert!(!checks[0].kwargs.contains_key("name"));
        assert_eq!(
            checks[1].kwargs["requires"],
            list(&["!ac_cv_type_bits16_t", "ac_cv_sizeof_short==2"])
        );
        assert!(notes.len() == 2 && notes[0].contains("folded into the first"));
    }

    #[test]
    fn test_identical_repeat_is_dropped() {
        // The same check with the same condition twice, in a select() arm as well: one stays.
        let mut target = Target::new("autoconf");
        target.selects = IndexMap::from([(
            "readline".to_string(),
            IndexMap::from([(
                ":readline_enabled".to_string(),
                vec![
                    call(
                        "checks.AC_CHECK_LIB",
                        vec!["termcap".into(), "tgetent".into()],
                        vec![("requires", list(&["!ac_cv_func_tgetent"]))],
                    )
                    .into(),
                    call(
                        "checks.AC_CHECK_LIB",
                        vec!["termcap".into(), "tgetent".into()],
                        vec![("requires", list(&["!ac_cv_func_tgetent"]))],
                    )
                    .into(),
                ],
            )]),
        )]);
        rename_repeated_probes(&mut target);
        let arm = calls(&target.selects["readline"][":readline_enabled"]);
        assert!(arm.len() == 1 && arm[0].kwargs["requires"] == list(&["!ac_cv_func_tgetent"]));
    }

    #[test]
    fn test_unconditional_repeat_makes_the_probe_unconditional() {
        // A repeat with no condition means the probe ran on every path: no `requires` at all.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_CHECK_TYPE",
                vec!["bits32_t".into()],
                vec![("requires", list(&["ac_cv_sizeof_int==4"]))],
            )
            .into(),
            call("checks.AC_CHECK_TYPE", vec!["bits32_t".into()], vec![]).into(),
        ];
        rename_repeated_probes(&mut target);
        let checks = calls(&target.checks);
        assert!(checks.len() == 1 && !checks[0].kwargs.contains_key("requires"));
    }

    #[test]
    fn test_other_includes_still_rename_the_repeat() {
        // libpcap's shape is unchanged: a repeat that differs beyond `requires` becomes
        // `<cache>_2`, run when the first failed, and later readers follow the new name.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_CHECK_DECL",
                vec!["ether_hostton".into()],
                vec![("includes", list(&["#include <a.h>"]))],
            )
            .into(),
            call(
                "checks.AC_CHECK_DECL",
                vec!["ether_hostton".into()],
                vec![("includes", list(&["#include <b.h>"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_ETHER_HOSTTON".into(), 1.into()],
                vec![("requires", list(&["ac_cv_have_decl_ether_hostton"]))],
            )
            .into(),
        ];
        rename_repeated_probes(&mut target);
        let checks = calls(&target.checks);
        assert_eq!(checks.len(), 3);
        assert_eq!(
            checks[1].kwargs["name"],
            AttrValue::from("ac_cv_have_decl_ether_hostton_2")
        );
        assert_eq!(checks[1].kwargs["requires"], list(&["!ac_cv_have_decl_ether_hostton"]));
        assert_eq!(checks[2].kwargs["requires"], list(&["ac_cv_have_decl_ether_hostton_2"]));
    }

    #[test]
    fn test_other_value_on_another_path_keeps_the_first_define_and_asks() {
        // The typedef defines of BASH_TYPE_BITS64_T: `char *` where a pointer is 8 bytes, `double`
        // elsewhere.  One producer per define: the first stays, the other is left out, and the value
        // the other path's platforms get is a `define:` decision; an unconditional define of another
        // name is untouched.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_DEFINE",
                vec!["bits64_t".into(), "char *".into()],
                vec![("requires", list(&["!ac_cv_type_bits64_t", "ac_cv_sizeof_char_p==8"]))],
            )
            .into(),
            call("checks.AC_DEFINE", vec!["HAVE_X".into(), 1.into()], vec![]).into(),
            call(
                "checks.AC_DEFINE",
                vec!["bits64_t".into(), "double".into()],
                vec![("requires", list(&["!ac_cv_type_bits64_t", "!ac_cv_sizeof_char_p==8"]))],
            )
            .into(),
        ];
        let mut asked = Decisions::default();
        let notes = merge_duplicate_defines(&mut target, Some(&mut asked)).unwrap();
        let checks = calls(&target.checks);
        assert_eq!(
            checks
                .iter()
                .map(|c| (c.fn_name.clone(), c.args.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("checks.AC_DEFINE".to_string(), vec!["bits64_t".into(), "char *".into()]),
                ("checks.AC_DEFINE".to_string(), vec!["HAVE_X".into(), 1.into()]),
            ]
        );
        assert_eq!(
            checks[0].kwargs["requires"],
            list(&["!ac_cv_type_bits64_t", "ac_cv_sizeof_char_p==8"])
        );
        let note = "configure.ac: bits64_t is defined as double on another path (!ac_cv_type_bits64_t && !ac_cv_sizeof_char_p==8); \
                    left out, the first path's define (char * under !ac_cv_type_bits64_t && ac_cv_sizeof_char_p==8) stays: \
                    the rules take one producer per define, so `define:bits64_t` says what the other paths' platforms get";
        assert_eq!(notes, vec![note]);
        assert_eq!(asked.pending.keys().collect::<Vec<_>>(), vec!["define:bits64_t"]);
        assert_eq!(
            asked.pending["define:bits64_t"].context,
            IndexMap::from([(
                "paths".to_string(),
                dec::ContextValue::from(vec![
                    "char * under !ac_cv_type_bits64_t && ac_cv_sizeof_char_p==8".to_string(),
                    "double under !ac_cv_type_bits64_t && !ac_cv_sizeof_char_p==8".to_string(),
                ])
            )])
        );
    }

    #[test]
    fn test_other_value_already_decided_is_not_asked_again() {
        // A `define:` decision in the file answers the request: nothing pending, the first stays.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_DEFINE",
                vec!["bits64_t".into(), "char *".into()],
                vec![("requires", list(&["ac_cv_sizeof_char_p==8"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["bits64_t".into(), "double".into()],
                vec![("requires", list(&["!ac_cv_sizeof_char_p==8"]))],
            )
            .into(),
        ];
        let mut decided = Decisions::from_text("DECISIONS = {\"define:bits64_t\": \"double\"}", "<decisions>").unwrap();
        merge_duplicate_defines(&mut target, Some(&mut decided)).unwrap();
        assert_eq!(
            calls(&target.checks).iter().map(|c| c.args.clone()).collect::<Vec<_>>(),
            vec![vec![AttrValue::from("bits64_t"), AttrValue::from("char *")]]
        );
        assert!(decided.pending.is_empty());
        assert_eq!(decided.used, IndexSet::from(["define:bits64_t".to_string()]));
    }

    #[test]
    fn test_explicit_define_of_a_probes_own_define_is_dropped() {
        // BASH_CHECK_LIB_SOCKET: the library check defines HAVE_LIBSOCKET itself, so the script's
        // `AC_DEFINE(HAVE_LIBSOCKET)` under the probe's success would be a second producer.
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_CHECK_LIB",
                vec!["socket".into(), "getpeername".into()],
                vec![("requires", list(&["!ac_cv_func_getpeername"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_LIBSOCKET".into()],
                vec![("requires", list(&["ac_cv_lib_socket_getpeername"]))],
            )
            .into(),
            call("checks.AC_DEFINE", vec!["HAVE_SOCKETS".into(), 1.into()], vec![]).into(),
        ];
        let notes = merge_duplicate_defines(&mut target, None).unwrap();
        let checks = calls(&target.checks);
        assert_eq!(
            first_args(&checks),
            vec![
                ("checks.AC_CHECK_LIB".to_string(), "socket".into()),
                ("checks.AC_DEFINE".to_string(), "HAVE_SOCKETS".into()),
            ]
        );
        let note = "configure.ac: AC_DEFINE(HAVE_LIBSOCKET) left out: AC_CHECK_LIB:socket defines it when it succeeds \
                    (configure defines it once either way; the rules take one producer per define)";
        assert_eq!(notes, vec![note]);
    }

    #[test]
    fn test_explicit_define_saying_more_than_the_probe_stays() {
        // An unconditional define, or one with another value, is not the probe's statement again:
        // both stay (the rules report the second producer, which needs a decision).
        let mut target = Target::new("autoconf");
        target.checks = vec![
            call(
                "checks.AC_CHECK_LIB",
                vec!["socket".into(), "getpeername".into()],
                vec![],
            )
            .into(),
            call("checks.AC_DEFINE", vec!["HAVE_LIBSOCKET".into()], vec![]).into(),
            call(
                "checks.AC_CHECK_LIB",
                vec!["nsl".into(), "gethostbyname".into()],
                vec![],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_LIBNSL".into(), 2.into()],
                vec![("requires", list(&["ac_cv_lib_nsl_gethostbyname"]))],
            )
            .into(),
        ];
        let notes = merge_duplicate_defines(&mut target, None).unwrap();
        assert_eq!(
            calls(&target.checks)
                .iter()
                .map(|c| c.args[0].clone())
                .collect::<Vec<_>>(),
            vec![
                AttrValue::from("socket"),
                "HAVE_LIBSOCKET".into(),
                "nsl".into(),
                "HAVE_LIBNSL".into()
            ]
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn test_identical_defines_in_a_select_arm_merge() {
        // BIND's HAVE_SIGWAIT inside `case $host`: from libc where sigwait is a function, else
        // from the library that has it.  `AC_DEFINE(HAVE_SIGWAIT)` is `AC_DEFINE(HAVE_SIGWAIT, 1)`.
        let mut main = Target::new("autoconf");
        main.arm("@platforms//os:linux", None).extend([
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_SIGWAIT".into()],
                vec![("requires", list(&["ac_cv_func_sigwait"]))],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_SIGWAIT".into(), AttrValue::Int(1)],
                vec![("requires", list(&["ac_cv_lib_c_sigwait"]))],
            )
            .into(),
        ]);
        let notes = merge_duplicate_defines(&mut main, None).unwrap();
        let arm = calls(main.arm_lists()[0]);
        assert_eq!(arm.len(), 1);
        assert_eq!(
            arm[0].kwargs["requires"],
            list(&["(ac_cv_func_sigwait) || (ac_cv_lib_c_sigwait)"])
        );
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn test_list_entry_dropped_for_a_conditional_define_widens_it() {
        // BASH_FUNC_LSTAT: `AC_CHECK_FUNCS([lstat])` plus `AC_DEFINE(HAVE_LSTAT)` on the fallback
        // path alone.  The list entry goes (one producer), and the define now holds where lstat
        // exists as well as where the fallback link test did.
        let mut main = Target::new("autoconf");
        main.checks = vec![
            plural("macros.AC_CHECK_FUNCS", &["dup2", "lstat"], vec![], &[]).into(),
            call(
                "checks.AC_DEFINE",
                vec!["HAVE_LSTAT".into()],
                vec![("requires", list(&["!ac_cv_func_lstat", "bash_cv_func_lstat"]))],
            )
            .into(),
        ];
        drop_duplicate_defines(&mut main, &mut [], None, &[], None).unwrap();
        let checks = calls(&main.checks);
        assert_eq!(
            first_args(&checks),
            vec![
                ("macros.AC_CHECK_FUNCS".to_string(), list(&["dup2"])),
                ("checks.AC_CHECK_FUNC".to_string(), "lstat".into()),
                ("checks.AC_DEFINE".to_string(), "HAVE_LSTAT".into()),
            ]
        );
        assert_eq!(
            checks[2].kwargs["requires"],
            list(&["(!ac_cv_func_lstat && bash_cv_func_lstat) || (ac_cv_func_lstat)"])
        );
    }

    #[test]
    fn test_list_entry_dropped_under_a_condition_carries_it_to_the_cache_check() {
        // `AC_CHECK_FUNCS([lstat])` under an `if`: the define-less check that keeps its cache
        // variable runs under the same condition, as the list did.
        let mut main = Target::new("autoconf");
        main.checks = vec![
            plural(
                "macros.AC_CHECK_FUNCS",
                &["lstat"],
                vec![("requires", list(&["ac_cv_header_sys_stat_h"]))],
                &[],
            )
            .into(),
            call("checks.AC_DEFINE", vec!["HAVE_LSTAT".into()], vec![]).into(),
        ];
        drop_duplicate_defines(&mut main, &mut [], None, &[], None).unwrap();
        let checks = calls(&main.checks);
        assert_eq!(
            first_args(&checks),
            vec![
                ("checks.AC_CHECK_FUNC".to_string(), "lstat".into()),
                ("checks.AC_DEFINE".to_string(), "HAVE_LSTAT".into()),
            ]
        );
        assert_eq!(
            checks[0].kwargs,
            IndexMap::from([("requires".to_string(), list(&["ac_cv_header_sys_stat_h"]))])
        );
        assert!(!checks[1].kwargs.contains_key("requires")); // unconditional already: nothing to widen
    }

    // The registry libraries configure links by hand (tests/libraries_test.py).

    #[test]
    fn test_configure_links_registry_library() {
        // `LIBS="-lgmp $LIBS"` in configure's own shell: the module is recorded, and the checks
        // that need the library move to a target of their own with it as cc_deps; the main target
        // stays toolchain-only and depends on that target.
        let mut state = <ProjectState as Default>::default();
        let sources: IndexMap<String, String> = IndexMap::from([
            (
                "configure.ac".to_string(),
                "dnl -lfoo in a comment is not a link\nLIBS=\"-lgmp $LIBS\"\n".to_string(),
            ),
            ("acinclude.m4".to_string(), "#include <zlib.h>\n".to_string()),
            ("gnulib-comp.m4".to_string(), "LIBS=\"-lpng $LIBS\"".to_string()),
        ]);
        let selected: IndexSet<String> = IndexSet::from(["configure.ac".to_string(), "acinclude.m4".to_string()]);
        let notes =
            registry_libraries_in_configure(&sources, &selected, &mut state, &mut Decisions::default(), ".").unwrap();
        assert_eq!(
            state.configure_libs,
            IndexMap::from([
                ("gmp".to_string(), "@gmp//:gmp".to_string()),
                ("z".to_string(), "@zlib//:z".to_string())
            ])
        );
        assert_eq!(
            state.external_modules.keys().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from(["gmp".to_string(), "zlib".to_string()])
        );
        assert_eq!(notes.len(), 2);
        let mut segment = Target::new("autoconf_1");
        segment.checks = vec![
            call("checks.AC_CHECK_HEADER", vec!["gmp.h".into()], vec![]).into(),
            call("checks.AC_CHECK_FUNC", vec!["strdup".into()], vec![]).into(),
        ];
        let mut main = Target::new("autoconf");
        main.checks = vec![
            call("checks.AC_CHECK_LIB", vec!["gmp".into(), "__gmpz_init".into()], vec![]).into(),
            call("checks.AC_SEARCH_LIBS", vec!["inflate".into(), list(&["z"])], vec![]).into(),
            call(
                "checks.AC_TRY_LINK",
                vec![],
                vec![
                    ("name", "my_cv_z".into()),
                    ("code", "#include <zlib.h>\nint main(void) { return 0; }".into()),
                ],
            )
            .into(),
            call(
                "checks.AC_DEFINE",
                vec!["USE_GMP".into(), 1.into()],
                vec![("requires", list(&["ac_cv_lib_gmp___gmpz_init"]))],
            )
            .into(),
        ];
        main.deps = vec![Dep::new("//autoconf/macros/AC_PROG_CC"), Dep::new(":autoconf_1")];
        let mut notes: Vec<String> = Vec::new();
        let mut segments = vec![segment];
        let targets = library_check_targets(&mut main, &mut segments, &mut state, &mut notes);
        let segment = &segments[0];
        assert_eq!(
            targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["autoconf_gmp", "autoconf_gmp_2", "autoconf_z"]
        );
        assert_eq!(
            calls(&targets[0].checks)
                .iter()
                .map(|c| c.args[0].clone())
                .collect::<Vec<_>>(),
            vec![AttrValue::from("gmp.h")]
        );
        assert_eq!(
            calls(&targets[1].checks)
                .iter()
                .map(|c| c.args[0].clone())
                .collect::<Vec<_>>(),
            vec![AttrValue::from("gmp")]
        );
        assert_eq!(
            calls(&targets[2].checks)
                .iter()
                .map(|c| c.fn_name.as_str())
                .collect::<Vec<_>>(),
            vec!["checks.AC_SEARCH_LIBS", "checks.AC_TRY_LINK"]
        );
        assert_eq!(
            targets[0].attrs,
            IndexMap::from([("cc_deps".to_string(), list(&["@gmp//:gmp"]))])
        );
        assert_eq!(labels(&targets[0].deps), vec!["//autoconf/macros/AC_PROG_CC"]);
        assert_eq!(
            labels(&targets[1].deps),
            vec!["//autoconf/macros/AC_PROG_CC", ":autoconf_1"]
        );
        assert!(!main.attrs.contains_key("cc_deps"));
        assert_eq!(
            calls(&segment.checks)
                .iter()
                .map(|c| c.args[0].clone())
                .collect::<Vec<_>>(),
            vec![AttrValue::from("strdup")]
        );
        assert_eq!(
            calls(&main.checks)
                .iter()
                .map(|c| c.args[0].clone())
                .collect::<Vec<_>>(),
            vec![AttrValue::from("USE_GMP")]
        );
        assert_eq!(
            labels(&main.deps),
            vec![
                "//autoconf/macros/AC_PROG_CC",
                ":autoconf_1",
                ":autoconf_gmp",
                ":autoconf_gmp_2",
                ":autoconf_z",
            ]
        );
        assert_eq!(labels(&segment.deps), vec![":autoconf_gmp"]); // its own checks may require them
        assert!(notes.iter().any(|n| n.contains("autoconf_gmp")));
        assert!(state.library_arms.is_empty()); // probed outside every select(): every target's
    }

    #[test]
    fn test_library_probed_only_under_an_option() {
        // gawk's `-lmpfr -lgmp`: the one probe that links them (a program including mpfr.h and
        // gmp.h) sits in the `:mpfr_enabled` arm.  Both libraries become the library target's
        // cc_deps, and `library_arms` records the arm, so what links them depends on them there
        // only.  A library a check also probes unconditionally, or one probed under a platform arm,
        // stays every target's.
        let mut state = ProjectState {
            configure_libs: IndexMap::from([
                ("gmp".to_string(), "@gmp//:gmp".to_string()),
                ("mpfr".to_string(), "@mpfr//:mpfr".to_string()),
                ("z".to_string(), "@zlib//:z".to_string()),
                ("bz2".to_string(), "@bzip2//:bz2".to_string()),
            ]),
            ..Default::default()
        };
        let mut main = Target::new("autoconf");
        main.checks = vec![call("checks.AC_CHECK_HEADER", vec!["zlib.h".into()], vec![]).into()];
        main.deps = vec![Dep::new("//autoconf/macros/AC_PROG_CC")];
        main.arm(":mpfr_enabled", Some("mpfr")).push(
            call(
                "checks.AC_TRY_LINK",
                vec![],
                vec![
                    ("name", "_found_mpfr".into()),
                    (
                        "code",
                        "#include <mpfr.h>\n#include <gmp.h>\nint main(void) { return 0; }".into(),
                    ),
                ],
            )
            .into(),
        );
        main.arm("//conditions:default", Some("mpfr"));
        main.arm(":zlib_enabled", Some("zlib"))
            .push(call("checks.AC_CHECK_LIB", vec!["z".into(), "inflate".into()], vec![]).into());
        main.arm("//conditions:default", Some("zlib"));
        main.arm("@platforms//os:linux", None).push(
            call(
                "checks.AC_CHECK_LIB",
                vec!["bz2".into(), "BZ2_bzCompress".into()],
                vec![],
            )
            .into(),
        );
        let mut notes: Vec<String> = Vec::new();
        let targets = library_check_targets(&mut main, &mut [], &mut state, &mut notes);
        assert_eq!(
            targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["autoconf_bz2", "autoconf_gmp", "autoconf_z"]
        );
        assert_eq!(
            calls(&targets[1].selects["mpfr"][":mpfr_enabled"])
                .iter()
                .map(|c| c.kwargs.get("name").cloned())
                .collect::<Vec<_>>(),
            vec![Some(AttrValue::from("_found_mpfr"))]
        );
        assert_eq!(
            state.library_arms,
            IndexMap::from([
                ("@gmp//:gmp".to_string(), ":mpfr_enabled".to_string()),
                ("@mpfr//:mpfr".to_string(), ":mpfr_enabled".to_string()),
            ])
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("-lmpfr: probed only under the :mpfr_enabled arm")),
            "{notes:?}"
        );
        // mpfr.h names mpfr too; both are cc_deps in the arm only, so the option off drops the modules.
        assert_eq!(
            as_raw(&targets[1].attrs["cc_deps"]).text,
            concat!(
                "select({\n        \":mpfr_enabled\": [\n            \"@gmp//:gmp\",\n            \"@mpfr//:mpfr\",\n        ],\n",
                "        \"//conditions:default\": [],\n    })"
            )
        );
        assert_eq!(
            targets[0].attrs,
            IndexMap::from([("cc_deps".to_string(), list(&["@bzip2//:bz2"]))])
        );
        assert_eq!(
            targets[2].attrs,
            IndexMap::from([("cc_deps".to_string(), list(&["@zlib//:z"]))])
        );
    }

    #[test]
    fn test_library_checks_requiring_an_option_take_its_variable_along() {
        // BIND: `AC_CHECK_FUNCS(EVP_sha256 ...)` runs while `-lcrypto` is in LIBS, under a test of
        // `--with-openssl` that `requires` spells over the option's variable.  The variable is set
        // in the body's select(): it moves to the library target with the checks, and the
        // library stays the option's (the shell links it unless the option is `no`).
        let flag = crate::translate::FlagInfo {
            macro_: "AC_ARG_WITH".to_string(),
            option: "openssl".to_string(),
            help: String::new(),
            default: false,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        };
        let mut state = ProjectState {
            configure_libs: IndexMap::from([("crypto".to_string(), "@openssl//:crypto".to_string())]),
            library_symbols: IndexMap::from([("crypto".to_string(), IndexSet::from(["EVP_sha256".to_string()]))]),
            flags: IndexMap::from([("openssl".to_string(), flag)]),
            library_assignments: IndexMap::from([(
                "@openssl//:crypto".to_string(),
                vec![Cond::FlagValue {
                    name: "openssl".to_string(),
                    value: "yes".to_string(),
                }],
            )]),
            ..Default::default()
        };
        let mut main = Target::new("autoconf");
        main.checks = vec![
            plural(
                "macros.AC_CHECK_FUNCS",
                &["EVP_sha256"],
                vec![("requires", list(&["rccac_option_openssl==yes"]))],
                &[],
            )
            .into(),
            call("checks.AC_CHECK_FUNC", vec!["strlcpy".into()], vec![]).into(),
        ];
        main.arm(":openssl_enabled", Some("openssl")).push(
            call(
                "checks.M4_VARIABLE",
                vec!["rccac_option_openssl".into(), "yes".into()],
                vec![],
            )
            .into(),
        );
        main.arm("//conditions:default", Some("openssl")).push(
            call(
                "checks.M4_VARIABLE",
                vec!["rccac_option_openssl".into(), "no".into()],
                vec![],
            )
            .into(),
        );
        let mut notes: Vec<String> = Vec::new();
        let targets = library_check_targets(&mut main, &mut [], &mut state, &mut notes);
        assert_eq!(
            targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["autoconf_crypto"]
        );
        assert_eq!(
            first_args(&calls(&targets[0].checks)),
            vec![("macros.AC_CHECK_FUNCS".to_string(), list(&["EVP_sha256"]))]
        );
        assert_eq!(
            first_args(&calls(&targets[0].selects["openssl"][":openssl_enabled"])),
            vec![("checks.M4_VARIABLE".to_string(), "rccac_option_openssl".into())]
        );
        assert!(
            main.selects["openssl"].values().all(Vec::is_empty),
            "{:?}",
            main.selects
        );
        assert_eq!(
            first_args(&calls(&main.checks)),
            vec![("checks.AC_CHECK_FUNC".to_string(), "strlcpy".into())]
        );
        // Not every target's: the option's arm only, the library target's cc_deps included.
        assert_eq!(
            state.library_arms,
            IndexMap::from([("@openssl//:crypto".to_string(), ":openssl_enabled".to_string())])
        );
        assert!(
            as_raw(&targets[0].attrs["cc_deps"])
                .text
                .contains("\":openssl_enabled\": [\"@openssl//:crypto\"]")
        );
    }

    #[test]
    fn test_linked_while_follows_the_libs_the_script_borrows() {
        let text = "\
__RCCAC_NODE_1__
saved_libs=\"$LIBS\"
LIBS=\"$DST_OPENSSL_LIBS $LIBS\"
__RCCAC_NODE_2__
if test yes = \"$x\"; then __RCCAC_NODE_3__; fi
LIBS=\"$saved_libs\"
__RCCAC_NODE_4__
";
        assert_eq!(
            linked_while(text),
            IndexMap::from([
                (2, vec!["\"$DST_OPENSSL_LIBS $LIBS\"".to_string()]),
                (3, vec!["\"$DST_OPENSSL_LIBS $LIBS\"".to_string()]),
            ])
        );
        assert_eq!(
            variable_reads("\"$DST_OPENSSL_LIBS ${LIBS}\""),
            ["DST_OPENSSL_LIBS", "LIBS"]
        );
        assert_eq!(
            included_headers("#include <openssl/evp.h>\n# include \"own.h\"\nint x;"),
            ["openssl/evp.h", "own.h"]
        );
    }

    #[test]
    fn test_library_checks_under_select_arms() {
        // libssh2's openssl probe sits in the `:crypto_openssl` arm (a `guard:` decision put it
        // there): it moves to the same arm of the library target, with both libraries it links as
        // cc_deps; the body's arm keeps what reads its result.
        let mut state = ProjectState {
            configure_libs: IndexMap::from([
                ("ssl".to_string(), "@openssl//:ssl".to_string()),
                ("crypto".to_string(), "@openssl//:crypto".to_string()),
            ]),
            ..Default::default()
        };
        let mut main = Target::new("autoconf");
        main.checks = vec![call("checks.AC_CHECK_FUNC", vec!["strdup".into()], vec![]).into()];
        main.deps = vec![Dep::new("//autoconf/macros/AC_PROG_CC")];
        let probe = call(
            "checks.AC_TRY_LINK",
            vec![],
            vec![
                ("name", "ac_cv_libssl".into()),
                ("code", "#include <openssl/ssl.h>\nint main(void) { return 0; }".into()),
                ("define", "HAVE_LIBSSL".into()),
                ("linkopts", list(&["-lssl", "-lcrypto"])),
            ],
        );
        let subst = call(
            "checks.AC_SUBST",
            vec!["HAVE_LIBSSL".into()],
            vec![
                ("condition", "ac_cv_libssl".into()),
                ("if_true", "yes".into()),
                ("if_false", "no".into()),
            ],
        );
        main.arm(":crypto_openssl", Some("crypto"))
            .extend([probe.into(), subst.into()]);
        main.arm("//conditions:default", Some("crypto"));
        let mut notes: Vec<String> = Vec::new();
        let targets = library_check_targets(&mut main, &mut [], &mut state, &mut notes);
        assert_eq!(
            targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["autoconf_crypto"]
        );
        let target = &targets[0];
        assert!(target.checks.is_empty());
        let arms: IndexMap<String, Vec<Option<AttrValue>>> = target.selects["crypto"]
            .iter()
            .map(|(label, items)| {
                (
                    label.clone(),
                    calls(items).iter().map(|c| c.kwargs.get("name").cloned()).collect(),
                )
            })
            .collect();
        assert_eq!(
            arms,
            IndexMap::from([
                (
                    ":crypto_openssl".to_string(),
                    vec![Some(AttrValue::from("ac_cv_libssl"))]
                ),
                ("//conditions:default".to_string(), vec![]),
            ])
        );
        // Both libraries as cc_deps, in the arm the probe runs in.
        let cc_deps = &as_raw(&target.attrs["cc_deps"]).text;
        assert!(cc_deps.starts_with("select({\n        \":crypto_openssl\": [\n            \"@openssl//:crypto\",\n"));
        assert!(cc_deps.contains("\"@openssl//:ssl\",") && cc_deps.contains("\"//conditions:default\": [],"));
        assert_eq!(
            calls(&main.selects["crypto"][":crypto_openssl"])
                .iter()
                .map(|c| c.fn_name.as_str())
                .collect::<Vec<_>>(),
            vec!["checks.AC_SUBST"]
        );
        assert_eq!(
            labels(&main.deps),
            vec!["//autoconf/macros/AC_PROG_CC", ":autoconf_crypto"]
        );
        assert!(notes.iter().any(|n| n.contains(":crypto_openssl arm")), "{notes:?}");
        // Probed under that one option only: linked in its arm.
        assert_eq!(
            state.library_arms,
            IndexMap::from([
                ("@openssl//:crypto".to_string(), ":crypto_openssl".to_string()),
                ("@openssl//:ssl".to_string(), ":crypto_openssl".to_string()),
            ])
        );
    }

    #[test]
    fn test_library_decision_ignore() {
        // `library:<package>:<name>` IGNORE leaves the registry library out of that package.
        let mut state = <ProjectState as Default>::default();
        let mut decisions = Decisions::new(IndexMap::from([(
            "library:extension:gmp".to_string(),
            DecisionValue::Word(Word::new("IGNORE")),
        )]));
        let sources: IndexMap<String, String> =
            IndexMap::from([("configure.ac".to_string(), "LIBS=\"-lgmp $LIBS\"\n".to_string())]);
        let selected: IndexSet<String> = IndexSet::from(["configure.ac".to_string()]);
        let notes =
            registry_libraries_in_configure(&sources, &selected, &mut state, &mut decisions, "extension").unwrap();
        assert!(state.configure_libs.is_empty());
        assert!(state.external_modules.is_empty());
        assert!(notes[0].contains("library:extension:gmp"));
        assert!(decisions.unused().is_empty());
    }

    #[test]
    fn test_appended_defines_are_the_literal_ones_kept() {
        let text = "\
CPPFLAGS=\"$CPPFLAGS -D_XPG4_2 -D__EXTENSIONS__\"
CPPFLAGS=\"$CPPFLAGS -I$use_geoip/include -DGEOIP=$geoip\"
saved_cppflags=\"$CPPFLAGS\"
CPPFLAGS=\"-DBORROWED $CPPFLAGS\"
__RCCAC_NODE_1__
CPPFLAGS=\"$saved_cppflags\"
CPPFLAGS=\"-DREPLACED\"
";
        // Not the probe's borrowed define, a computed word, or a plain assignment.
        assert_eq!(
            appended_defines(text).into_iter().collect::<Vec<_>>(),
            vec!["-D_XPG4_2".to_string(), "-D__EXTENSIONS__".to_string()]
        );
        assert_eq!(
            define_words("\"$CPPFLAGS -DA=1 -UB -Iinclude\";"),
            vec!["-DA=1".to_string(), "-UB".to_string()]
        );
    }

    #[test]
    fn test_appended_to_libs_skips_borrowed_flags() {
        let text = "\
SAVED_LIBS=\"$LIBS\"
LIBS=\"$LIBS $FREETYPE_LIBS\"
__RCCAC_NODE_1__
LIBS=\"$SAVED_LIBS\"
if test -n \"$XML_LIBS\"; then
  LIBS=\"$LIBS $XML_LIBS\"
fi
SAVED_LIBS=$LIBS
LIBS=\"$GSS_LIBS $LIBS\"
LIBS=$SAVED_LIBS
";
        // The second save holds the XML flags: restoring it keeps them.
        assert_eq!(
            appended_to_libs(text).into_iter().collect::<Vec<_>>(),
            vec!["XML_LIBS".to_string()]
        );
        assert!(reads_variable("$LIBS ${XML_LIBS}", "XML_LIBS"));
        assert!(!reads_variable("$LIBS $LIBXML_LIBS $XML_LIBS_STATIC", "XML_LIBS"));
        assert_eq!(label_library("@libxml2//:xml2"), "xml2");
        assert_eq!(label_library("@readline"), "readline");
    }
}
