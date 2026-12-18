//! Intermediate representation: what gets emitted as Starlark.
//!
//! Deliberately close to the output: a `Call` is a Starlark call expression with positional and
//! keyword arguments (`checks.AC_SUBST("X", 1)`), a `Target` is one `autoconf(...)` rule, a
//! `Package` is one BUILD file.

use std::fmt;

use indexmap::IndexMap;

/// Where in the project a construct comes from: a file and, when known, a line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Loc {
    /// The file, as the expansion names it.
    pub file: String,
    /// The line, when the markers record one.
    pub line: Option<u32>,
    /// The line is the nearest marker's, not the construct's own.
    pub approx: bool,
}

impl Loc {
    /// A location at `file:line`.
    pub fn new(file: impl Into<String>, line: Option<u32>) -> Self {
        Self {
            file: file.into(),
            line,
            approx: false,
        }
    }
}

impl fmt::Display for Loc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            None => write!(f, "{}", self.file),
            Some(line) => write!(f, "{}:{}{}", self.file, if self.approx { "~" } else { "" }, line),
        }
    }
}

/// Starlark source text to emit verbatim as a value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Raw {
    /// The text, emitted as is.
    pub text: String,
}

impl Raw {
    /// Verbatim `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

/// A Starlark call: `fn(*args, **kwargs)`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Call {
    /// The callee, namespace included (`checks.AC_SUBST`).
    pub fn_name: String,
    /// Positional arguments: scalars, lists, `Raw` text or nested calls.
    pub args: Vec<AttrValue>,
    /// Keyword arguments, rendered in `ordered_keys` order.
    pub kwargs: IndexMap<String, AttrValue>,
    /// Emitted above the call.
    pub comments: Vec<String>,
    /// Plural macros: concatenated with `+`.
    pub returns_list: bool,
    /// Written in the decisions file, not translated from configure.ac.
    pub from_decision: bool,
}

impl Call {
    /// A call of `fn_name` with no arguments yet.
    pub fn new(fn_name: impl Into<String>) -> Self {
        Self {
            fn_name: fn_name.into(),
            ..Default::default()
        }
    }

    /// The call with one more positional argument.
    pub fn arg(mut self, value: impl Into<AttrValue>) -> Self {
        self.args.push(value.into());
        self
    }

    /// The call with one more keyword argument.
    pub fn kwarg(mut self, key: impl Into<String>, value: impl Into<AttrValue>) -> Self {
        self.kwargs.insert(key.into(), value.into());
        self
    }

    /// The keyword argument `key`, when given.
    pub fn kw(&self, key: &str) -> Option<&AttrValue> {
        self.kwargs.get(key)
    }
}

/// What an attribute, a call argument or a top-level assignment holds: a Starlark literal (a
/// string, an int, a bool, `None`), a `Raw` expression, a nested `Call`, or a list or
/// string-keyed dict of these.  Closed: `emit::fmt` renders every kind and nothing else.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AttrValue {
    /// A string literal.
    Str(String),
    /// An int literal.
    Int(i64),
    /// A bool literal.
    Bool(bool),
    /// Starlark `None`.
    #[default]
    None,
    /// A nested call.
    Call(Box<Call>),
    /// Verbatim source text.
    Raw(Raw),
    /// A list of values.
    List(Vec<AttrValue>),
    /// A string-keyed dict of values.
    Dict(IndexMap<String, AttrValue>),
}

impl AttrValue {
    /// The string literal, when the value is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            AttrValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The list, when the value is one.
    pub fn as_list(&self) -> Option<&[AttrValue]> {
        match self {
            AttrValue::List(items) => Some(items),
            _ => None,
        }
    }

    /// The list, mutably, when the value is one.
    pub fn as_list_mut(&mut self) -> Option<&mut Vec<AttrValue>> {
        match self {
            AttrValue::List(items) => Some(items),
            _ => None,
        }
    }

    /// The dict, when the value is one.
    pub fn as_dict(&self) -> Option<&IndexMap<String, AttrValue>> {
        match self {
            AttrValue::Dict(items) => Some(items),
            _ => None,
        }
    }

    /// The nested call, when the value is one.
    pub fn as_call(&self) -> Option<&Call> {
        match self {
            AttrValue::Call(call) => Some(call),
            _ => None,
        }
    }

    /// The raw text, when the value is one.
    pub fn as_raw(&self) -> Option<&Raw> {
        match self {
            AttrValue::Raw(raw) => Some(raw),
            _ => None,
        }
    }

    /// `True` for the `None` literal.
    pub fn is_none(&self) -> bool {
        matches!(self, AttrValue::None)
    }

    /// A list of string literals.
    pub fn strings<I, S>(items: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        AttrValue::List(items.into_iter().map(|s| AttrValue::Str(s.into())).collect())
    }
}

impl From<&str> for AttrValue {
    fn from(value: &str) -> Self {
        AttrValue::Str(value.to_string())
    }
}

impl From<String> for AttrValue {
    fn from(value: String) -> Self {
        AttrValue::Str(value)
    }
}

impl From<i64> for AttrValue {
    fn from(value: i64) -> Self {
        AttrValue::Int(value)
    }
}

impl From<bool> for AttrValue {
    fn from(value: bool) -> Self {
        AttrValue::Bool(value)
    }
}

impl From<Call> for AttrValue {
    fn from(value: Call) -> Self {
        AttrValue::Call(Box::new(value))
    }
}

impl From<Raw> for AttrValue {
    fn from(value: Raw) -> Self {
        AttrValue::Raw(value)
    }
}

impl From<Vec<AttrValue>> for AttrValue {
    fn from(value: Vec<AttrValue>) -> Self {
        AttrValue::List(value)
    }
}

impl From<Vec<String>> for AttrValue {
    fn from(value: Vec<String>) -> Self {
        AttrValue::strings(value)
    }
}

impl From<Vec<&str>> for AttrValue {
    fn from(value: Vec<&str>) -> Self {
        AttrValue::strings(value)
    }
}

impl From<IndexMap<String, AttrValue>> for AttrValue {
    fn from(value: IndexMap<String, AttrValue>) -> Self {
        AttrValue::Dict(value)
    }
}

impl From<crate::decisions::Scalar> for AttrValue {
    fn from(value: crate::decisions::Scalar) -> Self {
        match value {
            crate::decisions::Scalar::Str(text) => AttrValue::Str(text),
            crate::decisions::Scalar::Int(n) => AttrValue::Int(n),
        }
    }
}

impl<T: Into<AttrValue>> From<Option<T>> for AttrValue {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(v) => v.into(),
            None => AttrValue::None,
        }
    }
}

/// The type error `strings` raises on a value that is not a list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected a list of strings, got {0}")]
pub struct NotAList(pub String);

/// The string items of a list value a builder reads back (a plural check's names, `requires`,
/// `srcs`, `textual_hdrs`); an absent keyword (`None`) reads as the empty list.  The narrowing of
/// `AttrValue` where the code needs the list's strings.
pub fn strings(value: Option<&AttrValue>) -> Result<Vec<String>, NotAList> {
    match value {
        None | Some(AttrValue::None) => Ok(Vec::new()),
        Some(AttrValue::List(items)) => Ok(items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()),
        Some(other) => Err(NotAList(format!("{other:?}"))),
    }
}

/// A `deps` entry: a label with an optional trailing comment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Dep {
    /// The label.
    pub label: String,
    /// The comment rendered after the label, when any.
    pub comment: Option<String>,
}

impl Dep {
    /// A dep of `label` without a comment.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            comment: None,
        }
    }
}

/// One item of a target's check list: a check call or raw text.
#[derive(Debug, Clone, PartialEq)]
pub enum CheckItem {
    /// A check call.
    Call(Call),
    /// Verbatim source text.
    Raw(Raw),
}

impl CheckItem {
    /// The call, when the item is one.
    pub fn as_call(&self) -> Option<&Call> {
        match self {
            CheckItem::Call(call) => Some(call),
            CheckItem::Raw(_) => None,
        }
    }

    /// The call, mutably, when the item is one.
    pub fn as_call_mut(&mut self) -> Option<&mut Call> {
        match self {
            CheckItem::Call(call) => Some(call),
            CheckItem::Raw(_) => None,
        }
    }
}

impl From<Call> for CheckItem {
    fn from(value: Call) -> Self {
        CheckItem::Call(value)
    }
}

impl From<Raw> for CheckItem {
    fn from(value: Raw) -> Self {
        CheckItem::Raw(value)
    }
}

/// The default arm of every `select()`.
pub const DEFAULT_ARM: &str = "//conditions:default";
/// The host-OS constraint family.
pub const OS_FAMILY: &str = "@platforms//os:";
/// The CPU constraint family.
pub const CPU_FAMILY: &str = "@platforms//cpu:";
/// The compiler constraint family.
pub const COMPILER_FAMILY: &str = "@rules_cc//cc/compiler:";
/// Mutually exclusive arms, one select each.
pub const PLATFORM_FAMILIES: [&str; 3] = [OS_FAMILY, CPU_FAMILY, COMPILER_FAMILY];

/// The `select()` a configuration label belongs to.
///
/// Bazel rejects a `select()` whose arms can match together (two configure options both
/// enabled), so the host-OS constraints share one select, the CPU constraints another, the
/// compilers a third, and every configure option gets its own (keyed by the option name), each
/// with its own default arm.
pub fn select_family(label: &str) -> String {
    for family in PLATFORM_FAMILIES {
        if label.starts_with(family) {
            return family.to_string();
        }
    }
    if label == DEFAULT_ARM {
        return OS_FAMILY.to_string();
    }
    option_family(label)
}

/// `:x_enabled`, `:x_openssl` -> the option's family (`:x`).
pub fn option_family(label: &str) -> String {
    let name = label.trim_start_matches(':');
    if let Some(stem) = name.strip_suffix("_enabled") {
        return format!(":{stem}");
    }
    match name.rsplit_once('_') {
        Some((stem, _)) => format!(":{stem}"),
        None => label.to_string(),
    }
}

/// The family of a decided `select({...})`: that of its first non-default label, or the OS.
pub fn family_of_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> String {
    match labels.into_iter().find(|label| *label != DEFAULT_ARM) {
        Some(label) => select_family(label),
        None => OS_FAMILY.to_string(),
    }
}

/// One `autoconf(...)` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// The rule's `name`.
    pub name: String,
    /// The unconditional checks, in order.
    pub checks: Vec<CheckItem>,
    /// Conditional checks, one `select({label: [...], "//conditions:default": [...]})` per
    /// family (see `select_family`).
    pub selects: IndexMap<String, IndexMap<String, Vec<CheckItem>>>,
    /// The `deps` labels, each with an optional trailing comment.
    pub deps: Vec<Dep>,
    /// `+ NAME` list variables appended to deps.
    pub deps_suffix: Vec<String>,
    /// The selects a decision answered with: (family, the labels the decision names, the checks
    /// of its default arm).  Every other arm of the family takes the default's checks, as the
    /// decision's own `select()` would pick them there (`settle_decided`).
    pub decided: Vec<(String, Vec<String>, Vec<CheckItem>)>,
    /// Expressions the decisions file adds to other attributes (`decision.attrs`): attribute ->
    /// (whether it is a dict, the expressions), rendered after what the converter gives it.
    pub appended: IndexMap<String, (bool, Vec<String>)>,
    /// Above the rule.
    pub comments: Vec<String>,
    /// The one `visibility` label.
    pub visibility: String,
    /// Where in configure.ac the target comes from, rendered as a comment with `--annotate`.
    pub loc: Option<Loc>,
    /// A shared-probe helper target; not in the aggregator.
    pub helper: bool,
    /// Other attributes (`cc_deps`, ...), rendered after the checks and deps.
    pub attrs: IndexMap<String, AttrValue>,
    /// "autoconf", or "autoconf_defaults" for a `_DEFAULTS` macro: literal values a probe may
    /// override, rendered as `substs` / `variables` / `defines` dicts instead of checks.
    pub kind: String,
    /// Defaults targets read beneath the results (`default_deps`; the `deps` of an
    /// autoconf_defaults target, which composes defaults).
    pub default_deps: Vec<Dep>,
    /// `+ NAME` list variables appended to default_deps.
    pub default_deps_suffix: Vec<String>,
}

impl Target {
    /// An empty `autoconf` target named `name`, public as the Python default.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            checks: Vec::new(),
            selects: IndexMap::new(),
            deps: Vec::new(),
            deps_suffix: Vec::new(),
            decided: Vec::new(),
            appended: IndexMap::new(),
            comments: Vec::new(),
            visibility: "//visibility:public".to_string(),
            loc: None,
            helper: false,
            attrs: IndexMap::new(),
            kind: "autoconf".to_string(),
            default_deps: Vec::new(),
            default_deps_suffix: Vec::new(),
        }
    }

    /// Add `label` to `deps`, merging the comment into an existing entry's.
    pub fn add_dep(&mut self, label: &str, comment: Option<&str>) {
        add_dep(&mut self.deps, label, comment);
    }

    /// Add `label` to `default_deps`, merging the comment into an existing entry's.
    pub fn add_default_dep(&mut self, label: &str, comment: Option<&str>) {
        add_dep(&mut self.default_deps, label, comment);
    }

    /// No checks, selects or deps of either kind.
    pub fn is_empty(&self) -> bool {
        self.checks.is_empty() && self.selects.is_empty() && self.deps.is_empty() && self.default_deps.is_empty()
    }

    /// The checks list of a `select()` arm.
    ///
    /// A new host-OS arm starts as a copy of the default arm: the default is "every other
    /// platform", and what was placed there without naming this OS holds on it as well.
    pub fn arm(&mut self, label: &str, family: Option<&str>) -> &mut Vec<CheckItem> {
        let family = family.map(str::to_string).unwrap_or_else(|| select_family(label));
        let arms = self.selects.entry(family.clone()).or_default();
        if !arms.contains_key(label) {
            let seed = if PLATFORM_FAMILIES.contains(&family.as_str()) && label != DEFAULT_ARM {
                arms.get(DEFAULT_ARM).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            arms.insert(label.to_string(), seed);
        }
        arms.get_mut(label).expect("the arm was just inserted")
    }

    /// Give the arms a decision's `select()` does not name its default arm's checks: an option's
    /// `auto` arm opened by another condition is, to a decision over `:x_enabled` and the
    /// default, the default.
    pub fn settle_decided(&mut self) {
        for (family, named, default) in std::mem::take(&mut self.decided) {
            let Some(arms) = self.selects.get_mut(&family) else {
                continue;
            };
            for (label, items) in arms.iter_mut() {
                if named.contains(label) {
                    continue;
                }
                for check in &default {
                    if !items.contains(check) {
                        items.push(check.clone());
                    }
                }
            }
        }
    }

    /// Every arm's check list, in select then arm order.
    pub fn arm_lists(&self) -> Vec<&Vec<CheckItem>> {
        self.selects.values().flat_map(|arms| arms.values()).collect()
    }

    /// Every arm's check list, mutably, in select then arm order.
    pub fn arm_lists_mut(&mut self) -> Vec<&mut Vec<CheckItem>> {
        self.selects.values_mut().flat_map(|arms| arms.values_mut()).collect()
    }
}

fn add_dep(deps: &mut Vec<Dep>, label: &str, comment: Option<&str>) {
    for dep in deps.iter_mut() {
        if dep.label == label {
            match (comment, &dep.comment) {
                (Some(new), Some(old)) if !old.contains(new) => dep.comment = Some(format!("{old}, {new}")),
                (Some(new), None) => dep.comment = Some(new.to_string()),
                _ => {}
            }
            return;
        }
    }
    deps.push(Dep {
        label: label.to_string(),
        comment: comment.map(str::to_string),
    });
}

/// Any other rule call: `kind(name = ..., attr = value, ...)`.
///
/// `load_from` names the .bzl file (repo-relative, e.g. "//autoconf:autoconf_hdr.bzl") the kind
/// is loaded from; None for natives.
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    /// The rule function called (`cc_library`, `selects.config_setting_group`).
    pub kind: String,
    /// The rule's `name`.
    pub name: String,
    /// Rendered in attribute order.
    pub attrs: IndexMap<String, AttrValue>,
    /// Above the rule.
    pub comments: Vec<String>,
    /// The .bzl file the kind is loaded from; None for natives.
    pub load_from: Option<String>,
    /// When the loaded symbol differs from `kind`.
    pub load_symbol: Option<String>,
}

impl Rule {
    /// A `kind` rule named `name` with no attributes yet.
    pub fn new(kind: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            attrs: IndexMap::new(),
            comments: Vec::new(),
            load_from: None,
            load_symbol: None,
        }
    }
}

/// A top-level `NAME = value` (lists shared by several rules).
#[derive(Debug, Clone, PartialEq)]
pub struct Assign {
    /// The variable assigned.
    pub name: String,
    /// The value, rendered by `emit::fmt`.
    pub value: AttrValue,
    /// Above the assignment.
    pub comments: Vec<String>,
}

impl Assign {
    /// `name = value` without comments.
    pub fn new(name: impl Into<String>, value: impl Into<AttrValue>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            comments: Vec::new(),
        }
    }
}

/// One rule call for every row of a table, as a list comprehension:
/// `[kind(name = ..., ...) for <over>]`.  Attribute values are literals or `Raw` expressions
/// over the loop variables.
#[derive(Debug, Clone, PartialEq)]
pub struct Each {
    /// The rule function called for every row.
    pub kind: String,
    /// Rendered in attribute order; "name" among them.
    pub attrs: IndexMap<String, AttrValue>,
    /// The `for` clause, e.g. `name, default in BOOL_OPTIONS.items()`.
    pub over: String,
    /// Above the comprehension.
    pub comments: Vec<String>,
    /// The .bzl file the kind is loaded from; None for natives.
    pub load_from: Option<String>,
    /// When the loaded symbol differs from `kind`.
    pub load_symbol: Option<String>,
}

/// A top-level statement of a BUILD file.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// An `autoconf` / `autoconf_defaults` target.
    Target(Box<Target>),
    /// Any other rule.
    Rule(Rule),
    /// A top-level assignment.
    Assign(Assign),
    /// Verbatim text.
    Raw(Raw),
    /// A comprehension of rules.
    Each(Each),
}

/// One emitted BUILD file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Package {
    /// Directory relative to the output root ("" for the root).
    pub path: String,
    /// The file's opening docstring, or its `#` banner when it starts with one.
    pub docstring: String,
    /// The `autoconf` / `autoconf_defaults` targets.
    pub targets: Vec<Target>,
    /// Statements emitted before the `autoconf` targets (project mode).
    pub before: Vec<Statement>,
    /// Statements emitted after the `autoconf` targets (project mode).
    pub after: Vec<Statement>,
    /// Extra `load(...)` lines (rules decisions bring in).
    pub loads: Vec<String>,
    /// Report lines.
    pub notes: Vec<String>,
}

impl Package {
    /// An empty package at `path` with `docstring`.
    pub fn new(path: impl Into<String>, docstring: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            docstring: docstring.into(),
            ..Default::default()
        }
    }

    /// The target named `name`, when the package has one.
    pub fn target(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|target| target.name == name)
    }

    /// The target named `name`, mutably, when the package has one.
    pub fn target_mut(&mut self, name: &str) -> Option<&mut Target> {
        self.targets.iter_mut().find(|target| target.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loc_renders_like_python() {
        assert_eq!(Loc::new("configure.ac", None).to_string(), "configure.ac");
        assert_eq!(Loc::new("configure.ac", Some(12)).to_string(), "configure.ac:12");
        assert_eq!(
            Loc {
                file: "m4/x.m4".into(),
                line: Some(3),
                approx: true
            }
            .to_string(),
            "m4/x.m4:~3"
        );
    }

    #[test]
    fn families() {
        assert_eq!(select_family("@platforms//os:windows"), OS_FAMILY);
        assert_eq!(select_family("@platforms//cpu:x86_64"), CPU_FAMILY);
        assert_eq!(select_family("@rules_cc//cc/compiler:msvc-cl"), COMPILER_FAMILY);
        assert_eq!(select_family(DEFAULT_ARM), OS_FAMILY);
        assert_eq!(select_family(":ssl_enabled"), ":ssl");
        assert_eq!(option_family(":x_openssl"), ":x");
        assert_eq!(option_family(":plain"), ":plain");
        assert_eq!(family_of_labels([DEFAULT_ARM, ":ssl_enabled"]), ":ssl");
        assert_eq!(family_of_labels([DEFAULT_ARM]), OS_FAMILY);
    }

    #[test]
    fn add_dep_merges_comments() {
        let mut target = Target::new("autoconf");
        target.add_dep("//a", None);
        target.add_dep("//a", Some("x"));
        target.add_dep("//a", Some("y"));
        target.add_dep("//a", Some("x"));
        assert_eq!(
            target.deps,
            vec![Dep {
                label: "//a".into(),
                comment: Some("x, y".into())
            }]
        );
    }

    #[test]
    fn os_arm_seeds_from_the_default() {
        let mut target = Target::new("autoconf");
        target.arm(DEFAULT_ARM, None).push(Call::new("checks.A").into());
        target
            .arm("@platforms//os:linux", None)
            .push(Call::new("checks.B").into());
        target.arm(":ssl_enabled", None).push(Call::new("checks.C").into());
        assert_eq!(target.selects[OS_FAMILY]["@platforms//os:linux"].len(), 2);
        assert_eq!(target.selects[":ssl"][":ssl_enabled"].len(), 1);
        assert_eq!(target.arm_lists().len(), 3);
        assert!(!target.is_empty());
    }

    #[test]
    fn strings_narrows_lists() {
        let value = AttrValue::from(vec!["a", "b"]);
        assert_eq!(strings(Some(&value)).unwrap(), vec!["a", "b"]);
        assert_eq!(strings(None).unwrap(), Vec::<String>::new());
        assert!(strings(Some(&AttrValue::from("x"))).is_err());
    }
}
