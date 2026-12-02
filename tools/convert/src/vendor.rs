//! Vendor the hand ports a converted project uses into the project itself.
//!
//! With `--vendor-ports` the generated project depends on rules_cc_autoconf for its rules only.
//! Every `@rules_cc_autoconf//gnulib/m4/...` (and `//autoconf/macros/...`,
//! `//gnulib/macros/...`) port the conversion resolved is copied, with the ports it depends on
//! in turn, into `third_party/rules_cc_autoconf/<package>/BUILD.bazel` of the project, labels
//! rewritten, and the project's references point at the copies.  The copies are pinned to the
//! gnulib snapshot the project was converted against: later changes to the ports in
//! rules_cc_autoconf do not reach it.
//!
//! What stays with rules_cc_autoconf: the rules and two ports that are rule implementations
//! rather than check data (AC_C_INLINE, AC_C_RESTRICT); the report says so.  The headers'
//! `:defaults` targets are ports like the rest: the `default_deps` that name them are rewritten
//! and the packages copied.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::{Captures, NoExpand, Regex};

use crate::index::PortIndex;
use crate::ir::{AttrValue, Call, CheckItem, Package, Raw, Statement};
use crate::modulebazel;
use crate::ownership;
use crate::translate::ProjectState;

/// Where the copies go in the project.
pub const VENDOR_ROOT: &str = "third_party/rules_cc_autoconf";
/// Ports that are rule implementations (a resolver binary, private rule machinery), not check
/// data: they stay references to rules_cc_autoconf.
pub const NOT_VENDORED: [&str; 2] = ["autoconf/macros/AC_C_INLINE", "autoconf/macros/AC_C_RESTRICT"];

/// A port label in the generated project (`@rules_cc_autoconf//gnulib/m4/chown:gl_FUNC_CHOWN`)
/// or in a port's own BUILD file (`//gnulib/m4/chown`).
static PORT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#""(?:@rules_cc_autoconf)?//((?:gnulib/m4|autoconf/macros|gnulib/macros)/[A-Za-z0-9_.+-]+)(:[A-Za-z0-9_.+-]+)?""#,
    )
    .expect("a valid regex")
});
/// The same inside a port's own files, any target name (a file label too): the groups of both
/// patterns are the package and the `:target` part, which `vendored_label` rewrites.
static PORT_PACKAGE_IN_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""//((?:gnulib/m4|autoconf/macros|gnulib/macros)/[A-Za-z0-9_.+-]+)(:[^"]*)?""#).expect("a valid regex")
});
static GNULIB_SUBPACKAGES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""//gnulib(/m4)?:__subpackages__""#).expect("a valid regex"));
static GNULIB_TESTS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""//gnulib/tests/[^"]*""#).expect("a valid regex"));
const LOAD_CACHE_RULE: &str = r#"load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")"#;
const LOAD_RULE: &str = r#"load("@rules_cc_autoconf//autoconf:autoconf.bzl", "autoconf")"#;

/// The copies `vendor_ports` makes and what it has to say about them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Vendored {
    /// Output path (relative to the module root, under `VENDOR_ROOT`) -> content.
    pub files: IndexMap<String, String>,
    /// The port packages copied, sorted: the referenced ones and their closure.
    pub packages: Vec<String>,
    /// Lines for the report: the count, what stays with rules_cc_autoconf, a package not found.
    pub notes: Vec<String>,
}

/// Rewrite `package` to use copies of its ports and return the copies; `confined` is the
/// visibility the copies get, the converted tree's own packages (the Python's default is
/// `//:__subpackages__`).  `_state` and `_index` are the Python's parameters, which it does not
/// read either.
pub fn vendor_ports(
    package: &mut Package,
    _state: Option<&ProjectState>,
    _index: &PortIndex,
    workspace: &Path,
    rules_version: &str,
    confined: &str,
) -> Vendored {
    let mut out = Vendored::default();
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    rewrite_package(package, &mut referenced);
    let closure = closure(&referenced, workspace, &mut out.notes);
    out.packages = closure.into_iter().collect();
    for pkg in &out.packages {
        out.files.extend(copy_package(pkg, workspace, rules_version, confined));
    }
    out.notes.insert(
        0,
        format!(
            "ports vendored: {} packages under {VENDOR_ROOT}/ (no dependency on rules_cc_autoconf's gnulib ports; \
             the rules themselves still come from it)",
            out.packages.len()
        ),
    );
    let anywhere = referenced_anywhere(package, &out.files);
    let kept: Vec<&str> = NOT_VENDORED
        .iter()
        .copied()
        .filter(|pkg| anywhere.contains(*pkg))
        .collect();
    if !kept.is_empty() {
        out.notes.push(format!(
            "still referenced from rules_cc_autoconf (rule implementations, not check data): {}",
            kept.join(", ")
        ));
    }
    out
}

fn referenced_anywhere(package: &Package, files: &IndexMap<String, String>) -> BTreeSet<String> {
    let mut texts: Vec<&str> = files.values().map(String::as_str).collect();
    for target in &package.targets {
        texts.extend(
            target
                .deps
                .iter()
                .chain(&target.default_deps)
                .map(|dep| dep.label.as_str()),
        );
    }
    texts
        .iter()
        .flat_map(|text| {
            PORT_LABEL_RE
                .captures_iter(&format!("\"{text}\""))
                .map(|m| m[1].to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

// -- references in the generated package -------------------------------------

fn vendored_label(m: &Captures<'_>) -> String {
    let pkg = &m[1];
    let target = m.get(2).map_or("", |g| g.as_str());
    if NOT_VENDORED.contains(&pkg) {
        return format!("\"@rules_cc_autoconf//{pkg}{target}\"");
    }
    format!("\"//{VENDOR_ROOT}/{pkg}{target}\"")
}

fn rewrite_text(text: &str, referenced: &mut BTreeSet<String>) -> String {
    for m in PORT_LABEL_RE.captures_iter(text) {
        if !NOT_VENDORED.contains(&&m[1]) {
            referenced.insert(m[1].to_string());
        }
    }
    PORT_LABEL_RE
        .replace_all(text, |m: &Captures<'_>| vendored_label(m))
        .into_owned()
}

/// A string value (a label among others) with its port labels rewritten.
fn rewrite_str(text: &str, referenced: &mut BTreeSet<String>) -> String {
    if !text.contains("//") {
        return text.to_string();
    }
    let rewritten = rewrite_text(&format!("\"{text}\""), referenced);
    rewritten[1..rewritten.len() - 1].to_string()
}

/// A dict value (attributes, a select's arms) with its keys and values rewritten.
fn rewrite_dict(value: &mut IndexMap<String, AttrValue>, referenced: &mut BTreeSet<String>) {
    let mut out = IndexMap::with_capacity(value.len());
    for (key, mut item) in value.drain(..) {
        rewrite_value(&mut item, referenced);
        out.insert(rewrite_str(&key, referenced), item);
    }
    *value = out;
}

/// A checks list with every Call and Raw rewritten in place.
fn rewrite_items(items: &mut [CheckItem], referenced: &mut BTreeSet<String>) {
    for item in items {
        match item {
            CheckItem::Call(call) => rewrite_call(call, referenced),
            CheckItem::Raw(raw) => rewrite_raw(raw, referenced),
        }
    }
}

fn rewrite_raw(raw: &mut Raw, referenced: &mut BTreeSet<String>) {
    raw.text = rewrite_text(&raw.text, referenced);
}

fn rewrite_call(call: &mut Call, referenced: &mut BTreeSet<String>) {
    for arg in &mut call.args {
        rewrite_value(arg, referenced);
    }
    for value in call.kwargs.values_mut() {
        rewrite_value(value, referenced);
    }
}

/// An attribute value with every port label rewritten (`vendored_label`), the packages it names
/// added to `referenced`: strings, lists and dicts of values, a Raw's text, a Call's arguments.
fn rewrite_value(value: &mut AttrValue, referenced: &mut BTreeSet<String>) {
    match value {
        AttrValue::Str(text) => *text = rewrite_str(text, referenced),
        AttrValue::List(items) => {
            for item in items {
                rewrite_value(item, referenced);
            }
        }
        AttrValue::Dict(dict) => rewrite_dict(dict, referenced),
        AttrValue::Raw(raw) => rewrite_raw(raw, referenced),
        AttrValue::Call(call) => rewrite_call(call, referenced),
        AttrValue::Int(_) | AttrValue::Bool(_) | AttrValue::None => {}
    }
}

fn rewrite_package(package: &mut Package, referenced: &mut BTreeSet<String>) {
    for target in &mut package.targets {
        for dep in target.deps.iter_mut().chain(&mut target.default_deps) {
            dep.label = rewrite_str(&dep.label, referenced);
        }
        rewrite_items(&mut target.checks, referenced);
        for arms in target.selects.values_mut() {
            let mut rewritten = IndexMap::with_capacity(arms.len());
            for (label, mut items) in arms.drain(..) {
                rewrite_items(&mut items, referenced);
                rewritten.insert(rewrite_str(&label, referenced), items);
            }
            *arms = rewritten;
        }
        rewrite_dict(&mut target.attrs, referenced);
    }
    for statement in package.before.iter_mut().chain(&mut package.after) {
        match statement {
            Statement::Assign(assign) => rewrite_value(&mut assign.value, referenced),
            Statement::Rule(rule) => rewrite_dict(&mut rule.attrs, referenced),
            Statement::Raw(raw) => rewrite_raw(raw, referenced),
            Statement::Target(_) | Statement::Each(_) => {}
        }
    }
}

// -- the ports' closure and copies ---------------------------------------------

/// Python's `Path.suffix`: the final `.ext` of the name, none for a dotfile or a trailing dot.
fn suffix(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rfind('.') {
        Some(index) if index > 0 && index < name.len() - 1 => name[index..].to_string(),
        _ => String::new(),
    }
}

fn is_starlark(path: &Path) -> bool {
    matches!(suffix(path).as_str(), ".bazel" | ".bzl")
}

/// `path.read_text(encoding="utf-8", errors="replace")`.
fn read_text(path: &Path) -> String {
    fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn package_files(pkg: &str, workspace: &Path) -> Vec<PathBuf> {
    let directory = workspace.join(pkg);
    if !directory.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort_by_key(|path| file_name(path));
    files
}

/// The referenced port packages and, transitively, the ones their BUILD files name.
fn closure(referenced: &BTreeSet<String>, workspace: &Path, notes: &mut Vec<String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: std::collections::VecDeque<String> = referenced.iter().cloned().collect();
    while let Some(pkg) = queue.pop_front() {
        if seen.contains(&pkg) || NOT_VENDORED.contains(&pkg.as_str()) {
            continue;
        }
        let files = package_files(&pkg, workspace);
        if files.is_empty() {
            notes.push(format!(
                "{pkg}: no such port package in {}; the reference is left as is",
                workspace.display()
            ));
            continue;
        }
        seen.insert(pkg);
        for path in &files {
            if is_starlark(path) {
                let text = read_text(path);
                queue.extend(
                    PORT_PACKAGE_IN_TEXT_RE
                        .captures_iter(&text)
                        .map(|m| m[1].to_string())
                        .filter(|found| !seen.contains(found)),
                );
            }
        }
    }
    seen
}

/// A port BUILD or .bzl file as it reads inside the project; `confined` is the visibility of
/// the project's own packages (`//:__subpackages__`), which read the ports.
fn rewrite_port_text(text: &str, confined: &str) -> String {
    let text = text.replace(LOAD_CACHE_RULE, LOAD_RULE);
    let text = text.replace("load(\"//", "load(\"@rules_cc_autoconf//");
    let text = PORT_PACKAGE_IN_TEXT_RE.replace_all(&text, |m: &Captures<'_>| vendored_label(m));
    // The ports' package-group visibilities (`//gnulib:__subpackages__`) kept
    // the defaults targets internal; inside the project the project's own
    // packages read them, and nothing else needs to.
    let quoted = format!("\"{confined}\"");
    let text = GNULIB_SUBPACKAGES_RE.replace_all(&text, NoExpand(&quoted));
    let text = GNULIB_TESTS_RE.replace_all(&text, NoExpand(&quoted));
    text.replace("\"//tools/", "\"@rules_cc_autoconf//tools/")
}

fn copy_package(pkg: &str, workspace: &Path, rules_version: &str, confined: &str) -> IndexMap<String, String> {
    let mut files = IndexMap::new();
    for path in package_files(pkg, workspace) {
        let name = file_name(&path);
        let out_path = format!("{VENDOR_ROOT}/{pkg}/{name}");
        if is_starlark(&path) {
            let text = rewrite_port_text(&read_text(&path), confined);
            let banner = format!(
                "# @generated: vendored from rules_cc_autoconf {rules_version}, {pkg}/{name}.\n\
                 # Regenerate with the converter (--vendor-ports); do not edit.\n"
            );
            files.insert(out_path, banner + &text);
        } else {
            // The other files of a port (a test source, a header template) carry the mark too,
            // so a regeneration may replace them and a stale one is removed.
            files.insert(
                out_path,
                ownership::marked(
                    &read_text(&path),
                    &suffix(&path),
                    &format!("vendored from rules_cc_autoconf {rules_version}, {pkg}/{name}"),
                ),
            );
        }
    }
    files
}

/// MODULE.bazel with the dependencies the vendored files load (a few ports use
/// `@bazel_skylib//lib:selects.bzl`) that the project did not already declare.
pub fn ensure_module_deps(module_text: &str, files: &IndexMap<String, String>) -> String {
    let mut needed: Vec<String> = Vec::new();
    if files.values().any(|content| content.contains("@bazel_skylib//")) && !module_text.contains("bazel_skylib") {
        needed.push(modulebazel::dep_line("bazel_skylib"));
    }
    if needed.is_empty() {
        return module_text.to_string();
    }
    let anchor = "bazel_dep(name = \"platforms\"";
    if module_text.contains(anchor) {
        return module_text.replacen(anchor, &format!("{}\n{anchor}", needed.join("\n")), 1);
    }
    format!("{}\n{}\n", module_text.trim_end_matches('\n'), needed.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Assign, Rule, Target};

    const FOO: &str = r#""""https://example.invalid/foo.m4"""

load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks")

autoconf(
    name = "foo",
    checks = [
        checks.AC_CHECK_FUNC(
            "foo",
            define = "HAVE_FOO",
        ),
    ],
    visibility = ["//visibility:public"],
    deps = [
        "//gnulib/m4/bar:gl_BAR_H",
        "//autoconf/macros/AC_CHECK_INCLUDES_DEFAULT",
    ],
)
"#;

    const BAR: &str = r#"load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks")
load("//gnulib:macros.bzl", gl_macros = "macros")

autoconf(
    name = "gl_BAR_H",
    checks = [
        checks.AC_SUBST("HAVE_BAR", 1),
    ],
    visibility = ["//gnulib:__subpackages__"],
)

autoconf(
    name = "gl_BAR_H_DEFAULTS",
    checks = [
        checks.AC_SUBST("REPLACE_BAR", 0),
        checks.M4_VARIABLE("GL_GENERATE_BAR_H", "false"),
    ],
    visibility = ["//visibility:private"],
)
"#;

    const BAZ_DEFAULTS: &str = r#"load("//autoconf:autoconf_defaults.bzl", "autoconf_defaults")

autoconf_defaults(
    name = "gl_BAZ_H_DEFAULTS",
    substs = {
        "REPLACE_BAZ": "0",
    },
    variables = {
        "GL_GENERATE_BAZ_H": "true",
    },
    visibility = ["//visibility:private"],
)

autoconf_defaults(
    name = "defaults",
    visibility = ["//gnulib:__subpackages__"],
    deps = [":gl_BAZ_H_DEFAULTS"],
)
"#;

    const TOOLCHAIN: &str = r#"autoconf_toolchain(
    name = "gnulib_toolchain",
    cache_deps = [
        "//gnulib/m4/foo",
    ],
)
"#;

    const INCLUDES: &str = r#"load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks")

autoconf(
    name = "AC_CHECK_INCLUDES_DEFAULT",
    checks = [checks.AC_CHECK_HEADER("stdlib.h", define = "HAVE_STDLIB_H")],
    visibility = ["//visibility:public"],
)
"#;

    fn labels(deps: &[crate::ir::Dep]) -> Vec<&str> {
        deps.iter().map(|d| d.label.as_str()).collect()
    }

    #[test]
    fn test_vendoring() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (pkg, text) in [
            ("gnulib/m4/foo", FOO),
            ("gnulib/m4/bar", BAR),
            ("gnulib/m4/baz", BAZ_DEFAULTS),
            ("autoconf/macros/AC_CHECK_INCLUDES_DEFAULT", INCLUDES),
        ] {
            fs::create_dir_all(root.join(pkg)).unwrap();
            fs::write(root.join(pkg).join("BUILD.bazel"), text).unwrap();
        }
        fs::create_dir(root.join("gnulib/macros")).unwrap();
        fs::create_dir(root.join("gnulib/toolchain")).unwrap();
        fs::write(root.join("gnulib/toolchain/BUILD.bazel"), TOOLCHAIN).unwrap();
        fs::create_dir(root.join("autoconf/macros/AC_C_INLINE")).unwrap();
        fs::write(root.join("autoconf/macros/AC_C_INLINE/BUILD.bazel"), INCLUDES).unwrap();
        let template = root.join("stdbaz.in.h");
        fs::write(
            &template,
            "#if @REPLACE_BAZ@ && @GL_GENERATE_BAZ_H@ && @HAVE_BAR@ && @NOBODY_SETS_THIS@\n",
        )
        .unwrap();
        let index = PortIndex::from_workspace(root).unwrap();

        let mut main = Target::new("autoconf");
        main.checks = vec![CheckItem::Call(Call::new("checks.AC_DEFINE").arg("X").arg(1i64))];
        main.add_dep("@rules_cc_autoconf//gnulib/m4/foo", None);
        main.add_dep("@rules_cc_autoconf//autoconf/macros/AC_C_INLINE", None);
        main.add_dep(":package", None);
        main.add_default_dep("@rules_cc_autoconf//gnulib/m4/baz:defaults", None);
        let mut package = Package::new("", "");
        package.targets.push(main);
        package.before.push(Statement::Assign(Assign::new(
            "GNULIB_M4_DEPS",
            vec![
                "@rules_cc_autoconf//gnulib/m4/foo",
                "@rules_cc_autoconf//gnulib/m4/bar:gl_BAR_H",
            ],
        )));
        package
            .after
            .push(Statement::Raw(Raw::new("autoconf_hdr(\n        name = \"x\",\n    )")));
        let mut rule = Rule::new("autoconf_srcs", "cond");
        let mut srcs = IndexMap::new();
        srcs.insert("a.c".to_string(), AttrValue::from("REPLACE_BAZ==1"));
        rule.attrs.insert("srcs".to_string(), AttrValue::Dict(srcs));
        rule.attrs
            .insert("deps".to_string(), AttrValue::from(vec![":autoconf"]));
        package.after.push(Statement::Rule(rule));
        let state = ProjectState {
            templates: vec![template],
            src_condition_exprs: IndexMap::from([("GL_COND_OBJ_A".to_string(), "REPLACE_BAZ==1".to_string())]),
            ..<ProjectState as Default>::default()
        };

        let vendored = vendor_ports(&mut package, Some(&state), &index, root, "1.2.3", "//:__subpackages__");

        // The closure: foo, bar (through foo), AC_CHECK_INCLUDES_DEFAULT (through foo), baz (the
        // defaults, through default_deps); not AC_C_INLINE, a rule implementation.
        assert_eq!(
            vendored.packages,
            [
                "autoconf/macros/AC_CHECK_INCLUDES_DEFAULT",
                "gnulib/m4/bar",
                "gnulib/m4/baz",
                "gnulib/m4/foo",
            ]
        );
        let baz = &vendored.files["third_party/rules_cc_autoconf/gnulib/m4/baz/BUILD.bazel"];
        assert!(baz.contains("load(\"@rules_cc_autoconf//autoconf:autoconf_defaults.bzl\", \"autoconf_defaults\")"));
        assert!(baz.contains("visibility = [\"//:__subpackages__\"]"));
        let main = &package.targets[0];
        assert_eq!(
            labels(&main.default_deps),
            ["//third_party/rules_cc_autoconf/gnulib/m4/baz:defaults"]
        );
        let foo = &vendored.files["third_party/rules_cc_autoconf/gnulib/m4/foo/BUILD.bazel"];
        assert!(foo.contains("load(\"@rules_cc_autoconf//autoconf:autoconf.bzl\", \"autoconf\")"));
        assert!(foo.contains("load(\"@rules_cc_autoconf//autoconf:checks.bzl\", \"checks\")"));
        assert!(foo.contains("\"//third_party/rules_cc_autoconf/gnulib/m4/bar:gl_BAR_H\""));
        assert!(foo.contains("\"//third_party/rules_cc_autoconf/autoconf/macros/AC_CHECK_INCLUDES_DEFAULT\""));
        assert!(foo.starts_with("# @generated: vendored from rules_cc_autoconf 1.2.3"));
        let bar = &vendored.files["third_party/rules_cc_autoconf/gnulib/m4/bar/BUILD.bazel"];
        assert!(bar.contains("visibility = [\"//:__subpackages__\"]"));
        assert!(!bar.contains("//gnulib:__subpackages__"));
        assert!(bar.contains("load(\"@rules_cc_autoconf//gnulib:macros.bzl\", gl_macros = \"macros\")"));
        // The project's references point at the copies; the rule-backed port stays external.
        assert_eq!(
            labels(&main.deps),
            [
                "//third_party/rules_cc_autoconf/gnulib/m4/foo",
                "@rules_cc_autoconf//autoconf/macros/AC_C_INLINE",
                ":package",
            ]
        );
        let Statement::Assign(ports) = &package.before[0] else {
            panic!("an Assign, not {:?}", package.before[0]);
        };
        assert_eq!(
            ports.value,
            AttrValue::from(vec![
                "//third_party/rules_cc_autoconf/gnulib/m4/foo",
                "//third_party/rules_cc_autoconf/gnulib/m4/bar:gl_BAR_H",
            ])
        );
        assert!(
            vendored.notes.iter().any(|n| n.contains("AC_C_INLINE")),
            "{:?}",
            vendored.notes
        );
        assert!(
            !vendored.notes.iter().any(|n| n.contains("defaults = True")),
            "{:?}",
            vendored.notes
        );
    }

    #[test]
    fn test_module_deps_for_vendored_loads() {
        let module = "module(name = \"x\")\nbazel_dep(name = \"rules_cc\", version = \"0.2.9\")\nbazel_dep(name = \"platforms\", version = \"1.0.0\")\n";
        let mut files = IndexMap::new();
        files.insert(
            "a/BUILD.bazel".to_string(),
            "load(\"@bazel_skylib//lib:selects.bzl\", \"selects\")\n".to_string(),
        );
        let out = ensure_module_deps(module, &files);
        assert!(
            out.contains("bazel_dep(name = \"bazel_skylib\", version = \"1.8.2\")\nbazel_dep(name = \"platforms\"")
        );
        assert_eq!(ensure_module_deps(&out, &files), out); // idempotent
        let mut plain = IndexMap::new();
        plain.insert("a/BUILD.bazel".to_string(), "autoconf()".to_string());
        assert_eq!(ensure_module_deps(module, &plain), module);
    }
}
