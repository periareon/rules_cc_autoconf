//! Decisions the generator cannot make on its own, supplied up front.
//!
//! The converter never emits a TODO.  Where a construct has no mechanical translation (a
//! runtime probe without a cross-compiling guess, a value computed by a shell command, a macro
//! without a port...), it looks the construct up in a decisions file by a stable key.  A missing
//! decision is reported, the construct is left out of the output, and the key is added to the
//! decisions file with its context as comments and `UNDECIDED` as its value; nothing is guessed.
//! `UNDECIDED` is that placeholder and not an answer: a file that still holds one is rejected at
//! load, so every key gets an explicit decision (`IGNORE` when the construct is to stay out).
//! Regenerating with the same sources and the same decisions file reproduces the same output.
//!
//! The decisions file is Starlark, written in the vocabulary of the output and read with the
//! `starlark` module (never executed).  It defines the `decision` struct inline (`STRUCT`), so
//! that the words read as `decision.IGNORE`:
//!
//! ```text
//! """Decisions for foo 1.2."""
//!
//! decision = struct(UNDECIDED = "UNDECIDED", IGNORE = "IGNORE", ...)
//!
//! DECISIONS = {
//!     "probe:gzip_cv_underline": "no",
//!     "probe:my_cv_feature": select({"@platforms//os:windows": 0, "//conditions:default": 1}),
//!     "probe:my_cv_works": checks.AC_TRY_COMPILE(name = "my_cv_works", code = "int main(void) { return 0; }"),
//!     "variable:WARN_CFLAGS": decision.IGNORE,
//!     "macro:gl_FOO": "@rules_cc_autoconf//gnulib/m4/foo",
//!     "flag:gcc_warnings": False,
//! }
//! ```
//!
//! A value is a word of the struct (`decision.IGNORE`, `decision.ACCEPT`,
//! `decision.ACCEPT_PARTIAL`, `decision.ALWAYS`, `decision.NEVER`, `decision.MANUAL`; the bare
//! word is still read, for files written before the struct); a literal; a `select({...})` over
//! configuration labels; or `checks.*` / `macros.*` / `utils.*` calls exactly as they would
//! appear in `BUILD.bazel` (one call or a list of calls).  Which of these a key accepts depends
//! on its kind; see `FORMS`.

use std::path::Path;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::ir::{AttrValue, Call, Raw};
use crate::starlark::{self, BinOp, Constant, Expr, ExprKind, Stmt, StmtKind, UnaryOp, python_repr};

/// The words of the `decision` struct.
pub const WORDS: [&str; 7] = [
    "UNDECIDED",
    "IGNORE",
    "ACCEPT",
    "ACCEPT_PARTIAL",
    "ALWAYS",
    "NEVER",
    "MANUAL",
];
/// `decision.IGNORE`: the struct each decisions file defines inline (`STRUCT`).
pub const STRUCT_NAME: &str = "decision";

/// The one function of the struct: `decision.attrs(<attribute> = <value>, ...)`.
const ATTRS_NAME: &str = "attrs";

/// The attributes of the generated `autoconf` rule `decision.attrs()` may add to, and whether
/// each is a dict (a list otherwise).
pub const RULE_ATTRS: [(&str, bool); 8] = [
    ("deps", false),
    ("default_deps", false),
    ("cc_deps", false),
    ("copts", false),
    ("conlyopts", false),
    ("cxxopts", false),
    ("build_settings", true),
    ("template_vars", true),
];
/// The namespaces a call in a decision may come from.
pub const CALL_NAMESPACES: [&str; 3] = ["checks", "macros", "utils"];
/// The name of the table.
pub const VARIABLE_NAME: &str = "DECISIONS";
/// kind -> the decision for every key of that kind the table leaves undecided.
pub const DEFAULTS_NAME: &str = "DEFAULTS";
/// The migration guide.
pub const MIGRATION_GUIDE: &str = "https://periareon.github.io/rules_cc_autoconf/migration.html";

/// The words a decision of each kind may be (`normalize`); a kind absent here takes none.
pub const WORD_FORMS: &[(&str, &[&str])] = &[
    ("probe", &["IGNORE", "ACCEPT"]),
    ("variable", &["IGNORE", "ACCEPT_PARTIAL"]),
    ("guard", &["ALWAYS", "NEVER"]),
    ("macro", &["IGNORE"]),
    ("actions", &["IGNORE"]),
    ("flag", &["IGNORE", "NEVER"]),
    ("am_conditional", &["ALWAYS", "NEVER"]),
    ("src_condition", &["ALWAYS", "NEVER"]),
    ("define", &["IGNORE"]),
    ("check", &["IGNORE"]),
    ("subst", &["IGNORE"]),
    ("generated", &["IGNORE"]),
    ("cppflag", &["IGNORE"]),
    ("link", &["IGNORE"]),
    ("library", &["IGNORE"]),
    ("program", &["ALWAYS", "NEVER", "MANUAL"]),
    ("subdir", &["ALWAYS", "NEVER", "MANUAL"]),
    ("license", &["IGNORE"]),
];

/// What a decision of each kind may be, in the words of the file.
pub const FORMS: &[(&str, &str)] = &[
    (
        "probe",
        "decision.IGNORE | decision.ACCEPT | \"<value>\" | select({\"<label>\": \"<value>\", ...}) | \
         checks.AC_TRY_COMPILE(name = \"<cache variable>\", ...) | checks.AC_TRY_LINK(...) | [checks ...]",
    ),
    (
        "variable",
        "decision.IGNORE | decision.ACCEPT_PARTIAL | \"<value>\" | select({\"<label>\": \"<value>\", ...}) | \
         checks.AC_SUBST(\"<NAME>\", ..., condition = ..., if_true = ..., if_false = ...) | [checks ...] | \
         decision.attrs(deps = [\":<autoconf target>\"], build_settings = {...}, ...) (each value may be a \
         select())",
    ),
    (
        "guard",
        "decision.ALWAYS | decision.NEVER | [\"<cache variable>\", ...] (requires) | \
         select({\"<label>\": [\"<cache variable>\", ...]})",
    ),
    (
        "macro",
        "decision.IGNORE | \"<dep label>\" | checks.X(...) | [checks ...]",
    ),
    ("actions", "decision.IGNORE | checks.X(...) | [checks ...]"),
    (
        "flag",
        "decision.IGNORE | decision.NEVER (the build does not offer the option: as --without-x, no flag) | \
         True | False (the default of the bool_flag) | \"<value>\" (the default of a value option's string_flag)",
    ),
    (
        "am_conditional",
        "decision.ALWAYS | decision.NEVER | \":<config_setting>\" (sources go in that select arm)",
    ),
    (
        "src_condition",
        "decision.ALWAYS | decision.NEVER | \"<condition expression>\"",
    ),
    (
        "define",
        "decision.IGNORE (a define a dependency already provides) | <value> | select({\"<label>\": <value>}) (the \
         config header's line pinned to that value, over a port's result; never requested)",
    ),
    (
        "check",
        "decision.IGNORE (a check a dependency already provides; never requested)",
    ),
    (
        "subst",
        "decision.IGNORE (a substitution a dependency already provides; never requested)",
    ),
    (
        "generated",
        "decision.IGNORE | genrule(...) / run_binary(...) / <rule>(...) writing the file | \
         [\"load(...)\", <rule>(...)] | \":<target>\" (a rule of the hand-written BUILD.bazel writing it) | \
         decision.attrs(deps = [\":<library>\"]) (a cc_library providing it, with what it includes)",
    ),
    (
        "cppflag",
        "decision.IGNORE | \"<value>\" (the C token, e.g. \"\\\"so\\\"\")",
    ),
    (
        "link",
        "decision.IGNORE | \":<label>\" (a dep) | \"-l<name>\" (a linkopt)",
    ),
    (
        "library",
        "decision.IGNORE (a registry library configure probes for, built without; never requested)",
    ),
    (
        "program",
        "decision.ALWAYS | decision.NEVER | decision.MANUAL (defined, tags = [\"manual\"]) | \
         [\"@platforms//os:linux\", ...] (the platforms the program builds on, as target_compatible_with; never \
         requested)",
    ),
    (
        "subdir",
        "decision.ALWAYS | decision.NEVER (the sub-configure is not converted) | decision.MANUAL (its targets \
         defined with tags = [\"manual\"], as while undecided) | [\"<label>\", ...] (the configuration labels, \
         platform constraints or config_settings, the sub-configure's targets build under, as \
         target_compatible_with; one \"!<label>,<label>\" entry for everywhere but those)",
    ),
    (
        "license",
        "decision.IGNORE | \"<SPDX identifier>\" (the registry's package metadata: a license() over the \
         exported license file; requested when the text and the source headers do not settle it)",
    ),
    (
        "copts",
        "[\"<flag>\", ...] (compiler options every target of the package compiles with, after NO_WARNINGS; \
         never requested)",
    ),
    (
        "conlyopts",
        "[\"<flag>\", ...] (C-only compiler options every target of the package compiles with; never requested)",
    ),
    (
        "cxxopts",
        "[\"<flag>\", ...] (C++-only compiler options every target of the package compiles with; never requested)",
    ),
    (
        "standard",
        "\"<standard>\" as -std= spells it (\"gnu11\", \"c++17\"): the mode every target and check of the package \
         compiles in, per compiler family (/std: on MSVC and clang-cl), when the script pins none; never requested",
    ),
];

/// `FORMS[kind]`, when `kind` is a kind of decision.
pub fn form(kind: &str) -> Option<&'static str> {
    FORMS.iter().find(|(k, _)| *k == kind).map(|(_, form)| *form)
}

/// `WORD_FORMS[kind]`: the words `kind` takes; empty for a kind absent from the table.
pub fn word_forms(kind: &str) -> &'static [&'static str] {
    WORD_FORMS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, words)| *words)
        .unwrap_or(&[])
}

/// Every kind of decision, in `FORMS` order.
fn kinds() -> impl Iterator<Item = &'static str> {
    FORMS.iter().map(|(kind, _)| *kind)
}

/// A standard as `-std=` spells it: `gnu11`, `c99`, `c++17`, `gnu++2b`.
static STANDARD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(gnu|c)(\+\+)?[0-9][0-9a-z]*)$").expect("a valid pattern"));

static SPDX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Za-z0-9][A-Za-z0-9.+-]*)$").expect("a valid pattern"));

/// The decisions file is malformed or a decision has the wrong shape.
#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    /// The message Python's `DecisionError` carries.
    #[error("{0}")]
    Malformed(String),
    /// Reading or writing the file failed (Python lets the `OSError` through).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl DecisionError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        DecisionError::Malformed(message.into())
    }
}

/// One of the bare words (`IGNORE`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Word {
    /// The word, as `WORDS` spells it.
    pub name: String,
}

impl Word {
    /// The word `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// `select({label: value, ...})`.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// The arms, label to value, in file order.
    pub arms: IndexMap<String, DecisionValue>,
}

/// A rule call other than the check builders, kept as its source text (`genrule(...)`,
/// `run_binary(...)`): emitted verbatim into the BUILD file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Snippet {
    /// The call's source text.
    pub text: String,
}

/// A literal a probe, a variable or a define may be decided to: a string or a number.  A bool
/// is not one (`flag` alone takes a bool); `scalar` tells them apart.
///
/// NOTE(port): Python's `Scalar` also admits a `float`; the `starlark` module reads no float
/// literal (it arrives as an unsupported expression), so none is modelled here.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    /// A string.
    Str(String),
    /// An int.
    Int(i64),
}

/// What `value` reads from a decisions file: a literal, a word of the `decision` struct, a
/// `select()`, a `checks.X(...)` call, a rule call kept as its text, or a list or string-keyed
/// dict of these.  Closed: `normalize` reads each kind's shapes out of it and rejects the rest.
/// `Raw` never comes from the file; a table built in code may hold one, as the IR's call
/// arguments do.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionValue {
    /// A string literal.
    Str(String),
    /// An int literal.
    Int(i64),
    /// A bool literal (`flag` alone takes one).
    Bool(bool),
    /// A word of the `decision` struct.
    Word(Word),
    /// `select({...})`.
    Select(Select),
    /// A rule call kept as its source text.
    Snippet(Snippet),
    /// A `checks.X(...)` / `macros.X(...)` / `utils.X(...)` call.
    Call(Call),
    /// Verbatim Starlark text (never read from a file).
    Raw(Raw),
    /// `decision.attrs(deps = [...], build_settings = {...})`: what the answer adds to
    /// attributes of the generated rule, attribute -> a list, a dict, or a `select()` of them.
    Attrs(IndexMap<String, DecisionValue>),
    /// A list of values.
    List(Vec<DecisionValue>),
    /// A string-keyed dict of values.
    Dict(IndexMap<String, DecisionValue>),
}

/// What a request's context holds under one heading: a text (one comment line per line), a
/// list of texts or of blocks (a list per program), a mapping of sub-headings to these, or None
/// (skipped, as an empty text or container is).  `render_context` renders every kind.
#[derive(Debug, Clone, PartialEq)]
pub enum ContextValue {
    /// A text, one comment line per line.
    Str(String),
    /// Nothing (skipped at the top level, rendered as `None` inside a container).
    None,
    /// A list of texts or blocks.
    List(Vec<ContextValue>),
    /// Sub-headings to their values.
    Map(IndexMap<String, ContextValue>),
}

impl From<&str> for ContextValue {
    fn from(value: &str) -> Self {
        ContextValue::Str(value.to_string())
    }
}

impl From<String> for ContextValue {
    fn from(value: String) -> Self {
        ContextValue::Str(value)
    }
}

impl From<Option<String>> for ContextValue {
    fn from(value: Option<String>) -> Self {
        match value {
            Some(text) => ContextValue::Str(text),
            None => ContextValue::None,
        }
    }
}

impl From<Vec<ContextValue>> for ContextValue {
    fn from(value: Vec<ContextValue>) -> Self {
        ContextValue::List(value)
    }
}

impl From<Vec<String>> for ContextValue {
    fn from(value: Vec<String>) -> Self {
        ContextValue::List(value.into_iter().map(ContextValue::Str).collect())
    }
}

impl From<IndexMap<String, ContextValue>> for ContextValue {
    fn from(value: IndexMap<String, ContextValue>) -> Self {
        ContextValue::Map(value)
    }
}

/// A decision the converter needs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Request {
    /// The stable key, `<kind>:<identifier>`: what the decisions file names the construct by.
    pub key: String,
    /// The kind of decision asked for: a key of `FORMS`.
    pub kind: String,
    /// The target and source location the construct is at, for the skeleton's comment and the
    /// report.
    pub where_: String,
    /// Why the decision is asked, in one line (a condition's text may span several).
    pub summary: String,
    /// What the skeleton's comment block shows below the summary: program text, the
    /// cross-compiling arm, the list of decisions asked for...
    pub context: IndexMap<String, ContextValue>,
}

impl Request {
    /// A request without context.
    pub fn new(
        key: impl Into<String>,
        kind: impl Into<String>,
        where_: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            kind: kind.into(),
            where_: where_.into(),
            summary: summary.into(),
            context: IndexMap::new(),
        }
    }
}

/// One arm of a guard's `select({label: [...]})`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardArm {
    /// The cache variables the guarded checks require there; empty for an ALWAYS arm (no
    /// requirement).
    Requires(Vec<String>),
    /// A NEVER arm: the checks stay out of it (Python's `"never"`).
    Never,
}

impl GuardArm {
    /// The requires list, when the arm has one.
    pub fn requires(&self) -> Option<&[String]> {
        match self {
            GuardArm::Requires(items) => Some(items),
            GuardArm::Never => None,
        }
    }
}

/// A decision as the converter consumes it: `normalize`'s reading of a file value for its kind.
/// One shape is set per decision and the fields of the other shapes stay None; a word
/// (`IGNORE`, ...) is `word`, read through the boolean methods.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Decision {
    /// The kind the value was read for: a key of `FORMS`.
    pub kind: String,
    /// The decisions file key the value answers (`DEFAULTS[kind]` for a kind's default).
    pub key: String,
    /// The word the decision is, as `WORDS` spells it (`IGNORE`, `ACCEPT`, `ACCEPT_PARTIAL`,
    /// `ALWAYS`, `NEVER`); None when the decision is a value.
    pub word: Option<String>,
    /// probe, variable, define, cppflag: the one literal the construct takes.
    pub value: Option<Scalar>,
    /// probe, variable, define: `select({label: value})`, one literal per configuration label.
    pub values: Option<IndexMap<String, Scalar>>,
    /// probe, variable, macro, actions: the replacement checks, emitted as written.
    pub checks: Option<Vec<Call>>,
    /// probe: one `checks.AC_TRY_COMPILE(...)` standing for the probe, `name` set to its cache
    /// variable.
    pub try_compile: Option<Call>,
    /// probe: one `checks.AC_TRY_LINK(...)` standing for the probe, `name` set to its cache
    /// variable.
    pub try_link: Option<Call>,
    /// program: the platform labels the program builds on (`target_compatible_with`).
    pub platforms: Option<Vec<String>>,
    /// copts, conlyopts, cxxopts: the compiler options every target of the package compiles with.
    pub flags: Option<Vec<String>>,
    /// guard: the cache variables the guarded checks require.
    pub requires: Option<Vec<String>>,
    /// guard: `select({label: [...]})`, the requires list per configuration label; `[]` for an
    /// ALWAYS arm (no requirement there), `Never` for a NEVER arm (the checks stay out of it).
    pub arms: Option<IndexMap<String, GuardArm>>,
    /// am_conditional: the `config_setting` label whose select() arm the sources go in (`!label`
    /// for the complement, from `sources.invert_am_decision`).
    pub arm: Option<String>,
    /// macro, link: the label of the dependency that stands for the construct.
    pub dep: Option<String>,
    /// variable: `decision.attrs(...)`, what the answer adds to each attribute of the generated
    /// rule (a list, a dict, or a `select()` of them; `starlark` spells one).
    pub attrs: Option<IndexMap<String, DecisionValue>>,
    /// flag: the default of the `bool_flag`.
    pub default: Option<bool>,
    /// license: the SPDX identifier of the license file.
    pub spdx: Option<String>,
    /// src_condition: the condition expression the sources compile under.
    pub condition: Option<String>,
    /// generated: the target of the hand-written BUILD file that writes the file.
    pub label: Option<String>,
    /// generated: the rule call writing the file, as its source text.
    pub rule: Option<String>,
    /// generated: the `load(...)` lines the rule needs, with `rule`.
    pub loads: Option<Vec<String>>,
    /// link: the `-l` option the program links with.
    pub linkopt: Option<String>,
}

impl Decision {
    /// A decision of `kind` for `key` with no shape set yet.
    pub fn new(kind: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            key: key.into(),
            ..Default::default()
        }
    }

    /// `decision.IGNORE`: leave the construct out for good.
    pub fn ignore(&self) -> bool {
        self.word.as_deref() == Some("IGNORE")
    }

    /// `decision.ACCEPT`: keep the converter's own translation of the probe.
    pub fn accept(&self) -> bool {
        self.word.as_deref() == Some("ACCEPT")
    }

    /// `decision.ACCEPT_PARTIAL`: keep the assignments the converter could follow, drop the rest.
    pub fn accept_partial(&self) -> bool {
        self.word.as_deref() == Some("ACCEPT_PARTIAL")
    }

    /// `decision.ALWAYS`: the guarded checks or sources always apply.
    pub fn always(&self) -> bool {
        self.word.as_deref() == Some("ALWAYS")
    }

    /// `decision.NEVER`: the guarded checks or sources never apply.
    pub fn never(&self) -> bool {
        self.word.as_deref() == Some("NEVER")
    }

    /// `decision.MANUAL` (program, subdir): the targets are defined with `tags = ["manual"]`, out
    /// of `//...`, where configure builds them only when a probe holds that no configuration
    /// expresses.
    pub fn manual(&self) -> bool {
        self.word.as_deref() == Some("MANUAL")
    }
}

// -- reading the file ---------------------------------------------------------

/// The table, its dict node and the defaults, as `parse` reads them.
type Parsed = (
    IndexMap<String, DecisionValue>,
    Option<Expr>,
    IndexMap<String, DecisionValue>,
);

/// The name a single-target assignment (`X = ...`) binds; None for any other statement.
fn assigned_name(statement: &Stmt) -> Option<&str> {
    match &statement.kind {
        StmtKind::Assign { targets, .. } if targets.len() == 1 => targets[0].as_name(),
        _ => None,
    }
}

static PARSE_ERROR_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-->\s*<string>:(\d+):").expect("a valid pattern"));

/// `source:lineno: msg` for a parse failure, as Python formats a `SyntaxError`.
///
/// NOTE(port): the message is `starlark_syntax`'s, not CPython's (`invalid syntax`, ...); the
/// line is read back out of its rendering.
fn syntax_error(source: &str, error: &starlark::SyntaxError) -> DecisionError {
    let text = &error.0;
    let message = text
        .lines()
        .next()
        .unwrap_or("")
        .trim_start_matches("error: ")
        .to_string();
    match PARSE_ERROR_LINE_RE.captures(text) {
        Some(captures) => DecisionError::new(format!("{source}:{}: {message}", &captures[1])),
        None => DecisionError::new(format!("{source}: {message}")),
    }
}

/// The items of a dict node.
fn dict_items(node: &Expr) -> &[(Expr, Expr)] {
    match &node.kind {
        ExprKind::Dict(items) => items,
        _ => &[],
    }
}

/// `node.keys` as Python has them for a dict node.
fn dict_keys(node: &Expr) -> impl Iterator<Item = &Expr> {
    dict_items(node).iter().map(|(key, _)| key)
}

/// The statement is a docstring (any constant expression statement).
fn is_docstring(statement: &Stmt) -> bool {
    matches!(
        &statement.kind,
        StmtKind::Expr(Expr {
            kind: ExprKind::Constant(_),
            ..
        })
    )
}

/// The statement is a `load(...)` line.
fn is_load(statement: &Stmt) -> bool {
    match &statement.kind {
        StmtKind::Load { .. } => true,
        StmtKind::Expr(expr) => matches!(expr.as_call(), Some((func, _, _)) if func.as_name() == Some("load")),
        _ => false,
    }
}

/// The `DECISIONS` table of a decisions file, its AST node, and the `DEFAULTS` by kind.
fn parse(text: &str, source: &str) -> Result<Parsed, DecisionError> {
    let module = starlark::parse(text).map_err(|error| syntax_error(source, &error))?;
    let mut table: IndexMap<String, DecisionValue> = IndexMap::new();
    let mut node: Option<Expr> = None;
    let mut defaults: IndexMap<String, DecisionValue> = IndexMap::new();
    for statement in &module.body {
        if is_docstring(statement) {
            continue; // docstring
        }
        if is_load(statement) {
            continue; // load() lines are for readers and buildifier
        }
        let assigned = assigned_name(statement);
        if assigned == Some(STRUCT_NAME) {
            continue; // `decision = struct(...)`: the words, spelled out for the reader
        }
        if assigned == Some(DEFAULTS_NAME) {
            let StmtKind::Assign { value: dict, .. } = &statement.kind else {
                unreachable!("assigned_name found an assignment")
            };
            if !matches!(dict.kind, ExprKind::Dict(_)) {
                return Err(DecisionError::new(format!(
                    "{source}:{}: {DEFAULTS_NAME} must be a dict literal",
                    statement.pos.lineno
                )));
            }
            for (key_node, value_node) in dict_items(dict) {
                let kind = match key_node.as_str() {
                    Some(kind) if form(kind).is_some() => kind,
                    _ => {
                        return Err(DecisionError::new(format!(
                            "{source}:{}: {DEFAULTS_NAME} keys are decision kinds ({})",
                            value_node.pos.lineno,
                            kinds().collect::<Vec<_>>().join(", ")
                        )));
                    }
                };
                let mut value = value(value_node, source, Some(text))?;
                if matches!(&value, DecisionValue::Word(word) if word.name == "UNDECIDED") {
                    return Err(DecisionError::new(format!(
                        "{source}:{}: a default cannot be UNDECIDED",
                        value_node.pos.lineno
                    )));
                }
                // the shape check, as for a key
                normalize(kind, &format!("{DEFAULTS_NAME}[{}]", python_repr(kind)), &mut value)?;
                defaults.insert(kind.to_string(), value);
            }
            continue;
        }
        if assigned == Some(VARIABLE_NAME) {
            let StmtKind::Assign { value: dict, .. } = &statement.kind else {
                unreachable!("assigned_name found an assignment")
            };
            if !matches!(dict.kind, ExprKind::Dict(_)) {
                return Err(DecisionError::new(format!(
                    "{source}:{}: {VARIABLE_NAME} must be a dict literal",
                    statement.pos.lineno
                )));
            }
            for (key_node, value_node) in dict_items(dict) {
                let Some(key) = key_node.as_str() else {
                    return Err(DecisionError::new(format!(
                        "{source}:{}: keys must be string literals",
                        value_node.pos.lineno
                    )));
                };
                if table.contains_key(key) {
                    return Err(DecisionError::new(format!(
                        "{source}:{}: duplicate key {}",
                        key_node.pos.lineno,
                        python_repr(key)
                    )));
                }
                table.insert(key.to_string(), value(value_node, source, Some(text))?);
            }
            node = Some(dict.clone());
            continue;
        }
        return Err(DecisionError::new(format!(
            "{source}:{}: only a docstring, load() lines, `{STRUCT_NAME} = struct(...)`, \
             `{DEFAULTS_NAME} = {{...}}` and `{VARIABLE_NAME} = {{...}}` are allowed",
            statement.pos.lineno
        )));
    }
    Ok((table, node, defaults))
}

/// `UNDECIDED` is the placeholder the skeleton writes for a key the converter asked about, not
/// an answer: a file that still holds one is rejected, naming the keys, so that every question
/// gets an explicit decision rather than a silent omission or a default.
fn reject_undecided(
    table: &IndexMap<String, DecisionValue>,
    node: Option<&Expr>,
    source: &str,
) -> Result<(), DecisionError> {
    let undecided: Vec<&str> = table
        .iter()
        .filter(|(_, value)| matches!(value, DecisionValue::Word(word) if word.name == "UNDECIDED"))
        .map(|(key, _)| key.as_str())
        .collect();
    if undecided.is_empty() {
        return Ok(());
    }
    let mut lines: IndexMap<&str, usize> = IndexMap::new();
    if let Some(node) = node {
        for key in dict_keys(node) {
            if let Some(name) = key.as_str() {
                lines.insert(name, key.pos.lineno);
            }
        }
    }
    let where_ = match lines.get(undecided[0]) {
        Some(lineno) => format!("{source}:{lineno}"),
        None => source.to_string(),
    };
    let count = format!(
        "{} {}",
        undecided.len(),
        if undecided.len() == 1 {
            "entry is"
        } else {
            "entries are"
        }
    );
    let shown = format!(
        "{}{}",
        undecided[..undecided.len().min(6)].join(", "),
        if undecided.len() > 6 { ", ..." } else { "" }
    );
    Err(DecisionError::new(format!(
        "{where_}: {count} still {STRUCT_NAME}.UNDECIDED ({shown}); that is the placeholder the \
         converter writes, not an answer: decide each ({STRUCT_NAME}.IGNORE leaves the construct out) \
         and run again"
    )))
}

/// The attributes `decision.attrs()` takes, for a message.
fn rule_attrs() -> String {
    RULE_ATTRS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
}

/// A value `decision.attrs()` adds to a dict (`is_dict`) or list attribute: a dict or list of
/// strings, one string as a list of it, or a `select()` whose every arm is one of these; None
/// for any other value.
fn attr_addition(value: DecisionValue, is_dict: bool) -> Option<DecisionValue> {
    let strings = |items: &[DecisionValue]| items.iter().all(|item| matches!(item, DecisionValue::Str(_)));
    match value {
        DecisionValue::Str(text) if !is_dict => Some(DecisionValue::List(vec![DecisionValue::Str(text)])),
        DecisionValue::List(items) if !is_dict && strings(&items) => Some(DecisionValue::List(items)),
        DecisionValue::Dict(items) if is_dict && items.values().all(|item| matches!(item, DecisionValue::Str(_))) => {
            Some(DecisionValue::Dict(items))
        }
        DecisionValue::Select(select) => {
            let mut arms = IndexMap::new();
            for (label, arm) in select.arms {
                if matches!(arm, DecisionValue::Select(_)) {
                    return None;
                }
                arms.insert(label, attr_addition(arm, is_dict)?);
            }
            Some(DecisionValue::Select(Select { arms }))
        }
        _ => None,
    }
}

/// A `decision.attrs()` value as Starlark: a list or dict of strings, or a `select()` of them.
pub fn starlark(value: &DecisionValue) -> String {
    let quote = crate::emit::quote;
    match value {
        DecisionValue::Str(text) => quote(text),
        DecisionValue::List(items) => format!("[{}]", items.iter().map(starlark).collect::<Vec<_>>().join(", ")),
        DecisionValue::Dict(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, item)| format!("{}: {}", quote(key), starlark(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        DecisionValue::Select(select) => format!(
            "select({{{}}})",
            select
                .arms
                .iter()
                .map(|(label, arm)| format!("{}: {}", quote(label), starlark(arm)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => repr(other),
    }
}

/// The strings of a `decision.attrs()` value: a list's items, a dict's keys, over every arm of a select.
pub fn attr_strings(value: &DecisionValue) -> Vec<&str> {
    match value {
        DecisionValue::Str(text) => vec![text.as_str()],
        DecisionValue::List(items) => items.iter().flat_map(attr_strings).collect(),
        DecisionValue::Dict(items) => items.keys().map(String::as_str).collect(),
        DecisionValue::Select(select) => select.arms.values().flat_map(attr_strings).collect(),
        _ => Vec::new(),
    }
}

/// A decision value as a call's argument: a Starlark value.  A word, a `select()` or a rule call
/// has no place inside `checks.X(...)` (the emitter renders none of them) and is an error.
fn attr_value(value: DecisionValue, where_: &str) -> Result<AttrValue, DecisionError> {
    match value {
        DecisionValue::Word(_) | DecisionValue::Select(_) | DecisionValue::Snippet(_) | DecisionValue::Attrs(_) => {
            Err(DecisionError::new(format!(
                "{where_}: only strings, ints, bools, lists, dicts and nested calls are allowed inside a call"
            )))
        }
        DecisionValue::Str(text) => Ok(AttrValue::Str(text)),
        DecisionValue::Int(number) => Ok(AttrValue::Int(number)),
        DecisionValue::Bool(flag) => Ok(AttrValue::Bool(flag)),
        DecisionValue::Call(call) => Ok(AttrValue::Call(Box::new(call))),
        DecisionValue::Raw(raw) => Ok(AttrValue::Raw(raw)),
        DecisionValue::Dict(items) => Ok(AttrValue::Dict(
            items
                .into_iter()
                .map(|(key, item)| Ok((key, attr_value(item, where_)?)))
                .collect::<Result<IndexMap<_, _>, DecisionError>>()?,
        )),
        DecisionValue::List(items) => Ok(AttrValue::List(
            items
                .into_iter()
                .map(|item| attr_value(item, where_))
                .collect::<Result<Vec<_>, _>>()?,
        )),
    }
}

/// A dict literal's items; the keys must be string literals.
fn dict(node: &Expr, source: &str, text: Option<&str>) -> Result<IndexMap<String, DecisionValue>, DecisionError> {
    let mut out = IndexMap::new();
    for (key_node, value_node) in dict_items(node) {
        let Some(key) = key_node.as_str() else {
            return Err(DecisionError::new(format!(
                "{source}:{}: dict keys must be string literals",
                node.pos.lineno
            )));
        };
        out.insert(key.to_string(), value(value_node, source, text)?);
    }
    Ok(out)
}

/// The Python `ast` class name of an expression, for the `unsupported expression` message.
///
/// NOTE(port): the `starlark` module folds subscripts, comprehensions, lambdas, f-strings and
/// float and bytes literals into `Other`; Python names each (`Subscript`, `Constant`, ...).
fn python_type_name(node: &Expr) -> &'static str {
    match &node.kind {
        ExprKind::Constant(_) => "Constant",
        ExprKind::Name(_) => "Name",
        ExprKind::Attribute { .. } => "Attribute",
        ExprKind::Call { .. } => "Call",
        ExprKind::List(_) => "List",
        ExprKind::Tuple(_) => "Tuple",
        ExprKind::Dict(_) => "Dict",
        ExprKind::UnaryOp { .. } => "UnaryOp",
        ExprKind::BinOp { .. } => "BinOp",
        ExprKind::ListComp(_) => "ListComp",
        ExprKind::Other(_) => "Other",
    }
}

/// A decision value from its AST: literal, Word, Select, Call, Snippet, list or dict.
fn value(node: &Expr, source: &str, text: Option<&str>) -> Result<DecisionValue, DecisionError> {
    let where_ = format!("{source}:{}", node.pos.lineno);
    let words = WORDS.join(", ");
    match &node.kind {
        ExprKind::Constant(Constant::None) => {
            return Err(DecisionError::new(format!("{where_}: None is not a decision")));
        }
        ExprKind::Constant(Constant::Str(text)) => return Ok(DecisionValue::Str(text.clone())),
        ExprKind::Constant(Constant::Int(number)) => return Ok(DecisionValue::Int(*number)),
        ExprKind::Constant(Constant::Bool(flag)) => return Ok(DecisionValue::Bool(*flag)), // a bool is an int
        ExprKind::UnaryOp {
            op: UnaryOp::USub,
            operand,
        } => match &operand.kind {
            ExprKind::Constant(Constant::Int(number)) => return Ok(DecisionValue::Int(-number)),
            // `-True` is `-1` to Python: a bool is an int.
            ExprKind::Constant(Constant::Bool(flag)) => return Ok(DecisionValue::Int(-i64::from(*flag))),
            _ => {}
        },
        ExprKind::Attribute { value, attr } if value.as_name() == Some(STRUCT_NAME) => {
            if WORDS.contains(&attr.as_str()) {
                return Ok(DecisionValue::Word(Word::new(attr)));
            }
            return Err(DecisionError::new(format!(
                "{where_}: {STRUCT_NAME} has no {} (one of {words})",
                python_repr(attr)
            )));
        }
        ExprKind::Name(name) => {
            if WORDS.contains(&name.as_str()) {
                // the bare word, as files written before the `decision` struct have it
                return Ok(DecisionValue::Word(Word::new(name)));
            }
            return Err(DecisionError::new(format!(
                "{where_}: unknown name {} (expected {STRUCT_NAME}.X, X one of {words})",
                python_repr(name)
            )));
        }
        ExprKind::List(items) | ExprKind::Tuple(items) => {
            return Ok(DecisionValue::List(
                items
                    .iter()
                    .map(|item| value(item, source, text))
                    .collect::<Result<Vec<_>, _>>()?,
            ));
        }
        ExprKind::Dict(_) => return Ok(DecisionValue::Dict(dict(node, source, text)?)),
        ExprKind::BinOp {
            left,
            op: BinOp::Add,
            right,
        } => {
            let (left, right) = (value(left, source, text)?, value(right, source, text)?);
            let mut items = match left {
                DecisionValue::List(items) => items,
                other => vec![other],
            };
            match right {
                DecisionValue::List(more) => items.extend(more),
                other => items.push(other),
            }
            return Ok(DecisionValue::List(items));
        }
        ExprKind::Call { func, args, keywords } => {
            if func.as_name() == Some("select") {
                if args.len() != 1 || !keywords.is_empty() || !matches!(args[0].kind, ExprKind::Dict(_)) {
                    return Err(DecisionError::new(format!("{where_}: select() takes one dict literal")));
                }
                return Ok(DecisionValue::Select(Select {
                    arms: dict(&args[0], source, text)?,
                }));
            }
            if let ExprKind::Attribute { value: namespace, attr } = &func.kind
                && namespace.as_name() == Some(STRUCT_NAME)
            {
                if attr != ATTRS_NAME {
                    return Err(DecisionError::new(format!(
                        "{where_}: {STRUCT_NAME} has no function {} (only {ATTRS_NAME})",
                        python_repr(attr)
                    )));
                }
                if !args.is_empty() || keywords.is_empty() {
                    return Err(DecisionError::new(format!(
                        "{where_}: {STRUCT_NAME}.{ATTRS_NAME}() takes <attribute> = <value> arguments ({})",
                        rule_attrs()
                    )));
                }
                let mut attrs: IndexMap<String, DecisionValue> = IndexMap::new();
                for keyword in keywords {
                    let Some(name) = &keyword.arg else {
                        return Err(DecisionError::new(format!("{where_}: **kwargs are not allowed")));
                    };
                    let Some(&(_, is_dict)) = RULE_ATTRS.iter().find(|(known, _)| known == name) else {
                        return Err(DecisionError::new(format!(
                            "{where_}: {STRUCT_NAME}.{ATTRS_NAME}() cannot add to {} (one of {})",
                            python_repr(name),
                            rule_attrs()
                        )));
                    };
                    let Some(addition) = attr_addition(value(&keyword.value, source, text)?, is_dict) else {
                        return Err(DecisionError::new(format!(
                            "{where_}: {name} is a {kind}: {STRUCT_NAME}.{ATTRS_NAME}({name} = ...) takes {form}, or \
                             a select() of them",
                            kind = if is_dict { "dict" } else { "list" },
                            form = if is_dict {
                                "a dict of strings"
                            } else {
                                "a list of strings (or one string)"
                            },
                        )));
                    };
                    attrs.insert(name.clone(), addition);
                }
                return Ok(DecisionValue::Attrs(attrs));
            }
            if let ExprKind::Attribute { value: namespace, attr } = &func.kind
                && let Some(namespace) = namespace.as_name()
                && CALL_NAMESPACES.contains(&namespace)
            {
                let fn_name = format!("{namespace}.{attr}");
                let args = args
                    .iter()
                    .map(|a| attr_value(value(a, source, text)?, &where_))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
                for keyword in keywords {
                    let Some(arg) = &keyword.arg else {
                        return Err(DecisionError::new(format!("{where_}: **kwargs are not allowed")));
                    };
                    kwargs.insert(arg.clone(), attr_value(value(&keyword.value, source, text)?, &where_)?);
                }
                return Ok(DecisionValue::Call(Call {
                    fn_name,
                    args,
                    kwargs,
                    comments: Vec::new(),
                    returns_list: namespace == "macros",
                    from_decision: true,
                }));
            }
            if func.as_name().is_some()
                && let Some(text) = text
                && let Some(segment) = starlark::get_source_segment(text, node.pos)
                && !segment.is_empty()
            {
                // a rule of the user's choosing (generated files)
                return Ok(DecisionValue::Snippet(Snippet {
                    text: segment.to_string(),
                }));
            }
            return Err(DecisionError::new(format!(
                "{where_}: only select(...), {}.X(...) and rule calls are allowed",
                CALL_NAMESPACES.join("/")
            )));
        }
        _ => {}
    }
    Err(DecisionError::new(format!(
        "{where_}: unsupported expression ({})",
        python_type_name(node)
    )))
}

// -- what a value means for each kind ----------------------------------------

/// The literal a probe, a variable or a define may take: a string or a number, not a bool (an
/// int to Python, a `flag` decision to the file); None for any other value.
fn scalar(value: &DecisionValue) -> Option<Scalar> {
    match value {
        DecisionValue::Str(text) => Some(Scalar::Str(text.clone())),
        DecisionValue::Int(number) => Some(Scalar::Int(*number)),
        _ => None,
    }
}

/// The items of a list whose items are all strings; None for any other value.
fn strings(value: &DecisionValue) -> Option<Vec<String>> {
    let DecisionValue::List(items) = value else {
        return None;
    };
    strings_of(items)
}

/// The items of `items` when all are strings; None otherwise.
fn strings_of(items: &[DecisionValue]) -> Option<Vec<String>> {
    items
        .iter()
        .map(|item| match item {
            DecisionValue::Str(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

static HEADER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<?[A-Za-z0-9_./+-]+\.h>?$").expect("a valid pattern"));

/// Python's `str()` of a call argument: a string as is, anything else as its `repr()`.
fn attr_str(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => text.clone(),
        other => attr_repr(other),
    }
}

/// A decision's `includes` as the checks render them: `#include` lines.  A bare header name
/// (`dirent.h`, `<sys/mtio.h>`), which reads naturally but would compile as a stray token and
/// fail the probe silently, becomes `#include <...>`; a line that already is a directive stays.
fn spell_includes(call: &mut Call) {
    let (items, is_list) = match call.kwargs.get("includes") {
        Some(AttrValue::List(items)) => (items.clone(), true),
        Some(value @ AttrValue::Str(_)) => (vec![value.clone()], false),
        _ => return,
    };
    let mut spelled = Vec::new();
    for item in &items {
        let mut text = attr_str(item).trim().to_string();
        if HEADER_NAME_RE.is_match(&text) {
            text = format!("#include <{}>", text.trim_matches(['<', '>']));
        }
        spelled.push(AttrValue::Str(text));
    }
    let value = if is_list {
        AttrValue::List(spelled)
    } else {
        spelled.into_iter().next().unwrap_or_default()
    };
    call.kwargs.insert("includes".to_string(), value);
}

/// One `checks.X(...)` call or a non-empty list of them, their `includes` spelled as directives;
/// None for any other value.  The calls are the table's own, so what is spelled stays spelled.
fn calls(value: &mut DecisionValue) -> Option<Vec<&mut Call>> {
    let mut calls: Vec<&mut Call> = match value {
        DecisionValue::Call(call) => vec![call],
        DecisionValue::List(items) if !items.is_empty() => {
            if !items.iter().all(|item| matches!(item, DecisionValue::Call(_))) {
                return None;
            }
            items
                .iter_mut()
                .filter_map(|item| match item {
                    DecisionValue::Call(call) => Some(call),
                    _ => None,
                })
                .collect()
        }
        _ => return None,
    };
    for call in calls.iter_mut() {
        spell_includes(call);
    }
    Some(calls)
}

/// A scalar as the decision's `value`, a `select()` of scalars as its `values`; None for any
/// other value.  A `select()` with an arm that is not a scalar raises `bad()`.
fn literal_or_select(
    kind: &str,
    key: &str,
    value: &DecisionValue,
    bad: &dyn Fn() -> DecisionError,
) -> Result<Option<Decision>, DecisionError> {
    if let Some(scalar) = scalar(value) {
        return Ok(Some(Decision {
            value: Some(scalar),
            ..Decision::new(kind, key)
        }));
    }
    if let DecisionValue::Select(select) = value {
        let mut arms: IndexMap<String, Scalar> = IndexMap::new();
        for (label, arm) in &select.arms {
            let Some(arm) = scalar(arm) else {
                return Err(bad());
            };
            arms.insert(label.clone(), arm);
        }
        return Ok(Some(Decision {
            values: Some(arms),
            ..Decision::new(kind, key)
        }));
    }
    Ok(None)
}

/// Python's `key.split(":", 1)[1]`: the text after the first colon.
///
/// NOTE(port): without a colon Python raises `IndexError` (a `DEFAULTS` entry that is a single
/// `checks.AC_TRY_COMPILE(...)`); here that is a `DecisionError` with the same text.
fn after_first_colon(key: &str) -> Result<&str, DecisionError> {
    key.split_once(':')
        .map(|(_, rest)| rest)
        .ok_or_else(|| DecisionError::new("list index out of range"))
}

/// The decision as the converter consumes it: the one shape of `Decision` the value has for its
/// kind (`value`, `checks`, a word...); `DecisionError` for a value the kind does not take.
///
/// The value is the table's own: a call's `includes` are spelled and a probe's `name` set in
/// place, as the Python mutates the objects it holds.
pub fn normalize(kind: &str, key: &str, value: &mut DecisionValue) -> Result<Decision, DecisionError> {
    let bad = || {
        DecisionError::new(format!(
            "decision {} has the wrong shape for its kind; expected {}",
            python_repr(key),
            form(kind).unwrap_or("?")
        ))
    };
    if form(kind).is_none() {
        return Err(DecisionError::new(format!(
            "decision {}: {} is not a kind of decision",
            python_repr(key),
            python_repr(kind)
        )));
    }
    // A key spells its kind (`program:src/hostid`): a caller asking for another kind is a bug of
    // the converter, which would otherwise read the decision in the wrong shape.
    let spelled_kind = key.split_once(':').map_or(key, |(head, _)| head);
    if spelled_kind != kind && !key.starts_with(&format!("{DEFAULTS_NAME}[")) {
        return Err(DecisionError::new(format!(
            "decision {} read as a {} decision, but its key says {}",
            python_repr(key),
            python_repr(kind),
            python_repr(spelled_kind)
        )));
    }
    if let DecisionValue::Attrs(attrs) = value {
        // A file's attributes are the `deps` that provide it: plain labels, on the cc rules.
        let provides = kind == "generated"
            && attrs.keys().all(|name| name == "deps")
            && attrs.values().all(|value| matches!(value, DecisionValue::List(_)));
        if kind != "variable" && !provides {
            return Err(bad());
        }
        return Ok(Decision {
            attrs: Some(attrs.clone()),
            ..Decision::new(kind, key)
        });
    }
    if let DecisionValue::Word(word) = value {
        if !word_forms(kind).contains(&word.name.as_str()) {
            return Err(bad());
        }
        return Ok(Decision {
            word: Some(word.name.clone()),
            ..Decision::new(kind, key)
        });
    }
    if (kind == "probe" || kind == "variable")
        && let Some(literal) = literal_or_select(kind, key, value, &bad)?
    {
        return Ok(literal);
    }
    match kind {
        "probe" => {
            let Some(mut calls) = calls(value) else {
                return Err(bad());
            };
            if calls.len() == 1 && ["checks.AC_TRY_COMPILE", "checks.AC_TRY_LINK"].contains(&calls[0].fn_name.as_str())
            {
                let call = &mut *calls[0];
                let var = after_first_colon(key)?;
                if let Some(name) = call.kwargs.get("name")
                    && name != &AttrValue::Str(var.to_string())
                    && !var.starts_with("autoconf_probe_")
                {
                    // An anonymous probe (`autoconf_probe_<n>`) has no cache variable of its own: the
                    // replacement may record the one its actions assigned (ppp's ac_cv_openssl_md4).
                    return Err(DecisionError::new(format!(
                        "decision {}: the probe must set {}, not {}",
                        python_repr(key),
                        python_repr(var),
                        attr_repr(name)
                    )));
                }
                call.kwargs
                    .entry("name".to_string())
                    .or_insert_with(|| AttrValue::Str(var.to_string()));
                let call = call.clone();
                if call.fn_name.ends_with("COMPILE") {
                    return Ok(Decision {
                        try_compile: Some(call),
                        ..Decision::new(kind, key)
                    });
                }
                return Ok(Decision {
                    try_link: Some(call),
                    ..Decision::new(kind, key)
                });
            }
            Ok(Decision {
                checks: Some(calls.iter().map(|call| (**call).clone()).collect()),
                ..Decision::new(kind, key)
            })
        }
        "variable" | "actions" => {
            let Some(calls) = calls(value) else {
                return Err(bad());
            };
            Ok(Decision {
                checks: Some(calls.iter().map(|call| (**call).clone()).collect()),
                ..Decision::new(kind, key)
            })
        }
        "program" => {
            if let Some(platforms) = strings(value)
                && platforms.iter().all(|v| v.starts_with('@'))
            {
                return Ok(Decision {
                    platforms: Some(platforms),
                    ..Decision::new(kind, key)
                });
            }
            Err(bad())
        }
        "subdir" => {
            // Platform constraints or config_settings; `!a,b` (everywhere but) only on its own.
            let labels = strings(value);
            if let Some(labels) = &labels
                && !labels.is_empty()
                && labels
                    .iter()
                    .all(|v| v.starts_with('@') || v.starts_with("//") || v.starts_with(':'))
            {
                return Ok(Decision {
                    platforms: Some(labels.clone()),
                    ..Decision::new(kind, key)
                });
            }
            if let Some(labels) = labels
                && labels.len() == 1
                && labels[0].starts_with('!')
            {
                return Ok(Decision {
                    platforms: Some(labels),
                    ..Decision::new(kind, key)
                });
            }
            Err(bad())
        }
        "copts" | "conlyopts" | "cxxopts" => {
            if let Some(flags) = strings(value) {
                return Ok(Decision {
                    flags: Some(flags),
                    ..Decision::new(kind, key)
                });
            }
            Err(bad())
        }
        "guard" => {
            if let Some(requires) = strings(value) {
                return Ok(Decision {
                    requires: Some(requires),
                    ..Decision::new(kind, key)
                });
            }
            if let DecisionValue::Select(select) = value {
                // An arm may also be ALWAYS (no requirement there) or NEVER (the checks stay out of it).
                let mut arms: IndexMap<String, GuardArm> = IndexMap::new();
                for (label, arm) in &select.arms {
                    if let DecisionValue::Word(word) = arm
                        && (word.name == "ALWAYS" || word.name == "NEVER")
                    {
                        arms.insert(
                            label.clone(),
                            if word.name == "ALWAYS" {
                                GuardArm::Requires(Vec::new())
                            } else {
                                GuardArm::Never
                            },
                        );
                        continue;
                    }
                    let Some(arm_requires) = strings(arm) else {
                        return Err(bad());
                    };
                    arms.insert(label.clone(), GuardArm::Requires(arm_requires));
                }
                return Ok(Decision {
                    arms: Some(arms),
                    ..Decision::new(kind, key)
                });
            }
            Err(bad())
        }
        "macro" => {
            if let DecisionValue::Str(dep) = value {
                return Ok(Decision {
                    dep: Some(dep.clone()),
                    ..Decision::new(kind, key)
                });
            }
            let Some(calls) = calls(value) else {
                return Err(bad());
            };
            Ok(Decision {
                checks: Some(calls.iter().map(|call| (**call).clone()).collect()),
                ..Decision::new(kind, key)
            })
        }
        "flag" => match value {
            DecisionValue::Bool(flag) => Ok(Decision {
                default: Some(*flag),
                ..Decision::new(kind, key)
            }),
            // the default of a value option's string_flag
            DecisionValue::Str(text) => Ok(Decision {
                value: Some(Scalar::Str(text.clone())),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "license" => match value {
            DecisionValue::Str(text) if SPDX_RE.is_match(text) => Ok(Decision {
                spdx: Some(text.clone()),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "am_conditional" => match value {
            DecisionValue::Str(text) => Ok(Decision {
                arm: Some(text.clone()),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "src_condition" => match value {
            DecisionValue::Str(text) => Ok(Decision {
                condition: Some(text.clone()),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "generated" => {
            match value {
                DecisionValue::Str(text)
                    if text.starts_with(':') || text.starts_with("//") || text.starts_with('@') =>
                {
                    return Ok(Decision {
                        label: Some(text.clone()),
                        ..Decision::new(kind, key)
                    });
                }
                DecisionValue::Snippet(snippet) => {
                    return Ok(Decision {
                        rule: Some(snippet.text.clone()),
                        loads: Some(Vec::new()),
                        ..Decision::new(kind, key)
                    });
                }
                DecisionValue::List(items) => {
                    if let Some(DecisionValue::Snippet(snippet)) = items.last()
                        && let Some(loads) = strings_of(&items[..items.len() - 1])
                        && loads.iter().all(|v| v.starts_with("load("))
                    {
                        return Ok(Decision {
                            rule: Some(snippet.text.clone()),
                            loads: Some(loads),
                            ..Decision::new(kind, key)
                        });
                    }
                }
                _ => {}
            }
            Err(bad())
        }
        "cppflag" => match value {
            DecisionValue::Str(text) => Ok(Decision {
                value: Some(Scalar::Str(text.clone())),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "standard" => match value {
            DecisionValue::Str(text) if STANDARD_RE.is_match(text) => {
                // NOTE(port): Python's `key.rsplit(":", 1)[1]` raises IndexError without a colon.
                let lang = key
                    .rsplit_once(':')
                    .map(|(_, lang)| lang)
                    .ok_or_else(|| DecisionError::new("list index out of range"))?;
                if lang != "C" && lang != "CXX" {
                    return Err(DecisionError::new(format!(
                        "decision {}: the key ends in the language, `:C` or `:CXX`",
                        python_repr(key)
                    )));
                }
                if text.contains("++") != (lang == "CXX") {
                    return Err(DecisionError::new(format!(
                        "decision {}: {} is not a {} standard",
                        python_repr(key),
                        python_repr(text),
                        if lang == "CXX" { "C++" } else { "C" }
                    )));
                }
                Ok(Decision {
                    value: Some(Scalar::Str(text.clone())),
                    ..Decision::new(kind, key)
                })
            }
            _ => Err(bad()),
        },
        "link" => match value {
            DecisionValue::Str(text) if text.starts_with([':', '@', '/']) => Ok(Decision {
                dep: Some(text.clone()),
                ..Decision::new(kind, key)
            }),
            DecisionValue::Str(text) if text.starts_with('-') => Ok(Decision {
                linkopt: Some(text.clone()),
                ..Decision::new(kind, key)
            }),
            _ => Err(bad()),
        },
        "define" => {
            // A value, or a select() of values: the project's config header pins the define there
            // (grep's NL_LANGINFO_MTSAFE on macOS, where its gnulib predates the port's).
            match literal_or_select(kind, key, value, &bad)? {
                Some(literal) => Ok(literal),
                None => Err(bad()),
            }
        }
        "check" | "subst" => Err(bad()),
        _ => Err(DecisionError::new(format!(
            "unknown decision kind {} for {}",
            python_repr(kind),
            python_repr(key)
        ))),
    }
}

// -- the decisions of one conversion -----------------------------------------

/// The decisions file plus the requests made while converting.
#[derive(Debug, Clone, Default)]
pub struct Decisions {
    /// The table, key to value as read.
    pub data: IndexMap<String, DecisionValue>,
    /// The file the table came from, for messages; None for a table built in code.
    pub source: Option<String>,
    /// The `DECISIONS` dict node, when the file had one.
    node: Option<Expr>,
    /// The file's text, as read.
    text: String,
    /// `DEFAULTS`: kind to the decision every undecided key of that kind takes.
    pub defaults: IndexMap<String, DecisionValue>,
    /// The requests no entry or default answered, by key.
    pub pending: IndexMap<String, Request>,
    /// Requests a kind's default answered.
    pub defaulted: IndexMap<String, Request>,
    /// The decisions bundled with the ports (`//gnulib/m4:decisions.bzl`), read after this
    /// file's own and before `DEFAULTS`: the answers to the questions every gnulib project raises.
    pub shared: Option<Box<Decisions>>,
    /// Keys the bundled file answered for this conversion, with the answer as spelled.
    pub inherited: IndexMap<String, String>,
    /// The keys a lookup counted as used.
    pub used: IndexSet<String>,
}

impl Decisions {
    /// A table built in code, without a file.
    pub fn new(data: IndexMap<String, DecisionValue>) -> Self {
        Self {
            data,
            ..Default::default()
        }
    }

    /// The decisions in `path`; a missing file means no decisions yet.
    pub fn load(path: Option<&Path>) -> Result<Decisions, DecisionError> {
        let Some(path) = path.filter(|path| path.is_file()) else {
            return Ok(Decisions {
                source: path.map(|path| path.to_string_lossy().into_owned()),
                ..Default::default()
            });
        };
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8(bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
            .replace("\r\n", "\n");
        let source = path.to_string_lossy().into_owned();
        let (data, node, defaults) = parse(&text, &source)?;
        reject_undecided(&data, node.as_ref(), &source)?;
        Ok(Decisions {
            data,
            source: Some(source),
            node,
            text,
            defaults,
            ..Default::default()
        })
    }

    /// The decisions in `text`, read as the file `source` (`<decisions>` when it has no name).
    pub fn from_text(text: &str, source: &str) -> Result<Decisions, DecisionError> {
        let (data, node, defaults) = parse(text, source)?;
        reject_undecided(&data, node.as_ref(), source)?;
        Ok(Decisions {
            data,
            source: Some(source.to_string()),
            node,
            text: text.to_string(),
            defaults,
            ..Default::default()
        })
    }

    fn record(&mut self, request: &Request) {
        if !self.pending.contains_key(&request.key) {
            self.pending.insert(request.key.clone(), request.clone());
        }
    }

    /// The normalized decision for `request`: the key's, else the kind's default (recorded under
    /// `defaulted`), else None and the request is pending.
    pub fn resolve(&mut self, request: &Request) -> Result<Option<Decision>, DecisionError> {
        if !self.data.contains_key(&request.key) {
            if let Some(shared) = self.shared_value(&request.key) {
                return normalize(&request.kind, &request.key, shared).map(Some);
            }
            if self.defaults.contains_key(&request.kind) {
                self.defaulted
                    .entry(request.key.clone())
                    .or_insert_with(|| request.clone());
                let value = self.defaults.get_mut(&request.kind).expect("the kind has a default");
                return normalize(&request.kind, &request.key, value).map(Some);
            }
            self.record(request);
            return Ok(None);
        }
        self.used.insert(request.key.clone());
        let value = self.data.get_mut(&request.key).expect("the key has an entry");
        normalize(&request.kind, &request.key, value).map(Some)
    }

    /// The value the file holds for `key`, the bundled file's when it has none: a presence test
    /// that does not count the key as used (`resolve` and `optional` do).  Raw, as read: the
    /// callers test for a Word or a literal, not a normalized decision.
    pub fn lookup(&self, key: &str) -> Option<&DecisionValue> {
        match self.data.get(key) {
            None => self.shared.as_ref().and_then(|shared| shared.data.get(key)),
            value => value,
        }
    }

    /// `lookup`, else the default the file gives the whole `kind`: what `resolve` would answer
    /// `key` with, raw and without counting the key as used.
    pub fn answer(&self, key: &str, kind: &str) -> Option<&DecisionValue> {
        self.lookup(key).or_else(|| self.defaults.get(kind))
    }

    /// Every (key, value) the conversion can answer with: the bundled file's beneath this file's
    /// own, which win.
    pub fn items(&self) -> Vec<(&str, &DecisionValue)> {
        let mut merged: IndexMap<&str, &DecisionValue> = IndexMap::new();
        if let Some(shared) = &self.shared {
            merged.extend(shared.data.iter().map(|(key, value)| (key.as_str(), value)));
        }
        merged.extend(self.data.iter().map(|(key, value)| (key.as_str(), value)));
        let mut items: Vec<(&str, &DecisionValue)> = merged.into_iter().collect();
        items.sort_by(|a, b| a.0.cmp(b.0));
        items
    }

    /// The bundled file's answer to `key`, recorded under `inherited`; None without one.
    fn shared_value(&mut self, key: &str) -> Option<&mut DecisionValue> {
        let shared = self.shared.as_mut()?;
        if !shared.data.contains_key(key) {
            return None;
        }
        shared.used.insert(key.to_string());
        let spelled = spell(&shared.data[key]);
        self.inherited.entry(key.to_string()).or_insert(spelled);
        self.shared.as_mut()?.data.get_mut(key)
    }

    /// A decision that is applied when present and never requested.
    pub fn optional(&mut self, key: &str, kind: &str) -> Result<Option<Decision>, DecisionError> {
        if !self.data.contains_key(key) {
            return match self.shared_value(key) {
                Some(shared) => normalize(kind, key, shared).map(Some),
                None => Ok(None),
            };
        }
        self.used.insert(key.to_string());
        let value = self.data.get_mut(key).expect("the key has an entry");
        normalize(kind, key, value).map(Some)
    }

    /// Whether the file, or the bundled one beneath it, has an entry for `key`.  Reading the
    /// tables directly, it does not count the key as used (`optional` and `resolve` do).
    pub fn decided(&self, key: &str) -> bool {
        self.data.contains_key(key) || self.shared.as_ref().is_some_and(|shared| shared.decided(key))
    }

    /// Decisions the conversion never asked for.
    pub fn unused(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .data
            .keys()
            .filter(|key| !self.used.contains(key.as_str()))
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    // -- writing the skeleton -------------------------------------------------

    /// Table entries for pending keys: context as comments, `UNDECIDED` as the value.
    pub fn entries(&self, keys: Option<&[&str]>) -> String {
        let mut lines: Vec<String> = Vec::new();
        let sorted: Vec<&str> = match keys {
            Some(keys) => keys.to_vec(),
            None => {
                let mut keys: Vec<&str> = self.pending.keys().map(String::as_str).collect();
                keys.sort();
                keys
            }
        };
        for key in sorted {
            let request = self.pending.get(key).expect("entries are written for pending keys");
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend(comment_block(request, "    "));
            lines.push(format!("    \"{key}\": {STRUCT_NAME}.UNDECIDED,"));
        }
        let mut out = lines.join("\n");
        if !lines.is_empty() {
            out.push('\n');
        }
        out
    }

    /// A complete decisions file for every pending key; `version` is the rules_cc_autoconf that
    /// wrote it, named in the header.  Python's defaults are `the rules_cc_autoconf converter`
    /// and `?`.
    pub fn skeleton(&self, title: &str, version: &str) -> String {
        format!(
            "{}{VARIABLE_NAME} = {{\n{}}}\n",
            format_header(title, version),
            self.entries(None)
        )
    }

    /// Create `path`, or add entries for the pending keys it lacks; returns the keys added.
    ///
    /// The table stays sorted by key (buildifier's `unsorted-dict-items`): a new entry goes in
    /// front of the first existing key that sorts after it, above that key's comment block, or
    /// at the end when none does.  Every pending key is absent from the file: an entry still
    /// `UNDECIDED` from an earlier run is rejected at load.
    pub fn write_needed(
        &mut self,
        path: &Path,
        title: Option<&str>,
        version: &str,
    ) -> Result<Vec<String>, DecisionError> {
        let mut keys: Vec<String> = self.pending.keys().cloned().collect();
        keys.sort();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        if self.node.is_none() || self.text.is_empty() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            let title = title.filter(|title| !title.is_empty()).unwrap_or(&stem);
            std::fs::write(path, self.skeleton(title, version))?;
            return Ok(keys);
        }
        let mut text = self.text.clone();
        for key in &keys {
            text = self.insert_entry(&text, key)?;
        }
        self.text = text;
        std::fs::write(path, &self.text)?;
        Ok(keys)
    }

    /// `text` with the skeleton entry for `key` at its sorted place in the table.
    fn insert_entry(&self, text: &str, key: &str) -> Result<String, DecisionError> {
        let (_, node, _) = parse(text, self.source.as_deref().unwrap_or("<decisions>"))?;
        // NOTE(port): a table built in code has no source; Python prints `None` there.
        let source = self.source.as_deref().unwrap_or("None");
        let Some(node) = node else {
            return Err(DecisionError::new(format!(
                "{source}: no {VARIABLE_NAME} table to add {} to",
                python_repr(key)
            )));
        };
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let mut end = node.pos.end_lineno; // 1-based line of the closing brace
        let keys: Vec<&Expr> = dict_keys(&node).collect();
        if node.pos.lineno == end {
            if !keys.is_empty() {
                return Err(DecisionError::new(format!(
                    "{source}:{end}: cannot add entries to a one-line {VARIABLE_NAME} table; \
                     put each entry on its own line"
                )));
            }
            let line = lines[end - 1].clone();
            let open = line.find('{').expect("a dict literal opens with a brace");
            let close = line.find('}').expect("a dict literal closes with a brace");
            lines[end - 1] = line[..open + 1].to_string();
            lines.insert(end, line[close..].to_string());
            end += 1;
        }
        let entries = self.entries(Some(&[key]));
        let mut entry: Vec<String> = entries.trim_end_matches('\n').split('\n').map(str::to_string).collect();
        let following: Vec<&Expr> = keys
            .iter()
            .copied()
            .filter(|k| k.as_str().is_some_and(|name| name > key))
            .collect();
        if let Some(first) = following.iter().map(|k| k.pos.lineno).min() {
            let mut at = first - 1; // 0-based line of that key
            while at > 0 && lines[at - 1].trim_start().starts_with('#') {
                at -= 1; // its comment block goes with it
            }
            entry.push(String::new());
            lines.splice(at..at, entry);
        } else {
            let at = end - 1;
            if !keys.is_empty() && !lines[at - 1].trim().is_empty() {
                entry.insert(0, String::new());
            }
            lines.splice(at..at, entry);
        }
        Ok(lines.join("\n"))
    }

    /// The report's lines for the pending requests.
    pub fn report_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut pending: Vec<(&String, &Request)> = self.pending.iter().collect();
        pending.sort_by(|a, b| a.0.cmp(b.0));
        for (key, request) in pending {
            lines.push(format!("- `{key}` ({}): {}", request.where_, request.summary));
            lines.push(format!("  - one of: `{}`", form(&request.kind).unwrap_or("?")));
        }
        lines
    }

    /// The report's lines for the answers the bundled file gave.
    pub fn inherited_lines(&self) -> Vec<String> {
        let mut inherited: Vec<(&String, &String)> = self.inherited.iter().collect();
        inherited.sort_by(|a, b| a.0.cmp(b.0));
        inherited
            .into_iter()
            .map(|(key, value)| format!("- `{key}` -> `{value}`"))
            .collect()
    }

    /// The requests a kind's default answered, with the default, for the report.
    pub fn defaulted_lines(&self) -> Vec<String> {
        let mut defaulted: Vec<(&String, &Request)> = self.defaulted.iter().collect();
        defaulted.sort_by(|a, b| a.0.cmp(b.0));
        defaulted
            .into_iter()
            .map(|(key, request)| {
                format!(
                    "- `{key}` ({}): {} -> `{}`",
                    request.where_,
                    request.summary,
                    spell(&self.defaults[&request.kind])
                )
            })
            .collect()
    }
}

/// A decision value as the file writes it.
fn spell(value: &DecisionValue) -> String {
    match value {
        DecisionValue::Word(word) => format!("{STRUCT_NAME}.{}", word.name),
        DecisionValue::Attrs(attrs) => format!(
            "{STRUCT_NAME}.{ATTRS_NAME}({})",
            attrs
                .iter()
                .map(|(name, value)| format!("{name} = {}", starlark(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => repr(other),
    }
}

/// Python's `repr()` of a decision value: literals as Python spells them, the dataclasses as
/// `Name(field=value, ...)`.
fn repr(value: &DecisionValue) -> String {
    match value {
        DecisionValue::Str(text) => python_repr(text),
        DecisionValue::Int(number) => number.to_string(),
        DecisionValue::Bool(flag) => python_bool(*flag),
        DecisionValue::Word(word) => format!("Word(name={})", python_repr(&word.name)),
        DecisionValue::Select(select) => format!("Select(arms={})", repr_dict(&select.arms, repr)),
        DecisionValue::Snippet(snippet) => format!("Snippet(text={})", python_repr(&snippet.text)),
        DecisionValue::Call(call) => call_repr(call),
        DecisionValue::Raw(raw) => format!("Raw(text={})", python_repr(&raw.text)),
        DecisionValue::Attrs(attrs) => format!("Attrs(attrs={})", repr_dict(attrs, repr)),
        DecisionValue::List(items) => repr_list(items, repr),
        DecisionValue::Dict(items) => repr_dict(items, repr),
    }
}

/// Python's `repr()` of a call argument.
fn attr_repr(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => python_repr(text),
        AttrValue::Int(number) => number.to_string(),
        AttrValue::Bool(flag) => python_bool(*flag),
        AttrValue::None => "None".to_string(),
        AttrValue::Call(call) => call_repr(call),
        AttrValue::Raw(raw) => format!("Raw(text={})", python_repr(&raw.text)),
        AttrValue::List(items) => repr_list(items, attr_repr),
        AttrValue::Dict(items) => repr_dict(items, attr_repr),
    }
}

/// The dataclass `repr()` of an `ir.Call`.
fn call_repr(call: &Call) -> String {
    format!(
        "Call(fn={}, args={}, kwargs={}, comments={}, returns_list={}, from_decision={})",
        python_repr(&call.fn_name),
        repr_list(&call.args, attr_repr),
        repr_dict(&call.kwargs, attr_repr),
        repr_list(&call.comments, |text| python_repr(text)),
        python_bool(call.returns_list),
        python_bool(call.from_decision)
    )
}

fn python_bool(flag: bool) -> String {
    if flag { "True" } else { "False" }.to_string()
}

fn repr_list<T>(items: &[T], item: impl Fn(&T) -> String) -> String {
    format!("[{}]", items.iter().map(item).collect::<Vec<_>>().join(", "))
}

fn repr_dict<T>(items: &IndexMap<String, T>, item: impl Fn(&T) -> String) -> String {
    format!(
        "{{{}}}",
        items
            .iter()
            .map(|(key, value)| format!("{}: {}", python_repr(key), item(value)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The `decision` struct a decisions file defines inline.
pub const STRUCT: &str = "# The words a decision may be, besides a literal, a select() or checks.X(...).
decision = struct(
    # The placeholder written for a key the converter asks about; not an answer.
    # The next run rejects the file while one remains.
    UNDECIDED = \"UNDECIDED\",
    # Leave the construct out for good.
    IGNORE = \"IGNORE\",
    # Keep the converter's own translation of the probe.
    ACCEPT = \"ACCEPT\",
    # Keep the assignments the converter could follow, drop the rest.
    ACCEPT_PARTIAL = \"ACCEPT_PARTIAL\",
    # The guarded checks or sources always apply.
    ALWAYS = \"ALWAYS\",
    # The guarded checks or sources never apply.
    NEVER = \"NEVER\",
    # Attributes of the generated rule that stand in place of a check, added to what the
    # converter gives them: `decision.attrs(deps = [\":target\"])`; a value may be a select().
    attrs = lambda **attrs: struct(attrs = attrs),
)
";

/// The decisions section of the converter's guide: the kinds, their forms, DEFAULTS, the
/// hand-added keys.
pub const CONVERT_GUIDE: &str = "https://periareon.github.io/rules_cc_autoconf/convert.html#decisions";

/// The head of a skeleton, with `{title}` and `{version}` to fill in (`format_header`).
pub static HEADER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "\"\"\"Decisions for {{title}}.

Generated by: rules_cc_autoconf {{version}}
What it is:   the answers the converter could not derive, read back by the
              converter on every run; Bazel never loads this file
To finish:    replace every `decision.UNDECIDED`, then run the same convert
              command again
Reference:    {CONVERT_GUIDE}
\"\"\"

{STRUCT}
"
    )
});

/// `HEADER.format(title=title, version=version)`: each field replaced once, left to right, the
/// substituted text never rescanned.
pub fn format_header(title: &str, version: &str) -> String {
    let template = HEADER.as_str();
    let mut out = String::with_capacity(template.len() + title.len() + version.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}').expect("the header's fields are closed");
        match &after[..close] {
            "title" => out.push_str(title),
            "version" => out.push_str(version),
            other => unreachable!("the header has no field {other:?}"),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Longest context block in the skeleton's comments.
pub const CONTEXT_LINES: usize = 40;

/// `file:line` or `file:first-last`.
static EXCERPT_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^\s:]+:~?\d+(?:-\d+)?$").expect("a valid pattern"));
/// The context key of `file:~line: statement` lines.
pub const SHELL_EXCERPT: &str = "m4 (shell)";
/// Context keys whose value is code, with the fence language.
const FENCED: &[(&str, &str)] = &[("program", "c"), ("recipe", "sh"), ("commands", "sh")];

/// The fence language of an excerpt at `location` (`file:lines`): m4 for configure.ac and the
/// m4 files, make for Makefiles and gnulib.mk, nothing for the rest.
pub fn excerpt_language(location: &str) -> &'static str {
    let path = location.split_once(':').map_or(location, |(path, _)| path);
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    if name == "configure.in" || name == "configure.ac" || name.ends_with(".m4") || name.ends_with(".ac") {
        return "m4";
    }
    if name.starts_with("Makefile") || name.ends_with(".am") || name.ends_with(".mk") || name.ends_with(".mak") {
        return "make";
    }
    ""
}

/// `header:` and the lines in a ```language fence, as comment lines.
fn fenced(indent: &str, header: &str, language: &str, lines: &[String]) -> Vec<String> {
    let mut out = vec![format!("{indent}# {header}:"), format!("{indent}# ```{language}")];
    out.extend(
        lines
            .iter()
            .map(|line| format!("{indent}#   {line}").trim_end().to_string()),
    );
    out.push(format!("{indent}# ```"));
    out
}

/// Python's `value in (None, "", [], {})`: nothing to render.
fn is_empty_context(value: &ContextValue) -> bool {
    match value {
        ContextValue::None => true,
        ContextValue::Str(text) => text.is_empty(),
        ContextValue::List(items) => items.is_empty(),
        ContextValue::Map(items) => items.is_empty(),
    }
}

/// The request's context as `#` lines: a banner naming the kind and the construct, why it is
/// asked, and its context.  One line locates the construct: an excerpt's `file:lines` header when
/// the context has one, the request's `where` otherwise.  Excerpts and other code (the probe
/// program, a recipe, shell commands) sit in fenced blocks tagged with their language, so they
/// stand out from the derived context around them.  The forms a kind accepts are the report's and
/// the documentation's to list; the `decision` struct at the top of the file names the words.
pub fn comment_block(request: &Request, indent: &str) -> Vec<String> {
    let (kind, name) = request.key.split_once(':').unwrap_or((request.key.as_str(), ""));
    let summary = request.summary.replace('\r', "");
    let why: Vec<&str> = summary.split('\n').collect(); // a condition's text may span lines
    let mut lines = vec![format!("{indent}# ---- {kind}: {name}")];
    if !request
        .context
        .keys()
        .any(|key| EXCERPT_KEY_RE.is_match(key) || key == SHELL_EXCERPT)
    {
        lines.push(format!("{indent}# where: {}", request.where_));
    }
    lines.push(format!("{indent}# why:   {}", why[0]));
    lines.extend(why[1..].iter().map(|line| format!("{indent}#        {}", line.trim())));
    for (name, value) in &request.context {
        if is_empty_context(value) {
            continue;
        }
        let mut rendered = render_context(value);
        if rendered.len() > CONTEXT_LINES {
            let more = rendered.len() - CONTEXT_LINES;
            rendered.truncate(CONTEXT_LINES);
            rendered.push(format!("... ({more} more lines)"));
        }
        if EXCERPT_KEY_RE.is_match(name) {
            lines.extend(fenced(indent, name, excerpt_language(name), &rendered));
        } else if name == SHELL_EXCERPT {
            for line in &rendered {
                let (location, statement) = line.split_once(": ").unwrap_or((line.as_str(), ""));
                lines.extend(fenced(indent, location, "sh", &[statement.to_string()]));
            }
        } else if let Some((_, language)) = FENCED.iter().find(|(key, _)| key == name) {
            lines.extend(fenced(indent, name, language, &rendered));
        } else if rendered.len() == 1 {
            lines.push(format!("{indent}# {name}: {}", rendered[0]));
        } else {
            lines.push(format!("{indent}# {name}:"));
            lines.extend(
                rendered
                    .iter()
                    .map(|line| format!("{indent}#   {line}").trim_end().to_string()),
            );
        }
    }
    lines
}

/// A request's context value as comment lines: a string line by line, a list item by item
/// (multi-line items under a `-`), a dict as `key: value` or `key:` followed by indented lines.
fn render_context(value: &ContextValue) -> Vec<String> {
    match value {
        ContextValue::Str(text) => text.replace('\r', "").split('\n').map(str::to_string).collect(),
        ContextValue::Map(items) => {
            let mut out = Vec::new();
            for (name, item) in items {
                let rendered = render_context(item);
                if rendered.len() == 1 {
                    out.push(format!("{name}: {}", rendered[0]));
                } else {
                    out.push(format!("{name}:"));
                    out.extend(rendered.iter().map(|line| format!("  {line}")));
                }
            }
            out
        }
        ContextValue::List(items) => {
            let mut out = Vec::new();
            for item in items {
                let rendered = render_context(item);
                if matches!(item, ContextValue::List(_) | ContextValue::Map(_)) && rendered.len() > 1 {
                    out.push("-".to_string());
                    out.extend(rendered.iter().map(|line| format!("  {line}")));
                } else {
                    out.extend(rendered);
                }
            }
            out
        }
        // `str(None)`, for a None nested in a container (the top level skips it).
        ContextValue::None => vec!["None".to_string()],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const FILE: &str = r##""""Decisions for a test."""

load("@rules_cc_autoconf//autoconf:checks.bzl", "checks", "macros")

DECISIONS = {
    # a comment
    "probe:gl_cv_a": "no",
    "probe:gl_cv_b": select({
        "@platforms//os:windows": 0,
        "//conditions:default": 1,
    }),
    "probe:gl_cv_c": checks.AC_TRY_COMPILE(
        includes = ["#include <x.h>"],
        code = """\
int main(void) { return 0; }""",
    ),
    "probe:gl_cv_d": [checks.AC_DEFINE("HAVE_D", 1)] + macros.AC_CHECK_FUNCS(["d"]),
    "variable:V": IGNORE,
    "variable:W": ACCEPT_PARTIAL,
    "guard:t:checks.AC_DEFINE(X)": ["gl_cv_a", "gl_cv_b"],
    "macro:gl_FOO": "@rules_cc_autoconf//gnulib/m4/foo",
    "flag:gcc_warnings": False,
    "src_condition:GL_X": "REPLACE_X==1",
    "am_conditional:AMC": ":dfltcc_enabled",
}
"##;

    /// `helpers.must`: the value a lookup was expected to find.
    fn must<T>(value: Option<T>) -> T {
        value.expect("the lookup found a value")
    }

    fn request(key: &str, kind: &str) -> Request {
        let mut request = Request::new(key, kind, "t (m4/t.m4:1)", format!("summary of {key}"));
        request.context.insert("program".to_string(), "int x;\nint y;".into());
        request
    }

    /// The fields the decision sets besides its kind and key: the one shape a value has.
    fn shape(decision: &Decision) -> BTreeSet<&'static str> {
        let fields: [(&'static str, bool); 19] = [
            ("word", decision.word.is_some()),
            ("value", decision.value.is_some()),
            ("values", decision.values.is_some()),
            ("checks", decision.checks.is_some()),
            ("try_compile", decision.try_compile.is_some()),
            ("try_link", decision.try_link.is_some()),
            ("platforms", decision.platforms.is_some()),
            ("flags", decision.flags.is_some()),
            ("requires", decision.requires.is_some()),
            ("arms", decision.arms.is_some()),
            ("arm", decision.arm.is_some()),
            ("dep", decision.dep.is_some()),
            ("default", decision.default.is_some()),
            ("spdx", decision.spdx.is_some()),
            ("condition", decision.condition.is_some()),
            ("label", decision.label.is_some()),
            ("rule", decision.rule.is_some()),
            ("loads", decision.loads.is_some()),
            ("linkopt", decision.linkopt.is_some()),
        ];
        fields
            .into_iter()
            .filter(|(_, set)| *set)
            .map(|(name, _)| name)
            .collect()
    }

    fn set(names: &[&'static str]) -> BTreeSet<&'static str> {
        names.iter().copied().collect()
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// FILE parsed afresh for each test: resolving records pending and unused keys.
    fn decisions() -> Decisions {
        Decisions::from_text(FILE, "test.bzl").expect("FILE parses")
    }

    fn sorted_keys<V>(map: &IndexMap<String, V>) -> Vec<String> {
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        keys
    }

    fn message(error: DecisionError) -> String {
        error.to_string()
    }

    // ---- Parsing and the per-kind shapes

    #[test]
    fn test_values() {
        let mut decisions = decisions();
        let mut resolve = |key: &str, kind: &str| -> Decision {
            let decision = must(decisions.resolve(&request(key, kind)).expect("the value has the shape"));
            assert_eq!((decision.kind.as_str(), decision.key.as_str()), (kind, key));
            decision
        };
        let a = resolve("probe:gl_cv_a", "probe");
        assert_eq!((shape(&a), a.value), (set(&["value"]), Some(Scalar::Str("no".into()))));
        let b = resolve("probe:gl_cv_b", "probe");
        let expected: IndexMap<String, Scalar> = IndexMap::from([
            ("@platforms//os:windows".to_string(), Scalar::Int(0)),
            ("//conditions:default".to_string(), Scalar::Int(1)),
        ]);
        assert_eq!((shape(&b), b.values), (set(&["values"]), Some(expected)));
        let c = resolve("probe:gl_cv_c", "probe");
        assert_eq!(shape(&c), set(&["try_compile"]));
        let probe = must(c.try_compile);
        assert_eq!(probe.fn_name, "checks.AC_TRY_COMPILE");
        // The probe sets the cache variable it replaces.
        assert_eq!(probe.kwargs["name"], AttrValue::from("gl_cv_c"));
        assert_eq!(probe.kwargs["code"], AttrValue::from("int main(void) { return 0; }"));
        let d = resolve("probe:gl_cv_d", "probe");
        assert_eq!(shape(&d), set(&["checks"]));
        let calls = must(d.checks);
        assert_eq!(
            calls.iter().map(|c| c.fn_name.as_str()).collect::<Vec<_>>(),
            ["checks.AC_DEFINE", "macros.AC_CHECK_FUNCS"]
        );
        assert!(calls[1].returns_list);
        let v = resolve("variable:V", "variable");
        assert_eq!(
            (shape(&v), v.ignore(), v.accept_partial()),
            (set(&["word"]), true, false)
        );
        let w = resolve("variable:W", "variable");
        assert_eq!(
            (shape(&w), w.accept_partial(), w.ignore()),
            (set(&["word"]), true, false)
        );
        let guard = resolve("guard:t:checks.AC_DEFINE(X)", "guard");
        assert_eq!(
            (shape(&guard), guard.requires),
            (set(&["requires"]), Some(strs(&["gl_cv_a", "gl_cv_b"])))
        );
        let macro_ = resolve("macro:gl_FOO", "macro");
        assert_eq!(
            (shape(&macro_), macro_.dep),
            (set(&["dep"]), Some("@rules_cc_autoconf//gnulib/m4/foo".to_string()))
        );
        let flag = must(decisions.optional("flag:gcc_warnings", "flag").expect("a bool"));
        assert_eq!((shape(&flag), flag.default), (set(&["default"]), Some(false)));
        let mut resolve = |key: &str, kind: &str| -> Decision {
            must(decisions.resolve(&request(key, kind)).expect("the value has the shape"))
        };
        let condition = resolve("src_condition:GL_X", "src_condition");
        assert_eq!(
            (shape(&condition), condition.condition),
            (set(&["condition"]), Some("REPLACE_X==1".to_string()))
        );
        let arm = resolve("am_conditional:AMC", "am_conditional");
        assert_eq!(
            (shape(&arm), arm.arm),
            (set(&["arm"]), Some(":dfltcc_enabled".to_string()))
        );
        assert!(decisions.pending.is_empty());
        assert!(decisions.unused().is_empty());
    }

    #[test]
    fn test_guard_select_arms() {
        // A guard's `select()`: a requires list per arm, `[]` for an ALWAYS arm, `"never"` for a NEVER arm.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {\"guard:t:checks.AC_DEFINE(X)\": select({\"@platforms//os:windows\": decision.NEVER, \
             \"@platforms//os:macos\": decision.ALWAYS, \"//conditions:default\": [\"gl_cv_a\"]})}",
            "<decisions>",
        )
        .unwrap();
        let guard = must(
            decisions
                .resolve(&Request::new("guard:t:checks.AC_DEFINE(X)", "guard", "", ""))
                .unwrap(),
        );
        assert_eq!(shape(&guard), set(&["arms"]));
        let expected: IndexMap<String, GuardArm> = IndexMap::from([
            ("@platforms//os:windows".to_string(), GuardArm::Never),
            ("@platforms//os:macos".to_string(), GuardArm::Requires(Vec::new())),
            (
                "//conditions:default".to_string(),
                GuardArm::Requires(strs(&["gl_cv_a"])),
            ),
        ]);
        assert_eq!(guard.arms, Some(expected));
    }

    #[test]
    fn test_define_values_pin_config_header_lines() {
        // `define:<NAME>` with a value or a select() of values (never IGNORE's only form any more).
        let mut decisions = Decisions::from_text(
            "DECISIONS = {\"define:NL_LANGINFO_MTSAFE\": select({\"@platforms//os:macos\": 1}), \"define:X\": 2, \
             \"define:Y\": decision.IGNORE}",
            "<decisions>",
        )
        .unwrap();
        let pinned = must(decisions.optional("define:NL_LANGINFO_MTSAFE", "define").unwrap());
        let expected: IndexMap<String, Scalar> = IndexMap::from([("@platforms//os:macos".to_string(), Scalar::Int(1))]);
        assert_eq!((shape(&pinned), pinned.values), (set(&["values"]), Some(expected)));
        let x = must(decisions.optional("define:X", "define").unwrap());
        assert_eq!((shape(&x), x.value), (set(&["value"]), Some(Scalar::Int(2))));
        let y = must(decisions.optional("define:Y", "define").unwrap());
        assert_eq!((shape(&y), y.ignore()), (set(&["word"]), true));
    }

    #[test]
    fn test_includes_spelled_as_directives() {
        // `includes = ["dirent.h"]` on a decision's check becomes an `#include` line, as the
        // converter's own checks spell it; a directive is left alone.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {
    \"macro:AC_STRUCT_DIRENT_D_TYPE\": [checks.AC_CHECK_MEMBER(\"struct dirent.d_type\", includes = [\"dirent.h\", \"#include <sys/types.h>\"])],
    \"probe:my_cv_x\": checks.AC_TRY_COMPILE(name = \"my_cv_x\", code = \"int main(void) { return 0; }\", includes = \"<sys/mtio.h>\"),
}",
            "<decisions>",
        )
        .unwrap();
        let macro_ = must(
            decisions
                .resolve(&Request::new("macro:AC_STRUCT_DIRENT_D_TYPE", "macro", "", ""))
                .unwrap(),
        );
        assert_eq!(
            must(macro_.checks)[0].kwargs["includes"],
            AttrValue::from(vec!["#include <dirent.h>", "#include <sys/types.h>"])
        );
        let probe = must(
            decisions
                .resolve(&Request::new("probe:my_cv_x", "probe", "", ""))
                .unwrap(),
        );
        assert_eq!(
            must(probe.try_compile).kwargs["includes"],
            AttrValue::from("#include <sys/mtio.h>")
        );
    }

    #[test]
    fn test_defaults_by_kind() {
        // `DEFAULTS` answers every key of a kind the table has no entry for; an entry overrides it;
        // the answered keys are reported apart and never pending; a bad default is an error at load.
        let mut decisions = Decisions::from_text(
            "DEFAULTS = {
    \"probe\": decision.IGNORE,
}

DECISIONS = {
    \"probe:my_cv_kept\": decision.ACCEPT,
}",
            "<decisions>",
        )
        .unwrap();
        let mut resolve = |key: &str, kind: &str| -> Option<Decision> {
            decisions
                .resolve(&Request::new(key, kind, "configure.ac:1", "why"))
                .unwrap()
        };
        assert!(must(resolve("probe:my_cv_kept", "probe")).accept());
        assert!(must(resolve("probe:my_cv_new", "probe")).ignore());
        assert!(resolve("variable:X", "variable").is_none());
        assert_eq!(sorted_keys(&decisions.defaulted), ["probe:my_cv_new"]);
        assert_eq!(sorted_keys(&decisions.pending), ["variable:X"]);
        assert!(decisions.unused().is_empty());
        assert!(decisions.defaulted_lines()[0].contains("-> `decision.IGNORE`"));
        assert!(
            Decisions::from_text("DEFAULTS = {\"guard\": decision.IGNORE}\nDECISIONS = {}", "<decisions>").is_err()
        );
        assert!(
            Decisions::from_text(
                "DEFAULTS = {\"nonsense\": decision.IGNORE}\nDECISIONS = {}",
                "<decisions>"
            )
            .is_err()
        );
    }

    #[test]
    fn test_project_kinds() {
        // generated / cppflag / link: the Makefile.am constructs the converter hands over.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {
    \"generated:src/gen.c\": genrule(
        name = \"gen_c\",
        srcs = [\"src/gen.sh\"],
        outs = [\"src/gen.c\"],
        cmd = \"$(execpath src/gen.sh) > $@\",
    ),
    \"generated:src/tab.c\": ['load(\"@bazel_skylib//rules:run_binary.bzl\", \"run_binary\")', run_binary(name = \"tab\")],
    \"generated:src/skip.c\": IGNORE,
    \"generated:src/keys.h\": \":keys_h\",
    \"cppflag:.:SHLIBEXT\": \"\\\"so\\\"\",
    \"link:src/foo:../lib/libbar.a\": \":lib/bar\",
    \"link:src/foo:$(top_builddir)/x.a\": \"-lx\",
    \"license:COPYING\": \"GPL-3.0-or-later\",
    \"license:LICENSE\": IGNORE,
}",
            "<decisions>",
        )
        .unwrap();
        let copying = must(decisions.optional("license:COPYING", "license").unwrap());
        assert_eq!(
            (shape(&copying), copying.spdx),
            (set(&["spdx"]), Some("GPL-3.0-or-later".to_string()))
        );
        assert!(must(decisions.optional("license:LICENSE", "license").unwrap()).ignore());

        let mut resolve =
            |key: &str, kind: &str| -> Decision { must(decisions.resolve(&Request::new(key, kind, "", "")).unwrap()) };

        let generated = resolve("generated:src/gen.c", "generated");
        assert_eq!(
            (shape(&generated), generated.loads.clone()),
            (set(&["rule", "loads"]), Some(Vec::new()))
        );
        let rule = must(generated.rule);
        assert!(rule.starts_with("genrule(\n") && rule.ends_with(')'), "{rule}");
        let tab = resolve("generated:src/tab.c", "generated");
        assert_eq!(
            (shape(&tab), tab.rule, tab.loads),
            (
                set(&["rule", "loads"]),
                Some("run_binary(name = \"tab\")".to_string()),
                Some(strs(&["load(\"@bazel_skylib//rules:run_binary.bzl\", \"run_binary\")"])),
            )
        );
        assert!(resolve("generated:src/skip.c", "generated").ignore());
        let keys = resolve("generated:src/keys.h", "generated");
        assert_eq!(
            (shape(&keys), keys.label),
            (set(&["label"]), Some(":keys_h".to_string()))
        );
        let cppflag = resolve("cppflag:.:SHLIBEXT", "cppflag");
        assert_eq!(
            (shape(&cppflag), cppflag.value),
            (set(&["value"]), Some(Scalar::Str("\"so\"".to_string())))
        );
        let bar = resolve("link:src/foo:../lib/libbar.a", "link");
        assert_eq!((shape(&bar), bar.dep), (set(&["dep"]), Some(":lib/bar".to_string())));
        let x = resolve("link:src/foo:$(top_builddir)/x.a", "link");
        assert_eq!((shape(&x), x.linkopt), (set(&["linkopt"]), Some("-lx".to_string())));
        assert!(
            Decisions::from_text("DECISIONS = {\"cppflag:.:X\": 1}", "<decisions>")
                .unwrap()
                .resolve(&Request::new("cppflag:.:X", "cppflag", "", ""))
                .is_err()
        );
        assert!(
            Decisions::from_text("DECISIONS = {\"link:a/b:c\": \"c\"}", "<decisions>")
                .unwrap()
                .resolve(&Request::new("link:a/b:c", "link", "", ""))
                .is_err()
        );
    }

    #[test]
    fn test_program_kind() {
        // `program:` (never requested): ALWAYS, NEVER or the platforms the program builds on.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {
    \"program:hostid\": [\"@platforms//os:linux\", \"@platforms//os:macos\"],
    \"program:stdbuf\": decision.ALWAYS,
    \"program:arch\": decision.NEVER,
}",
            "<decisions>",
        )
        .unwrap();
        let hostid = must(decisions.optional("program:hostid", "program").unwrap());
        assert_eq!(
            (shape(&hostid), hostid.platforms),
            (
                set(&["platforms"]),
                Some(strs(&["@platforms//os:linux", "@platforms//os:macos"]))
            )
        );
        assert!(must(decisions.optional("program:stdbuf", "program").unwrap()).always());
        assert!(must(decisions.optional("program:arch", "program").unwrap()).never());
        assert!(
            Decisions::from_text("DECISIONS = {\"program:x\": [\"linux\"]}", "<decisions>")
                .unwrap()
                .optional("program:x", "program")
                .is_err()
        );
    }

    #[test]
    fn test_subdir_kind() {
        // `subdir:`: ALWAYS, NEVER (not converted), the labels the sub-configure's package builds under
        // (platform constraints or config_settings), or one `!a,b` entry for everywhere but those.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {
    \"subdir:extension\": [\"!@rules_cc//cc/compiler:msvc-cl,//:extensions_off\"],
    \"subdir:libs/zlib\": [\"@platforms//os:linux\", \":bundled_zlib\"],
    \"subdir:doc\": decision.NEVER,
    \"subdir:tests\": decision.ALWAYS,
}",
            "<decisions>",
        )
        .unwrap();
        let extension = must(decisions.optional("subdir:extension", "subdir").unwrap());
        assert_eq!(
            (shape(&extension), extension.platforms),
            (
                set(&["platforms"]),
                Some(strs(&["!@rules_cc//cc/compiler:msvc-cl,//:extensions_off"]))
            )
        );
        assert_eq!(
            must(decisions.optional("subdir:libs/zlib", "subdir").unwrap()).platforms,
            Some(strs(&["@platforms//os:linux", ":bundled_zlib"]))
        );
        assert!(must(decisions.optional("subdir:doc", "subdir").unwrap()).never());
        assert!(must(decisions.optional("subdir:tests", "subdir").unwrap()).always());
        for bad in [
            "[\"linux\"]",
            "[\"!a\", \"@platforms//os:linux\"]",
            "[]",
            "\"@platforms//os:linux\"",
        ] {
            assert!(
                Decisions::from_text(&format!("DECISIONS = {{\"subdir:x\": {bad}}}"), "<decisions>")
                    .unwrap()
                    .optional("subdir:x", "subdir")
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn test_words_per_kind() {
        // A word is only a decision for the kinds that list it: MANUAL for `program:` and `subdir:`
        // (the two that say whether a target is in `//...`), not elsewhere; IGNORE never for those two.
        // The legend (`FORMS`) names exactly the words `WORD_FORMS` accepts, every word is one the
        // `decision` struct defines (`WORDS`), and a key read as another kind than it spells is refused.
        let word_re = Regex::new(r"decision\.([A-Z_]+)").unwrap();
        for (kind, words) in WORD_FORMS {
            assert!(form(kind).is_some(), "{kind}");
            assert!(words.iter().all(|word| WORDS.contains(word)), "{kind}: {words:?}");
            let named: BTreeSet<&str> = word_re
                .captures_iter(form(kind).unwrap())
                .map(|c| c.get(1).unwrap().as_str())
                .collect();
            assert_eq!(named, words.iter().copied().collect::<BTreeSet<_>>(), "{kind}");
        }
        for (kind, form) in FORMS {
            assert!(!word_re.is_match(form) || !word_forms(kind).is_empty(), "{kind}");
        }
        assert!(
            must(
                Decisions::from_text("DECISIONS = {\"program:x\": decision.MANUAL}", "<decisions>")
                    .unwrap()
                    .optional("program:x", "program")
                    .unwrap()
            )
            .manual()
        );
        assert!(
            must(
                Decisions::from_text("DECISIONS = {\"subdir:x\": decision.MANUAL}", "<decisions>")
                    .unwrap()
                    .optional("subdir:x", "subdir")
                    .unwrap()
            )
            .manual()
        );
        let mut others: Vec<&str> = kinds().filter(|kind| !["program", "subdir"].contains(kind)).collect();
        others.sort_unstable();
        for kind in others {
            assert!(
                Decisions::from_text(&format!("DECISIONS = {{\"{kind}:x\": decision.MANUAL}}"), "<decisions>")
                    .unwrap()
                    .optional(&format!("{kind}:x"), kind)
                    .is_err(),
                "{kind}"
            );
        }
        for kind in ["program", "subdir"] {
            assert!(
                Decisions::from_text(&format!("DECISIONS = {{\"{kind}:x\": decision.IGNORE}}"), "<decisions>")
                    .unwrap()
                    .optional(&format!("{kind}:x"), kind)
                    .is_err(),
                "{kind}"
            );
        }
        let error = Decisions::from_text("DECISIONS = {\"program:x\": decision.ALWAYS}", "<decisions>")
            .unwrap()
            .optional("program:x", "subdir")
            .err()
            .map(message)
            .unwrap();
        assert!(error.contains("its key says 'program'"), "{error}");
        let error = normalize("nosuch", "nosuch:x", &mut DecisionValue::Word(Word::new("ALWAYS")))
            .err()
            .map(message)
            .unwrap();
        assert!(error.contains("not a kind"), "{error}");
    }

    #[test]
    fn test_multiline_reason_stays_a_comment() {
        // A `why` spanning lines (a `case` condition) is commented on every line.
        let request = Request::new(
            "guard:autoconf:X",
            "guard",
            "autoconf",
            "cannot be expressed (case $x in\n  *yes*) ;; esac)",
        );
        let lines = comment_block(&request, "    ");
        assert!(lines.iter().all(|line| line.trim_start().starts_with('#')), "{lines:?}");
        assert!(lines.contains(&"    #        *yes*) ;; esac)".to_string()));
    }

    #[test]
    fn test_missing_keys_are_pending() {
        let mut decisions = decisions();
        assert!(
            decisions
                .resolve(&request("probe:gl_cv_new", "probe"))
                .unwrap()
                .is_none()
        );
        assert_eq!(sorted_keys(&decisions.pending), ["probe:gl_cv_new"]);
    }

    #[test]
    fn test_undecided_entry_is_rejected() {
        // `UNDECIDED` is the skeleton's placeholder, not an answer: a file that still holds one is
        // rejected at load, naming the keys and the first one's line, whatever else it answers.  A
        // bundled answer or a `DEFAULTS` entry for the key does not excuse it.
        let text = "DEFAULTS = {\"probe\": decision.IGNORE}\n\
                    DECISIONS = {\n    \
                        \"probe:gl_cv_a\": \"yes\",\n    \
                        \"probe:gl_cv_later\": decision.UNDECIDED,\n    \
                        \"variable:Z\": UNDECIDED,\n\
                    }\n";
        let error = message(Decisions::from_text(text, "d.bzl").err().unwrap());
        assert!(
            error.starts_with("d.bzl:4: 2 entries are still decision.UNDECIDED (probe:gl_cv_later, variable:Z)"),
            "{error}"
        );
        let error = message(
            Decisions::from_text("DECISIONS = {\"macro:m\": decision.UNDECIDED}\n", "<decisions>")
                .err()
                .unwrap(),
        );
        assert!(error.contains("1 entry is still"), "{error}");
    }

    #[test]
    fn test_wrong_shapes() {
        let mut decisions = decisions();
        // a string is not a flag default
        assert!(decisions.resolve(&request("probe:gl_cv_a", "flag")).is_err());
        // IGNORE is not a guard decision
        assert!(decisions.resolve(&request("variable:V", "guard")).is_err());
        let mut wrong_name = Decisions::from_text(
            "DECISIONS = {\"probe:a\": checks.AC_TRY_LINK(name = \"b\", code = \"x\")}\n",
            "<decisions>",
        )
        .unwrap();
        assert!(wrong_name.resolve(&request("probe:a", "probe")).is_err());
    }

    #[test]
    fn test_rejected_syntax() {
        for (id, text) in [
            ("unknown-call", "DECISIONS = {\"k\": foo.bar()}\n"),
            ("none-value", "DECISIONS = {\"k\": None}\n"),
            ("no-table", "x = 1\n"),
            ("unknown-word", "DECISIONS = {\"k\": SOMETHING}\n"),
            ("duplicate-key", "DECISIONS = {\"k\": 1, \"k\": 2}\n"),
            ("undecided-entry", "DECISIONS = {\"probe:k\": decision.UNDECIDED}\n"),
            ("bytes-literal", "DECISIONS = {\"k\": b\"x\"}\n"),
            (
                "word-in-call",
                "DECISIONS = {\"k\": checks.AC_DEFINE(\"X\", decision.IGNORE)}\n",
            ),
            (
                "select-in-call",
                "DECISIONS = {\"k\": checks.AC_DEFINE(\"X\", select({\"//conditions:default\": 1}))}\n",
            ),
        ] {
            assert!(Decisions::from_text(text, "<decisions>").is_err(), "{id}");
        }
    }

    // ---- The in-place skeleton

    #[test]
    fn test_create_then_append() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("decisions.bzl");
        let mut first = Decisions::load(Some(&path)).unwrap();
        assert!(first.resolve(&request("probe:gl_cv_x", "probe")).unwrap().is_none());
        assert!(first.resolve(&request("variable:Y", "variable")).unwrap().is_none());
        assert_eq!(
            first.write_needed(&path, Some("a test"), "?").unwrap(),
            strs(&["probe:gl_cv_x", "variable:Y"])
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("\"\"\"Decisions for a test."));
        assert!(text.contains("    \"probe:gl_cv_x\": decision.UNDECIDED,\n"));
        // The probe program sits in a fenced block tagged with its language.
        assert!(text.contains("    # program:\n    # ```c\n    #   int x;\n    #   int y;\n    # ```\n"));
        assert!(text.contains("Generated by: rules_cc_autoconf ?\n")); // no version given here
        // The skeleton is not an answer: the file is rejected until every key is decided.
        let error = message(Decisions::load(Some(&path)).err().unwrap());
        assert!(
            error.contains("2 entries are still") && error.contains("probe:gl_cv_x, variable:Y"),
            "{error}"
        );
        // The user decides both keys and hand-formats the file; a later run adds the new key only.
        let edited = text.replace(
            "\"probe:gl_cv_x\": decision.UNDECIDED,",
            "\"probe:gl_cv_x\": \"no\",  # decided",
        );
        let edited = edited.replace(
            "\"variable:Y\": decision.UNDECIDED,",
            "\"variable:Y\": decision.IGNORE,",
        );
        std::fs::write(&path, &edited).unwrap();
        let mut second = Decisions::load(Some(&path)).unwrap();
        assert_eq!(
            must(second.resolve(&request("probe:gl_cv_x", "probe")).unwrap()).value,
            Some(Scalar::Str("no".into()))
        );
        assert!(must(second.resolve(&request("variable:Y", "variable")).unwrap()).ignore());
        assert!(second.resolve(&request("macro:gl_Z", "macro")).unwrap().is_none());
        assert_eq!(second.write_needed(&path, None, "?").unwrap(), strs(&["macro:gl_Z"]));
        let final_ = std::fs::read_to_string(&path).unwrap();
        // The new key sorts first: its block goes in right after the opening brace and the
        // existing text follows unchanged, hand formatting included.
        let (head, body) = edited.split_once("DECISIONS = {\n").unwrap();
        assert!(
            final_.starts_with(&format!("{head}DECISIONS = {{\n    # ---- macro: gl_Z\n")),
            "{}",
            &final_[..400]
        );
        assert!(final_.ends_with(body), "existing text is kept");
        assert!(final_.contains("\"macro:gl_Z\": decision.UNDECIDED,\n\n    # ---- probe: gl_cv_x\n"));
        assert_eq!(final_.matches("UNDECIDED,").count(), 1);
        // the new entry is the one still to decide
        let error = message(Decisions::load(Some(&path)).err().unwrap());
        assert!(
            error.contains("1 entry is still") && error.contains("(macro:gl_Z)"),
            "{error}"
        );
    }

    #[test]
    fn test_append_to_empty_table() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("decisions.bzl");
        std::fs::write(&path, "\"\"\"Doc.\"\"\"\n\nDECISIONS = {}\n").unwrap();
        let mut decisions = Decisions::load(Some(&path)).unwrap();
        decisions.resolve(&request("flag:x", "flag")).unwrap();
        assert_eq!(decisions.write_needed(&path, None, "?").unwrap(), strs(&["flag:x"]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("DECISIONS = {\n"));
        assert!(
            text.trim_end().ends_with("    \"flag:x\": decision.UNDECIDED,\n}"),
            "{text}"
        );
        // parses; rejected for the entry still to decide
        let error = message(Decisions::load(Some(&path)).err().unwrap());
        assert!(error.contains("(flag:x)"), "{error}");
    }

    #[test]
    fn test_new_entries_keep_the_table_sorted() {
        // A later run's entries go in at their sorted place, above the comment block of the key
        // that follows them, or at the end; the file stays free of buildifier's unsorted-dict-items.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("decisions.bzl");
        std::fs::write(
            &path,
            "\"\"\"Doc.\"\"\"\n\nDECISIONS = {\n    # Why a.\n    \"guard:a\": decision.ALWAYS,\n\n    # Why p.\n    \
             # Two lines.\n    \"probe:p\": \"yes\",\n}\n",
        )
        .unwrap();
        let mut decisions = Decisions::load(Some(&path)).unwrap();
        for (key, kind) in [("variable:z", "variable"), ("macro:m", "macro"), ("probe:b", "probe")] {
            decisions.resolve(&request(key, kind)).unwrap();
        }
        assert_eq!(
            decisions.write_needed(&path, None, "?").unwrap(),
            strs(&["macro:m", "probe:b", "variable:z"])
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let keys: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("    \""))
            .map(|line| line.split('"').nth(1).unwrap())
            .collect();
        assert_eq!(keys, ["guard:a", "macro:m", "probe:b", "probe:p", "variable:z"]);
        // Each new entry carries its own comment block; probe:p's two comment lines stay with it.
        assert!(text.contains("\"macro:m\": decision.UNDECIDED,\n\n    # ---- probe: b\n"));
        assert!(text.contains(
            "\"probe:b\": decision.UNDECIDED,\n\n    # Why p.\n    # Two lines.\n    \"probe:p\": \"yes\",\n\n    \
             # ---- variable: z\n"
        ));
        assert!(
            text.trim_end().ends_with("    \"variable:z\": decision.UNDECIDED,\n}"),
            "{text}"
        );
        // parses; the three new entries are the ones still to decide
        let error = message(Decisions::load(Some(&path)).err().unwrap());
        assert!(error.contains("(macro:m, probe:b, variable:z)"), "{error}");
    }

    #[test]
    fn test_bundled_layer() {
        // The bundled decisions answer beneath the project's own: a key the project leaves out
        // takes the bundled answer and is recorded as inherited; the project's own entry wins; the
        // bundled file's keys never count as unused; `decided` sees both.
        let bundled = Decisions::from_text(
            "DECISIONS = {\"variable:LIBINTL\": decision.IGNORE, \"variable:POSUB\": decision.IGNORE, \"probe:x\": \"no\"}\n",
            "gnulib/m4/decisions.bzl",
        )
        .unwrap();
        let mut own = Decisions::from_text(
            "DECISIONS = {\"probe:x\": \"yes\", \"probe:own\": \"1\"}\n",
            "decisions.bzl",
        )
        .unwrap();
        own.shared = Some(Box::new(bundled));
        let request = Request::new("variable:LIBINTL", "variable", "configure.ac", "libintl");
        assert!(must(own.resolve(&request).unwrap()).ignore());
        assert!(must(own.optional("variable:POSUB", "variable").unwrap()).ignore());
        assert_eq!(
            must(
                own.resolve(&Request::new("probe:x", "probe", "configure.ac", "x"))
                    .unwrap()
            )
            .value,
            Some(Scalar::Str("yes".into()))
        );
        assert!(
            own.resolve(&Request::new("probe:y", "probe", "configure.ac", "y"))
                .unwrap()
                .is_none()
        );
        let expected: IndexMap<String, String> = IndexMap::from([
            ("variable:LIBINTL".to_string(), "decision.IGNORE".to_string()),
            ("variable:POSUB".to_string(), "decision.IGNORE".to_string()),
        ]);
        assert_eq!(own.inherited, expected);
        assert_eq!(
            own.inherited_lines(),
            [
                "- `variable:LIBINTL` -> `decision.IGNORE`",
                "- `variable:POSUB` -> `decision.IGNORE`",
            ]
        );
        assert_eq!(sorted_keys(&own.pending), ["probe:y"]);
        assert_eq!(own.unused(), ["probe:own"]);
        assert!(own.decided("variable:POSUB") && own.decided("probe:x") && !own.decided("probe:y"));
        // The presence tests the translator makes see both layers, the project's entry first.
        assert!(own.lookup("variable:POSUB").is_some() && own.lookup("probe:y").is_none());
        assert_eq!(
            own.items().iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            ["probe:own", "probe:x", "variable:LIBINTL", "variable:POSUB"]
        );
        let items: IndexMap<&str, &DecisionValue> = own.items().into_iter().collect();
        assert_eq!(items["probe:x"], &DecisionValue::Str("yes".into()));
        assert_eq!(own.unused(), ["probe:own"]); // a presence test counts nothing as used
    }

    #[test]
    fn test_spell_reprs_like_python() {
        // `repr()` of the values a report may spell.
        let mut decisions = Decisions::from_text(
            "DECISIONS = {\"probe:x\": checks.AC_DEFINE(\"X\", 1, flag = True), \"probe:s\": select({\"a\": -1}), \
             \"probe:l\": [\"it's\", \"say \\\"hi\\\"\"]}\n",
            "<decisions>",
        )
        .unwrap();
        assert_eq!(
            spell(&decisions.data["probe:x"]),
            "Call(fn='checks.AC_DEFINE', args=['X', 1], kwargs={'flag': True}, comments=[], returns_list=False, \
             from_decision=True)"
        );
        assert_eq!(spell(&decisions.data["probe:s"]), "Select(arms={'a': -1})");
        assert_eq!(spell(&decisions.data["probe:l"]), "[\"it's\", 'say \"hi\"']");
        assert_eq!(spell(&DecisionValue::Word(Word::new("IGNORE"))), "decision.IGNORE");
        assert_eq!(
            message(
                decisions
                    .resolve(&Request::new("probe:l", "probe", "", ""))
                    .err()
                    .unwrap()
            ),
            format!(
                "decision 'probe:l' has the wrong shape for its kind; expected {}",
                form("probe").unwrap()
            )
        );
    }

    #[test]
    fn test_header_and_comment_blocks() {
        let header = format_header("x {version}", "1.2");
        assert!(header.starts_with("\"\"\"Decisions for x {version}.\n\nGenerated by: rules_cc_autoconf 1.2\n"));
        assert!(header.ends_with(")\n\n"));
        let mut request = Request::new("probe:p", "probe", "configure.ac:3", "why");
        request
            .context
            .insert("configure.ac:3-4".into(), "AC_FOO\nAC_BAR".into());
        request.context.insert(SHELL_EXCERPT.into(), "m4/x.m4:~7: x=1".into());
        request.context.insert("skip".into(), ContextValue::None);
        request.context.insert("empty".into(), "".into());
        request.context.insert(
            "arms".into(),
            ContextValue::Map(IndexMap::from([
                ("a".to_string(), ContextValue::from("1")),
                ("b".to_string(), ContextValue::from("1\n2")),
            ])),
        );
        request.context.insert(
            "list".into(),
            ContextValue::List(vec![
                ContextValue::from("x"),
                ContextValue::List(vec!["y".into(), "z".into()]),
                ContextValue::None,
            ]),
        );
        request.context.insert(
            "long".into(),
            (0..42).map(|i| i.to_string()).collect::<Vec<_>>().join("\n").into(),
        );
        let lines = comment_block(&request, "");
        let expected: Vec<String> = [
            "# ---- probe: p",
            "# why:   why",
            "# configure.ac:3-4:",
            "# ```m4",
            "#   AC_FOO",
            "#   AC_BAR",
            "# ```",
            "# m4/x.m4:~7:",
            "# ```sh",
            "#   x=1",
            "# ```",
            "# arms:",
            "#   a: 1",
            "#   b:",
            "#     1",
            "#     2",
            "# list:",
            "#   x",
            "#   -",
            "#     y",
            "#     z",
            "#   None",
            "# long:",
        ]
        .into_iter()
        .map(str::to_string)
        .chain((0..40).map(|i| format!("#   {i}")))
        .chain(["#   ... (2 more lines)".to_string()])
        .collect();
        assert_eq!(lines, expected);
        assert_eq!(excerpt_language("m4/x.m4:3"), "m4");
        assert_eq!(excerpt_language("lib/gnulib.mk:3-4"), "make");
        assert_eq!(excerpt_language("src/Makefile.am:3"), "make");
        assert_eq!(excerpt_language("src/x.c:3"), "");
    }
}
