//! Render `ir::Package`s as Starlark in the style buildifier leaves behind.
//!
//! The output is meant to be a fixed point of `buildifier`: four-space indentation, one element
//! per line with trailing commas for multi-element lists and keyword calls, `name` first then
//! `checks`, `visibility`, `deps`, and `deps` sorted the way buildifier sorts labels.

use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::ir::{
    Assign, AttrValue, Call, CheckItem, DEFAULT_ARM, Dep, Each, PLATFORM_FAMILIES, Package, Raw, Rule, Statement,
    Target,
};
use crate::starlark::{self, ExprKind, StmtKind};

/// One level of indentation.
pub const INDENT: &str = "    ";

/// A Starlark string literal.
pub fn quote(text: &str) -> String {
    if text.contains('\n') {
        let body = text.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"");
        return format!("\"\"\"\\\n{body}\"\"\"");
    }
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn is_scalar(value: &AttrValue) -> bool {
    matches!(
        value,
        AttrValue::Str(_) | AttrValue::Int(_) | AttrValue::Bool(_) | AttrValue::None
    )
}

fn short(value: &AttrValue) -> bool {
    is_scalar(value) && !matches!(value, AttrValue::Str(s) if s.contains('\n'))
}

/// Render a value; continuation lines are indented relative to `indent`.
pub fn fmt(value: &AttrValue, indent: &str) -> String {
    match value {
        AttrValue::Raw(raw) => raw.text.clone(),
        AttrValue::Bool(true) => "True".to_string(),
        AttrValue::Bool(false) => "False".to_string(),
        AttrValue::None => "None".to_string(),
        AttrValue::Int(i) => i.to_string(),
        AttrValue::Str(s) => quote(s),
        AttrValue::Call(call) => fmt_call(call, indent, false, ""),
        AttrValue::List(items) => fmt_list(items, indent, false),
        AttrValue::Dict(items) => {
            let inner = format!("{indent}{INDENT}");
            let mut lines = vec!["{".to_string()];
            for (key, item) in dict_items(items) {
                lines.push(format!("{inner}{}: {},", quote(key), fmt(item, &inner)));
            }
            lines.push(format!("{indent}}}"));
            lines.join("\n")
        }
    }
}

/// buildifier's order for the keys of a dict literal (`unsorted-dict-items`): plain string
/// order, with `//conditions:default` after the other keys and keys that start with an
/// underscore last.
pub fn dict_key_order(key: &str) -> (u8, String) {
    let group = if key.starts_with('_') {
        2
    } else if key == DEFAULT_ARM {
        1
    } else {
        0
    };
    (group, key.to_string())
}

/// The items of a dict in the order buildifier wants them written (every key of an
/// `AttrValue` dict is a string).
pub fn dict_items<V>(value: &IndexMap<String, V>) -> Vec<(&String, &V)> {
    let mut items: Vec<(&String, &V)> = value.iter().collect();
    items.sort_by_key(|(key, _)| dict_key_order(key));
    items
}

/// A Starlark list: inline when it has one short item, one item per line otherwise, with a
/// Call's comments above it.  With `force`, always one element per line (checks lists).
pub fn fmt_list(items: &[AttrValue], indent: &str, force: bool) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    if !force && items.len() == 1 && short(&items[0]) {
        return format!("[{}]", fmt(&items[0], indent));
    }
    let inner = format!("{indent}{INDENT}");
    let mut lines = vec!["[".to_string()];
    for item in items {
        if let AttrValue::Call(call) = item {
            lines.extend(comment_lines(&call.comments, &inner));
        }
        lines.push(format!("{inner}{},", fmt(item, &inner)));
    }
    lines.push(format!("{indent}]"));
    lines.join("\n")
}

/// `# ...` lines; a comment with embedded newlines becomes several.
pub fn comment_lines(comments: &[String], indent: &str) -> Vec<String> {
    let mut out = Vec::new();
    for comment in comments {
        for line in comment.replace('\r', "").split('\n') {
            if line.trim().is_empty() {
                out.push(format!("{indent}#"));
            } else {
                out.push(format!("{indent}# {}", line.trim_end()));
            }
        }
    }
    out
}

/// Positional-only calls with short scalars stay on one line; with `force`, always one argument
/// per line (list-valued macro calls).
///
/// A `trailing` comment on the call goes on its own line inside the parentheses, which is where
/// buildifier moves a trailing comment after `(`.
pub fn fmt_call(call: &Call, indent: &str, force: bool, trailing: &str) -> String {
    if !force && call.kwargs.is_empty() && call.args.iter().all(short) {
        let args: Vec<String> = call.args.iter().map(|a| fmt(a, indent)).collect();
        let text = format!("{}({})", call.fn_name, args.join(", "));
        if text.chars().count() + indent.chars().count() <= 100 {
            return text;
        }
    }
    let inner = format!("{indent}{INDENT}");
    let mut lines = vec![format!("{}(", call.fn_name)];
    if !trailing.is_empty() {
        lines.extend(comment_lines(&[trailing.to_string()], &inner));
    }
    for arg in &call.args {
        lines.push(format!("{inner}{},", fmt(arg, &inner)));
    }
    for key in ordered_keys(&call.kwargs) {
        lines.push(format!("{inner}{key} = {},", fmt_kwarg(key, &call.kwargs[key], &inner)));
    }
    lines.push(format!("{indent})"));
    lines.join("\n")
}

static ORDERED_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*#\s*(if|ifdef|ifndef|elif|else|endif|define|undef)\b").expect("a valid pattern"));

/// The lines of an ordered `includes` list with no entry repeated: a line an earlier entry
/// already spells joins the entry before it (`"# include <b.h>\n#endif"`).  buildifier drops a
/// repeated entry of an `includes` list even under `# do not sort`, and the second `#endif` of
/// two conditionals with it; the checks join the entries with newlines, so the text is the same.
fn without_repeats(items: &[AttrValue]) -> Vec<AttrValue> {
    let mut out: Vec<AttrValue> = Vec::new();
    for item in items {
        let mut item = item.clone();
        if matches!(&item, AttrValue::Str(line) if line.trim().is_empty()) && out.contains(&item) {
            continue; // a second blank line says nothing
        }
        while matches!(&item, AttrValue::Str(_)) && out.contains(&item) {
            let (AttrValue::Str(line), Some(AttrValue::Str(before))) = (&item, out.last()) else {
                break;
            };
            item = AttrValue::Str(format!("{before}\n{line}"));
            out.pop();
        }
        out.push(item);
    }
    out
}

/// A keyword argument; an `includes` list with preprocessor conditionals keeps its order
/// (buildifier sorts `includes` lists otherwise) and every line of it.
pub fn fmt_kwarg(key: &str, value: &AttrValue, indent: &str) -> String {
    if key == "includes"
        && let AttrValue::List(items) = value
        && items.len() > 1
        && items
            .iter()
            .any(|v| matches!(v, AttrValue::Str(s) if ORDERED_LINE_RE.is_match(s)))
    {
        let inner = format!("{indent}{INDENT}");
        let mut lines = vec!["[".to_string(), format!("{inner}# do not sort")];
        lines.extend(
            without_repeats(items)
                .iter()
                .map(|v| format!("{inner}{},", fmt(v, &inner))),
        );
        lines.push(format!("{indent}]"));
        return lines.join("\n");
    }
    fmt(value, indent)
}

/// `name` first, the rest alphabetically (the hand ports' convention).
pub fn ordered_keys(kwargs: &IndexMap<String, AttrValue>) -> Vec<&String> {
    let mut keys: Vec<&String> = kwargs.keys().collect();
    keys.sort();
    if let Some(index) = keys.iter().position(|k| *k == "name") {
        let name = keys.remove(index);
        keys.insert(0, name);
    }
    keys
}

/// buildifier's label order: `:local`, then `//`, then `@`, lexicographic.
pub fn label_sort_key(label: &str) -> (u8, String) {
    let group = if label.starts_with(':') {
        0
    } else if label.starts_with("//") {
        1
    } else {
        2
    };
    (group, label.to_string())
}

/// A `deps` list in buildifier's label order, each comment after its label.
pub fn fmt_deps(deps: &[Dep], indent: &str) -> String {
    let inner = format!("{indent}{INDENT}");
    let mut ordered: Vec<&Dep> = deps.iter().collect();
    ordered.sort_by_key(|d| label_sort_key(&d.label));
    if ordered.len() == 1 && ordered[0].comment.as_deref().unwrap_or("").is_empty() {
        return format!("[{}]", quote(&ordered[0].label));
    }
    let mut lines = vec!["[".to_string()];
    for dep in ordered {
        let mut line = format!("{inner}{},", quote(&dep.label));
        if let Some(comment) = &dep.comment
            && !comment.is_empty()
        {
            line.push_str(&format!("  # {comment}"));
        }
        lines.push(line);
    }
    lines.push(format!("{indent}]"));
    lines.join("\n")
}

/// A segment of a checks expression: a list of items, or one list-valued item.
enum Segment<'a> {
    /// A `[...]` of single-valued items.
    List(Vec<&'a CheckItem>),
    /// A list-valued macro call.
    Call(&'a Call),
    /// Raw text.
    Raw(&'a Raw),
}

/// `[...] + macros.X(...) + [...]`: list segments and list-valued calls.
pub fn fmt_checks(items: &[CheckItem], indent: &str) -> String {
    let mut segments: Vec<Segment> = Vec::new();
    // Whether the last segment is an open list, closed by a list-valued item.
    let mut open = false;
    for item in items {
        match item {
            CheckItem::Call(call) if call.returns_list => {
                segments.push(Segment::Call(call));
                open = false;
            }
            CheckItem::Raw(raw) => {
                segments.push(Segment::Raw(raw));
                open = false;
            }
            CheckItem::Call(_) => {
                if !open {
                    segments.push(Segment::List(Vec::new()));
                    open = true;
                }
                if let Some(Segment::List(current)) = segments.last_mut() {
                    current.push(item);
                }
            }
        }
    }
    let rendered: Vec<String> = segments
        .iter()
        .map(|segment| match segment {
            Segment::List(items) => {
                let values: Vec<AttrValue> = items.iter().map(|item| check_item_value(item)).collect();
                fmt_list(&values, indent, true)
            }
            Segment::Raw(raw) => raw.text.clone(),
            Segment::Call(call) => fmt_call(call, indent, true, &call.comments.join("; ")),
        })
        .collect();
    rendered.join(" + ")
}

/// A check item as the value `fmt` renders.
fn check_item_value(item: &CheckItem) -> AttrValue {
    match item {
        CheckItem::Call(call) => AttrValue::Call(Box::new(call.clone())),
        CheckItem::Raw(raw) => AttrValue::Raw(raw.clone()),
    }
}

/// Drop every comment and source location from the IR (the default output).
///
/// The translator records where each check, dep and rule came from; with `--annotate` that is
/// rendered as comments, otherwise the BUILD file stays short.
pub fn strip_annotations(package: &mut Package) {
    fn value(item: &mut AttrValue) {
        match item {
            AttrValue::Call(call) => strip_call(call),
            AttrValue::List(elements) => elements.iter_mut().for_each(value),
            AttrValue::Dict(elements) => elements.values_mut().for_each(value),
            _ => {}
        }
    }
    fn strip_call(call: &mut Call) {
        call.comments = Vec::new();
        call.args.iter_mut().for_each(value);
        call.kwargs.values_mut().for_each(value);
    }
    fn check_item(item: &mut CheckItem) {
        if let CheckItem::Call(call) = item {
            strip_call(call);
        }
    }
    fn target(target: &mut Target) {
        target.comments = Vec::new();
        target.loc = None;
        target.checks.iter_mut().for_each(check_item);
        for items in target.arm_lists_mut() {
            items.iter_mut().for_each(check_item);
        }
        for dep in target.deps.iter_mut().chain(target.default_deps.iter_mut()) {
            dep.comment = None;
        }
    }
    fn statement(statement: &mut Statement) {
        match statement {
            Statement::Target(t) => target(t),
            Statement::Rule(rule) => {
                rule.comments = Vec::new();
                rule.attrs.values_mut().for_each(value);
            }
            Statement::Assign(assign) => {
                assign.comments = Vec::new();
                value(&mut assign.value);
            }
            Statement::Each(each) => {
                each.comments = Vec::new();
                each.attrs.values_mut().for_each(value);
            }
            Statement::Raw(_) => {}
        }
    }
    package.before.iter_mut().for_each(statement);
    package.targets.iter_mut().for_each(target);
    package.after.iter_mut().for_each(statement);
}

/// The default arm last, the rest in label order.
pub fn arm_sort_key(label: &str) -> (u8, String) {
    if label == DEFAULT_ARM {
        (1, String::new())
    } else {
        (0, label.to_string())
    }
}

fn fmt_arm_checks(items: &[CheckItem], indent: &str) -> String {
    // An arm holds list-valued macro calls too (libpcap's per-OS AC_CHECK_HEADERS):
    // `[...] + macros.X(...)`, never a nested list.
    if items.is_empty() {
        "[]".to_string()
    } else {
        fmt_checks(items, indent)
    }
}

/// A `select({...})` over `arms`, the default arm last (added empty when absent), each arm's
/// items rendered by `render(items, inner_indent)`.
pub fn fmt_select<T>(arms: &IndexMap<String, Vec<T>>, indent: &str, render: impl Fn(&[T], &str) -> String) -> String {
    let inner = format!("{indent}{INDENT}");
    let mut lines = vec!["select({".to_string()];
    let mut labels: Vec<&str> = arms.keys().map(String::as_str).collect();
    labels.sort_by_key(|label| arm_sort_key(label));
    if !labels.contains(&DEFAULT_ARM) {
        labels.push(DEFAULT_ARM);
    }
    for label in labels {
        let items: &[T] = arms.get(label).map(Vec::as_slice).unwrap_or(&[]);
        lines.push(format!("{inner}{}: {},", quote(label), render(items, &inner)));
    }
    lines.push(format!("{indent}}})"));
    lines.join("\n")
}

/// The plain checks of a target followed by one `select()` per family, the platform families
/// first.
pub fn fmt_all_checks(target: &Target, indent: &str) -> String {
    let mut parts = Vec::new();
    if !target.checks.is_empty() {
        parts.push(fmt_checks(&target.checks, indent));
    }
    let mut families: Vec<&String> = target.selects.keys().collect();
    families.sort_by_key(|f| (!PLATFORM_FAMILIES.contains(&f.as_str()), f.to_string()));
    for family in families {
        parts.push(fmt_select(&target.selects[family], indent, fmt_arm_checks));
    }
    parts.join(" + ")
}

fn fmt_dep_list(deps: &[Dep], suffix: &[String], indent: &str) -> String {
    let rendered = if deps.is_empty() {
        String::new()
    } else {
        fmt_deps(deps, indent)
    };
    let joined = suffix.join(" + ");
    if !rendered.is_empty() && !joined.is_empty() {
        format!("{rendered} + {joined}")
    } else if !rendered.is_empty() {
        rendered
    } else {
        joined
    }
}

/// The attribute of an autoconf_defaults target each literal check kind renders as.
const DEFAULTS_ATTR: [(&str, &str); 3] = [
    ("checks.AC_SUBST", "substs"),
    ("checks.M4_VARIABLE", "variables"),
    ("checks.AC_DEFINE", "defines"),
];

/// Python's `str()` of an attribute value, as the defaults dicts quote names and values.
fn py_str(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(s) => s.clone(),
        AttrValue::Int(i) => i.to_string(),
        AttrValue::Bool(true) => "True".to_string(),
        AttrValue::Bool(false) => "False".to_string(),
        AttrValue::None => "None".to_string(),
        AttrValue::Raw(raw) => format!("Raw(text={})", starlark::python_repr(&raw.text)),
        // NOTE(port): the dataclass reprs of a Call, a list or a dict; the translator never
        // puts one in a literal AC_SUBST / M4_VARIABLE / AC_DEFINE.
        other => format!("{other:?}"),
    }
}

/// `{"NAME": "value", ...}` from literal AC_SUBST / M4_VARIABLE / AC_DEFINE calls, their
/// comments above the entries.
pub fn fmt_defaults_dict(items: &[&Call], indent: &str) -> String {
    let inner = format!("{indent}{INDENT}");
    let mut lines = vec!["{".to_string()];
    for item in items {
        lines.extend(comment_lines(&item.comments, &inner));
        let name = item.args.first().expect("a literal default names its variable");
        let value = item.args.get(1).expect("a literal default has a value");
        lines.push(format!("{inner}{}: {},", quote(&py_str(name)), quote(&py_str(value))));
    }
    lines.push(format!("{indent}}}"));
    lines.join("\n")
}

/// The `substs`, `variables` and `defines` of an autoconf_defaults target: the plain checks as
/// one dict each, a select() over the per-family arms appended with `|`.
pub fn fmt_defaults(target: &Target, indent: &str) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for (fn_name, attr) in DEFAULTS_ATTR {
        fn calls_of<'a>(items: &'a [CheckItem], fn_name: &str) -> Vec<&'a Call> {
            items
                .iter()
                .filter_map(CheckItem::as_call)
                .filter(|c| c.fn_name == fn_name)
                .collect()
        }
        let plain = calls_of(&target.checks, fn_name);
        let mut parts = Vec::new();
        if !plain.is_empty() {
            parts.push(fmt_defaults_dict(&plain, indent));
        }
        for family in target.selects.values() {
            let arms: IndexMap<String, Vec<&Call>> = family
                .iter()
                .map(|(label, items)| (label.clone(), calls_of(items, fn_name)))
                .collect();
            if arms.values().all(Vec::is_empty) {
                continue;
            }
            parts.push(fmt_select(&arms, indent, |items, inner| {
                fmt_defaults_dict(items, inner)
            }));
        }
        if !parts.is_empty() {
            out.insert(attr.to_string(), parts.join(" | "));
        }
    }
    out
}

/// An `autoconf(...)` rule: comments and location above it, then name, checks (the plain ones
/// plus one select() per family), the extra attributes, default_deps, visibility and deps, in
/// buildifier's attribute order.  An `autoconf_defaults(...)` rule renders its literal checks
/// as `substs` / `variables` / `defines` and the defaults it composes as `deps`.
pub fn render_target(target: &Target) -> String {
    let mut lines = comment_lines(&target.comments, "");
    if let Some(loc) = &target.loc {
        lines.push(format!("# {loc}"));
    }
    lines.push(format!("{}(", target.kind));
    lines.push(format!("{INDENT}name = {},", quote(&target.name)));
    let mut rendered: IndexMap<String, String> = IndexMap::new();
    if target.kind == "autoconf_defaults" {
        rendered.extend(fmt_defaults(target, INDENT));
        let deps: Vec<Dep> = target.default_deps.iter().chain(&target.deps).cloned().collect();
        if !deps.is_empty() || !target.default_deps_suffix.is_empty() || !target.deps_suffix.is_empty() {
            let suffix: Vec<String> = target
                .default_deps_suffix
                .iter()
                .chain(&target.deps_suffix)
                .cloned()
                .collect();
            rendered.insert("deps".to_string(), fmt_dep_list(&deps, &suffix, INDENT));
        }
    } else {
        if !target.checks.is_empty() || !target.selects.is_empty() {
            rendered.insert("checks".to_string(), fmt_all_checks(target, INDENT));
        }
        if !target.default_deps.is_empty() || !target.default_deps_suffix.is_empty() {
            rendered.insert(
                "default_deps".to_string(),
                fmt_dep_list(&target.default_deps, &target.default_deps_suffix, INDENT),
            );
        }
        if !target.deps.is_empty() || !target.deps_suffix.is_empty() {
            rendered.insert(
                "deps".to_string(),
                fmt_dep_list(&target.deps, &target.deps_suffix, INDENT),
            );
        }
    }
    for (key, value) in &target.attrs {
        rendered.insert(key.clone(), fmt_kwarg(key, value, INDENT));
    }
    for (key, (is_dict, expressions)) in &target.appended {
        // Lists concatenate, dicts union: what the decisions file adds comes last.
        let operator = if *is_dict { " | " } else { " + " };
        let mut parts: Vec<String> = rendered.get(key).cloned().into_iter().collect();
        parts.extend(expressions.iter().cloned());
        rendered.insert(key.clone(), parts.join(operator));
    }
    rendered.insert("visibility".to_string(), format!("[{}]", quote(&target.visibility)));
    let mut keys: Vec<&String> = rendered.keys().collect();
    keys.sort_by_key(|key| attr_sort_key(key));
    for key in keys {
        lines.push(format!("{INDENT}{key} = {},", rendered[key]));
    }
    lines.push(")".to_string());
    lines.join("\n")
}

/// buildifier's attribute order: a priority per well-known name, 0 (then alphabetical) for the
/// rest.
pub const ATTR_PRIORITY: [(&str, i32); 25] = [
    ("name", -99),
    ("archive", -98),
    ("gwt_name", -98),
    ("gwt_module", -97),
    ("size", -96),
    ("timeout", -95),
    ("testonly", -94),
    ("src", -93),
    ("srcdir", -92),
    ("srcs", -91),
    ("out", -90),
    ("outs", -89),
    ("hdrs", -88),
    ("has_services", -87),
    ("include", -86),
    ("of", -85),
    ("baseline", -84),
    ("package_name", -83),
    ("destdir", 1),
    ("exports", 2),
    ("runtime_deps", 3),
    ("deps", 4),
    ("implementation", 5),
    ("implements", 6),
    ("alwayslink", 7),
];

/// The sort key of an attribute: its buildifier priority, then its name.
pub fn attr_sort_key(name: &str) -> (i32, String) {
    let priority = ATTR_PRIORITY
        .iter()
        .find(|(attr, _)| *attr == name)
        .map_or(0, |(_, priority)| *priority);
    (priority, name.to_string())
}

/// Any other rule: its comments, then `kind(name = ..., attr = ..., ...)` in attribute order.
pub fn render_rule(rule: &Rule) -> String {
    let mut lines = comment_lines(&rule.comments, "");
    lines.push(format!("{}(", rule.kind));
    let mut ordered: Vec<&str> = vec!["name"];
    ordered.extend(rule.attrs.keys().filter(|k| *k != "name").map(String::as_str));
    ordered.sort_by_key(|key| attr_sort_key(key));
    for key in ordered {
        let value = if key == "name" {
            quote(&rule.name)
        } else {
            fmt(&rule.attrs[key], INDENT)
        };
        lines.push(format!("{INDENT}{key} = {value},"));
    }
    lines.push(")".to_string());
    lines.join("\n")
}

/// A top-level assignment under its comments.
pub fn render_assign(assign: &Assign) -> String {
    let mut lines = comment_lines(&assign.comments, "");
    lines.push(format!("{} = {}", assign.name, fmt(&assign.value, "")));
    lines.join("\n")
}

/// A comprehension statement: `[kind(...) for <over>]`, the attributes in attribute order.
pub fn render_each(each: &Each) -> String {
    let inner = format!("{INDENT}{INDENT}");
    let mut lines = comment_lines(&each.comments, "");
    lines.push("[".to_string());
    lines.push(format!("{INDENT}{}(", each.kind));
    let mut keys: Vec<&String> = each.attrs.keys().collect();
    keys.sort_by_key(|key| attr_sort_key(key));
    for key in keys {
        lines.push(format!("{inner}{key} = {},", fmt(&each.attrs[key], &inner)));
    }
    lines.push(format!("{INDENT})"));
    lines.push(format!("{INDENT}for {}", each.over));
    lines.push("]".to_string());
    lines.join("\n")
}

/// A statement of any kind as Starlark text.
pub fn render_statement(statement: &Statement) -> String {
    match statement {
        Statement::Target(target) => render_target(target),
        Statement::Rule(rule) => render_rule(rule),
        Statement::Assign(assign) => render_assign(assign),
        Statement::Each(each) => render_each(each),
        Statement::Raw(raw) => raw.text.trim_end_matches('\n').to_string(),
    }
}

/// Where a rule the generated text calls is loaded from; a `//` path is this repository's and
/// gets the rendering repo in front.  Found in the rendered text, so the comprehensions over
/// GNULIB_GENERATED_HDRS count too and a load stays even when every `Rule` of the kind is
/// replaced by BUILD.bazel's (cpio's `config`, the one autoconf_hdr Rule beside two
/// comprehensions of them).
pub const LOAD_FILES: [(&str, &str); 14] = [
    ("autoconf", "//autoconf:autoconf.bzl"),
    ("autoconf_defaults", "//autoconf:autoconf_defaults.bzl"),
    ("autoconf_hdr", "//autoconf:autoconf_hdr.bzl"),
    ("autoconf_linkopts", "//autoconf:autoconf_linkopts.bzl"),
    ("autoconf_package_info", "//autoconf:autoconf_package_info.bzl"),
    ("autoconf_srcs", "//autoconf:autoconf_srcs.bzl"),
    ("cc_gnulib_conditional_hdrs", "//gnulib:conditional_hdrs.bzl"),
    ("bool_flag", "@bazel_skylib//rules:common_settings.bzl"),
    ("string_flag", "@bazel_skylib//rules:common_settings.bzl"),
    ("copy_file", "@bazel_skylib//rules:copy_file.bzl"),
    ("write_file", "@bazel_skylib//rules:write_file.bzl"),
    ("cc_binary", "@rules_cc//cc:cc_binary.bzl"),
    ("cc_library", "@rules_cc//cc:cc_library.bzl"),
    ("cc_shared_library", "@rules_cc//cc:cc_shared_library.bzl"),
];
/// The file the check namespaces are loaded from.
pub const CHECKS_FILE: &str = "//autoconf:checks.bzl";
/// The check namespaces of `CHECKS_FILE`, loaded when the text reads a member of one.
pub const NAMESPACES: [&str; 3] = ["checks", "macros", "utils"];
/// A single-line `load()`: the quoted file and the symbol list.
pub static LOAD_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^load\(("[^"]+"),\s*(.+)\)$"#).expect("a valid pattern"));

/// `load("<path>", <symbols>)`, the symbols as written (`"x"`, `alias = "x"`); a `//` path gets
/// `repo` in front.
pub fn load_statement(path: &str, symbols: &[String], repo: &str) -> String {
    let file = if path.starts_with("//") {
        format!("{repo}{path}")
    } else {
        path.to_string()
    };
    format!("load({}, {})", quote(&file), symbols.join(", "))
}

/// One `load()` per file: the symbols of single-line statements for the same file joined and
/// sorted; multi-line statements pass through.  Sorted by file, as buildifier orders them.
pub fn merge_loads(statements: &[String]) -> Vec<String> {
    let mut by_file: IndexMap<String, IndexSet<String>> = IndexMap::new();
    let mut passthrough: Vec<String> = Vec::new();
    for statement in statements {
        let stripped = statement.trim();
        match LOAD_LINE_RE.captures(stripped) {
            Some(m) if !statement.contains('\n') => {
                by_file
                    .entry(m[1].to_string())
                    .or_default()
                    .extend(m[2].split(',').map(|s| s.trim().to_string()));
            }
            _ => passthrough.push(statement.clone()),
        }
    }
    let mut merged: Vec<String> = by_file
        .iter()
        .map(|(path, symbols)| {
            let mut symbols: Vec<&str> = symbols.iter().map(String::as_str).collect();
            symbols.sort_unstable();
            format!("load({path}, {})", symbols.join(", "))
        })
        .collect();
    merged.extend(passthrough);
    // NOTE(port): the Python sorts a `set`, so two statements of one file (a merged one and a
    // multi-line one) come out in hash order there; here they keep their first appearance.
    let unique: IndexSet<String> = merged.into_iter().collect();
    let mut out: Vec<String> = unique.into_iter().collect();
    out.sort_by_key(|s| {
        s.split('"')
            .nth(1)
            .expect("a load statement quotes its file")
            .to_string()
    });
    out
}

static GL_MACROS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bgl_macros\.").expect("a valid pattern"));

/// The `load()` statements the rendered body needs, one per file, sorted.
pub fn loads(body: &str, package: &Package, repo: &str, in_repo: bool) -> Vec<String> {
    let mut statements: Vec<String> = Vec::new();
    let kinds: IndexSet<&str> = package.targets.iter().map(|t| t.kind.as_str()).collect();
    for (kind, path) in LOAD_FILES {
        let called = Regex::new(&format!(r"(?m)^\s*{kind}\(")).expect("a valid pattern");
        if kinds.contains(kind) || called.is_match(body) {
            if kind == "autoconf" && in_repo {
                // The ports of this repository use the toolchain's cache rule under the same name.
                statements
                    .push("load(\"//autoconf:autoconf_toolchain.bzl\", autoconf = \"autoconf_cache\")".to_string());
            } else {
                statements.push(load_statement(path, &[quote(kind)], repo));
            }
        }
    }
    // `utils.AC_LANG_PROGRAM(`, not ppp's source "pppd/utils.c": the namespaces' members are
    // macro-cased.
    let symbols: Vec<String> = NAMESPACES
        .iter()
        .filter(|s| {
            let member = fancy_regex::Regex::new(&format!(r"(?<![\w/]){s}\.(?=[A-Z_])")).expect("a valid pattern");
            member.is_match(body).unwrap_or(false)
        })
        .map(|s| quote(s))
        .collect();
    if !symbols.is_empty() {
        statements.push(load_statement(CHECKS_FILE, &symbols, repo));
    }
    if GL_MACROS_RE.is_match(body) {
        statements.push(load_statement(
            "//gnulib:macros.bzl",
            &["gl_macros = \"macros\"".to_string()],
            repo,
        ));
    }
    for statement in package.before.iter().chain(&package.after) {
        let (kind, load_from, load_symbol) = match statement {
            Statement::Rule(rule) => (&rule.kind, &rule.load_from, &rule.load_symbol),
            Statement::Each(each) => (&each.kind, &each.load_from, &each.load_symbol),
            _ => continue,
        };
        let Some(load_from) = load_from.as_deref().filter(|f| !f.is_empty()) else {
            continue;
        };
        let symbol = load_symbol.as_deref().filter(|s| !s.is_empty()).unwrap_or(kind);
        // `selects.config_setting_group` loads `selects`.
        let local = kind.split('.').next().unwrap_or_default();
        let entry = if symbol == local {
            quote(symbol)
        } else {
            format!("{local} = {}", quote(symbol))
        };
        statements.push(load_statement(load_from, &[entry], repo));
    }
    // The decisions' loads (`package.loads`) merge into the same files' statements.
    statements.extend(package.loads.iter().cloned());
    merge_loads(&statements)
}

static LOAD_START_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^load\(").expect("a valid pattern"));

/// The top-level `load(...)` statements of a BUILD text (multi-line ones included) and the text
/// without them.
pub fn split_loads(text: &str) -> (Vec<String>, String) {
    let mut loads: Vec<String> = Vec::new();
    let mut rest = String::new();
    let mut pos = 0;
    for m in LOAD_START_RE.find_iter(text) {
        if m.start() < pos {
            continue;
        }
        let mut depth = 0i64;
        let mut end = m.start();
        for (offset, byte) in text.as_bytes()[m.start()..].iter().enumerate() {
            end = m.start() + offset;
            if *byte == b'(' {
                depth += 1;
            } else if *byte == b')' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        end += 1;
        if text.as_bytes().get(end) == Some(&b'\n') {
            end += 1;
        }
        rest.push_str(&text[pos..m.start()]);
        loads.push(text[m.start()..end].trim_end_matches('\n').to_string());
        pos = end;
    }
    rest.push_str(&text[pos..]);
    (loads, rest)
}

static CALL_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([A-Za-z_][A-Za-z0-9_.]*)\(").expect("a valid pattern"));
static NAME_KWARG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bname\s*=\s*"([^"]+)""#).expect("a valid pattern"));

/// The `name` of every top-level rule call in a BUILD text, in order.
pub fn rule_names(text: &str) -> Vec<String> {
    rule_kinds(text).into_keys().collect()
}

/// The `name` of every top-level rule call in a BUILD text, in order, with the rule called
/// (`cc_library`, `alias`, `string_flag`; `native.alias` as `alias`).  Parsed as Starlark; a
/// text the parser rejects falls back to a scan of the calls that start at column 0.
pub fn rule_kinds(text: &str) -> IndexMap<String, String> {
    let mut kinds: IndexMap<String, String> = IndexMap::new();
    let Ok(module) = starlark::parse(text) else {
        for m in CALL_START_RE.captures_iter(text) {
            let from = m.get(0).map_or(0, |whole| whole.end());
            let end = text[from..].find("\n)").map_or(text.len(), |i| from + i);
            if let Some(name) = NAME_KWARG_RE.captures(&text[from..end]) {
                let kind = m[1].rsplit('.').next().unwrap_or_default();
                kinds.insert(name[1].to_string(), kind.to_string());
            }
        }
        return kinds;
    };
    for statement in &module.body {
        let StmtKind::Expr(expr) = &statement.kind else {
            continue;
        };
        let Some((func, _, keywords)) = expr.as_call() else {
            continue;
        };
        let kind = match &func.kind {
            ExprKind::Name(name) => name,
            ExprKind::Attribute { attr, .. } => attr,
            _ => continue,
        };
        for keyword in keywords {
            if keyword.arg.as_deref() == Some("name")
                && let Some(name) = keyword.value.as_str()
            {
                kinds.insert(name.to_string(), kind.clone());
            }
        }
    }
    kinds
}

/// The target names a statement declares (a Raw may hold several rules).
pub fn statement_names(statement: &Statement) -> Vec<String> {
    match statement {
        Statement::Target(target) => vec![target.name.clone()],
        Statement::Rule(rule) => vec![rule.name.clone()],
        Statement::Raw(raw) => rule_names(&raw.text),
        Statement::Assign(_) | Statement::Each(_) => Vec::new(),
    }
}

/// Drop the generated statements whose every declared name the hand-written BUILD.bazel declares
/// too (`hand_names`): that rule stands under the label instead, and consumers are unchanged.  A
/// Raw statement holding a replaced rule among others is kept whole: that case is reported, not
/// resolved.  A constant nothing left reads goes with them, the readers being the remaining
/// statements and `hand_text`, the BUILD.bazel's text (gmp's NO_WARNINGS goes once every library
/// is replaced; bison's stays for COPTS, libpcap's for the program BUILD.bazel declares with it).
/// Returns the names dropped, for the report and the macro's docstring.
pub fn omit_replaced(package: &mut Package, hand_names: &IndexSet<String>, hand_text: &str) -> Vec<String> {
    let mut replaced: Vec<String> = Vec::new();
    drop_replaced(
        &mut package.targets,
        |t| vec![t.name.clone()],
        hand_names,
        &mut replaced,
    );
    drop_replaced(&mut package.before, statement_names, hand_names, &mut replaced);
    drop_replaced(&mut package.after, statement_names, hand_names, &mut replaced);
    if !replaced.is_empty() {
        // Every statement's rendering under an identity: the targets, then before, then after.
        let mut rendered: IndexMap<usize, String> = IndexMap::new();
        for (key, target) in package.targets.iter().enumerate() {
            rendered.insert(key, render_target(target));
        }
        let first_before = package.targets.len();
        let first_after = first_before + package.before.len();
        let mut before: Vec<(usize, Statement)> = package
            .before
            .drain(..)
            .enumerate()
            .map(|(i, s)| (first_before + i, s))
            .collect();
        let mut after: Vec<(usize, Statement)> = package
            .after
            .drain(..)
            .enumerate()
            .map(|(i, s)| (first_after + i, s))
            .collect();
        for (key, statement) in before.iter().chain(&after) {
            rendered.insert(*key, render_statement(statement));
        }
        loop {
            let unread: Vec<(usize, Statement)> = before
                .iter()
                .chain(&after)
                .filter(|(key, st)| {
                    let Statement::Assign(assign) = st else {
                        return false;
                    };
                    let reads = Regex::new(&format!(r"\b{}\b", regex::escape(&assign.name))).expect("a valid pattern");
                    let mut texts: Vec<&str> = rendered
                        .iter()
                        .filter(|(k, _)| *k != key)
                        .map(|(_, text)| text.as_str())
                        .collect();
                    texts.push(hand_text);
                    !reads.is_match(&texts.join("\n"))
                })
                .cloned()
                .collect();
            if unread.is_empty() {
                break;
            }
            // NOTE(port): the Python drops by equality (`st not in unread`), so an equal
            // statement elsewhere goes too, its rendering staying in `rendered`.
            before.retain(|(_, st)| !unread.iter().any(|(_, u)| u == st));
            after.retain(|(_, st)| !unread.iter().any(|(_, u)| u == st));
            for (key, _) in &unread {
                rendered.shift_remove(key);
            }
        }
        package.before = before.into_iter().map(|(_, s)| s).collect();
        package.after = after.into_iter().map(|(_, s)| s).collect();
    }
    replaced
}

/// Remove from `statements`, in place, the ones whose every declared name is in `hand_names`,
/// appending the names to `replaced`.
fn drop_replaced<T>(
    statements: &mut Vec<T>,
    names_of: impl Fn(&T) -> Vec<String>,
    hand_names: &IndexSet<String>,
    replaced: &mut Vec<String>,
) {
    statements.retain(|statement| {
        let declared = names_of(statement);
        if !declared.is_empty() && declared.iter().all(|n| hand_names.contains(n)) {
            replaced.extend(declared);
            return false;
        }
        true
    });
}

/// The whole BUILD text of a package: its docstring or banner, the loads, then the statements.
pub fn render_package(package: &Package, repo: &str, in_repo: bool) -> String {
    let mut rendered: Vec<String> = package.before.iter().map(render_statement).collect();
    rendered.extend(package.targets.iter().map(render_target));
    rendered.extend(package.after.iter().map(render_statement));
    let body = rendered.join("\n\n");
    // A generated file's banner is a comment block; any other docstring is quoted.
    let head = if package.docstring.starts_with('#') {
        package.docstring.clone()
    } else if package.docstring.contains('\n') {
        format!("\"\"\"{}\n\"\"\"", package.docstring)
    } else {
        format!("\"\"\"{}\"\"\"", package.docstring)
    };
    let mut parts = vec![head, String::new()];
    parts.extend(loads(&body, package, repo, in_repo));
    parts.push(String::new());
    parts.push(body);
    format!("{}\n", parts.join("\n").trim_end_matches('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Loc;

    /// The copts constant that turns warnings off (`common.NO_WARNINGS`).
    const NO_WARNINGS: &str = "NO_WARNINGS";

    /// `common.no_warnings_statement`: the `NO_WARNINGS` select, one per package.
    fn no_warnings_statement() -> Statement {
        let mut assign = Assign::new(
            NO_WARNINGS,
            Raw::new(
                "select({\n    \"@rules_cc//cc/compiler:clang-cl\": [\"/w\"],\n    \"@rules_cc//cc/compiler:msvc-cl\": [\"/w\"],\n    \"//conditions:default\": [\"-w\"],\n})",
            ),
        );
        assign.comments = vec![
            "Warnings off on every compiler: a consumer cannot act on upstream's and cannot change".to_string(),
            "the flags of a module it depends on.".to_string(),
        ];
        Statement::Assign(assign)
    }

    fn call(fn_name: &str, args: Vec<AttrValue>) -> Call {
        Call {
            fn_name: fn_name.to_string(),
            args,
            ..Default::default()
        }
    }

    fn commented(mut call: Call, comments: &[&str]) -> Call {
        call.comments = comments.iter().map(|c| c.to_string()).collect();
        call
    }

    fn rule(kind: &str, name: &str, attrs: Vec<(&str, AttrValue)>) -> Statement {
        let mut rule = Rule::new(kind, name);
        rule.attrs = attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        Statement::Rule(rule)
    }

    fn loc(file: &str, line: u32) -> Loc {
        Loc::new(file, Some(line))
    }

    fn names(items: &[&str]) -> IndexSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn count(text: &str, needle: &str) -> usize {
        text.matches(needle).count()
    }

    fn index(text: &str, needle: &str) -> usize {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {text:?}"))
    }

    #[test]
    fn test_target_attrs_in_buildifier_order() {
        let mut target = Target::new("autoconf");
        target.attrs.insert("copts".to_string(), AttrValue::from(vec!["-w"]));
        let text = render_target(&target);
        assert_eq!(
            text.lines().skip(1).collect::<Vec<_>>(),
            vec![
                "    name = \"autoconf\",",
                "    copts = [\"-w\"],",
                "    visibility = [\"//visibility:public\"],",
                ")",
            ]
        );
    }

    #[test]
    fn test_values() {
        assert_eq!(fmt(&AttrValue::from("a\"b"), ""), "\"a\\\"b\"");
        assert_eq!(fmt(&AttrValue::from(1), ""), "1");
        assert_eq!(fmt(&AttrValue::from(true), ""), "True");
        assert_eq!(fmt(&AttrValue::from(vec!["x"]), ""), "[\"x\"]");
        assert_eq!(
            fmt(&AttrValue::from(vec!["x", "y"]), "    "),
            "[\n        \"x\",\n        \"y\",\n    ]"
        );
        assert_eq!(
            fmt(&AttrValue::from("int a;\nint b;"), ""),
            "\"\"\"\\\nint a;\nint b;\"\"\""
        );
        assert_eq!(
            fmt(&call("checks.AC_SUBST", vec!["X".into(), 1.into()]).into(), ""),
            "checks.AC_SUBST(\"X\", 1)"
        );
        let try_compile = Call::new("checks.AC_TRY_COMPILE")
            .kwarg("language", "cpp")
            .kwarg("name", "v")
            .kwarg("code", "x");
        assert_eq!(
            fmt(&try_compile.into(), ""),
            "checks.AC_TRY_COMPILE(\n    name = \"v\",\n    code = \"x\",\n    language = \"cpp\",\n)"
        );
    }

    #[test]
    fn test_render_package() {
        let mut target = Target::new("gl_FOO");
        target.loc = Some(loc("m4/foo.m4", 9));
        target.checks = vec![
            commented(
                call("checks.AC_DEFINE", vec!["HAVE_FOO".into(), 1.into()]),
                &["m4/foo.m4:~12: AC_DEFINE([HAVE_FOO])"],
            )
            .into(),
            Call {
                returns_list: true,
                ..commented(
                    call("macros.AC_CHECK_HEADERS", vec![vec!["a.h", "b.h"].into()]),
                    &["headers"],
                )
            }
            .into(),
            call("checks.AC_SUBST", vec!["BAR".into(), "x".into()]).into(),
        ];
        target.add_dep("//gnulib/m4/zed", Some("AC_REQUIRE([gl_ZED])"));
        target.add_dep(":gl_BAR", None);
        target.add_dep("@other//x", None);
        let mut foo = Target::new("foo");
        foo.deps = vec![Dep::new(":gl_FOO")];
        let mut package = Package::new("m4/foo", "https://example.org/foo.m4");
        package.targets = vec![target, foo];
        let expected = r#""""https://example.org/foo.m4"""

load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks", "macros")

# m4/foo.m4:9
autoconf(
    name = "gl_FOO",
    checks = [
        # m4/foo.m4:~12: AC_DEFINE([HAVE_FOO])
        checks.AC_DEFINE("HAVE_FOO", 1),
    ] + macros.AC_CHECK_HEADERS(
        # headers
        [
            "a.h",
            "b.h",
        ],
    ) + [
        checks.AC_SUBST("BAR", "x"),
    ],
    visibility = ["//visibility:public"],
    deps = [
        ":gl_BAR",
        "//gnulib/m4/zed",  # AC_REQUIRE([gl_ZED])
        "@other//x",
    ],
)

autoconf(
    name = "foo",
    visibility = ["//visibility:public"],
    deps = [":gl_FOO"],
)
"#;
        assert_eq!(render_package(&package, "", true), expected);
    }

    #[test]
    fn test_multiline_comments_stay_comments() {
        let mut target = Target::new("t");
        target.checks =
            vec![commented(call("checks.AC_DEFINE", vec!["X".into()]), &["a\nb", "first\nsecond\n"]).into()];
        let text = render_target(&target);
        for line in text.lines() {
            let stripped = line.trim_start();
            assert!(
                line.trim().is_empty()
                    || stripped.starts_with('#')
                    || line.contains('(')
                    || [")", "],", "]"].contains(&line.trim())
                    || ["name", "checks", "visibility", "checks."]
                        .iter()
                        .any(|p| stripped.starts_with(p)),
                "{line}"
            );
        }
        assert!(text.contains("        # a\n        # b\n        # first\n        # second\n        #\n"));
    }

    #[test]
    fn test_strip_annotations() {
        let mut target = Target::new("gl_FOO");
        target.loc = Some(loc("m4/foo.m4", 9));
        target.comments = vec!["AC_DEFUN([gl_FOO])".to_string()];
        target.checks = vec![
            commented(
                call("checks.AC_DEFINE", vec!["HAVE_FOO".into(), 1.into()]),
                &["m4/foo.m4:~12: AC_DEFINE([HAVE_FOO])"],
            )
            .into(),
            Call::new("checks.AC_TRY_COMPILE")
                .kwarg(
                    "code",
                    commented(
                        call(
                            "utils.AC_LANG_PROGRAM",
                            vec![AttrValue::List(Vec::new()), AttrValue::List(Vec::new())],
                        ),
                        &["x"],
                    ),
                )
                .into(),
        ];
        target
            .arm("@platforms//os:windows", None)
            .push(commented(call("checks.AC_DEFINE", vec!["W".into()]), &["w"]).into());
        target.add_dep("//gnulib/m4/zed", Some("AC_REQUIRE([gl_ZED])"));
        let mut package = Package::new("", "d");
        package.targets = vec![target];
        strip_annotations(&mut package);
        let text = render_package(&package, "", true);
        let (_, rest) = text.split_once('\n').expect("a docstring line");
        assert!(!rest.replace("//", "").contains('#'), "{text}");
    }

    #[test]
    fn test_external_loads() {
        let mut target = Target::new("t");
        target.checks = vec![
            Call {
                returns_list: true,
                ..call("gl_macros.GL_NEXT_HEADERS", vec![vec!["x.h"].into()])
            }
            .into(),
        ];
        let mut package = Package::new("", "d");
        package.targets = vec![target];
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(text.contains("load(\"@rules_cc_autoconf//autoconf:autoconf.bzl\", \"autoconf\")"));
        assert!(text.contains("load(\"@rules_cc_autoconf//gnulib:macros.bzl\", gl_macros = \"macros\")"));
        assert!(!text.contains("checks.bzl"));
    }

    #[test]
    fn test_one_select_per_flag() {
        // Host OS arms share a select(); each configure option gets its own, with its own
        // default arm, so two enabled options never match together.
        let mut target = Target::new("t");
        target
            .arm("@platforms//os:windows", None)
            .push(call("checks.AC_DEFINE", vec!["W".into(), 1.into()]).into());
        target.arm("//conditions:default", None);
        target
            .arm(":a_enabled", Some(":a_enabled"))
            .push(call("checks.AC_DEFINE", vec!["A".into(), 1.into()]).into());
        target.arm("//conditions:default", Some(":a_enabled"));
        target
            .arm(":b_enabled", Some(":b_enabled"))
            .push(call("checks.AC_DEFINE", vec!["B".into(), 1.into()]).into());
        target.arm("//conditions:default", Some(":b_enabled"));
        let text = render_target(&target);
        assert_eq!(count(&text, "select({"), 3);
        assert_eq!(count(&text, "\"//conditions:default\": []"), 3);
        assert!(index(&text, "os:windows") < index(&text, ":a_enabled"));
        assert!(index(&text, ":a_enabled") < index(&text, ":b_enabled"));
    }

    #[test]
    fn test_conditional_includes_keep_their_order() {
        // buildifier sorts `includes` lists; a preprocessor conditional must not be.
        let mut target = Target::new("t");
        target.checks.push(
            call("macros.AC_CHECK_MEMBERS", vec![vec!["struct dirent.d_ino"].into()])
                .kwarg(
                    "includes",
                    vec![
                        "#if HAVE_DIRENT_H",
                        "# include <dirent.h>",
                        "#else",
                        "# include <sys/dir.h>",
                        "#endif",
                    ],
                )
                .into(),
        );
        target.checks.push(
            call("checks.AC_CHECK_DECL", vec!["x".into()])
                .kwarg("includes", vec!["#include <a.h>", "#include <b.h>"])
                .into(),
        );
        // Two conditionals: the second `#endif` is a repeated entry, which buildifier would
        // drop; it joins the line before it.
        target.checks.push(
            call("macros.AC_CHECK_HEADERS", vec![vec!["net/route.h"].into()])
                .kwarg(
                    "includes",
                    vec![
                        "#ifdef HAVE_SYS_PARAM_H",
                        "",
                        "# include <sys/param.h>",
                        "#endif",
                        "",
                        "#ifdef HAVE_SYS_SOCKET_H",
                        "# include <sys/socket.h>",
                        "#endif",
                    ],
                )
                .into(),
        );
        let text = render_target(&target);
        assert_eq!(count(&text, "# do not sort"), 2);
        assert_eq!(text.lines().filter(|line| line.trim() == "\"\",").count(), 1);
        assert!(index(&text, "# do not sort") < index(&text, "#if HAVE_DIRENT_H"));
        assert_eq!(count(&text, "\"#endif\","), 2);
        assert_eq!(count(&text, "# include <sys/socket.h>\n#endif\"\"\","), 1);
    }

    #[test]
    fn test_omit_replaced() {
        // A generated target whose name the hand-written BUILD.bazel declares is left out,
        // whatever statement kind carried it; the names come back for the report and the
        // macro's docstring, and the rest is untouched.
        let mut package = Package::new("", "");
        let mut target = Target::new("autoconf");
        target.checks = vec![call("checks.AC_DEFINE", vec!["X".into(), 1.into()]).into()];
        package.targets.push(target);
        package
            .after
            .push(rule("cc_library", "foo", vec![("srcs", vec!["foo.c"].into())]));
        package.after.push(rule(
            "cc_binary",
            "bar",
            vec![("srcs", vec!["bar.c"].into()), ("deps", vec![":foo"].into())],
        ));
        package.after.push(Statement::Raw(Raw::new(
            "genrule(\n    name = \"gen_h\",\n    outs = [\"gen.h\"],\n    cmd = \"touch $@\",\n)",
        )));
        let hand = "load(\":autoconf.bzl\", \"configure\")\nload(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")\n\nconfigure()\n\ncc_library(\n    name = \"foo\",\n    srcs = [\"foo.c\", \"foo_extra.c\"],\n    hdrs = [\"foo.h\"],\n)\n\ngenrule(\n    name = \"gen_h\",\n    srcs = [\"gen.h.in\"],\n    outs = [\"gen.h\"],\n    cmd = \"sed s/@V@/1/ $< > $@\",\n)\n";
        let hand_names: IndexSet<String> = rule_names(hand).into_iter().collect();
        assert_eq!(omit_replaced(&mut package, &hand_names, ""), vec!["foo", "gen_h"]);
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(!text.contains("name = \"foo\""));
        assert!(!text.contains("name = \"gen_h\""));
        assert!(text.contains("name = \"bar\"")); // untouched, still depends on :foo
        assert_eq!(
            rule_names("cc_library(\n    name = \"x\",\n    srcs = select({\"a\": []}),\n)\n"),
            vec!["x"]
        );
        let kinds = rule_kinds(
            "native.alias(\n    name = \"x\",\n    actual = \":y\",\n)\nstring_flag(name = \"f\", build_setting_default = \"a\")\n",
        );
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
            vec![
                ("x".to_string(), "alias".to_string()),
                ("f".to_string(), "string_flag".to_string())
            ]
        );
        // Not parseable (a dangling `if`): the column-0 scan still finds the names.
        assert_eq!(
            rule_names(
                "x = [1,]\nfoo(\n    name = \"a\",\n)\nbar(name = \"b\", deps = [\":a\"] + glob([\"*\"]),)\nif True:\n"
            ),
            vec!["a", "b"]
        );
    }

    #[test]
    fn test_omit_replaced_keeps_no_warnings_behind_copts() {
        // NO_WARNINGS stays when BUILD.bazel replaces every rule that named it but COPTS still
        // reads it (bison: BUILD.bazel declares the program, the gnulib library compiles with
        // COPTS), and goes when nothing is left that does (gmp).
        let mut package = Package::new("", "");
        package.before.push(no_warnings_statement());
        package.before.push(Statement::Assign(Assign::new(
            "COPTS",
            Raw::new(format!("{NO_WARNINGS} + [\"-DX\"]")),
        )));
        package.after.push(rule(
            "cc_library",
            "lib",
            vec![("srcs", vec!["lib.c"].into()), ("copts", Raw::new("COPTS").into())],
        ));
        package.after.push(rule(
            "cc_binary",
            "prog",
            vec![("srcs", vec!["prog.c"].into()), ("copts", Raw::new(NO_WARNINGS).into())],
        ));
        assert_eq!(omit_replaced(&mut package, &names(&["prog"]), ""), vec!["prog"]);
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(text.contains("NO_WARNINGS = select("));
        assert!(text.contains("COPTS = NO_WARNINGS + [\"-DX\"]"));
        let mut package = Package::new("", "");
        package.before.push(no_warnings_statement());
        package.after.push(rule(
            "cc_binary",
            "prog",
            vec![("srcs", vec!["prog.c"].into()), ("copts", Raw::new(NO_WARNINGS).into())],
        ));
        omit_replaced(&mut package, &names(&["prog"]), "");
        assert!(!render_package(&package, "@rules_cc_autoconf", false).contains("NO_WARNINGS"));
        // BUILD.bazel's own program reads it (libpcap): kept at the top level, where it is
        // loadable.
        let mut package = Package::new("", "");
        package.before.push(no_warnings_statement());
        package.after.push(rule(
            "cc_binary",
            "prog",
            vec![("srcs", vec!["prog.c"].into()), ("copts", Raw::new(NO_WARNINGS).into())],
        ));
        let hand = "load(\":autoconf.bzl\", \"NO_WARNINGS\", \"configure\")\n\nconfigure()\n\ncc_binary(\n    name = \"prog\",\n    srcs = [\"prog.c\"],\n    copts = NO_WARNINGS,\n)\n";
        omit_replaced(&mut package, &names(&["prog"]), hand);
        assert!(render_package(&package, "@rules_cc_autoconf", false).contains("NO_WARNINGS = select("));
        // Any constant: one only the replaced rule read goes, with the one only it read in turn.
        let mut package = Package::new("", "");
        package
            .before
            .push(Statement::Assign(Assign::new("PROG_HDRS", vec!["prog.h"])));
        package.before.push(Statement::Assign(Assign::new(
            "PROG_SRCS",
            Raw::new("[\"prog.c\"] + PROG_HDRS"),
        )));
        package
            .before
            .push(Statement::Assign(Assign::new("LIB_SRCS", vec!["lib.c"])));
        package
            .after
            .push(rule("cc_library", "lib", vec![("srcs", Raw::new("LIB_SRCS").into())]));
        package
            .after
            .push(rule("cc_binary", "prog", vec![("srcs", Raw::new("PROG_SRCS").into())]));
        assert_eq!(omit_replaced(&mut package, &names(&["prog"]), ""), vec!["prog"]);
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(text.contains("LIB_SRCS = ") && !text.contains("PROG_SRCS") && !text.contains("PROG_HDRS"));
    }

    #[test]
    fn test_each() {
        // A comprehension statement: the rule once over a table, its load() found, comments
        // stripped with the rest.
        let mut package = Package::new("", "");
        let mut options = Assign::new(
            "BOOL_OPTIONS",
            AttrValue::Dict(IndexMap::from([
                ("nls".to_string(), AttrValue::Bool(true)),
                ("dfltcc".to_string(), AttrValue::Bool(false)),
            ])),
        );
        options.comments = vec!["nls: NLS".to_string()];
        package.before.push(Statement::Assign(options));
        package.before.push(Statement::Each(Each {
            kind: "bool_flag".to_string(),
            attrs: IndexMap::from([
                ("name".to_string(), Raw::new("name").into()),
                ("build_setting_default".to_string(), Raw::new("default").into()),
                ("visibility".to_string(), vec!["//visibility:public"].into()),
            ]),
            over: "name, default in BOOL_OPTIONS.items()".to_string(),
            comments: Vec::new(),
            load_from: Some("@bazel_skylib//rules:common_settings.bzl".to_string()),
            load_symbol: None,
        }));
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(text.contains("load(\"@bazel_skylib//rules:common_settings.bzl\", \"bool_flag\")"));
        assert!(text.contains(concat!(
            "# nls: NLS\nBOOL_OPTIONS = {\n    \"dfltcc\": False,\n    \"nls\": True,\n}\n\n[\n    bool_flag(\n",
            "        name = name,\n        build_setting_default = default,\n",
            "        visibility = [\"//visibility:public\"],\n    )\n    for name, default in BOOL_OPTIONS.items()\n]"
        )));
        strip_annotations(&mut package);
        let Statement::Assign(options) = &package.before[0] else {
            panic!("an Assign");
        };
        assert!(options.comments.is_empty());
        assert!(statement_names(&package.before[1]).is_empty());
    }

    #[test]
    fn test_dict_items_in_buildifier_order() {
        // Dict keys as buildifier's unsorted-dict-items wants them: string order, the default
        // condition after the rest, underscore keys last.
        let dict: IndexMap<String, AttrValue> = ["zeta", "_under", "//conditions:default", "__dunder", "<lt>", "libc"]
            .into_iter()
            .map(|k| (k.to_string(), AttrValue::Int(1)))
            .collect();
        let text = fmt(&AttrValue::Dict(dict), "");
        let lines: Vec<&str> = text.lines().collect();
        let keys: Vec<&str> = lines[1..lines.len() - 1]
            .iter()
            .map(|line| line.split('"').nth(1).expect("a quoted key"))
            .collect();
        assert_eq!(
            keys,
            vec!["<lt>", "libc", "zeta", "//conditions:default", "__dunder", "_under"]
        );
    }

    #[test]
    fn test_split_loads() {
        let (loads, rest) = split_loads("x = 1\nload(\"a\", \"b\")\nload(\n  \"c\",\n  \"d\",\n)\ny = 2\n");
        assert_eq!(loads, vec!["load(\"a\", \"b\")", "load(\n  \"c\",\n  \"d\",\n)"]);
        assert_eq!(rest, "x = 1\ny = 2\n");
    }
}
