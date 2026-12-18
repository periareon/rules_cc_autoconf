//! The module-level helpers of the translator: the text and tree readers the `Translator`
//! leans on while turning expanded DEFUN bodies into `autoconf` targets.
//!
//! Names of checks and cache variables (`check_key`, `cache_var`, `define_of`), the shapes
//! an action argument may take (`action_define`, `action_subst`, `list_append_words`,
//! `fatal_only`), the probes whose actions the dataflow sees through (`sees_through`,
//! `action_shell`), program text as the decisions show it (`block_lines`, `program`), and the
//! translations of autoconf builtins without a port (`BUILTIN_CHECKS`).  Everything here is
//! stateless; the `Translator` itself is ported beside this module.

use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::dataflow::{self as df, Cond, Value};
use crate::decisions::Scalar;
use crate::ir::{AttrValue, Call, CheckItem, strings};
use crate::lower;
use crate::m4args;
use crate::makefiles::option_switch;
use crate::markers::{Item, Kind, NodeRef, Text, Tree, normalize_path};
use crate::shparse as sh;
use crate::translate::ProjectState;

/// Calls whose expansion we look *through*: their children are the body's statements (the
/// probe inside AC_CACHE_CHECK), their own text is boilerplate.
pub const TRANSPARENT: [&str; 2] = ["AC_CACHE_CHECK", "AC_CACHE_VAL"];

/// An integer literal as m4 spells it (`literal`).
pub static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+$").expect("a valid pattern"));

/// A character that is not part of a shell identifier.
static NON_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_]").expect("a valid pattern"));
/// A character that is neither a letter nor a digit.
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").expect("a valid pattern"));
/// A character of a package name that is not part of a tarname.
static NON_TARNAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^_a-z0-9]").expect("a valid pattern"));
/// A run of characters a slug replaces by one underscore.
static SLUG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_]+").expect("a valid pattern"));
/// A run of whitespace.
static WHITESPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("a valid pattern"));

/// A condition the rules can read, or why it cannot be expressed (`always` for TRUE, `?` for
/// a reason the lowering left blank).
pub fn describe(cond: &Cond) -> String {
    lower::prose(cond, &|name| format!("--enable-{name}"))
}

/// `describe` with each option under the switch the project declares it with (`--with-openssl`
/// for an `AC_ARG_WITH`).
pub fn describe_in(state: &ProjectState, cond: &Cond) -> String {
    lower::prose(cond, &|name| option_switch(state, name))
}

/// The option a variable's assignments take their value from, and the assignments of the
/// option-not-given invocation (the default), when the assignments have that shape: every one
/// that runs with the option given assigns the option's own value, the rest run without it and
/// assign a literal, and no other condition is mixed in.  None otherwise.
pub fn value_option_parts(decisions: &[df::Assignment]) -> Option<(String, Vec<df::Assignment>)> {
    let conds: Vec<Cond> = decisions.iter().map(|d| d.cond.clone()).collect();
    let whole = if conds.len() > 1 {
        Cond::Or { conds }
    } else {
        conds.into_iter().next().unwrap_or(Cond::FALSE)
    };
    let names = df::option_names(&whole);
    if names.len() != 1 {
        return None;
    }
    let flag = &names[0];
    let given: Vec<&df::Assignment> = decisions
        .iter()
        .filter(|d| df::substitute_option(&d.cond, flag, Some("VALUE")) == Cond::TRUE)
        .collect();
    let absent: Vec<&df::Assignment> = decisions
        .iter()
        .filter(|d| df::substitute_option(&d.cond, flag, None) == Cond::TRUE)
        .collect();
    if given.is_empty() || given.len() + absent.len() != decisions.len() {
        return None;
    }
    if !given.iter().all(|d| is_option_value_text(&d.value, flag)) {
        return None;
    }
    if !absent.iter().all(|d| {
        matches!(
            d.value,
            Value::Lit { .. } | Value::UnknownValue { .. } | Value::HostDir { .. }
        )
    }) {
        return None;
    }
    Some((flag.clone(), absent.into_iter().cloned().collect()))
}

/// Whether an assigned value is the option's own: the evaluator's option-value reference, or
/// the shell spelling the body uses (`"$with_runtime_dir"`, `${enable_x}`, `$withval`), opaque
/// to the evaluator because the option variable is set on one path and emptied on the other.
pub fn is_option_value_text(value: &Value, flag: &str) -> bool {
    let text = match value {
        Value::Ref { name } => return *name == format!("{}{flag}", df::OPTVAL_PREFIX),
        Value::Lit { text } | Value::UnknownValue { text } | Value::HostDir { text } => text,
        Value::Probe { .. } => return false,
    };
    let text = sh::unquote_word(text).trim().to_string();
    let names = [
        format!("with_{flag}"),
        format!("enable_{flag}"),
        "withval".to_string(),
        "enableval".to_string(),
        format!("{}{flag}", df::OPTVAL_PREFIX),
    ];
    names
        .iter()
        .any(|n| text == format!("${n}") || text == format!("${{{n}}}"))
}

/// A stable name for a check: the macro and its subject.
pub fn check_key(call: &Call) -> String {
    let short = call.fn_name.rsplit('.').next().unwrap_or(&call.fn_name);
    let subject = match call.args.first() {
        Some(first @ AttrValue::List(_)) => strings(Some(first)).expect("a list").join(" "),
        Some(first) => py_str(first),
        None => call.kwargs.get("name").map(py_str).unwrap_or_default(),
    };
    if subject.is_empty() {
        short.to_string()
    } else {
        format!("{short}:{}", slug(&subject))
    }
}

/// Python's `str()` of an attribute value: a string as it is, the rest as its `repr`.
fn py_str(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr()` of an attribute value (the dataclass spelling for calls and raw text).
fn py_repr(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => df::python_repr(text),
        AttrValue::Int(n) => n.to_string(),
        AttrValue::Bool(true) => "True".to_string(),
        AttrValue::Bool(false) => "False".to_string(),
        AttrValue::None => "None".to_string(),
        AttrValue::Raw(raw) => format!("Raw(text={})", df::python_repr(&raw.text)),
        AttrValue::List(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        AttrValue::Dict(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| format!("{}: {}", df::python_repr(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::Call(call) => format!(
            "Call(fn={}, args={}, kwargs={}, comments=[{}], returns_list={}, from_decision={})",
            df::python_repr(&call.fn_name),
            py_repr(&AttrValue::List(call.args.clone())),
            py_repr(&AttrValue::Dict(call.kwargs.clone())),
            call.comments
                .iter()
                .map(|c| df::python_repr(c))
                .collect::<Vec<_>>()
                .join(", "),
            if call.returns_list { "True" } else { "False" },
            if call.from_decision { "True" } else { "False" },
        ),
    }
}

/// `${name+y}`: the cache-hit test of an AC_CACHE_VAL expansion.
static CACHE_HIT_TEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\+y\}").expect("a valid pattern"));

/// The cache variable of an AC_CACHE_CHECK / AC_CACHE_VAL node.  The markers keep the argument as
/// written; an AS_VAR_PUSHDEF alias (nasm's `AC_CACHE_VAL([cache], ...)` after `AS_VAR_PUSHDEF([cache],
/// [pa_cv_$1_$2])`) is spelled out by the expansion's cache-hit test, `if test ${pa_cv_CFLAGS__Wall+y}`.
pub fn cache_node_var(tree: &Tree, node: NodeRef, language: &str) -> String {
    let data = &tree[node];
    let arg = if data.name == "AC_CACHE_CHECK" {
        data.args.get(1)
    } else {
        data.args.first()
    };
    let var = m4_cache_name(arg.map(String::as_str).unwrap_or("").trim(), language);
    if var.contains('$') {
        return var;
    }
    let hits: Vec<String> = data
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Text(text) => Some(text),
            Item::Node(_) => None,
        })
        .flat_map(|text| {
            CACHE_HIT_TEXT_RE
                .captures_iter(&text.text)
                .map(|captures| captures[1].to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    if hits.contains(&var) || hits.is_empty() {
        return var;
    }
    hits[0].clone()
}

/// A cache variable named with m4 in it: `bison_cv_[]_AC_LANG_ABBREV[]_supports_posixly_correct`
/// is `bison_cv_c_...` in the C part and `bison_cv_cxx_...` in the C++ part (the expansion
/// keeps the call's arguments unexpanded).
pub fn m4_cache_name(text: &str, language: &str) -> String {
    let text = text.replace("[]", "");
    let abbrev = match language {
        "c" => "c",
        "cpp" => "cxx",
        other => other,
    };
    let prefix = match language {
        "c" => "C".to_string(),
        "cpp" => "CXX".to_string(),
        other => other.to_uppercase(),
    };
    text.replace("_AC_LANG_ABBREV", abbrev)
        .replace("_AC_LANG_PREFIX", &prefix)
}

/// The cache variable autoconf's singular check macros set.
pub fn cache_var(macro_name: &str, subject: &str) -> String {
    let normalized = NON_IDENT_RE
        .replace_all(&subject.trim().replace('*', "p"), "_")
        .to_lowercase();
    let base = macro_name.replace("_ONCE", "");
    let prefix = match base.as_str() {
        "AC_CHECK_HEADER" | "AC_CHECK_HEADERS" => "ac_cv_header_",
        "AC_CHECK_FUNC" | "AC_CHECK_FUNCS" => "ac_cv_func_",
        "AC_CHECK_DECL" | "AC_CHECK_DECLS" => "ac_cv_have_decl_",
        "AC_CHECK_TYPE" | "AC_CHECK_TYPES" => "ac_cv_type_",
        "AC_CHECK_MEMBER" | "AC_CHECK_MEMBERS" => "ac_cv_member_",
        _ => "ac_cv_",
    };
    format!("{prefix}{normalized}")
}

/// The bool_flag name of a configure option (`gcc-warnings` -> `gcc_warnings`).
pub fn flag_bool_name(option: &str) -> String {
    NON_IDENT_RE.replace_all(option.trim(), "_").into_owned()
}

/// AC_INIT's default PACKAGE_TARNAME for a package name.
pub fn default_tarname(name: &str) -> String {
    let stripped = name.strip_prefix("GNU ").unwrap_or(name);
    NON_TARNAME_RE.replace_all(&stripped.to_lowercase(), "-").into_owned()
}

/// The option's default as its help string spells it: `--disable-x` and
/// `--without-x` document a feature that is on unless turned off.
pub fn default_from_help(arg: &str) -> bool {
    let call = m4args::parse_call(arg);
    let option = match &call {
        Some(call) if (call.name == "AS_HELP_STRING" || call.name == "AC_HELP_STRING") && !call.args.is_empty() => {
            call.args[0].as_str()
        }
        _ => arg,
    };
    let option = option.trim();
    option.starts_with("--disable-") || option.starts_with("--without-")
}

/// The description of an AS_HELP_STRING argument.
pub fn help_text(arg: &str) -> String {
    let call = m4args::parse_call(arg);
    let text = match &call {
        Some(call) if (call.name == "AS_HELP_STRING" || call.name == "AC_HELP_STRING") && call.args.len() > 1 => {
            call.args[1].as_str()
        }
        _ => arg,
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// An AC_MSG_RESULT / AC_MSG_CHECKING / AC_MSG_NOTICE / AC_MSG_WARN call: what configure prints
/// and goes on from.
static MESSAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AC_MSG_(?:RESULT|CHECKING|NOTICE|WARN)\(\[?[^()\]]*\]?\)").expect("a valid pattern"));
/// A `dnl` comment and the rest of its line.
static DNL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bdnl\b[^\n]*").expect("a valid pattern"));
/// An AC_MSG_ERROR / AC_MSG_FAILURE call, the whitespace after it included.
pub static FATAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)AC_MSG_(?:ERROR|FAILURE)\(.*?\)\s*").expect("a valid pattern"));

/// An automake program or library list variable (`bin_PROGRAMS`, `noinst_LTLIBRARIES`).
pub static TARGET_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][A-Za-z0-9_]*_(PROGRAMS|LIBRARIES|LTLIBRARIES)$").expect("a valid pattern"));
/// The shell of an expanded probe: the conftest heredoc or an `ac_fn_c_try_*` call.
pub static EXPANDED_PROBE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"cat confdefs\.h - <<_ACEOF|ac_fn_c_try_(?:compile|link|cpp|run)").expect("a valid pattern")
});
/// `int main (void) { return 0; }`, anchored at both ends (Python's `fullmatch`).
static EMPTY_MAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^int\s+main\s*\(\s*(?:void)?\s*\)\s*\{\s*return\s+0\s*;\s*\}$").expect("a valid pattern")
});
/// Any macro or function call.
static ANY_CALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z_][A-Za-z0-9_]*\(").expect("a valid pattern"));

/// Checks whose action arguments the dataflow sees as `if test "$cache" = yes; then ...; else ...; fi`
/// around the placeholder: macro -> index of its action-if-found argument (the cache variable's
/// spelling is `subject_cache`'s).
pub static ACTION_PROBES: LazyLock<IndexMap<&'static str, usize>> = LazyLock::new(|| {
    IndexMap::from([
        ("AC_CHECK_FUNC", 1),
        ("AC_CHECK_FUNCS", 1),
        ("AC_CHECK_HEADER", 1),
        ("AC_CHECK_HEADERS", 1),
        ("AC_CHECK_DECL", 1),
        ("AC_CHECK_DECLS", 1),
        ("AC_CHECK_TYPE", 1),
        ("AC_CHECK_TYPES", 1),
        ("AC_CHECK_MEMBER", 1),
        ("AC_CHECK_MEMBERS", 1),
        ("AC_CHECK_LIB", 2),
        ("AC_SEARCH_LIBS", 2),
    ])
});

/// The checks whose actions `sees_through` hands to the dataflow (see `_singular` and `_m_AC_SEARCH_LIBS`).
pub const SINGULAR_CHECKS: [&str; 6] = [
    "AC_CHECK_FUNC",
    "AC_CHECK_HEADER",
    "AC_CHECK_DECL",
    "AC_CHECK_TYPE",
    "AC_CHECK_MEMBER",
    "AC_SEARCH_LIBS",
];

/// The cache variable of a singular check, whatever its actions hold.
pub fn subject_cache(tree: &Tree, node: NodeRef) -> Option<String> {
    let data = &tree[node];
    if !ACTION_PROBES.contains_key(data.name.as_str()) || data.args.is_empty() {
        return None;
    }
    let subjects = m4args::words(&data.args[0]);
    if subjects.len() != 1 {
        return None;
    }
    if data.name == "AC_CHECK_LIB" {
        if data.args.len() < 2 {
            return None;
        }
        return Some(format!(
            "ac_cv_lib_{}_{}",
            NON_IDENT_RE.replace_all(&subjects[0], "_"),
            NON_IDENT_RE.replace_all(data.args[1].trim(), "_")
        ));
    }
    if data.name == "AC_SEARCH_LIBS" {
        return Some(format!("ac_cv_search_{}", NON_IDENT_RE.replace_all(&subjects[0], "_")));
    }
    Some(cache_var(&data.name, &subjects[0]))
}

/// The obsolete spellings a probe may have in the source (libpcap's aclocal.m4 uses AC_TRY_LINK).
pub static IFELSE_SPELLINGS: LazyLock<IndexMap<&'static str, Vec<&'static str>>> = LazyLock::new(|| {
    IndexMap::from([
        ("AC_LINK_IFELSE", vec!["AC_TRY_LINK", "AC_TRY_LINK_FUNC"]),
        ("AC_COMPILE_IFELSE", vec!["AC_TRY_COMPILE"]),
        ("AC_RUN_IFELSE", vec!["AC_TRY_RUN"]),
        ("AC_PREPROC_IFELSE", vec!["AC_TRY_CPP"]),
    ])
});

/// Text of a program argument that says nothing about which call it is: the `int main (void)
/// { ... return 0; }` of an AC_LANG_PROGRAM expansion, a closing parenthesis.
static PROGRAM_BOILERPLATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\)*|int|main\s*\((?:void)?\)\)*|\{|\}\)*|;|return\s+0\s*;\)*)$").expect("a valid pattern")
});
/// The opening of an AC_LANG_* wrapper call.
static LANG_WRAPPER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"AC_LANG_(?:PROGRAM|SOURCE|CALL|FUNC_LINK_TRY|BOOL_COMPILE_TRY)\s*\(").expect("a valid pattern")
});

/// An empty program as the source spells it: `AC_LANG_PROGRAM([[]], [[]])`, `AC_LANG_PROGRAM([], [])`,
/// `AC_TRY_LINK([], [], ...)`.
pub static EMPTY_PROGRAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:AC_LANG_(?:PROGRAM|SOURCE)\s*\(|AC_TRY_(?:LINK|COMPILE|RUN)\s*\()\s*\[*\s*\]*\s*,?\s*\[*\s*\]*\s*[),]",
    )
    .expect("a valid pattern")
});

/// A line of the program that the source spells the same way: the first distinctive text
/// once the `AC_LANG_PROGRAM([[`, the quotes and the argument commas are set aside
/// (`AC_LANG_PROGRAM([[#include <netdb.h>]], [[` -> `#include <netdb.h>`, the way the source's
/// `AC_TRY_LINK([#include <netdb.h>], [` carries it).
pub fn probe_needle(arg: &str) -> String {
    for line in arg.split('\n') {
        let mut text = line.to_string();
        if LANG_WRAPPER_RE.is_match(line) {
            // `AC_LANG_SOURCE([int main(){}])`: the wrapper's own parenthesis goes with it.
            let replaced = LANG_WRAPPER_RE.replace_all(line, "");
            let trimmed = replaced.trim_end();
            text = trimmed.strip_suffix(')').unwrap_or(trimmed).to_string();
        }
        let text = text.replace(['[', ']'], "");
        for segment in text.split(',') {
            let segment = segment.trim();
            if segment.chars().count() >= 3 && !PROGRAM_BOILERPLATE_RE.is_match(segment) {
                return segment.chars().take(40).collect();
            }
        }
    }
    String::new()
}

/// The decision key of a check's action arguments: `actions:AC_CHECK_FUNC:tgetent`.
pub fn actions_key(tree: &Tree, node: NodeRef) -> String {
    let data = &tree[node];
    let first = data
        .args
        .first()
        .and_then(|arg| arg.split('\n').next())
        .unwrap_or("")
        .trim();
    format!("actions:{}:{}", data.name, slug(first))
}

/// A singular check with actions: its expansion is body shell for the dataflow (the actions,
/// nested calls included, under `if test "x$cache" = xyes`), see `_placeholder_text`.
pub fn sees_through(tree: &Tree, node: NodeRef) -> bool {
    let data = &tree[node];
    let Some(&index) = ACTION_PROBES.get(data.name.as_str()) else {
        return false;
    };
    if !SINGULAR_CHECKS.contains(&data.name.as_str()) || data.args.len() <= index {
        return false;
    }
    let yes = data.args.get(index).map(String::as_str).unwrap_or("");
    let no = data.args.get(index + 1).map(String::as_str).unwrap_or("");
    if fold_define(yes).is_some() && no.trim().is_empty() {
        return false; // a plain AC_DEFINE on success folds into `define =`; nothing to see through
    }
    (!yes.trim().is_empty() || !no.trim().is_empty()) && subject_cache(tree, node).is_some()
}

/// The cache variable of a check whose actions are plain shell over one subject, or None.
pub fn action_probe_cache(tree: &Tree, node: NodeRef) -> Option<String> {
    let data = &tree[node];
    let &index = ACTION_PROBES.get(data.name.as_str())?;
    if data.args.len() <= index {
        return None;
    }
    let subjects = m4args::words(&data.args[0]);
    if subjects.len() != 1 {
        return None;
    }
    let actions: Vec<&String> = data.args[index..data.args.len().min(index + 2)]
        .iter()
        .filter(|a| !a.trim().is_empty())
        .collect();
    if actions.is_empty()
        || actions
            .iter()
            .any(|a| ANY_CALL_RE.is_match(&m4args::strip_m4(&strip_messages(a))))
    {
        return None;
    }
    subject_cache(tree, node)
}

/// The plural checks whose subjects are words, one cache variable each.
const WORD_LIST_CHECKS: [&str; 2] = ["AC_CHECK_HEADERS", "AC_CHECK_FUNCS"];

/// The cache variables, in order, of a plural check over several subjects whose actions only
/// assign literals (BIND's `AC_CHECK_HEADERS(sys/devpoll.h devpoll.h, X="#define X 1", X="#undef
/// X")`): the expansion loops over the subjects, and with nothing in an action naming the
/// subject the loop is the same shell once per subject, each under its own result.  Empty for
/// any other check.
pub fn plural_assignment_caches(tree: &Tree, node: NodeRef) -> Vec<String> {
    let data = &tree[node];
    if data.kind != Kind::Call || !WORD_LIST_CHECKS.contains(&data.name.as_str()) || data.args.len() < 2 {
        return Vec::new();
    }
    let subjects = m4args::words(&data.args[0]);
    let actions: Vec<&String> = data.args[1..data.args.len().min(3)]
        .iter()
        .filter(|a| !a.trim().is_empty())
        .collect();
    if subjects.len() < 2 || actions.is_empty() || !actions.iter().all(|a| pure_assignments(a)) {
        return Vec::new();
    }
    subjects.iter().map(|subject| cache_var(&data.name, subject)).collect()
}

/// The check's action arguments as shell around its placeholder (see `ACTION_PROBES`); the
/// plural forms (`AC_CHECK_FUNCS([strlcat],, [needstrlcat=yes])`), whose expansion loops.
/// `see_through`: the actions are already the body's shell (`Translator._sees_through`).
pub fn action_shell(tree: &Tree, node: NodeRef, see_through: bool) -> String {
    let plural = plural_assignment_caches(tree, node);
    let caches = match action_probe_cache(tree, node) {
        Some(cache) => vec![cache],
        None if !plural.is_empty() => plural,
        None => return String::new(),
    };
    if see_through {
        return String::new();
    }
    let data = &tree[node];
    let index = ACTION_PROBES[data.name.as_str()];
    let yes = data
        .args
        .get(index)
        .map(|a| m4args::strip_m4(&strip_messages(a)))
        .unwrap_or_default();
    let no = data
        .args
        .get(index + 1)
        .map(|a| m4args::strip_m4(&strip_messages(a)))
        .unwrap_or_default();
    if yes.trim().is_empty() && no.trim().is_empty() {
        return String::new();
    }
    let or_colon = |text: &str| {
        if text.is_empty() {
            ":".to_string()
        } else {
            text.to_string()
        }
    };
    caches
        .iter()
        .map(|cache| {
            format!(
                "\nif test \"${cache}\" = yes; then\n{}\nelse\n{}\nfi\n",
                or_colon(yes.trim()),
                or_colon(no.trim())
            )
        })
        .collect()
}

/// The compile and link probes whose actions `assigning_probe` hands to the dataflow.
const ASSIGNING_PROBES: [&str; 3] = ["AC_COMPILE_IFELSE", "AC_LINK_IFELSE", "AC_PREPROC_IFELSE"];

/// One action of an `assigning_probe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeArm {
    /// The literal assignments, as shell; empty when the action has none.
    pub shell: String,
    /// The `AC_DEFINE`s among them, `(NAME, VALUE)`.
    pub defines: Vec<(String, String)>,
}

/// `action` as its `AC_DEFINE(NAME[, VALUE[, description]])` calls and the text around them.
/// None when a call is not closed or gives an empty value (`AC_DEFINE(inline, )` defines the
/// name to nothing, which is not a literal a check spells).
fn split_defines(action: &str) -> Option<ProbeArm> {
    const CALL: &str = "AC_DEFINE(";
    let mut arm = ProbeArm::default();
    let mut rest = action;
    while let Some(at) = rest.find(CALL) {
        if rest[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
            return None; // another macro whose name ends the same way
        }
        let mut depth = 0usize;
        let mut end = None;
        for (index, c) in rest[at..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(at + index + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end?;
        let call = m4args::parse_call(&rest[at..end])?;
        let name = call.args.first()?.trim().to_string();
        let value = match call.args.get(1) {
            None => "1".to_string(),
            Some(value) if value.trim().is_empty() => return None,
            Some(value) => value.trim().to_string(),
        };
        if name.is_empty() {
            return None;
        }
        arm.defines.push((name, value));
        arm.shell.push_str(&rest[..at]);
        arm.shell.push('\n');
        rest = &rest[end..];
    }
    arm.shell.push_str(rest);
    arm.shell = arm.shell.trim().to_string();
    Some(arm)
}

/// The two actions of a probe without a cache variable whose actions only assign literals and
/// define names (BIND's `AC_TRY_COMPILE(..., [ISC_PLATFORM_HAVESALEN="#define ISC_PLATFORM_HAVESALEN 1"],
/// [ISC_PLATFORM_HAVESALEN="#undef ISC_PLATFORM_HAVESALEN"])`): the probe is its success, the
/// assignments are the body's shell under it, so what they set is known to the substitutions
/// that follow, and the defines follow its result.  None for any other probe: one in a cache
/// check, one whose action names its result (`x=yes`), one whose actions do anything else.
pub fn assigning_probe(tree: &Tree, node: NodeRef) -> Option<(ProbeArm, ProbeArm)> {
    let data = &tree[node];
    if data.kind == Kind::Call && EGREP_PROBES.contains(&data.name.as_str()) {
        // The grep is a compile probe when the token stands under one `#ifdef`.
        let (pattern, program) = (data.args.first()?, data.args.get(1)?);
        egrep_defined(&m4args::quadrigraphs(program), pattern.trim())?;
        return assigning_actions(tree, node, 2);
    }
    if data.kind != Kind::Call || !ASSIGNING_PROBES.contains(&data.name.as_str()) {
        return None;
    }
    assigning_actions(tree, node, 1)
}

/// The macros that grep the preprocessed program.
const EGREP_PROBES: [&str; 2] = ["AC_EGREP_CPP", "AC_EGREP_HEADER"];

/// `#ifdef X` (or `#if defined X`) / one line / `#endif`.
static EGREP_DEFINED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"#[ \t]*(?:if[ \t]+defined|ifdef)[ \t]*\(?[ \t]*([A-Za-z_][A-Za-z0-9_]*)[ \t]*\)?[ \t]*\n([^\n#]*)\n[ \t]*#[ \t]*endif",
    )
    .expect("a valid pattern")
});

/// An AC_EGREP_CPP program whose token stands on the one line under one `#ifdef X` and nowhere
/// else (BIND's `#ifdef TCP_FASTOPEN / int has_tfo() { return (0); } / #endif` grepped for
/// `has_tfo`): the grep finds it exactly when the headers above define X.  The macro, and the
/// program without the block; None for any other program.
pub fn egrep_defined(program: &str, pattern: &str) -> Option<(String, String)> {
    if pattern.is_empty() || NON_IDENT_RE.is_match(pattern) {
        return None;
    }
    let mut blocks = EGREP_DEFINED_RE.captures_iter(program);
    let block = blocks.next()?;
    if blocks.next().is_some() || !block[2].contains(pattern) {
        return None;
    }
    let rest = EGREP_DEFINED_RE.replace(program, "").into_owned();
    if rest.contains(pattern)
        || rest
            .lines()
            .any(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
    {
        return None;
    }
    Some((block[1].to_string(), rest))
}

/// `assigning_probe` for a runtime probe (`AC_RUN_IFELSE(..., [X="#define X 1"], [X="#undef X"],
/// [X="#undef X"])`), with its cross-compiling action as shell.  The probe itself is never run:
/// the decision that answers it picks the action.
pub fn assigning_run_probe(tree: &Tree, node: NodeRef) -> Option<(ProbeArm, ProbeArm, String)> {
    let data = &tree[node];
    if data.kind != Kind::Call || data.name != "AC_RUN_IFELSE" {
        return None;
    }
    let (yes, no) = assigning_actions(tree, node, 1)?;
    if !yes.defines.is_empty() || !no.defines.is_empty() {
        return None;
    }
    let cross = data.args.get(3).map(|a| strip_messages(a)).unwrap_or_default();
    let cross = m4args::strip_m4(&cross).trim().to_string();
    let cross = if pure_assignments(&cross) { cross } else { String::new() };
    Some((yes, no, cross))
}

/// One action of a runtime probe as shell, when it only assigns literals: the found action or
/// the other one.  For a probe whose other action does more (BIND's AES probe: `have_aes="evp"`
/// when the program runs, an `AC_CHECK_FUNC` with actions of its own when it does not), where a
/// decision that answers the probe needs only the action it picks.
pub fn run_probe_action(tree: &Tree, node: NodeRef, found: bool) -> Option<String> {
    let data = &tree[node];
    if data.kind != Kind::Call || data.name != "AC_RUN_IFELSE" || node.enclosing(tree, &TRANSPARENT).is_some() {
        return None;
    }
    let text = data
        .args
        .get(if found { 1 } else { 2 })
        .map(|a| strip_messages(a))
        .unwrap_or_default();
    let shell = m4args::strip_m4(&text).trim().to_string();
    (shell.is_empty() || (pure_assignments(&shell) && action_var(&shell).is_none())).then_some(shell)
}

/// The two actions of `assigning_probe`, for a probe of any kind whose found action is argument `first`.
fn assigning_actions(tree: &Tree, node: NodeRef, first: usize) -> Option<(ProbeArm, ProbeArm)> {
    let data = &tree[node];
    if node.enclosing(tree, &TRANSPARENT).is_some() {
        return None;
    }
    let action = |index: usize| {
        let text = data.args.get(index).map(|a| strip_messages(a)).unwrap_or_default();
        let mut arm = split_defines(&text)?;
        arm.shell = m4args::strip_m4(&arm.shell).trim().to_string();
        if action_var(&arm.shell).is_some() || !(arm.shell.is_empty() || pure_assignments(&arm.shell)) {
            return None;
        }
        Some(arm)
    };
    let (yes, no) = (action(first)?, action(first + 1)?);
    if yes == ProbeArm::default() && no == ProbeArm::default() {
        return None;
    }
    Some((yes, no))
}

/// One shell variable assignment of a literal (`x=yes`, `x="a b"`, `x='c'`).
static PURE_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^[A-Za-z_][A-Za-z0-9_]*=(?:"[^"$`]*"|'[^']*'|[^\s"'$`]*)$"#).expect("a valid pattern")
});

/// Whether an action is only shell variable assignments (`needstrlcat=yes`), which the dataflow
/// models when the check's actions were rendered around its placeholder.
pub fn pure_assignments(action: &str) -> bool {
    let text = m4args::strip_m4(&strip_messages(action)).trim().to_string();
    if text.is_empty() {
        return false;
    }
    for line in text.split([';', '\n']) {
        let line = line.trim();
        if !line.is_empty() && !PURE_ASSIGNMENT_RE.is_match(line) {
            return false;
        }
    }
    true
}

/// A `GL_STDC_*` module indicator variable.
pub static STDC_INDICATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^GL_STDC_[A-Z0-9_]+$").expect("a valid pattern"));
/// `for x in $LIST;`: the list variable a loop reads.
pub static FOR_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bfor\s+\w+\s+in\s+\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?\s*;").expect("a valid pattern"));
/// `X="$X a b"` or `X=w`: one append to, or assignment of, a shell list.
static LIST_APPEND_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r#"^\s*([A-Za-z_][A-Za-z0-9_]*)=(?:"\$\{?\1\}?\s+([^"$`]+)"|([^\s"$`;]+))\s*;?\s*$"#)
        .expect("a valid pattern")
});

/// The right-hand side of `var=...` as the analysis recorded it, quotes kept.
pub fn assignment_value(text: &str, var: &str) -> Option<String> {
    let pattern = format!(r"(?s)^\s*{}=(.*)\z", regex::escape(var));
    let re = Regex::new(&pattern).expect("an escaped name makes a valid pattern");
    let captures = re.captures(text.trim())?;
    let mut value = captures[1].trim();
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0] == bytes[bytes.len() - 1] && matches!(bytes[0], b'"' | b'\'') {
        value = &value[1..value.len() - 1];
    }
    Some(value.to_string())
}

/// `$(EXEEXT)` or `$EXEEXT`.
static EXEEXT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(EXEEXT\)|\$EXEEXT").expect("a valid pattern"));

/// A program as configure spells it in a `*_PROGRAMS` value: `src/"$p"'$(EXEEXT)'` decorations and
/// quadrigraphs (`@<:@` is `[`) undone, the directory left to the Makefile.
pub fn program_word(word: &str) -> String {
    let word = m4args::quadrigraphs(word.trim_matches(['\'', '"']));
    let word = EXEEXT_RE.replace_all(&word, "");
    word.rsplit('/').next().unwrap_or("").to_string()
}

/// The braces around a `{ ...; }` group.
static GROUP_BRACES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\{\s*|\s*\}$").expect("a valid pattern"));
/// The `if test -z "$X"; then` / `else` / `fi` of coreutils' `gl_ADD_PROG`.
static IF_EMPTY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bif\s+test\s+-z\s+"?\$\{?[A-Za-z_][A-Za-z0-9_]*\}?"?\s*;\s*then\b|\belse\b|\bfi\b"#)
        .expect("a valid pattern")
});

/// `(var, words)` when the action only appends words to shell list `var`: the body of coreutils'
/// `gl_ADD_PROG` (`if test -z "$X"; then X=w; else X="$X w"; fi`), or plain `X="$X w"` / `X=w` lines;
/// None for anything else.
pub fn list_append_words(action: &str) -> Option<(String, Vec<String>)> {
    let text = action.trim();
    let text = GROUP_BRACES_RE.replace_all(text, "");
    let text = IF_EMPTY_RE.replace_all(&text, "\n");
    let mut var: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut appends = false; // at least one `X="$X w"`: a lone `X=w` is an ordinary assignment, not a list
    for line in text.split('\n') {
        let line = line.trim().trim_end_matches(';').trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Some(captures)) = LIST_APPEND_RE.captures(line) else {
            return None;
        };
        let name = &captures[1];
        if var.as_deref().is_some_and(|v| v != name) {
            return None;
        }
        var = Some(name.to_string());
        appends = appends || captures.get(2).is_some();
        let list = captures.get(2).or_else(|| captures.get(3)).map_or("", |m| m.as_str());
        for word in list.split_whitespace() {
            if !words.iter().any(|w| w == word) {
                words.push(word.to_string());
            }
        }
    }
    match var {
        Some(var) if !var.is_empty() && !words.is_empty() && appends => Some((var, words)),
        _ => None,
    }
}

/// The action without its AC_MSG_RESULT / AC_MSG_CHECKING / AC_MSG_WARN calls and `dnl` comments.
pub fn strip_messages(action: &str) -> String {
    DNL_RE
        .replace_all(&MESSAGE_RE.replace_all(action, ""), "")
        .trim()
        .to_string()
}

/// `[(NAME, VALUE), ...]` when `action` is AC_DEFINE calls and nothing else (mpfr defines
/// `MPFR_WANT_FLOAT128` and `mpfr_float128` in one action), else `[]`.
pub fn action_defines(action: &str) -> Vec<(String, String)> {
    let Some(calls) = m4args::parse_calls(action.trim()) else {
        return Vec::new();
    };
    if calls.is_empty()
        || calls
            .iter()
            .any(|call| call.name != "AC_DEFINE" || call.args.is_empty())
    {
        return Vec::new();
    }
    calls
        .iter()
        .map(|call| {
            let value = call
                .args
                .get(1)
                .map(|a| a.trim())
                .filter(|a| !a.is_empty())
                .unwrap_or("1");
            (call.args[0].trim().to_string(), value.to_string())
        })
        .collect()
}

/// An `if` whose only command is the fatal call `FATAL_RE` took out.
static IF_THEN_FI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^if\s+[^\n]*?[;\n]\s*then\s*fi$").expect("a valid pattern"));

/// An action that only stops configure: `AC_MSG_ERROR(...)` / `AC_MSG_FAILURE(...)` alone, or as
/// the only command of an `if` (mpfr's `if test "$enable_float128" = yes; then AC_MSG_ERROR(...) fi`).
pub fn fatal_only(action: &str) -> bool {
    let text = action.trim();
    if text.is_empty() || !FATAL_RE.is_match(text) {
        return false;
    }
    let rest = FATAL_RE.replace_all(text, "").trim().to_string();
    rest.is_empty() || IF_THEN_FI_RE.is_match(&rest)
}

/// The probe macro an obsolete one expands to (`AC_TRY_COMPILE` is `AC_COMPILE_IFELSE` over
/// `AC_LANG_PROGRAM`); None for any other name.
pub fn obsolete_probe(name: &str) -> Option<&'static str> {
    match name {
        "AC_TRY_COMPILE" => Some("AC_COMPILE_IFELSE"),
        "AC_TRY_LINK" => Some("AC_LINK_IFELSE"),
        "AC_TRY_RUN" => Some("AC_RUN_IFELSE"),
        "AC_TRY_CPP" => Some("AC_PREPROC_IFELSE"),
        _ => None,
    }
}

/// The call node of the probe `nested` written in `outer`'s not-found action: its expansion is
/// recorded inside the outer call's, after whatever the found action expanded.
pub fn nested_probe(tree: &Tree, outer: NodeRef, nested: &m4args::Call) -> Option<NodeRef> {
    let candidates: Vec<NodeRef> = outer
        .children(tree)
        .into_iter()
        .filter(|child| tree[*child].kind == Kind::Call && tree[*child].name == nested.name)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if let Some(first) = nested.args.first() {
        let wanted = WHITESPACE_RE.replace_all(first, "");
        for child in &candidates {
            if let Some(arg) = tree[*child].args.first()
                && WHITESPACE_RE.replace_all(arg, "") == wanted
            {
                return Some(*child);
            }
        }
    }
    candidates.last().copied()
}

/// The value a `checks.AC_DEFINE` call gives (`[name, value]`, `value =`, or 1).
pub fn define_value(call: &Call) -> Scalar {
    let value = if call.args.len() > 1 {
        Some(&call.args[1])
    } else {
        call.kwargs.get("value")
    };
    match value {
        Some(AttrValue::Str(text)) => literal(text),
        Some(AttrValue::Int(n)) => Scalar::Int(*n),
        // NOTE(port): Python's `isinstance(True, int)` holds, so a bool value is returned as it is;
        // it compares equal to the int it stands for, which is what the callers do with it.
        Some(AttrValue::Bool(b)) => Scalar::Int(i64::from(*b)),
        _ => Scalar::Int(1),
    }
}

/// name -> value for what a probe `var` defines: its `define =` (value 1) and the
/// `checks.AC_DEFINE` items of `items` that require exactly it.
pub fn probe_defines(probe: &Call, items: &[CheckItem], var: &str) -> IndexMap<String, Scalar> {
    let mut out: IndexMap<String, Scalar> = IndexMap::new();
    if let Some(AttrValue::Str(define)) = probe.kwargs.get("define") {
        out.insert(define.clone(), Scalar::Int(1));
    }
    for item in items {
        let CheckItem::Call(item) = item else {
            continue;
        };
        if item.fn_name != "checks.AC_DEFINE" || item.args.is_empty() {
            continue;
        }
        let requires = strings(item.kwargs.get("requires")).expect("`requires` is always a list");
        if requires == [var]
            && let AttrValue::Str(name) = &item.args[0]
        {
            out.insert(name.clone(), define_value(item));
        }
    }
    out
}

/// Take the define `name` off `probe` (its `define =`) or out of `items` (its AC_DEFINE).
pub fn remove_define(probe: &mut Call, items: &mut Vec<CheckItem>, name: &str) {
    if probe.kwargs.get("define").and_then(AttrValue::as_str) == Some(name) {
        probe.kwargs.shift_remove("define");
        return;
    }
    let found = items.iter().position(|item| {
        matches!(item, CheckItem::Call(call)
            if call.fn_name == "checks.AC_DEFINE" && call.args.first().and_then(AttrValue::as_str) == Some(name))
    });
    if let Some(index) = found {
        items.remove(index);
    }
}

/// `NAME=value` followed by `AC_SUBST([NAME])`, anchored at both ends (Python's `fullmatch`).
static SUBST_ASSIGNMENT_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r#"(?s)^([A-Za-z_][A-Za-z0-9_]*)="?([^\s"$`]*)"?\s+AC_SUBST\(\[?\1\]?\)$"#)
        .expect("a valid pattern")
});

/// `(NAME, value)` for an action that only substitutes one literal: `AC_SUBST([NAME], [value])`,
/// or `NAME=value` followed by `AC_SUBST([NAME])`.
pub fn action_subst(action: &str) -> Option<(String, String)> {
    let text = action.trim();
    if let Some(call) = m4args::parse_call(text)
        && call.name == "AC_SUBST"
        && call.args.len() == 2
        && !call.args[0].trim().is_empty()
    {
        let value = m4args::unquote_level(&call.args[1]).trim().to_string();
        return if !value.contains('$') && !value.contains('`') {
            Some((call.args[0].trim().to_string(), value))
        } else {
            None
        };
    }
    let Ok(Some(captures)) = SUBST_ASSIGNMENT_RE.captures(text) else {
        return None;
    };
    Some((captures[1].to_string(), captures[2].to_string()))
}

/// Brackets and whitespace.
static BRACKET_WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\[\]\s]").expect("a valid pattern"));
/// Whitespace and semicolons.
static WS_SEMI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s;]").expect("a valid pattern"));

/// A probe over an empty program (`AC_LANG_PROGRAM([],[])`, `int main(void) { return 0; }`): it tests the
/// compiler options of the moment, not any code.
pub fn compiler_option_test(tree: &Tree, node: NodeRef) -> bool {
    let program = tree[node].args.first().map(String::as_str).unwrap_or("");
    if let Some(lang) = m4args::lang_program(program) {
        return BRACKET_WS_RE
            .replace_all(&format!("{}{}", lang.prologue, lang.body), "")
            .is_empty();
    }
    let source = m4args::lang_source(program);
    let text = m4args::quadrigraphs(source.as_deref().unwrap_or(program));
    let text = text.trim_matches(['[', ']', ' ', '\n', '\t']);
    if text.is_empty() || EMPTY_MAIN_RE.is_match(text) {
        return true;
    }
    let expanded = node.program(tree).unwrap_or_default();
    !expanded.is_empty() && WS_SEMI_RE.replace_all(&expanded, "") == "intmain(void){return0;}"
}

/// `x=yes` or `x=no`, anchored at both ends (Python's `fullmatch`).
static ACTION_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_]*)=(yes|no)\s*$").expect("a valid pattern"));

/// `x` for an action that is exactly `x=yes` or `x=no`.
pub fn action_var(action: &str) -> Option<String> {
    ACTION_VAR_RE.captures(action).map(|captures| captures[1].to_string())
}

/// A copy of a call with its own argument lists (`from_decision` reset, as Python's constructor does).
pub fn clone(call: &Call) -> Call {
    Call {
        fn_name: call.fn_name.clone(),
        args: call.args.clone(),
        kwargs: call.kwargs.clone(),
        comments: call.comments.clone(),
        returns_list: call.returns_list,
        from_decision: false,
    }
}

/// The last component of a path, backslashes read as separators.
pub fn basename(path: &str) -> String {
    normalize_path(path).rsplit('/').next().unwrap_or("").to_string()
}

/// The base name without its extension (`.m4` or whatever follows the last dot).
pub fn stem(path: &str) -> String {
    let name = basename(path);
    match name.strip_suffix(".m4") {
        Some(stem) => stem.to_string(),
        None => name
            .rsplit_once('.')
            .map_or(name.as_str(), |(stem, _)| stem)
            .to_string(),
    }
}

/// `text` as a key fragment: runs of other characters become one underscore, `x` when nothing is left.
pub fn slug(text: &str) -> String {
    let slug = SLUG_RE.replace_all(text.trim(), "_");
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "x".to_string()
    } else {
        slug.to_string()
    }
}

/// `text` as autoconf spells it in a cache variable (`*` is `p`, the rest `_`).
pub fn cache_name(text: &str) -> String {
    NON_IDENT_RE
        .replace_all(&text.trim().replace('*', "p"), "_")
        .into_owned()
}

/// `text` as the upper-case shell identifier gnulib derives from it (`stdckdint.h` -> `STDCKDINT_H`).
pub fn shell_ident(text: &str) -> String {
    NON_ALNUM_RE.replace_all(text, "_").to_uppercase()
}

/// An includes argument of a check macro as the lines the `includes =` kwarg takes.
pub fn includes_arg(arg: &str) -> Vec<String> {
    m4args::includes_lines(&m4args::quadrigraphs(&m4args::unquote(arg)))
}

/// An action argument as the shell the analysis reads: m4 stripped, quadrigraphs and one quote level
/// undone, m4sh spelled out, and the macro calls among it replaced by their `placeholders`.
pub fn action_text(arg: &str, placeholders: &mut Vec<(String, String)>) -> String {
    m4args::neutralize_macros(
        &m4args::m4sh_to_shell(&m4args::unquote_level(&m4args::quadrigraphs(&m4args::strip_m4(arg)))),
        Some(placeholders),
    )
}

/// A value that is one shell variable reference: `$x`, `${x}`, `"$x"`; anchored at both ends
/// (every Python use is a `fullmatch`).
pub static VAR_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?\s*$"#).expect("a valid pattern"));

/// `value` with its references to `var` itself blanked: the words `X="$X a b"` appends.
pub fn without_self_reference(value: &str, var: &str) -> String {
    let pattern = format!(r#""?\$\{{?{}\}}?"?"#, regex::escape(var));
    let re = Regex::new(&pattern).expect("an escaped name makes a valid pattern");
    re.replace_all(value, " ").into_owned()
}

/// `comment`, with the condition appended when there is one.
pub fn when(comment: &str, cond: &Cond) -> String {
    if *cond != Cond::TRUE {
        format!("{comment} (when {})", describe(cond))
    } else {
        comment.to_string()
    }
}

/// Append `call` to `dest` unless an identical call is there already.
pub fn append_unique(dest: &mut Vec<CheckItem>, call: Call) {
    let present = dest
        .iter()
        .any(|other| matches!(other, CheckItem::Call(other) if same_call(&call, other)));
    if !present {
        dest.push(CheckItem::Call(call));
    }
}

/// Starlark value for an m4 literal: ints stay ints, the rest are strings.
pub fn literal(value: &str) -> Scalar {
    let text = value.trim();
    if NUMBER_RE.is_match(text) {
        // NOTE(port): Python's int is unbounded; a literal past i64 stays a string here.
        if let Ok(n) = text.parse::<i64>() {
            return Scalar::Int(n);
        }
    }
    Scalar::Str(m4args::quadrigraphs(text))
}

/// The shell an unquoted AC_DEFINE expands to: `printf '%s\n' "#define X 1" >>confdefs.h`.
static SHELL_DEFINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r##"^\s*(?:printf\s+['"]%s\\n['"]|\$as_echo)\s+"#define\s+([A-Za-z_][A-Za-z0-9_]*)(?:\s+(.*?))?"\s*>>\s*confdefs\.h\s*$"##,
    )
    .expect("a valid pattern")
});

/// `(NAME, VALUE)` when `action` is one AC_DEFINE: as m4 (`AC_DEFINE([HAVE_X])`)
/// or as the shell it expands to when the action was written unquoted
/// (`printf '%s\\n' "#define HAVE_X 1" >>confdefs.h`).
pub fn action_define(action: &str) -> Option<(String, String)> {
    let (name, value) = if let Some(call) = m4args::parse_call(action) {
        if call.name != "AC_DEFINE" || call.args.is_empty() {
            return None;
        }
        let value = call
            .args
            .get(1)
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .unwrap_or("1");
        (call.args[0].trim().to_string(), value.to_string())
    } else {
        let captures = SHELL_DEFINE_RE.captures(action.trim())?;
        let value = captures
            .get(2)
            .map(|m| m.as_str())
            .filter(|v| !v.is_empty())
            .unwrap_or("1");
        (captures[1].to_string(), value.trim().to_string())
    };
    if name.is_empty() || name.contains('$') || name.contains('(') || value.contains('$') || value.contains('`') {
        return None;
    }
    Some((name, value))
}

/// `#define NAME VALUE` in the shell an AC_DEFINE expanded to.
static EXPANDED_DEFINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)#define[ \t]+([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]+([^"\n]*?))?[ \t]*"?[ \t]*(?:>>confdefs\.h)?$"#)
        .expect("a valid pattern")
});

/// `(NAME, VALUE)` from the shell an AC_DEFINE call expanded to: the value
/// after m4 did its work (`gl_MODULE_INDICATOR_CONDITION` -> `1`).
pub fn expanded_define(tree: &Tree, node: NodeRef) -> Option<(String, String)> {
    let full = node.full_text(tree);
    let captures = EXPANDED_DEFINE_RE.captures(&full)?;
    let value = captures
        .get(2)
        .map(|m| m.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("1");
    Some((captures[1].to_string(), value.trim().to_string()))
}

/// `HAVE_X` when `action` is exactly `AC_DEFINE([HAVE_X], [1], ...)`.
pub fn fold_define(action: &str) -> Option<String> {
    let (name, value) = action_define(action)?;
    if value != "1" {
        return None;
    }
    Some(name)
}

/// A `$var` / `${var}` reference in program text.
pub static SHELL_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?").expect("a valid pattern"));
/// configure's AC_INCLUDES_DEFAULT text, as a shell variable.
pub const INCLUDES_DEFAULT_VARIABLE: &str = "ac_includes_default";

/// The `$var` names left in a program's text (a string, a list of lines, or a `utils.AC_LANG_PROGRAM`
/// call; `Raw` parts are Starlark, not text).
pub fn shell_refs(value: &AttrValue) -> IndexSet<String> {
    match value {
        AttrValue::Call(call) => call.args.iter().flat_map(shell_refs).collect(),
        AttrValue::List(parts) => parts.iter().flat_map(shell_refs).collect(),
        AttrValue::Str(text) => SHELL_REF_RE
            .captures_iter(text)
            .map(|captures| captures[1].to_string())
            .collect(),
        _ => IndexSet::new(),
    }
}

/// configure's directories: a program reading them (`#include "$srcdir/gmp-h.in"`) wants a file of
/// the tree, which no literal stands for (the body's `srcdir=.` is where configure ran).
pub const TREE_PATH_VARIABLES: [&str; 13] = [
    "srcdir",
    "top_srcdir",
    "abs_srcdir",
    "abs_top_srcdir",
    "builddir",
    "top_builddir",
    "abs_builddir",
    "abs_top_builddir",
    "ac_aux_dir",
    "ac_abs_confdir",
    "ac_pwd",
    "ac_confdir",
    "PWD",
];
/// Checks whose define carries the recorded value (`SIZEOF_X`), not a yes/no.
pub const VALUE_DEFINING_CHECKS: [&str; 3] = [
    "checks.AC_CHECK_SIZEOF",
    "checks.AC_CHECK_ALIGNOF",
    "checks.AC_COMPUTE_INT",
];

/// The program text of a check (its includes and code), as lines for a decision's context.
pub fn program_lines(call: &Call) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for key in ["includes", "code"] {
        let parts: Vec<&AttrValue> = match call.kwargs.get(key) {
            Some(AttrValue::Call(inner)) => inner.args.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        };
        for part in parts {
            match part {
                AttrValue::List(items) => lines.extend(items.iter().map(|line| match line {
                    AttrValue::Str(text) => text.clone(),
                    AttrValue::Raw(raw) => raw.text.clone(),
                    other => py_str(other),
                })),
                AttrValue::Str(text) => lines.extend(text.split('\n').map(str::to_string)),
                _ => {}
            }
        }
    }
    lines
}

/// The lines of a program block: carriage returns dropped, blank lines at either end removed,
/// the common indentation cut.
pub fn block_lines(text: &str) -> Vec<String> {
    let text = text.replace('\r', "");
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    dedent(&lines)
}

/// The lines with their common indentation (over the non-blank ones) cut and trailing whitespace dropped.
pub fn dedent<S: AsRef<str>>(lines: &[S]) -> Vec<String> {
    let indents: Vec<usize> = lines
        .iter()
        .map(AsRef::as_ref)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().count() - line.trim_start().chars().count())
        .collect();
    let cut = indents.iter().min().copied().unwrap_or(0);
    lines
        .iter()
        .map(|line| {
            line.as_ref()
                .chars()
                .skip(cut)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Whether two calls are the same call: callee, positional and keyword arguments.
pub fn same_call(a: &Call, b: &Call) -> bool {
    a.fn_name == b.fn_name && a.args == b.args && a.kwargs == b.kwargs
}

/// `utils.AC_LANG_PROGRAM(prologue lines, body lines)`.
pub fn program(prologue: &str, body: &str) -> Call {
    Call::new("utils.AC_LANG_PROGRAM")
        .arg(block_lines(prologue))
        .arg(block_lines(body))
}

/// The builtin translation table: macro -> (checks, note).
pub type BuiltinChecks = IndexMap<&'static str, (Vec<Call>, Option<&'static str>)>;

/// Translations of autoconf builtins that have no port under //autoconf/macros,
/// in the shape of the hand ports.  Each entry is (checks, note); the note
/// documents what GNU autoconf does that the translation does not.
pub static BUILTIN_CHECKS: LazyLock<BuiltinChecks> = LazyLock::new(|| {
    let plural = |fn_name: &str, name: &str| Call {
        fn_name: fn_name.to_string(),
        args: vec![AttrValue::from(vec![name])],
        returns_list: true,
        ..Default::default()
    };
    let try_compile = |name: &str, code: Call| {
        Call::new("checks.AC_TRY_COMPILE")
            .kwarg("name", name)
            .kwarg("code", code)
    };
    IndexMap::from([
        // AC_HEADER_DIRENT takes the first of dirent.h, sys/ndir.h, sys/dir.h,
        // ndir.h that declares DIR; every supported platform has dirent.h.
        (
            "AC_HEADER_DIRENT",
            (
                vec![plural("macros.AC_CHECK_HEADERS", "dirent.h")],
                Some(
                    "AC_HEADER_DIRENT: only dirent.h is probed (sys/ndir.h, sys/dir.h and ndir.h are \
                         pre-POSIX fallbacks GNU autoconf tries after it)",
                ),
            ),
        ),
        // AC_FUNC_GETPGRP: GETPGRP_VOID unless `getpgrp (0)` compiles (the BSD form).
        (
            "AC_FUNC_GETPGRP",
            (
                vec![
                    try_compile("ac_cv_func_getpgrp_arg", program("#include <unistd.h>", "getpgrp (0);")),
                    Call::new("checks.AC_DEFINE")
                        .arg("GETPGRP_VOID")
                        .arg(1i64)
                        .kwarg("requires", vec!["!ac_cv_func_getpgrp_arg"]),
                ],
                Some(
                    "AC_FUNC_GETPGRP: ac_cv_func_getpgrp_arg is the compile test itself (GNU autoconf's \
                         ac_cv_func_getpgrp_void is its negation)",
                ),
            ),
        ),
        (
            "AC_FUNC_STRCOLL",
            (
                vec![plural("macros.AC_CHECK_FUNCS", "strcoll")],
                Some("AC_FUNC_STRCOLL: the run-time test that strcoll orders correctly is assumed to pass"),
            ),
        ),
        (
            "AC_FUNC_VPRINTF",
            (
                vec![plural("macros.AC_CHECK_FUNCS", "vprintf")],
                Some("AC_FUNC_VPRINTF: HAVE_DOPRNT (the pre-ANSI fallback) is not probed"),
            ),
        ),
        (
            "AC_C_PROTOTYPES",
            (
                vec![
                    Call::new("checks.AC_DEFINE").arg("PROTOTYPES").arg(1i64),
                    Call::new("checks.AC_DEFINE").arg("__PROTOTYPES").arg(1i64),
                ],
                None,
            ),
        ),
        (
            "AC_C_CONST",
            (
                vec![],
                Some("AC_C_CONST: `const` is only redefined for pre-ANSI compilers; nothing to emit"),
            ),
        ),
        (
            "AC_C_VOLATILE",
            (
                vec![],
                Some("AC_C_VOLATILE: `volatile` is only redefined for pre-ANSI compilers; nothing to emit"),
            ),
        ),
        (
            "AC_C_STRINGIZE",
            (
                vec![Call::new("checks.AC_DEFINE").arg("HAVE_STRINGIZE").arg(1i64)],
                None,
            ),
        ),
        (
            "AC_TYPE_SIGNAL",
            (vec![Call::new("checks.AC_DEFINE").arg("RETSIGTYPE").arg("void")], None),
        ),
        (
            "AC_C_CHAR_UNSIGNED",
            (
                vec![try_compile(
                    "ac_cv_c_char_unsigned",
                    program(
                        "",
                        "static int test_array[1 - 2 * !(((char) -1) > 0)];\ntest_array[0] = 0;\nreturn test_array[0];",
                    ),
                )],
                Some(
                    "AC_C_CHAR_UNSIGNED: GNU autoconf defines __CHAR_UNSIGNED__ only for non-GCC compilers; \
                         the compilers Bazel drives predefine it where it applies",
                ),
            ),
        ),
        (
            "AC_C_VARARRAYS",
            (
                vec![
                    try_compile(
                        "ac_cv_c_vararrays",
                        program(
                            "#ifdef __STDC_NO_VLA__\n#error no variable-length arrays\n#endif",
                            "int n = 1;\nchar a[n];\na[0] = 0;\nreturn a[0];",
                        ),
                    )
                    .kwarg("define", "HAVE_C_VARARRAYS"),
                ],
                None,
            ),
        ),
        (
            "AC_HEADER_SYS_WAIT",
            (
                vec![
                    try_compile(
                        "ac_cv_header_sys_wait_h",
                        program(
                            "#include <sys/types.h>\n#include <sys/wait.h>\n#ifndef WEXITSTATUS\n\
                                 # define WEXITSTATUS(stat_val) ((unsigned int) (stat_val) >> 8)\n#endif\n\
                                 #ifndef WIFEXITED\n# define WIFEXITED(stat_val) (((stat_val) & 255) == 0)\n#endif",
                            "int s;\nwait (&s);\ns = WIFEXITED (s) ? WEXITSTATUS (s) : 1;",
                        ),
                    )
                    .kwarg("define", "HAVE_SYS_WAIT_H"),
                ],
                None,
            ),
        ),
        (
            "AC_HEADER_TIME",
            (
                vec![
                    try_compile(
                        "ac_cv_header_time",
                        program(
                            "#include <sys/types.h>\n#include <sys/time.h>\n#include <time.h>",
                            "struct tm *tp;\n(void) tp;",
                        ),
                    )
                    .kwarg("define", "TIME_WITH_SYS_TIME"),
                ],
                None,
            ),
        ),
        (
            "AC_HEADER_TIOCGWINSZ",
            (
                vec![
                    try_compile(
                        "ac_cv_sys_tiocgwinsz_in_termios_h",
                        program(
                            "#include <sys/types.h>\n#include <termios.h>\n#ifndef TIOCGWINSZ\n\
                                 #error TIOCGWINSZ is not in termios.h\n#endif",
                            "",
                        ),
                    ),
                    try_compile(
                        "ac_cv_sys_tiocgwinsz_in_sys_ioctl_h",
                        program(
                            "#include <sys/types.h>\n#include <sys/ioctl.h>\n#ifndef TIOCGWINSZ\n\
                                 #error TIOCGWINSZ is not in sys/ioctl.h\n#endif",
                            "",
                        ),
                    ),
                    Call::new("checks.AC_DEFINE")
                        .arg("GWINSZ_IN_SYS_IOCTL")
                        .arg(1i64)
                        .kwarg(
                            "requires",
                            vec![
                                "!ac_cv_sys_tiocgwinsz_in_termios_h",
                                "ac_cv_sys_tiocgwinsz_in_sys_ioctl_h",
                            ],
                        ),
                ],
                None,
            ),
        ),
    ])
});

/// What each kind of emitted check provides, for `_validate_conditions`.
pub const PLURAL_CHECKS: [&str; 5] = [
    "AC_CHECK_HEADERS",
    "AC_CHECK_FUNCS",
    "AC_CHECK_DECLS",
    "AC_CHECK_TYPES",
    "AC_CHECK_MEMBERS",
];
/// Checks whose first argument is the one subject their key names (`AC_CHECK_HEADER:stdio_h`).
pub const SUBJECT_CHECKS: [&str; 5] = [
    "AC_CHECK_HEADER",
    "AC_CHECK_FUNC",
    "AC_CHECK_DECL",
    "AC_CHECK_TYPE",
    "AC_CHECK_MEMBER",
];
/// Checks whose first argument is the name they produce.
pub const NAMED_CHECKS: [&str; 5] = [
    "AC_SUBST",
    "M4_VARIABLE",
    "AC_DEFINE",
    "AC_DEFINE_UNQUOTED",
    "AC_COMPUTE_INT",
];
/// A name in a `requires` entry or `condition` string.
static CONDITION_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s(!&|])\s*([A-Za-z_][A-Za-z0-9_]*)").expect("a valid pattern"));
/// `x_cv_y=`: an assignment of a cache variable.
static CACHE_ASSIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*_cv_[A-Za-z0-9_]*)=").expect("a valid pattern"));

/// The ISO name of a standard: `gnu11` -> `c11`, `gnu++17` -> `c++17` (the dialects report the same value).
pub fn iso_standard(standard: &str) -> String {
    let standard = standard.to_lowercase();
    // `gnu++17` and `gnu11` alike: the `gnu` prefix becomes `c`.
    if let Some(rest) = standard.strip_prefix("gnu") {
        return format!("c{rest}");
    }
    standard
}

/// `CFLAGS="$CFLAGS -std=gnu99"`, `CXXFLAGS="-std=c++17 $CXXFLAGS"`: a standard for every check.
pub static STANDARD_FLAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b(C|CXX)FLAGS="[^"\n]*?(-std=[A-Za-z0-9+:]+)"#).expect("a valid pattern"));
/// `test "$with_ssl" = openssl`, `test "x$enable_x" != xauto` (or `"X$with_x" = Xyes`), `case $with_x in gnutls)`.
pub static OPTION_COMPARE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""?[xX]?\$\{?(?:enable|with)_([A-Za-z0-9_]+)\}?"?\s*(?:=|==|!=)\s*"?[xX]?([A-Za-z0-9_.+/-]+)"?"#)
        .expect("a valid pattern")
});
/// `ISC=yes`, `for X in`, `read X`: ALLCAPS shell variables the script sets.
pub static ALLCAPS_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\b|^)([A-Z][A-Z0-9_]*)=|\bfor\s+([A-Z][A-Z0-9_]*)\s+in\b|\bread\s+([A-Z][A-Z0-9_]*)\b")
        .expect("a valid pattern")
});

/// The `Text` items of a tree, in order, down through every node.
pub fn iter_texts<'a>(tree: &'a Tree, items: &'a [Item]) -> Vec<&'a Text> {
    let mut out: Vec<&'a Text> = Vec::new();
    for item in items {
        match item {
            Item::Text(text) => out.push(text),
            Item::Node(node) => out.extend(iter_texts(tree, &tree[*node].items)),
        }
    }
    out
}

/// Any shell variable `text` assigns or loops over; `-DFOO=1` and `--enable-x=` are not assignments.
static SHELL_ASSIGN_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?<![\w$.\-])([A-Za-z_]\w*)=|\bfor\s+([A-Za-z_]\w*)\s+in\b").expect("a valid pattern")
});

/// Every shell variable `text` assigns (a `for` loop's included).
pub fn shell_assigned(text: &str) -> IndexSet<String> {
    SHELL_ASSIGN_RE
        .captures_iter(text)
        .filter_map(Result::ok)
        .map(|captures| {
            captures
                .get(1)
                .or_else(|| captures.get(2))
                .map_or(String::new(), |m| m.as_str().to_string())
        })
        .collect()
}

/// The assignments of a decision list that can be the final one: last assignment wins, so one
/// the later assignments cover on every path contributes nothing (`X=$enableval` under the
/// option, then `X=yes` or `X=no` by the checks' outcome; `X=""` then `X="$X -flag"` in one
/// branch, the second spelled out by the dataflow, whatever opaque condition the branch
/// carries).  `--disable-x` counts as a path of its own: readline's `-DBRACKETED_PASTE_DEFAULT=0`
/// is assigned on that path only.
pub fn last_wins<T: Clone>(items: &[T], cond: impl Fn(&T) -> &Cond) -> Vec<T> {
    let conds: Vec<&Cond> = items.iter().map(&cond).collect();
    items
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            let later = &conds[index + 1..];
            !later.iter().any(|c| *c == conds[*index])
                && !df::tautology_with_disabled(&df::disj(
                    std::iter::once(df::neg(conds[*index].clone())).chain(later.iter().map(|c| (*c).clone())),
                ))
        })
        .map(|(_, item)| item.clone())
        .collect()
}

/// The cache variable a standard macro sets and the standard check that stands for it.
pub static STANDARD_MACRO_VARIABLES: LazyLock<IndexMap<&'static str, (&'static str, &'static str)>> =
    LazyLock::new(|| {
        IndexMap::from([
            ("AC_PROG_CC_C99", ("ac_cv_prog_cc_c99", "ac_cv_std_c99")),
            ("AC_PROG_CC_STDC", ("ac_cv_prog_cc_stdc", "ac_cv_std_c99")),
        ])
    });

/// The cache variables (`*_cv_*`) and ALLCAPS shell variables the shell `text` sets.
pub fn assigned_names(text: &str) -> IndexSet<String> {
    let mut out: IndexSet<String> = CACHE_ASSIGN_RE
        .captures_iter(text)
        .map(|captures| captures[1].to_string())
        .collect();
    for captures in ALLCAPS_ASSIGN_RE.captures_iter(text) {
        for group in 1..=3 {
            if let Some(name) = captures.get(group)
                && !name.as_str().is_empty()
            {
                out.insert(name.as_str().to_string());
            }
        }
    }
    out
}

/// gnulib-comp.m4's tests witness: `M4tests_WITNESS=IN_`echo "${PACKAGE-$PACKAGE_TARNAME}"
/// | tr a-z A-Z | sed ...`_GNULIB_TESTS`, the package name upper-cased by a pipeline.
pub static TESTS_WITNESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"IN_`echo "\$\{PACKAGE-\$PACKAGE_TARNAME\}"[^`\n]*`_GNULIB_TESTS"#).expect("a valid pattern")
});
/// `name=value` lines of the script preamble that are not autoconf's own
/// (ac_*, as_*, PACKAGE_*...): what m4_divert_text([INIT_PREPARE]) put there.
pub static PRELUDE_ASSIGN_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(concat!(
        r"(?m)^((?!ac_|as_|PACKAGE_|MFLAGS|MAKEFLAGS|SHELL|PATH_SEPARATOR|exec_prefix|prefix|",
        r"program_|bindir|sbindir|libexecdir|datarootdir|datadir|sysconfdir|sharedstatedir|",
        r"localstatedir|runstatedir|includedir|oldincludedir|docdir|infodir|htmldir|dvidir|",
        r"pdfdir|psdir|libdir|localedir|mandir|LIBOBJS|LTLIBOBJS|cross_compiling|subdirs|",
        r"DUALCASE|CONFIG_SHELL|LC_|LANG)[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_./-]*)$",
    ))
    .expect("a valid pattern")
});
/// `case "$host_os" in mingw* | windows*) true;; *) false;; esac` (and the
/// inverse): the test gnulib's AM_CONDITIONALs spell a platform with.
pub static CASE_CONDITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)^case\s+"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?\s+in\s+(.+?)\)\s*(true|false|:)\s*;;\s*\*\)\s*(true|false|:)\s*;;\s*esac$"#,
    )
    .expect("a valid pattern")
});

/// The program and tool lookup macros.
pub const PROGRAM_LOOKUPS: [&str; 8] = [
    "AC_CHECK_PROG",
    "AC_CHECK_PROGS",
    "AC_CHECK_TOOL",
    "AC_CHECK_TOOLS",
    "AC_PATH_PROG",
    "AC_PATH_PROGS",
    "AC_PATH_TOOL",
    "AC_PATH_PROGS_FEATURE_CHECK",
];

/// True when `child` sits in `node`'s own body, with only cache wrappers between them.
pub fn directly_in(tree: &Tree, child: NodeRef, node: NodeRef) -> bool {
    // The root body is a synthesized node: its items still point at the
    // original tree's root, so reaching any `defun` counts as reaching it.
    for ancestor in child.ancestors(tree) {
        if ancestor == node || tree[ancestor].kind == Kind::Defun {
            return true;
        }
        if !TRANSPARENT.contains(&tree[ancestor].name.as_str()) {
            return false;
        }
    }
    true
}

/// The variable a program lookup sets and the value the converter stands in for the
/// found program: its plain name (the value-if-found for AC_CHECK_PROG).
pub fn program_lookup_value(macro_name: &str, args: &[String]) -> (String, String) {
    let mut padded: Vec<String> = args.iter().map(|a| a.trim().to_string()).collect();
    padded.extend(["", "", ""].map(String::from));
    let var = padded[0].clone();
    let candidates = m4args::words(&padded[1]);
    match macro_name {
        "AC_CHECK_PROG" => {
            let value = if padded[2].is_empty() { &padded[1] } else { &padded[2] };
            (var, value.clone())
        }
        "AC_PATH_PROGS_FEATURE_CHECK" => (
            format!("ac_cv_path_{var}"),
            candidates.last().cloned().unwrap_or_default(),
        ),
        "AC_CHECK_PROGS" | "AC_PATH_PROGS" | "AC_CHECK_TOOLS" => {
            (var, candidates.first().cloned().unwrap_or_else(|| padded[2].clone()))
        }
        _ => (var, padded[1].clone()),
    }
}

/// `provided_names` by namespace, as the rules keep them: a define and a substitution of one
/// name are two results (lib-link's probe defines HAVE_LIBSSL while `AC_SUBST([HAVE_LIBSSL])`
/// substitutes it), so one is not a second producer of the other.
pub fn produced_keys(call: &Call) -> IndexSet<(String, String)> {
    if call.fn_name == "checks.AC_SUBST" {
        return call
            .args
            .first()
            .map(|first| IndexSet::from([("subst".to_string(), py_str(first))]))
            .unwrap_or_default();
    }
    let mut out: IndexSet<(String, String)> = IndexSet::new();
    let named = call.kwargs.get("name").and_then(AttrValue::as_str);
    for name in provided_names(call) {
        let kind = if named == Some(name.as_str()) || name.contains("_cv_") {
            "cache"
        } else {
            "define"
        };
        out.insert((kind.to_string(), name.clone()));
        if kind == "define" && call.kwargs.get("subst") == Some(&AttrValue::Bool(true)) {
            out.insert(("subst".to_string(), name));
        }
    }
    out
}

/// The cache variables and defines a check produces.
pub fn provided_names(call: &Call) -> IndexSet<String> {
    let short = call.fn_name.rsplit('.').next().unwrap_or(&call.fn_name);
    let mut out: IndexSet<String> = IndexSet::new();
    let first = call.args.first();
    let first_str = first.and_then(AttrValue::as_str);
    if PLURAL_CHECKS.contains(&short)
        && let Some(AttrValue::List(names)) = first
    {
        for name in names {
            let name = py_str(name);
            out.insert(cache_var(short, &name));
            out.insert(define_of(short, &name));
        }
    } else if SUBJECT_CHECKS.contains(&short)
        && let Some(first) = first_str
    {
        out.insert(cache_var(short, first)); // the HAVE_* define only with `define =` (see the kwargs below)
    } else if (short == "AC_CHECK_SIZEOF" || short == "AC_CHECK_ALIGNOF")
        && let Some(first) = first_str
    {
        let kind = if short == "AC_CHECK_SIZEOF" {
            "sizeof"
        } else {
            "alignof"
        };
        out.insert(format!("ac_cv_{kind}_{}", cache_name(first)));
        out.insert(format!("{}_{}", kind.to_uppercase(), cache_name(first).to_uppercase()));
    } else if NAMED_CHECKS.contains(&short)
        && let Some(first) = first_str
    {
        out.insert(first.to_string());
    } else if short == "AC_CHECK_LIB" && call.args.len() >= 2 {
        let lib = cache_name(&py_str(&call.args[0]));
        out.insert(format!("ac_cv_lib_{lib}_{}", cache_name(&py_str(&call.args[1]))));
        out.insert(format!("HAVE_LIB{}", lib.to_uppercase()));
    } else if short == "AC_SEARCH_LIBS"
        && let Some(first) = first_str
    {
        out.insert(format!("ac_cv_search_{}", cache_name(first)));
    } else if short.starts_with("GL_CHECK_FUNCS_")
        && let Some(AttrValue::List(names)) = first
    {
        for name in names {
            let name = cache_name(&py_str(name));
            out.insert(format!("ac_cv_func_{name}"));
            out.insert(format!("HAVE_{}", name.to_uppercase()));
        }
    }
    if let Some(AttrValue::Str(name)) = call.kwargs.get("name") {
        out.insert(name.clone());
    }
    if let Some(AttrValue::Str(define)) = call.kwargs.get("define") {
        out.insert(define.clone());
    }
    out
}

/// The HAVE_* define autoconf's check macros make from a subject.
pub fn define_of(macro_name: &str, subject: &str) -> String {
    let base = macro_name.replace("_ONCE", "");
    let prefix = if base == "AC_CHECK_DECL" || base == "AC_CHECK_DECLS" {
        "HAVE_DECL_"
    } else {
        "HAVE_"
    };
    format!(
        "{prefix}{}",
        NON_IDENT_RE
            .replace_all(&subject.trim().replace('*', "P"), "_")
            .to_uppercase()
    )
}

/// The variables a `requires` entry or `condition` string refers to.
pub fn condition_names(expression: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for captures in CONDITION_NAME_RE.captures_iter(expression) {
        let name = &captures[1];
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Raw;
    use crate::markers;

    const T: &str = "\t";

    fn marker(kind: &str, fields: &[&str]) -> String {
        format!("#RCCAC{T}{kind}{T}{}", fields.join(T))
    }

    fn call(node_id: u64, macro_name: &str, args: &[&str], body: &str) -> Vec<String> {
        let mut lines = vec![marker(
            "CALL",
            &[&format!("id={node_id}"), &format!("macro={macro_name}")],
        )];
        for (index, arg) in args.iter().enumerate() {
            let mut parts = arg.split('\n');
            let first = parts.next().unwrap_or("");
            lines.push(marker(
                "ARG",
                &[&format!("id={node_id}"), &format!("n={}", index + 1), first],
            ));
            lines.extend(parts.map(|line| format!("#RCCAC|{line}")));
        }
        if !body.is_empty() {
            lines.push(body.to_string());
        }
        lines.push(marker(
            "ENDCALL",
            &[&format!("id={node_id}"), &format!("macro={macro_name}")],
        ));
        lines
    }

    /// The tree of `expect2.py`: one DEFUN holding every node shape the node helpers read.
    fn tree() -> Tree {
        let heredoc = "cat confdefs.h - <<_ACEOF >conftest.$ac_ext\nint\nmain (void)\n{\n  return 0;\n}\n_ACEOF\n";
        let mut lines = vec![
            "#! /bin/sh".to_string(),
            marker("BEGIN", &["id=1", "name=gl_FOO", "loc=m4/foo.m4:3"]),
        ];
        lines.extend(call(
            2,
            "AC_CACHE_CHECK",
            &["for x", "cache", "probe"],
            "if test ${pa_cv_x+y}; then :; fi\nif test ${other_cv+y}; then :; fi",
        ));
        lines.extend(call(
            3,
            "AC_CACHE_VAL",
            &["bison_cv_[]_AC_LANG_ABBREV[]_x", "probe"],
            "",
        ));
        lines.extend(call(
            4,
            "AC_CACHE_CHECK",
            &["for y", "ac_cv_$1", "probe"],
            "if test ${pa_cv_z+y}; then :; fi",
        ));
        lines.extend(call(
            5,
            "AC_CHECK_FUNC",
            &["tgetent", "have_tgetent=yes", "AC_MSG_RESULT([no]) have_tgetent=no"],
            "",
        ));
        lines.extend(call(
            6,
            "AC_CHECK_FUNC",
            &["strlcat", "AC_DEFINE([HAVE_STRLCAT], [1])", ""],
            "",
        ));
        lines.extend(call(7, "AC_CHECK_FUNCS", &["strlcat", "", "AC_LIBOBJ([strlcat])"], ""));
        lines.extend(call(
            8,
            "AC_CHECK_LIB",
            &["dl", "dlopen", "", "LIBS=\"$LIBS -ldl\""],
            "",
        ));
        lines.extend(call(9, "AC_SEARCH_LIBS", &["a b", "x", "y=1"], ""));
        lines.extend(call(
            10,
            "AC_COMPILE_IFELSE",
            &["AC_LANG_PROGRAM([[]], [[ ]])", "x=yes"],
            "",
        ));
        lines.extend(call(
            11,
            "AC_LINK_IFELSE",
            &["[[int main (void) { return 0; }]]", "x=yes"],
            heredoc,
        ));
        lines.extend(call(
            12,
            "AC_LINK_IFELSE",
            &["AC_LANG_SOURCE([[int x;]])", ""],
            "cat confdefs.h - <<_ACEOF >conftest.$ac_ext\nint x;\n_ACEOF\n",
        ));
        lines.extend(call(
            13,
            "AC_DEFINE",
            &["HAVE_FOO", "gl_MODULE_INDICATOR_CONDITION"],
            "printf \"%s\\n\" \"#define HAVE_FOO 1\" >>confdefs.h",
        ));
        lines.extend(call(
            14,
            "AC_DEFINE",
            &["HAVE_BAR"],
            "$as_echo \"#define HAVE_BAR\" >>confdefs.h",
        ));
        lines.extend(call(
            15,
            "AC_DEFINE",
            &["HAVE_BAZ", "\"str\""],
            "printf \"%s\\n\" \"#define HAVE_BAZ \\\"str\\\"\" >>confdefs.h",
        ));
        let mut outer = call(
            17,
            "AC_LINK_IFELSE",
            &["AC_LANG_PROGRAM([[#include <a.h>]], [[x]])", "", "y"],
            "",
        );
        outer.extend(call(
            18,
            "AC_LINK_IFELSE",
            &["AC_LANG_PROGRAM([[#include <b.h>]], [[x]])", "", "y"],
            "",
        ));
        outer.extend(call(19, "AC_COMPILE_IFELSE", &["p"], ""));
        lines.extend(call(
            16,
            "AC_CHECK_HEADER",
            &["foo.h", "", "AC_LINK_IFELSE(...)"],
            &outer.join("\n"),
        ));
        lines.extend(call(
            20,
            "AC_CACHE_CHECK",
            &["for sed", "ac_cv_path_SED", "x"],
            &call(21, "AC_PATH_PROG", &["SED", "sed"], "").join("\n"),
        ));
        lines.extend(call(
            22,
            "AC_REQUIRE",
            &["x"],
            &call(23, "AC_PATH_PROG", &["AWK", "awk"], "").join("\n"),
        ));
        lines.extend(call(24, "AC_CHECK_HEADER", &["foo.h", "", ""], ""));
        lines.extend(call(25, "AC_CHECK_HEADER", &["foo.h", "x=1", "AC_DEFINE([Y])"], ""));
        lines.extend(call(26, "AC_CHECK_DECL", &["x\ny", "x=1", ""], ""));
        lines.extend(call(27, "AC_COMPILE_IFELSE", &["[[]]", "x=yes"], ""));
        lines.extend(call(
            28,
            "AC_COMPILE_IFELSE",
            &["", "x=yes"],
            "cat confdefs.h - <<_ACEOF >conftest.$ac_ext\nint\nmain (void)\n{\n  ;\n  return 0;\n}\n_ACEOF\n",
        ));
        lines.extend(call(
            29,
            "AC_COMPILE_IFELSE",
            &["AC_LANG_PROGRAM([[int x;]], [[]])", "x=yes"],
            "",
        ));
        lines.push(marker("END", &["id=1", "name=gl_FOO"]));
        let tree = markers::parse(&(lines.join("\n") + "\n")).unwrap();
        assert_eq!(tree.warnings, Vec::<String>::new());
        tree
    }

    fn by_id(tree: &Tree, id: u64) -> NodeRef {
        tree.walk().into_iter().find(|node| tree[*node].id == id).unwrap()
    }

    fn sorted(names: IndexSet<String>) -> Vec<String> {
        let mut out: Vec<String> = names.into_iter().collect();
        out.sort();
        out
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn list(items: &[&str]) -> AttrValue {
        AttrValue::from(items.to_vec())
    }

    // ---- ported from tests/translate_test.py ----

    #[test]
    fn test_fold_define() {
        assert_eq!(
            fold_define("AC_DEFINE([HAVE_X], [1], [desc])").as_deref(),
            Some("HAVE_X")
        );
        assert_eq!(fold_define("AC_DEFINE([HAVE_X])").as_deref(), Some("HAVE_X"));
        assert_eq!(fold_define("AC_DEFINE([HAVE_X], [2])"), None);
        assert_eq!(fold_define("x=yes"), None);
    }

    #[test]
    fn test_action_defines_and_fatal_only() {
        assert_eq!(
            action_defines("AC_DEFINE([A], [2])\n AC_DEFINE([b_t], [__b], [desc])"),
            vec![
                ("A".to_string(), "2".to_string()),
                ("b_t".to_string(), "__b".to_string())
            ]
        );
        assert_eq!(action_defines("AC_DEFINE([A]) x=yes"), vec![]);
        assert_eq!(action_defines("x=yes"), vec![]);
        assert!(fatal_only("AC_MSG_ERROR([no])"));
        assert!(fatal_only(
            "if test \"$enable_x\" = yes; then\n AC_MSG_ERROR([no x])\n fi"
        ));
        assert!(!fatal_only("x=no\nAC_MSG_ERROR([no])"));
        assert!(!fatal_only(""));
    }

    #[test]
    fn test_default_from_help() {
        assert!(default_from_help(
            "AS_HELP_STRING([--disable-perl-regexp], [disable PCRE])"
        ));
        assert!(default_from_help("AS_HELP_STRING([--without-libiconv], [no iconv])"));
        assert!(!default_from_help(
            "AS_HELP_STRING([--enable-gcc-warnings], [warnings])"
        ));
        assert!(!default_from_help("AS_HELP_STRING([--with-foo=DIR], [foo])"));
        assert!(!default_from_help(""));
    }

    #[test]
    fn test_condition_names() {
        assert_eq!(condition_names("!SHLIB_STATUS==unsupported"), strs(&["SHLIB_STATUS"]));
        assert_eq!(condition_names("USE_NLS && !gt_val"), strs(&["USE_NLS", "gt_val"]));
        assert_eq!(
            condition_names("(a_cv_x || b_cv_y) && HAVE_Z!=no"),
            strs(&["a_cv_x", "b_cv_y", "HAVE_Z"])
        );
    }

    #[test]
    fn test_provided_names() {
        assert_eq!(
            sorted(provided_names(
                &Call::new("macros.AC_CHECK_HEADERS").arg(list(&["sys/wait.h", "dirent.h"]))
            )),
            strs(&[
                "HAVE_DIRENT_H",
                "HAVE_SYS_WAIT_H",
                "ac_cv_header_dirent_h",
                "ac_cv_header_sys_wait_h"
            ])
        );
        assert_eq!(
            sorted(provided_names(
                &Call::new("macros.AC_CHECK_DECLS").arg(list(&["alarm"]))
            )),
            strs(&["HAVE_DECL_ALARM", "ac_cv_have_decl_alarm"])
        );
        assert_eq!(
            sorted(provided_names(
                &Call::new("checks.AC_TRY_COMPILE")
                    .kwarg("name", "gl_cv_x")
                    .kwarg("define", "HAVE_X")
            )),
            strs(&["HAVE_X", "gl_cv_x"])
        );
        assert_eq!(
            sorted(provided_names(&Call::new("checks.AC_SUBST").arg("FOO_VAR").arg(7i64))),
            strs(&["FOO_VAR"])
        );
        assert_eq!(
            sorted(provided_names(
                &Call::new("checks.AC_CHECK_LIB").arg("dl").arg("dlopen")
            )),
            strs(&["HAVE_LIBDL", "ac_cv_lib_dl_dlopen"])
        );
    }

    #[test]
    fn test_produced_keys_keep_namespaces_apart() {
        let key = |kind: &str, name: &str| (kind.to_string(), name.to_string());
        let probe = Call::new("checks.AC_TRY_LINK")
            .kwarg("name", "ac_cv_libssl")
            .kwarg("code", "x")
            .kwarg("define", "HAVE_LIBSSL");
        let subst = Call::new("checks.AC_SUBST")
            .arg("HAVE_LIBSSL")
            .kwarg("condition", "ac_cv_libssl")
            .kwarg("if_true", "yes")
            .kwarg("if_false", "no");
        assert_eq!(
            produced_keys(&probe),
            IndexSet::from([key("cache", "ac_cv_libssl"), key("define", "HAVE_LIBSSL")])
        );
        assert_eq!(produced_keys(&subst), IndexSet::from([key("subst", "HAVE_LIBSSL")]));
        let dual = Call::new("checks.AC_CHECK_FUNC")
            .arg("openat")
            .kwarg("define", "HAVE_OPENAT")
            .kwarg("subst", true);
        assert_eq!(
            produced_keys(&dual),
            IndexSet::from([
                key("cache", "ac_cv_func_openat"),
                key("define", "HAVE_OPENAT"),
                key("subst", "HAVE_OPENAT")
            ])
        );
    }

    #[test]
    fn test_m4_cache_name() {
        // bison names one cache variable per language with m4: the C and C++ spellings.
        let name = "bison_cv_[]_AC_LANG_ABBREV[]_supports_posixly_correct";
        assert_eq!(m4_cache_name(name, "c"), "bison_cv_c_supports_posixly_correct");
        assert_eq!(m4_cache_name(name, "cpp"), "bison_cv_cxx_supports_posixly_correct");
        assert_eq!(
            m4_cache_name("ac_cv_[]_AC_LANG_PREFIX[]_works", "cpp"),
            "ac_cv_CXX_works"
        );
    }

    #[test]
    fn test_gl_add_prog_body() {
        let action = "{\n          if test -z \"$optional_bin_progs\"; then\n            optional_bin_progs=hostid\n          \
                      else\n            optional_bin_progs=\"$optional_bin_progs hostid\"\n          fi\n        }";
        assert_eq!(
            list_append_words(action),
            Some(("optional_bin_progs".to_string(), strs(&["hostid"])))
        );
    }

    #[test]
    fn test_plain_appends_and_other_actions() {
        assert_eq!(
            list_append_words("PROGS=\"$PROGS a b\"\nPROGS=\"$PROGS c\""),
            Some(("PROGS".to_string(), strs(&["a", "b", "c"])))
        );
        assert_eq!(list_append_words("PROGS=\"$PROGS a\"\nOTHER=1"), None);
        assert_eq!(list_append_words("AC_DEFINE([HAVE_X], [1])"), None);
        assert_eq!(list_append_words("LIBS=\"-lfoo $LIBS\""), None);
        assert_eq!(list_append_words("have_guile=yes"), None); // an ordinary assignment, not a list
    }

    #[test]
    fn test_value_option_parts() {
        // The module-level half of `test_value_option_becomes_a_string_flag_and_a_template_variable`.
        let optval = Value::reference(&format!("{}runtime_dir", df::OPTVAL_PREFIX));
        let given = Cond::flag("runtime_dir");
        let decisions = vec![
            df::Assignment {
                cond: given.clone(),
                value: optval.clone(),
                text: "PPPD_RUNTIME_DIR=\"$with_runtime_dir\"".to_string(),
            },
            df::Assignment {
                cond: df::neg(given.clone()),
                value: Value::lit("${runstatedir}/pppd"),
                text: "PPPD_RUNTIME_DIR=\"${runstatedir}/pppd\"".to_string(),
            },
        ];
        let parts = value_option_parts(&decisions).unwrap();
        assert_eq!(parts.0, "runtime_dir");
        assert_eq!(
            parts.1.iter().map(|d| d.text.clone()).collect::<Vec<_>>(),
            vec![decisions[1].text.clone()]
        );
        // Not that shape: the given arm assigns something else, or a platform is mixed in.
        let other = df::Assignment {
            cond: given.clone(),
            value: Value::lit("yes"),
            text: String::new(),
        };
        assert_eq!(value_option_parts(&[other, decisions[1].clone()]), None);
        let platform = df::Assignment {
            cond: df::conj([given, Cond::host_os(&["linux*"])]),
            value: optval,
            text: String::new(),
        };
        assert_eq!(value_option_parts(&[platform, decisions[1].clone()]), None);
    }

    #[test]
    fn test_default_tarname() {
        // The `default_tarname` assertions of `test_project_helpers`.
        assert_eq!(default_tarname("GNU M4"), "m4");
        assert_eq!(default_tarname("gzip"), "gzip");
        assert_eq!(default_tarname("GNU Libtool Plus"), "libtool-plus");
    }

    // ---- expectations produced by running the Python functions (py/expect.py) ----

    #[test]
    fn test_help_text() {
        assert_eq!(
            help_text("AS_HELP_STRING([--enable-x],\n   [turn   on\n  the x   feature])"),
            "turn on the x feature"
        );
        assert_eq!(help_text("  plain   text\n here "), "plain text here");
        assert_eq!(help_text("AC_HELP_STRING([--with-y], [y support])"), "y support");
        assert_eq!(help_text("AS_HELP_STRING([--with-y])"), "AS_HELP_STRING([--with-y])");
        assert_eq!(help_text(""), "");
    }

    #[test]
    fn test_assigned_names() {
        // `-DQUX=1` counts: the word boundary after `-` is one (Python's regex does the same).
        assert_eq!(
            sorted(assigned_names(
                "ac_cv_func_x=yes\nFOO=1 for BAR in a b; do read BAZ; done -DQUX=1 x_cv_y_cv_z=\"a\""
            )),
            strs(&["BAR", "BAZ", "DQUX", "FOO", "ac_cv_func_x", "x_cv_y_cv_z"])
        );
        assert!(assigned_names("").is_empty());
    }

    #[test]
    fn test_program() {
        assert_eq!(
            program("  #include <a.h>\n  int x;\n", "  return x;\n"),
            Call::new("utils.AC_LANG_PROGRAM")
                .arg(list(&["#include <a.h>", "int x;"]))
                .arg(list(&["return x;"]))
        );
        assert_eq!(
            program("\n\n    #ifdef X\n      int y;\n    #endif\n\n", ""),
            Call::new("utils.AC_LANG_PROGRAM")
                .arg(list(&["#ifdef X", "  int y;", "#endif"]))
                .arg(AttrValue::List(vec![]))
        );
    }

    #[test]
    fn test_block_lines_and_dedent() {
        assert_eq!(block_lines("\r\n  a\r\n\n    b  \n  \n"), strs(&["a", "", "  b"]));
        assert_eq!(block_lines(""), Vec::<String>::new());
        assert_eq!(block_lines("   \n\t\n"), Vec::<String>::new());
        assert_eq!(block_lines("x\n  y\nz"), strs(&["x", "  y", "z"]));
        assert_eq!(dedent(&["    a", "", "  b  ", "\t"]), strs(&["  a", "", "b", ""]));
        assert_eq!(dedent::<&str>(&[]), Vec::<String>::new());
    }

    #[test]
    fn test_fold_define_shell_forms() {
        let pair = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(
            fold_define("printf '%s\\n' \"#define HAVE_X 1\" >>confdefs.h").as_deref(),
            Some("HAVE_X")
        );
        assert_eq!(
            fold_define("$as_echo \"#define HAVE_Y\" >>confdefs.h").as_deref(),
            Some("HAVE_Y")
        );
        assert_eq!(fold_define("AC_DEFINE([HAVE_$x])"), None);
        assert_eq!(fold_define("AC_DEFINE([HAVE_X], [\"$y\"])"), None);
        assert_eq!(
            fold_define("AC_DEFINE([HAVE_X], [1]) dnl comment").as_deref(),
            Some("HAVE_X")
        );
        assert_eq!(
            action_define("printf '%s\\n' \"#define SIZEOF_INT 4\" >>confdefs.h"),
            pair("SIZEOF_INT", "4")
        );
        assert_eq!(action_define("printf '%s\\n' \"#define FOO(x) 1\" >>confdefs.h"), None);
        assert_eq!(
            action_define("AC_DEFINE([NAME], [\"str\"], [desc])"),
            pair("NAME", "\"str\"")
        );
        assert_eq!(action_define("x=yes"), None);
        assert_eq!(action_define(""), None);
    }

    #[test]
    fn test_list_append_words_shapes() {
        assert_eq!(
            list_append_words("PROGS=\"$PROGS a\";\nPROGS=b;"),
            Some(("PROGS".to_string(), strs(&["a", "b"])))
        );
        assert_eq!(
            list_append_words("{ if test -z \"${PROGS}\"; then PROGS=a; else PROGS=\"${PROGS} a\"; fi; }"),
            Some(("PROGS".to_string(), strs(&["a"])))
        );
    }

    #[test]
    fn test_pure_assignments() {
        assert!(pure_assignments("a=yes; b='x y'\nc=\"q\""));
        assert!(!pure_assignments("a=$x"));
        assert!(pure_assignments("AC_MSG_RESULT([ok]) a=1"));
        assert!(!pure_assignments(""));
        assert!(!pure_assignments("a=1 b=2"));
    }

    #[test]
    fn test_probe_needle() {
        assert_eq!(
            probe_needle("AC_LANG_PROGRAM([[#include <netdb.h>]], [[\n  struct hostent *h;]])"),
            "#include <netdb.h>"
        );
        assert_eq!(probe_needle("AC_LANG_SOURCE([int main(){}])"), "int main(){}");
        assert_eq!(probe_needle("AC_LANG_PROGRAM([[]], [[]])"), "");
        assert_eq!(
            probe_needle("[[int main (void) { return 0; }]]"),
            "int main (void) { return 0; }"
        );
        assert_eq!(
            probe_needle(
                "AC_LANG_PROGRAM([[\n#include <x.h>\n]], [[\nabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJ;]])"
            ),
            "#include <x.h>"
        );
        assert_eq!(probe_needle("AC_LANG_PROGRAM([[int]], [[ x = 1; ]])"), "x = 1;");
    }

    #[test]
    fn test_assignment_value_and_program_word() {
        assert_eq!(assignment_value("  X=\"a b\"  ", "X").as_deref(), Some("a b"));
        assert_eq!(assignment_value("X='a'", "X").as_deref(), Some("a"));
        assert_eq!(assignment_value("Y=1", "X"), None);
        assert_eq!(assignment_value("X=\n a\n", "X").as_deref(), Some("a"));
        assert_eq!(assignment_value("X.Y=\"a", "X.Y").as_deref(), Some("\"a"));
        assert_eq!(program_word("src/\"$p\"'$(EXEEXT)'"), "\"$p\"'");
        assert_eq!(program_word("'@<:@'"), "[");
        assert_eq!(program_word("a/b/c$EXEEXT"), "c");
    }

    #[test]
    fn test_action_subst_and_fatal_shapes() {
        let pair = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(action_subst("AC_SUBST([FOO], [bar])"), pair("FOO", "bar"));
        assert_eq!(action_subst("AC_SUBST([FOO], [$bar])"), None);
        assert_eq!(action_subst("FOO=\"bar\"\nAC_SUBST([FOO])"), pair("FOO", "bar"));
        assert_eq!(action_subst("FOO=bar AC_SUBST(BAR)"), None);
        assert_eq!(action_subst("AC_SUBST([FOO], [[a b]])"), pair("FOO", "a b"));
        assert!(fatal_only("AC_MSG_FAILURE([bad])\n"));
        assert!(fatal_only("if test x = y\nthen AC_MSG_ERROR([no]) fi"));
        assert!(!fatal_only("if test x = y; then AC_MSG_ERROR([no]); x=1; fi"));
        assert_eq!(
            action_defines("AC_DEFINE([A])"),
            vec![("A".to_string(), "1".to_string())]
        );
        assert_eq!(
            action_defines("AC_DEFINE([A], [ ])"),
            vec![("A".to_string(), "1".to_string())]
        );
        assert_eq!(action_defines("AC_DEFINE"), vec![]);
        assert_eq!(action_var(" x=yes "), Some("x".to_string()));
        assert_eq!(action_var("x=maybe"), None);
    }

    #[test]
    fn test_literal_slug_and_names() {
        assert_eq!(literal(" 42 "), Scalar::Int(42));
        assert_eq!(literal("-7"), Scalar::Int(-7));
        assert_eq!(literal("@<:@x@:>@"), Scalar::Str("[x]".to_string()));
        assert_eq!(literal("1.5"), Scalar::Str("1.5".to_string()));
        assert_eq!(literal("007"), Scalar::Int(7));
        assert_eq!(slug("  sys/wait.h "), "sys_wait_h");
        assert_eq!(slug("***"), "x");
        assert_eq!(slug("a--b__c"), "a_b__c");
        assert_eq!(
            cache_var("AC_CHECK_HEADERS_ONCE", " Sys/Wait.h "),
            "ac_cv_header_sys_wait_h"
        );
        assert_eq!(cache_var("AC_CHECK_TYPE", "struct foo *"), "ac_cv_type_struct_foo_p");
        assert_eq!(cache_var("AC_FOO", "X-Y"), "ac_cv_x_y");
        assert_eq!(define_of("AC_CHECK_DECLS_ONCE", "alarm"), "HAVE_DECL_ALARM");
        assert_eq!(define_of("AC_CHECK_TYPES", "struct foo *"), "HAVE_STRUCT_FOO_P");
        assert_eq!(
            ["gnu11", "GNU++17", "c99", "gnu", "iso9899:1999"].map(iso_standard),
            ["c11", "c++17", "c99", "c", "iso9899:1999"]
        );
        assert_eq!(cache_name(" char * "), "char_p");
        assert_eq!(shell_ident("stdckdint.h"), "STDCKDINT_H");
        assert_eq!(shell_ident("sys/wait-x.h"), "SYS_WAIT_X_H");
        assert_eq!(flag_bool_name(" gcc-warnings "), "gcc_warnings");
        assert_eq!(default_tarname("GNU Foo_Bar 1.0!"), "foo_bar-1-0-");
        assert_eq!(
            m4_cache_name("x_cv_[]_AC_LANG_ABBREV[]_y_AC_LANG_PREFIX", "objc"),
            "x_cv_objc_yOBJC"
        );
        assert_eq!(
            ["m4\\foo.m4", "a/b.c.h", "noext", "x.m4.in"].map(stem),
            ["foo", "b.c", "noext", "x.m4"]
        );
        assert_eq!(basename("a\\b/c.txt"), "c.txt");
    }

    #[test]
    fn test_check_key() {
        assert_eq!(
            check_key(&Call::new("macros.AC_CHECK_HEADERS").arg(AttrValue::List(vec![
                "sys/wait.h".into(),
                1i64.into(),
                "dirent.h".into()
            ]))),
            "AC_CHECK_HEADERS:sys_wait_h_dirent_h"
        );
        assert_eq!(
            check_key(&Call::new("checks.AC_CHECK_HEADER").arg("stdio.h")),
            "AC_CHECK_HEADER:stdio_h"
        );
        assert_eq!(
            check_key(&Call::new("checks.AC_TRY_COMPILE").kwarg("name", "gl_cv_x")),
            "AC_TRY_COMPILE:gl_cv_x"
        );
        assert_eq!(check_key(&Call::new("checks.AC_TRY_COMPILE")), "AC_TRY_COMPILE");
        assert_eq!(
            check_key(&Call::new("checks.AC_SUBST").arg("FOO").arg(7i64)),
            "AC_SUBST:FOO"
        );
        assert_eq!(check_key(&Call::new("checks.AC_DEFINE").arg(7i64)), "AC_DEFINE:7");
        assert_eq!(
            check_key(&Call::new("checks.AC_DEFINE").arg(AttrValue::List(vec!["a".into(), list(&["b"])]))),
            "AC_DEFINE:a"
        );
        assert_eq!(check_key(&Call::new("checks.AC_DEFINE").arg(true)), "AC_DEFINE:True");
        assert_eq!(
            check_key(&Call::new("checks.AC_DEFINE").arg(AttrValue::None)),
            "AC_DEFINE:None"
        );
    }

    #[test]
    fn test_shell_assigned_and_refs() {
        assert_eq!(
            sorted(shell_assigned(
                "X=1 -DY=2 --enable-z= $W=3 a.B=4 for Q in 1 2; do :; done\n  V=5; \"T\"=6 (U=7)"
            )),
            strs(&["Q", "U", "V", "X"])
        );
        let program = Call::new("utils.AC_LANG_PROGRAM")
            .arg(AttrValue::List(vec![
                "#include \"$srcdir/x.h\"".into(),
                Raw::new("$raw").into(),
            ]))
            .arg("${top_srcdir}/y $1 $$ x")
            .kwarg("k", "$ignored");
        assert_eq!(sorted(shell_refs(&program.into())), strs(&["srcdir", "top_srcdir"]));
        assert!(shell_refs(&7i64.into()).is_empty());
    }

    #[test]
    fn test_condition_names_shapes() {
        assert_eq!(
            condition_names(" a&&b || c  (d)!e==x"),
            strs(&["a", "b", "c", "d", "e"])
        );
        assert_eq!(condition_names("a a a"), strs(&["a"]));
        assert_eq!(condition_names("x1==y1 2z"), strs(&["x1"]));
    }

    #[test]
    fn test_program_lookup_value() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            program_lookup_value("AC_CHECK_PROG", &strs(&["VAR", " prog ", "found", "none"])),
            pair("VAR", "found")
        );
        assert_eq!(
            program_lookup_value("AC_CHECK_PROG", &strs(&["VAR", "prog"])),
            pair("VAR", "prog")
        );
        assert_eq!(
            program_lookup_value("AC_PATH_PROGS_FEATURE_CHECK", &strs(&["SED", "sed gsed"])),
            pair("ac_cv_path_SED", "gsed")
        );
        assert_eq!(
            program_lookup_value("AC_PATH_PROGS_FEATURE_CHECK", &strs(&["SED", ""])),
            pair("ac_cv_path_SED", "")
        );
        assert_eq!(
            program_lookup_value("AC_CHECK_PROGS", &strs(&["YACC", "bison byacc", "yacc"])),
            pair("YACC", "bison")
        );
        assert_eq!(
            program_lookup_value("AC_CHECK_PROGS", &strs(&["YACC", "", "yacc"])),
            pair("YACC", "yacc")
        );
        assert_eq!(
            program_lookup_value("AC_PATH_PROG", &strs(&["PERL", "perl"])),
            pair("PERL", "perl")
        );
        assert_eq!(program_lookup_value("AC_CHECK_TOOL", &[]), pair("", ""));
    }

    #[test]
    fn test_provided_names_shapes() {
        assert_eq!(
            sorted(provided_names(&Call::new("checks.AC_CHECK_SIZEOF").arg("long long"))),
            strs(&["SIZEOF_LONG_LONG", "ac_cv_sizeof_long_long"])
        );
        assert_eq!(
            sorted(provided_names(&Call::new("checks.AC_CHECK_ALIGNOF").arg("char *"))),
            strs(&["ALIGNOF_CHAR_P", "ac_cv_alignof_char_p"])
        );
        assert_eq!(
            sorted(provided_names(&Call::new("checks.AC_SEARCH_LIBS").arg("dlopen"))),
            strs(&["ac_cv_search_dlopen"])
        );
        assert_eq!(
            sorted(provided_names(
                &Call::new("gl_macros.GL_CHECK_FUNCS_ANDROID").arg(list(&["x", "y-z"]))
            )),
            strs(&["HAVE_X", "HAVE_Y_Z", "ac_cv_func_x", "ac_cv_func_y_z"])
        );
        assert_eq!(
            sorted(provided_names(&Call::new("checks.M4_VARIABLE").arg("V"))),
            strs(&["V"])
        );
        assert_eq!(
            sorted(provided_names(
                &Call::new("checks.AC_CHECK_HEADER")
                    .arg("x.h")
                    .kwarg("define", "HAVE_X")
                    .kwarg("name", 1i64)
            )),
            strs(&["HAVE_X", "ac_cv_header_x_h"])
        );
        assert!(produced_keys(&Call::new("checks.AC_SUBST")).is_empty());
        let mut keys: Vec<(String, String)> = produced_keys(
            &Call::new("checks.AC_CHECK_FUNC")
                .arg("f")
                .kwarg("name", "f_cv")
                .kwarg("subst", 1i64),
        )
        .into_iter()
        .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                ("cache".to_string(), "ac_cv_func_f".to_string()),
                ("cache".to_string(), "f_cv".to_string())
            ]
        );
    }

    #[test]
    fn test_strip_messages_and_self_reference() {
        assert_eq!(
            strip_messages(" AC_MSG_RESULT([yes]) x=1 dnl note\n AC_MSG_CHECKING(for x) y=2 AC_MSG_NOTICE([a(b)]) "),
            "x=1 \n  y=2 AC_MSG_NOTICE([a(b)])"
        );
        // BIND's `[AC_MSG_RESULT(no) AC_MSG_WARN([uname is not correctly supported])]`: no action.
        assert_eq!(
            strip_messages("AC_MSG_RESULT(no)\n\t AC_MSG_WARN([uname is not correctly supported])"),
            ""
        );
        assert_eq!(
            without_self_reference("\"$X\" a ${X} b $Xy \"${X}\"", "X"),
            "  a   b  y  "
        );
        assert_eq!(without_self_reference("$A.B", "A.B"), " ");
    }

    #[test]
    fn test_describe_and_when() {
        assert_eq!(describe(&Cond::TRUE), "always");
        assert_eq!(describe(&Cond::truthy("x")), "x");
        assert_eq!(describe(&df::neg(Cond::truthy("x"))), "!x");
        assert_eq!(describe(&Cond::unknown("?? t")), "?? t");
        assert_eq!(when("c", &Cond::TRUE), "c");
        assert_eq!(when("c", &Cond::truthy("x")), "c (when x)");
        assert_eq!(when("c", &df::neg(Cond::truthy("x"))), "c (when !x)");
    }

    #[test]
    fn test_define_value_probe_defines_and_remove() {
        assert_eq!(
            define_value(&Call::new("checks.AC_DEFINE").arg("N").arg("7")),
            Scalar::Int(7)
        );
        assert_eq!(
            define_value(&Call::new("checks.AC_DEFINE").arg("N").kwarg("value", "x")),
            Scalar::Str("x".to_string())
        );
        assert_eq!(define_value(&Call::new("checks.AC_DEFINE").arg("N")), Scalar::Int(1));
        assert_eq!(
            define_value(&Call::new("checks.AC_DEFINE").arg("N").arg(AttrValue::None)),
            Scalar::Int(1)
        );
        assert_eq!(
            define_value(&Call::new("checks.AC_DEFINE").arg("N").arg(3i64)),
            Scalar::Int(3)
        );
        let mut probe = Call::new("checks.AC_TRY_LINK").kwarg("name", "v").kwarg("define", "D");
        let mut items: Vec<CheckItem> = vec![
            Call::new("checks.AC_DEFINE")
                .arg("E")
                .arg("2")
                .kwarg("requires", vec!["v"])
                .into(),
            Call::new("checks.AC_DEFINE")
                .arg("F")
                .kwarg("requires", vec!["v", "w"])
                .into(),
            Raw::new("x").into(),
            Call::new("checks.AC_DEFINE")
                .arg("G")
                .arg(5i64)
                .kwarg("requires", vec!["v"])
                .into(),
        ];
        assert_eq!(
            probe_defines(&probe, &items, "v"),
            IndexMap::from([
                ("D".to_string(), Scalar::Int(1)),
                ("E".to_string(), Scalar::Int(2)),
                ("G".to_string(), Scalar::Int(5))
            ])
        );
        remove_define(&mut probe, &mut items, "D");
        assert_eq!(
            probe.kwargs,
            IndexMap::from([("name".to_string(), AttrValue::from("v"))])
        );
        assert_eq!(items.len(), 4);
        remove_define(&mut probe, &mut items, "G");
        let names: Vec<String> = items
            .iter()
            .map(|item| match item {
                CheckItem::Call(call) => call.args[0].as_str().unwrap().to_string(),
                CheckItem::Raw(_) => "raw".to_string(),
            })
            .collect();
        assert_eq!(names, strs(&["E", "F", "raw"]));
        remove_define(&mut probe, &mut items, "Z");
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn test_includes_arg_action_text_clone_and_same_call() {
        assert_eq!(
            includes_arg("[[#include <a.h>\n\n  @<:@x@:>@ ]]"),
            strs(&["[#include <a.h>", "[x] ]"])
        );
        let mut placeholders = vec![("AC_DEFINE".to_string(), "__RCCAC_NODE_1__".to_string())];
        assert_eq!(
            action_text("[AS_IF([test x = y], [AC_DEFINE([X])])] dnl c", &mut placeholders),
            "\nif test x = y; then\n__RCCAC_NODE_1__\n:\nfi\n "
        );
        let a = Call {
            fn_name: "a".to_string(),
            args: vec![1i64.into()],
            kwargs: IndexMap::from([("k".to_string(), 1i64.into())]),
            comments: vec!["c".to_string()],
            returns_list: false,
            from_decision: false,
        };
        let b = Call {
            comments: vec![],
            returns_list: true,
            ..a.clone()
        };
        assert!(same_call(&a, &b));
        let original = Call {
            returns_list: true,
            from_decision: true,
            ..a.clone()
        };
        let copy = clone(&original);
        assert_eq!(
            copy,
            Call {
                returns_list: true,
                from_decision: false,
                ..a.clone()
            }
        );
        let mut dest: Vec<CheckItem> = vec![];
        append_unique(&mut dest, a.clone());
        append_unique(&mut dest, b.clone());
        assert_eq!(dest.len(), 1);
    }

    #[test]
    fn test_last_wins() {
        let c = Cond::truthy("c");
        let o = Cond::truthy("o");
        let g = Cond::flag("m");
        let items = vec![(g, "a"), (c.clone(), "b"), (df::neg(c.clone()), "d"), (c.clone(), "e")];
        assert_eq!(
            last_wins(&items, |item| &item.0),
            vec![(df::neg(c.clone()), "d"), (c.clone(), "e")]
        );
        let two = vec![(c.clone(), "a"), (o.clone(), "b")];
        assert_eq!(last_wins(&two, |item| &item.0), two);
        assert_eq!(last_wins(&Vec::<(Cond, &str)>::new(), |item| &item.0), vec![]);
    }

    #[test]
    fn test_is_option_value_text() {
        assert!(is_option_value_text(&Value::lit("\"${with_x}\""), "x"));
        assert!(is_option_value_text(&Value::unknown(" $withval "), "x"));
        assert!(!is_option_value_text(&Value::probe("p"), "x"));
        assert!(!is_option_value_text(
            &Value::reference(&format!("{}y", df::OPTVAL_PREFIX)),
            "x"
        ));
        assert!(is_option_value_text(&Value::lit("$enable_x"), "x"));
        assert_eq!(value_option_parts(&[]), None);
        let one = df::Assignment {
            cond: Cond::truthy("a"),
            value: Value::lit("x"),
            text: String::new(),
        };
        assert_eq!(value_option_parts(&[one]), None);
        let absent = df::Assignment {
            cond: Cond::flag_value("x", "no"),
            value: Value::lit("d"),
            text: "t".to_string(),
        };
        let given = df::Assignment {
            cond: Cond::flag("x"),
            value: Value::lit("$with_x"),
            text: "u".to_string(),
        };
        assert_eq!(
            value_option_parts(&[absent.clone(), given.clone()]),
            Some(("x".to_string(), vec![absent.clone()]))
        );
        assert_eq!(value_option_parts(&[absent]), None);
        let probe = df::Assignment {
            cond: df::neg(Cond::flag("x")),
            value: Value::probe("p"),
            text: "t".to_string(),
        };
        assert_eq!(value_option_parts(&[given, probe]), None);
    }

    #[test]
    fn test_program_lines() {
        let call = Call::new("checks.AC_TRY_COMPILE")
            .kwarg("includes", list(&["#include <a.h>", "#include <b.h>"]))
            .kwarg("code", program("int x;", "return x;"));
        assert_eq!(
            program_lines(&call),
            strs(&["#include <a.h>", "#include <b.h>", "int x;", "return x;"])
        );
        let text = Call::new("checks.AC_TRY_COMPILE").kwarg("code", "a\nb");
        assert_eq!(program_lines(&text), strs(&["a", "b"]));
        assert_eq!(program_lines(&Call::new("checks.AC_TRY_COMPILE")), Vec::<String>::new());
    }

    // ---- node helpers (expectations from py/expect2.py over the same tree) ----

    #[test]
    fn test_cache_node_var() {
        let tree = tree();
        assert_eq!(cache_node_var(&tree, by_id(&tree, 2), "c"), "pa_cv_x");
        assert_eq!(cache_node_var(&tree, by_id(&tree, 3), "c"), "bison_cv_c_x");
        assert_eq!(cache_node_var(&tree, by_id(&tree, 3), "cpp"), "bison_cv_cxx_x");
        assert_eq!(cache_node_var(&tree, by_id(&tree, 4), "c"), "ac_cv_$1");
        assert_eq!(cache_node_var(&tree, by_id(&tree, 20), "c"), "ac_cv_path_SED");
    }

    #[test]
    fn test_action_probes() {
        let tree = tree();
        let node = |id: u64| by_id(&tree, id);
        assert_eq!(subject_cache(&tree, node(5)).as_deref(), Some("ac_cv_func_tgetent"));
        assert!(sees_through(&tree, node(5)));
        assert_eq!(
            action_probe_cache(&tree, node(5)).as_deref(),
            Some("ac_cv_func_tgetent")
        );
        assert_eq!(
            action_shell(&tree, node(5), false),
            "\nif test \"$ac_cv_func_tgetent\" = yes; then\nhave_tgetent=yes\nelse\nhave_tgetent=no\nfi\n"
        );
        assert_eq!(action_shell(&tree, node(5), true), "");
        assert_eq!(actions_key(&tree, node(5)), "actions:AC_CHECK_FUNC:tgetent");

        assert_eq!(subject_cache(&tree, node(6)).as_deref(), Some("ac_cv_func_strlcat"));
        assert!(!sees_through(&tree, node(6)));
        assert_eq!(action_probe_cache(&tree, node(6)), None);
        assert_eq!(action_shell(&tree, node(6), false), "");

        assert_eq!(subject_cache(&tree, node(7)).as_deref(), Some("ac_cv_func_strlcat"));
        assert!(!sees_through(&tree, node(7)));
        assert_eq!(action_probe_cache(&tree, node(7)), None);
        assert_eq!(actions_key(&tree, node(7)), "actions:AC_CHECK_FUNCS:strlcat");

        assert_eq!(subject_cache(&tree, node(8)).as_deref(), Some("ac_cv_lib_dl_dlopen"));
        assert!(!sees_through(&tree, node(8)));
        assert_eq!(
            action_probe_cache(&tree, node(8)).as_deref(),
            Some("ac_cv_lib_dl_dlopen")
        );
        assert_eq!(
            action_shell(&tree, node(8), false),
            "\nif test \"$ac_cv_lib_dl_dlopen\" = yes; then\n:\nelse\nLIBS=\"$LIBS -ldl\"\nfi\n"
        );
        assert_eq!(actions_key(&tree, node(8)), "actions:AC_CHECK_LIB:dl");

        assert_eq!(subject_cache(&tree, node(9)), None);
        assert!(!sees_through(&tree, node(9)));
        assert_eq!(action_probe_cache(&tree, node(9)), None);
        assert_eq!(actions_key(&tree, node(9)), "actions:AC_SEARCH_LIBS:a_b");

        assert_eq!(subject_cache(&tree, node(16)).as_deref(), Some("ac_cv_header_foo_h"));
        assert!(sees_through(&tree, node(16)));
        assert_eq!(action_probe_cache(&tree, node(16)), None);
        assert_eq!(action_shell(&tree, node(16), false), "");

        assert!(!sees_through(&tree, node(24)));
        assert!(sees_through(&tree, node(25)));
        assert_eq!(action_probe_cache(&tree, node(25)), None);
        assert_eq!(subject_cache(&tree, node(26)), None);
        assert!(!sees_through(&tree, node(26)));
        assert_eq!(actions_key(&tree, node(26)), "actions:AC_CHECK_DECL:x");
    }

    #[test]
    fn test_compiler_option_test() {
        let tree = tree();
        assert!(compiler_option_test(&tree, by_id(&tree, 10)));
        assert!(compiler_option_test(&tree, by_id(&tree, 11)));
        assert!(!compiler_option_test(&tree, by_id(&tree, 12)));
        assert!(compiler_option_test(&tree, by_id(&tree, 27)));
        assert!(compiler_option_test(&tree, by_id(&tree, 28)));
        assert!(!compiler_option_test(&tree, by_id(&tree, 29)));
    }

    #[test]
    fn test_expanded_define() {
        let tree = tree();
        let pair = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        assert_eq!(expanded_define(&tree, by_id(&tree, 13)), pair("HAVE_FOO", "1"));
        assert_eq!(expanded_define(&tree, by_id(&tree, 14)), pair("HAVE_BAR", "1"));
        assert_eq!(expanded_define(&tree, by_id(&tree, 15)), None);
        assert_eq!(expanded_define(&tree, by_id(&tree, 5)), None);
    }

    #[test]
    fn test_nested_probe_and_directly_in() {
        let tree = tree();
        let outer = by_id(&tree, 16);
        let nested = |name: &str, args: &[&str]| m4args::Call {
            name: name.to_string(),
            args: strs(args),
        };
        let id = |node: Option<NodeRef>| node.map(|n| tree[n].id);
        assert_eq!(
            id(nested_probe(
                &tree,
                outer,
                &nested("AC_LINK_IFELSE", &["AC_LANG_PROGRAM([[#include <a.h>]],[[x]])"])
            )),
            Some(17)
        );
        assert_eq!(
            id(nested_probe(
                &tree,
                outer,
                &nested("AC_LINK_IFELSE", &["AC_LANG_PROGRAM([[#include <zz.h>]],[[x]])"])
            )),
            Some(18)
        );
        assert_eq!(id(nested_probe(&tree, outer, &nested("AC_LINK_IFELSE", &[]))), Some(18));
        assert_eq!(
            id(nested_probe(&tree, outer, &nested("AC_COMPILE_IFELSE", &["q"]))),
            Some(19)
        );
        assert_eq!(id(nested_probe(&tree, outer, &nested("AC_RUN_IFELSE", &[]))), None);
        let root = by_id(&tree, 1);
        assert!(directly_in(&tree, by_id(&tree, 21), root));
        assert!(!directly_in(&tree, by_id(&tree, 23), root));
        assert!(!directly_in(&tree, by_id(&tree, 17), root));
        assert!(directly_in(&tree, by_id(&tree, 21), by_id(&tree, 20)));
        assert!(directly_in(&tree, by_id(&tree, 23), by_id(&tree, 22)));
        assert!(iter_texts(&tree, &tree[outer].items).is_empty());
        assert_eq!(iter_texts(&tree, &tree.items).len(), 10);
    }

    #[test]
    fn test_builtin_checks_table() {
        // The table as Python's `repr` prints it (py/expect3.py), entry by entry.
        let mut dump = format!("{}\n", BUILTIN_CHECKS.len());
        for (name, (calls, note)) in BUILTIN_CHECKS.iter() {
            dump.push_str(&format!("{name}\n"));
            for call in calls {
                dump.push_str(&format!("   {}\n", py_repr(&AttrValue::Call(Box::new(call.clone())))));
            }
            let note = note.map_or("None".to_string(), df::python_repr);
            dump.push_str(&format!("  note: {note}\n"));
        }
        assert_eq!(dump, EXPECTED_BUILTIN_CHECKS);
    }

    const EXPECTED_BUILTIN_CHECKS: &str = r##"14
AC_HEADER_DIRENT
   Call(fn='macros.AC_CHECK_HEADERS', args=[['dirent.h']], kwargs={}, comments=[], returns_list=True, from_decision=False)
  note: 'AC_HEADER_DIRENT: only dirent.h is probed (sys/ndir.h, sys/dir.h and ndir.h are pre-POSIX fallbacks GNU autoconf tries after it)'
AC_FUNC_GETPGRP
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_func_getpgrp_arg', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#include <unistd.h>'], ['getpgrp (0);']], kwargs={}, comments=[], returns_list=False, from_decision=False)}, comments=[], returns_list=False, from_decision=False)
   Call(fn='checks.AC_DEFINE', args=['GETPGRP_VOID', 1], kwargs={'requires': ['!ac_cv_func_getpgrp_arg']}, comments=[], returns_list=False, from_decision=False)
  note: "AC_FUNC_GETPGRP: ac_cv_func_getpgrp_arg is the compile test itself (GNU autoconf's ac_cv_func_getpgrp_void is its negation)"
AC_FUNC_STRCOLL
   Call(fn='macros.AC_CHECK_FUNCS', args=[['strcoll']], kwargs={}, comments=[], returns_list=True, from_decision=False)
  note: 'AC_FUNC_STRCOLL: the run-time test that strcoll orders correctly is assumed to pass'
AC_FUNC_VPRINTF
   Call(fn='macros.AC_CHECK_FUNCS', args=[['vprintf']], kwargs={}, comments=[], returns_list=True, from_decision=False)
  note: 'AC_FUNC_VPRINTF: HAVE_DOPRNT (the pre-ANSI fallback) is not probed'
AC_C_PROTOTYPES
   Call(fn='checks.AC_DEFINE', args=['PROTOTYPES', 1], kwargs={}, comments=[], returns_list=False, from_decision=False)
   Call(fn='checks.AC_DEFINE', args=['__PROTOTYPES', 1], kwargs={}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_C_CONST
  note: 'AC_C_CONST: `const` is only redefined for pre-ANSI compilers; nothing to emit'
AC_C_VOLATILE
  note: 'AC_C_VOLATILE: `volatile` is only redefined for pre-ANSI compilers; nothing to emit'
AC_C_STRINGIZE
   Call(fn='checks.AC_DEFINE', args=['HAVE_STRINGIZE', 1], kwargs={}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_TYPE_SIGNAL
   Call(fn='checks.AC_DEFINE', args=['RETSIGTYPE', 'void'], kwargs={}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_C_CHAR_UNSIGNED
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_c_char_unsigned', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[[], ['static int test_array[1 - 2 * !(((char) -1) > 0)];', 'test_array[0] = 0;', 'return test_array[0];']], kwargs={}, comments=[], returns_list=False, from_decision=False)}, comments=[], returns_list=False, from_decision=False)
  note: 'AC_C_CHAR_UNSIGNED: GNU autoconf defines __CHAR_UNSIGNED__ only for non-GCC compilers; the compilers Bazel drives predefine it where it applies'
AC_C_VARARRAYS
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_c_vararrays', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#ifdef __STDC_NO_VLA__', '#error no variable-length arrays', '#endif'], ['int n = 1;', 'char a[n];', 'a[0] = 0;', 'return a[0];']], kwargs={}, comments=[], returns_list=False, from_decision=False), 'define': 'HAVE_C_VARARRAYS'}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_HEADER_SYS_WAIT
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_header_sys_wait_h', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#include <sys/types.h>', '#include <sys/wait.h>', '#ifndef WEXITSTATUS', '# define WEXITSTATUS(stat_val) ((unsigned int) (stat_val) >> 8)', '#endif', '#ifndef WIFEXITED', '# define WIFEXITED(stat_val) (((stat_val) & 255) == 0)', '#endif'], ['int s;', 'wait (&s);', 's = WIFEXITED (s) ? WEXITSTATUS (s) : 1;']], kwargs={}, comments=[], returns_list=False, from_decision=False), 'define': 'HAVE_SYS_WAIT_H'}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_HEADER_TIME
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_header_time', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#include <sys/types.h>', '#include <sys/time.h>', '#include <time.h>'], ['struct tm *tp;', '(void) tp;']], kwargs={}, comments=[], returns_list=False, from_decision=False), 'define': 'TIME_WITH_SYS_TIME'}, comments=[], returns_list=False, from_decision=False)
  note: None
AC_HEADER_TIOCGWINSZ
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_sys_tiocgwinsz_in_termios_h', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#include <sys/types.h>', '#include <termios.h>', '#ifndef TIOCGWINSZ', '#error TIOCGWINSZ is not in termios.h', '#endif'], []], kwargs={}, comments=[], returns_list=False, from_decision=False)}, comments=[], returns_list=False, from_decision=False)
   Call(fn='checks.AC_TRY_COMPILE', args=[], kwargs={'name': 'ac_cv_sys_tiocgwinsz_in_sys_ioctl_h', 'code': Call(fn='utils.AC_LANG_PROGRAM', args=[['#include <sys/types.h>', '#include <sys/ioctl.h>', '#ifndef TIOCGWINSZ', '#error TIOCGWINSZ is not in sys/ioctl.h', '#endif'], []], kwargs={}, comments=[], returns_list=False, from_decision=False)}, comments=[], returns_list=False, from_decision=False)
   Call(fn='checks.AC_DEFINE', args=['GWINSZ_IN_SYS_IOCTL', 1], kwargs={'requires': ['!ac_cv_sys_tiocgwinsz_in_termios_h', 'ac_cv_sys_tiocgwinsz_in_sys_ioctl_h']}, comments=[], returns_list=False, from_decision=False)
  note: None
"##;
}
