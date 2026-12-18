//! translate_test.py, first half: the shared fixtures (the synthetic `gl_FOO` expansion, the
//! port index, the marker helpers) and the tests up to `test_define_decision_drops_list_member`.
//!
//! The wrappers at the bottom of the file call the ports' entry points as the Python tests do
//! (unwrapping the `Result`s the ports return where the Python raises).

use crate::gnulib_lib::gnulib_names;
use crate::project::{gnulib_file_list, probe_defines, repo_bazel, standard_flags};
use std::path::Path;

use indexmap::{IndexMap, IndexSet};

use crate::common::{NO_WARNINGS, no_warnings_statement, platform_labels};
use crate::dataflow::{self as df, Cond};
use crate::decisions::{ContextValue, DecisionValue, Decisions};
use crate::emit::{render_package, render_statement};
use crate::index::{Port, PortIndex, parse_build};
use crate::ir::{AttrValue, Call, CheckItem, Package, Raw, Rule, Statement, Target, strings};
use crate::makefiles::{configured_subdirs, library_target};
use crate::markers::{self, Tree};
use crate::results::drop_duplicate_defines;
use crate::translate::*;

const T: &str = "\t";

fn marker(kind: &str, fields: &[&str]) -> String {
    format!("#RCCAC{T}{kind}{T}{}", fields.join(T))
}

/// The Python `call(node_id, macro, *args)` without a body.
fn call(node_id: u32, macro_: &str, args: &[&str]) -> Vec<String> {
    call_body(node_id, macro_, args, "")
}

/// The Python `call(node_id, macro, *args, body=body)`.
fn call_body(node_id: u32, macro_: &str, args: &[&str], body: &str) -> Vec<String> {
    let mut lines = vec![marker("CALL", &[&format!("id={node_id}"), &format!("macro={macro_}")])];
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
        &[&format!("id={node_id}"), &format!("macro={macro_}")],
    ));
    lines
}

/// The rules among the statements after the package's targets, by name.
fn rules_by_name(package: &Package) -> IndexMap<String, Rule> {
    package
        .after
        .iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule.clone())),
            _ => None,
        })
        .collect()
}

/// The check items, every one of which is a Call.
fn as_calls(items: &[CheckItem]) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    for item in items {
        match item {
            CheckItem::Call(call) => calls.push(call.clone()),
            other => panic!("{other:?}"),
        }
    }
    calls
}

/// The Python `[c for c in target.checks if isinstance(c, Call)]`.
fn calls_of(target: &Target) -> Vec<Call> {
    target
        .checks
        .iter()
        .filter_map(|item| item.as_call().cloned())
        .collect()
}

fn fn_names(calls: &[Call]) -> Vec<&str> {
    calls.iter().map(|c| c.fn_name.as_str()).collect()
}

/// `tests/helpers.py`'s `must`.
fn must<T>(value: Option<T>) -> T {
    value.expect("the test expects the lookup to have found it")
}

/// `tests/helpers.py`'s `as_call`.
fn as_call(value: &AttrValue) -> &Call {
    match value {
        AttrValue::Call(call) => call,
        other => panic!("{other:?}"),
    }
}

/// `tests/helpers.py`'s `as_raw`.
fn as_raw(value: &AttrValue) -> &Raw {
    match value {
        AttrValue::Raw(raw) => raw,
        other => panic!("{other:?}"),
    }
}

/// `tests/helpers.py`'s `as_str`.
fn as_str(value: &AttrValue) -> &str {
    match value {
        AttrValue::Str(text) => text,
        other => panic!("{other:?}"),
    }
}

fn s(text: &str) -> String {
    text.to_string()
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn set(items: &[&str]) -> IndexSet<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn av_list(items: &[&str]) -> AttrValue {
    AttrValue::strings(items.iter().copied())
}

fn kwargs(items: &[(&str, AttrValue)]) -> IndexMap<String, AttrValue> {
    items
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn parse(lines: &[String]) -> Tree {
    markers::parse(&(lines.join("\n") + "\n")).unwrap()
}

fn decisions_text(text: &str) -> Decisions {
    Decisions::from_text(text, "<decisions>").unwrap()
}

/// The Python `Decisions({key: value, ...})`.
fn decisions_of(items: &[(&str, DecisionValue)]) -> Decisions {
    Decisions::new(
        items
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect(),
    )
}

/// The Python `ProjectState()`: `ProjectState` has an inherent `default(name)` method (the
/// Python's `default`), so the trait's is named.
fn project_state() -> ProjectState {
    <ProjectState as Default>::default()
}

fn m4_sources(items: &[(&str, &str)]) -> IndexMap<String, String> {
    items
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// The Python `Translator(tree, index=..., selected_files=..., m4_sources=..., options=Options(),
/// decisions=..., project=...)`.
fn new_translator(
    tree: Tree,
    index: Option<PortIndex>,
    selected_files: &[&str],
    m4: &[(&str, &str)],
    project: Option<ProjectState>,
    decisions: Option<Decisions>,
) -> Translator {
    Translator::new(
        tree,
        index,
        &set(selected_files),
        &m4_sources(m4),
        Options::default(),
        project,
        decisions,
    )
}

fn index() -> PortIndex {
    PortIndex::new(vec![
        parse_build(
            "autoconf/macros/AC_CANONICAL_HOST",
            "autoconf(name = \"AC_CANONICAL_HOST\")",
        ),
        parse_build(
            "gnulib/m4/other",
            "\"\"\"https://github.com/coreutils/gnulib/blob/abc/m4/other.m4\"\"\"\n\
             autoconf(name = \"gl_OTHER\")\nautoconf(name = \"other\")",
        ),
    ])
}

const M4: &str = "\
AC_DEFUN([gl_FOO],
[
  AC_REQUIRE([AC_CANONICAL_HOST])
  AC_REQUIRE([gl_OTHER])
  AC_CHECK_HEADERS([a.h b.h])
  AC_CHECK_HEADER([c.h], [AC_DEFINE([HAVE_C_H], [1], [c])], [], [[#include <a.h>]])
  AC_CACHE_CHECK([for foo], [gl_cv_foo],
    [AC_COMPILE_IFELSE([AC_LANG_PROGRAM([[#include <a.h>]], [[return 0;]])],
       [gl_cv_foo=yes], [gl_cv_foo=no])])
  if test $gl_cv_foo = yes; then
    AC_DEFINE([HAVE_FOO], [1], [foo])
  fi
  FOO_VAR=7
  AC_SUBST([FOO_VAR])
])
";

fn expansion() -> String {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.push(marker("BEGIN", &["id=1", "name=gl_FOO", "loc=m4/foo.m4:1"]));
    lines.extend(call(2, "AC_REQUIRE", &["AC_CANONICAL_HOST"]));
    lines.extend(call(3, "AC_REQUIRE", &["gl_OTHER"]));
    lines.extend(call_body(
        4,
        "AC_CHECK_HEADERS",
        &["a.h b.h"],
        &call(5, "AC_REQUIRE", &["AC_CHECK_INCLUDES_DEFAULT"]).join("\n"),
    ));
    lines.extend(call(
        6,
        "AC_CHECK_HEADER",
        &["c.h", "AC_DEFINE([HAVE_C_H], [1], [c])", "", "#include <a.h>"],
    ));
    lines.extend([
        marker("CALL", &["id=7", "macro=AC_CACHE_CHECK"]),
        marker("ARG", &["id=7", "n=1", "for foo"]),
        marker("ARG", &["id=7", "n=2", "gl_cv_foo"]),
        marker(
            "ARG",
            &[
                "id=7",
                "n=3",
                "AC_COMPILE_IFELSE([AC_LANG_PROGRAM([[#include <a.h>]], [[return 0;]])],",
            ],
        ),
        s("#RCCAC|       [gl_cv_foo=yes], [gl_cv_foo=no])"),
        s("printf checking"),
    ]);
    lines.extend(call_body(
        8,
        "AC_COMPILE_IFELSE",
        &[
            "AC_LANG_PROGRAM([[#include <a.h>]], [[return 0;]])",
            "gl_cv_foo=yes",
            "gl_cv_foo=no",
        ],
        "if ac_fn_c_try_compile; then :; fi",
    ));
    lines.push(marker("ENDCALL", &["id=7", "macro=AC_CACHE_CHECK"]));
    lines.push(s("if test $gl_cv_foo = yes; then"));
    lines.extend(call(9, "AC_DEFINE", &["HAVE_FOO", "1", "foo"]));
    lines.push(s("fi"));
    lines.push(s("FOO_VAR=7"));
    lines.extend(call(10, "AC_SUBST", &["FOO_VAR"]));
    lines.push(marker("END", &["id=1", "name=gl_FOO"]));
    lines.join("\n")
}

// ---- Translator: the synthetic gl_FOO expansion ----

type Translation = (Translator, Vec<Package>);

/// The gl_FOO expansion translated: the translator and the packages it produced.
fn translation() -> Translation {
    let tree = markers::parse(&expansion()).unwrap();
    assert_eq!(tree.warnings, Vec::<String>::new());
    let mut translator = new_translator(tree, Some(index()), &["foo.m4"], &[("m4/foo.m4", M4)], None, None);
    let packages = translator.translate().unwrap();
    (translator, packages)
}

/// ppp: configure checks <crypt.h> and `AC_CHECK_LIB([crypt])` independently, and a sysroot
/// with the header and no library compiles crypt() calls it cannot link.  A `guard:` decision
/// nobody asked for, keyed by the one header, splits it out of the grouped check with the
/// requires list; the other headers stay grouped, and NEVER drops one.
#[test]
fn test_volunteered_guard_adds_a_condition_to_an_unconditional_check() {
    let tree = markers::parse(&expansion()).unwrap();

    let translate = |text: &str| -> (Decisions, Vec<Call>) {
        let decisions = decisions_text(text);
        let mut translator = new_translator(
            tree.clone(),
            Some(index()),
            &["foo.m4"],
            &[("m4/foo.m4", M4)],
            None,
            Some(decisions),
        );
        let packages = translator.translate().unwrap();
        assert_eq!(packages.len(), 1);
        let foo = must(packages[0].target("gl_FOO"));
        (translator.decisions, calls_of(foo))
    };

    let (decided, calls) = translate("DECISIONS = {\"guard:gl_FOO:AC_CHECK_HEADER:b_h\": [\"ac_cv_header_a_h\"]}");
    let headers: IndexMap<String, Vec<String>> = calls
        .iter()
        .filter(|c| c.fn_name == "macros.AC_CHECK_HEADERS")
        .map(|c| {
            (
                strings(Some(&c.args[0])).unwrap().join(" "),
                strings(c.kwargs.get("requires")).unwrap(),
            )
        })
        .collect();
    assert_eq!(headers["a.h"], Vec::<String>::new());
    assert_eq!(headers["b.h"], strs(&["ac_cv_header_a_h"]));
    assert_eq!(decided.unused(), Vec::<String>::new());
    let (_, calls) = translate("DECISIONS = {\"guard:gl_FOO:AC_CHECK_HEADER:b_h\": NEVER}");
    let grouped: Vec<String> = calls
        .iter()
        .filter(|c| c.fn_name == "macros.AC_CHECK_HEADERS")
        .map(|c| strings(Some(&c.args[0])).unwrap().join(" "))
        .collect();
    assert!(grouped.iter().any(|g| g == "a.h") && !grouped.iter().any(|g| g.contains("b.h")));
}

#[test]
fn test_targets_and_deps() {
    let (_, packages) = translation();
    assert_eq!(packages.len(), 1);
    let package = &packages[0];
    assert_eq!(package.path, "m4/foo");
    assert_eq!(
        package.targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["gl_FOO", "foo"]
    );
    let foo = must(package.target("gl_FOO"));
    let mut labels: Vec<&str> = foo.deps.iter().map(|d| d.label.as_str()).collect();
    labels.sort();
    assert_eq!(
        labels,
        ["//autoconf/macros/AC_CANONICAL_HOST", "//gnulib/m4/other:gl_OTHER"]
    );
    let plain = must(package.target("foo"));
    assert_eq!(plain.deps[0].label, ":gl_FOO");
}

#[test]
fn test_checks() {
    let (translator, packages) = translation();
    let foo = must(packages[0].target("gl_FOO"));
    let calls = calls_of(foo);
    assert_eq!(
        fn_names(&calls),
        [
            "macros.AC_CHECK_HEADERS",
            "checks.AC_CHECK_HEADER",
            "checks.AC_TRY_COMPILE",
            "checks.AC_DEFINE",
            "checks.AC_SUBST",
        ]
    );
    let [headers, header, probe, define, subst] = calls.as_slice() else {
        panic!("five calls");
    };
    assert_eq!(headers.args, vec![av_list(&["a.h", "b.h"])]);
    assert!(headers.returns_list);
    assert_eq!(header.args, vec![AttrValue::from("c.h")]);
    assert_eq!(
        header.kwargs,
        kwargs(&[
            ("define", AttrValue::from("HAVE_C_H")),
            ("includes", av_list(&["#include <a.h>"]))
        ])
    );
    assert_eq!(probe.kwargs["name"], AttrValue::from("gl_cv_foo"));
    assert_eq!(as_call(&probe.kwargs["code"]).fn_name, "utils.AC_LANG_PROGRAM");
    assert_eq!(
        as_call(&probe.kwargs["code"]).args,
        vec![av_list(&["#include <a.h>"]), av_list(&["return 0;"])]
    );
    assert!(
        probe.comments[0].starts_with("m4/foo.m4:~7: AC_CACHE_CHECK([for foo], [gl_cv_foo]"),
        "{:?}",
        probe.comments
    );
    assert_eq!(define.args, vec![AttrValue::from("HAVE_FOO"), AttrValue::from(1)]);
    // The `if test $gl_cv_foo = yes` around the define became its `requires`.
    assert_eq!(define.kwargs, kwargs(&[("requires", av_list(&["gl_cv_foo"]))]));
    // `AC_SUBST([FOO_VAR])` takes the value of the body's `FOO_VAR=7`.
    assert_eq!(subst.args, vec![AttrValue::from("FOO_VAR"), AttrValue::from(7)]);
    // Everything was followed: no decision was requested.
    assert!(translator.decisions.pending.is_empty());
    // Source locations were recovered from the m4 text.
    assert!(
        headers.comments.iter().any(|c| c.starts_with("m4/foo.m4:~5:")),
        "{:?}",
        headers.comments
    );
    assert!(
        define.comments.iter().any(|c| c.starts_with("m4/foo.m4:~11:")),
        "{:?}",
        define.comments
    );
}

#[test]
fn test_renders() {
    let (_, packages) = translation();
    let text = render_package(&packages[0], "", true);
    assert!(text.contains("load(\"//autoconf:checks.bzl\", \"checks\", \"macros\", \"utils\")"));
    assert!(text.contains(
        "checks.AC_DEFINE(\n            \"HAVE_FOO\",\n            1,\n            requires = [\"gl_cv_foo\"],\n        ),"
    ));
}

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
        vec![(s("A"), s("2")), (s("b_t"), s("__b"))]
    );
    assert_eq!(action_defines("AC_DEFINE([A]) x=yes"), Vec::<(String, String)>::new());
    assert_eq!(action_defines("x=yes"), Vec::<(String, String)>::new());
    assert!(fatal_only("AC_MSG_ERROR([no])"));
    assert!(fatal_only(
        "if test \"$enable_x\" = yes; then\n AC_MSG_ERROR([no x])\n fi"
    ));
    assert!(!fatal_only("x=no\nAC_MSG_ERROR([no])"));
    assert!(!fatal_only(""));
}

// ---- Translator helpers and project assembly ----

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
        provided_names(&Call::new("macros.AC_CHECK_HEADERS").arg(av_list(&["sys/wait.h", "dirent.h"]))),
        set(&[
            "ac_cv_header_sys_wait_h",
            "HAVE_SYS_WAIT_H",
            "ac_cv_header_dirent_h",
            "HAVE_DIRENT_H",
        ])
    );
    assert_eq!(
        provided_names(&Call::new("macros.AC_CHECK_DECLS").arg(av_list(&["alarm"]))),
        set(&["ac_cv_have_decl_alarm", "HAVE_DECL_ALARM"])
    );
    assert_eq!(
        provided_names(
            &Call::new("checks.AC_TRY_COMPILE")
                .kwarg("name", "gl_cv_x")
                .kwarg("define", "HAVE_X")
        ),
        set(&["gl_cv_x", "HAVE_X"])
    );
    assert_eq!(
        provided_names(&Call::new("checks.AC_SUBST").arg("FOO_VAR").arg(7)),
        set(&["FOO_VAR"])
    );
    assert_eq!(
        provided_names(&Call::new("checks.AC_CHECK_LIB").arg("dl").arg("dlopen")),
        set(&["ac_cv_lib_dl_dlopen", "HAVE_LIBDL"])
    );
}

/// A check conditional on `cross_compiling` (no check produces it) is a
/// guard decision; a self-guarding default assignment is unconditional.
#[test]
fn test_dangling_conditions_become_guard_decisions() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.push(marker("BEGIN", &["id=1", "name=gl_ENV", "loc=m4/env.m4:1"]));
    lines.push(s(
        "if test \"x$GCC\" = \"xyes\"; then\n  CROSS_COMPILE=\"-DCROSS_COMPILING\"\nelse\n  \
         CROSS_COMPILE=\"\"\nfi\ntest -n \"$ARFLAGS\" || ARFLAGS=\"cr\"",
    ));
    lines.extend(call(2, "AC_SUBST", &["CROSS_COMPILE"]));
    lines.extend(call(3, "AC_SUBST", &["ARFLAGS"]));
    lines.push(marker("END", &["id=1", "name=gl_ENV"]));
    let tree = parse(&lines);
    let m4 = "AC_DEFUN([gl_ENV], [AC_SUBST([CROSS_COMPILE]) AC_SUBST([ARFLAGS])])\n";

    let translate = |decisions: Decisions| -> (Translator, Target) {
        let mut translator = new_translator(
            tree.clone(),
            Some(index()),
            &["m4/env.m4"],
            &[("m4/env.m4", m4)],
            None,
            Some(decisions),
        );
        let packages = translator.translate().unwrap();
        assert_eq!(packages.len(), 1);
        let target = packages[0].targets[0].clone();
        (translator, target)
    };

    let asked = Decisions::default();
    let (translator, target) = translate(asked);
    let asked = &translator.decisions;
    let names: Vec<AttrValue> = calls_of(&target).into_iter().map(|c| c.args[0].clone()).collect();
    assert_eq!(names, vec![AttrValue::from("ARFLAGS")]); // unconditional: ARFLAGS is unset before the m4 sets it
    assert!(!calls_of(&target)[0].kwargs.contains_key("requires"));
    // `$GCC = yes` is the compiler, a select() dimension: no decision needed.
    assert_eq!(asked.pending.keys().collect::<Vec<_>>(), Vec::<&String>::new());
    assert_eq!(target.selects.len(), 1);
    let family = target.selects.keys().next().unwrap();
    assert_eq!(family, "@rules_cc//cc/compiler:");
    let arms: IndexMap<String, Vec<(AttrValue, AttrValue)>> = target.selects[family]
        .iter()
        .map(|(label, items)| {
            (
                label.clone(),
                as_calls(items)
                    .iter()
                    .map(|c| (c.args[0].clone(), c.args[1].clone()))
                    .collect(),
            )
        })
        .collect();
    let expected: IndexMap<String, Vec<(AttrValue, AttrValue)>> = IndexMap::from([
        (
            s("@rules_cc//cc/compiler:msvc-cl"),
            vec![(AttrValue::from("CROSS_COMPILE"), AttrValue::from(""))],
        ),
        (
            s("@rules_cc//cc/compiler:clang-cl"),
            vec![(AttrValue::from("CROSS_COMPILE"), AttrValue::from(""))],
        ),
        (
            s("//conditions:default"),
            vec![(AttrValue::from("CROSS_COMPILE"), AttrValue::from("-DCROSS_COMPILING"))],
        ),
    ]);
    assert_eq!(arms, expected);
}

/// `test "$gl_cv_have_unlimited_file_name_length" = no` on a variable a port provides with
/// M4_VARIABLE (words "no" / "yes", as GNU assigns them) lowers to `==no`; the same test on a
/// probe's cache variable is the probe's success (`!gl_cv_foo`).
#[test]
fn test_port_variable_compares_by_value() {
    let index = PortIndex::new(vec![
        parse_build(
            "gnulib/m4/chdir-long",
            "autoconf(name = \"gl_FUNC_CHDIR_LONG\", checks = [checks.M4_VARIABLE(\
             \"gl_cv_have_unlimited_file_name_length\", condition = \"x\", if_true = \"no\", if_false = \"yes\")])",
        ),
        parse_build(
            "gnulib/m4/x_h",
            "autoconf(name = \"gl_X_H\", checks = [checks.M4_VARIABLE(\"GL_GENERATE_X_H\", \"true\")])",
        ),
    ]);
    assert_eq!(
        index.variables(),
        set(&["gl_cv_have_unlimited_file_name_length", "GL_GENERATE_X_H"])
    );
    let mut lines = strs(&["#! /bin/sh"]);
    lines.push(marker("BEGIN", &["id=1", "name=gl_USE", "loc=m4/use.m4:1"]));
    lines.extend(call(2, "AC_REQUIRE", &["gl_FUNC_CHDIR_LONG"]));
    lines.push(s("if test \"$gl_cv_have_unlimited_file_name_length\" = no; then"));
    lines.extend(call(3, "AC_DEFINE", &["NEED_CHDIR_LONG", "1", "x"]));
    lines.push(s("fi"));
    lines.extend(call_body(
        4,
        "AC_COMPILE_IFELSE",
        &["AC_LANG_PROGRAM([[]], [[return 0;]])", "gl_cv_foo=yes", "gl_cv_foo=no"],
        "if ac_fn_c_try_compile; then :; fi",
    ));
    lines.push(s("if test $gl_cv_foo = no; then"));
    lines.extend(call(5, "AC_DEFINE", &["NO_FOO", "1", "x"]));
    lines.push(s("fi"));
    // The body's own assignment of a port variable decides (gl_INIT's defaults for the
    // headers of modules not in use): no reference to a result the port would have to provide.
    lines.push(s("GL_GENERATE_X_H=false\nif test $GL_GENERATE_X_H = true; then"));
    lines.extend(call(6, "AC_DEFINE", &["GENERATED_X", "1", "x"]));
    lines.push(s("fi"));
    lines.push(marker("END", &["id=1", "name=gl_USE"]));
    let tree = parse(&lines);
    let m4 = "AC_DEFUN([gl_USE], [AC_REQUIRE([gl_FUNC_CHDIR_LONG])])\n";
    let mut translator = new_translator(tree, Some(index), &["m4/use.m4"], &[("m4/use.m4", m4)], None, None);
    let packages = translator.translate().unwrap();
    assert_eq!(packages.len(), 1);
    let target = &packages[0].targets[0];
    let requires: IndexMap<String, Option<AttrValue>> = calls_of(target)
        .iter()
        .filter(|c| c.fn_name == "checks.AC_DEFINE")
        .map(|c| (as_str(&c.args[0]).to_string(), c.kwargs.get("requires").cloned()))
        .collect();
    let expected: IndexMap<String, Option<AttrValue>> = IndexMap::from([
        (
            s("NEED_CHDIR_LONG"),
            Some(av_list(&["gl_cv_have_unlimited_file_name_length==no"])),
        ),
        (s("NO_FOO"), Some(av_list(&["!gl_cv_foo"]))),
    ]);
    assert_eq!(requires, expected);
}

/// `libfoo.a` -> `foo`; `lib/foo` plus a `libfoo` alias only when a program `foo` exists;
/// an archive in a subdirectory (`lib/libnvc.a`) keeps the directory in front.
#[test]
fn test_library_target_names() {
    assert_eq!(library_target("", "libgzip.a", &set(&[])), (s("gzip"), None));
    assert_eq!(
        library_target("", "libnvc.a", &set(&["nvc"])),
        (s("lib/nvc"), Some(s("libnvc")))
    );
    assert_eq!(library_target("src", "libssh2.la", &set(&[])), (s("src/ssh2"), None));
    assert_eq!(library_target("", "lib/libnvc.a", &set(&[])), (s("lib/nvc"), None));
    assert_eq!(
        library_target("", "lib/libnvc.a", &set(&["lib/nvc"])),
        (s("lib/lib/nvc"), Some(s("lib/libnvc")))
    );
    assert_eq!(library_target("", "plugin.la", &set(&[])), (s("plugin"), None));
}

/// A computed SUBDIRS plus children with their own configure.ac: texlive's libs/.
#[test]
fn test_configured_subdirs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = . $(MAKE_SUBDIRS)\n").unwrap();
    for (child, has_configure) in [("zlib", true), ("mpfi", true), ("doc", true), ("am", false)] {
        std::fs::create_dir(root.join(child)).unwrap();
        if has_configure {
            std::fs::write(root.join(child).join("configure.ac"), "AC_INIT\n").unwrap();
        }
    }
    assert_eq!(configured_subdirs(root, &set(&["zlib"])).unwrap(), strs(&["mpfi"]));
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = zlib mpfi\n").unwrap();
    assert_eq!(configured_subdirs(root, &set(&[])).unwrap(), Vec::<String>::new());
}

/// An autoconf project without automake: libraries and programs from Makefile.in's rules, the
/// install rule saying which of them `make install` ships.
#[test]
fn test_makefile_in_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.in"),
        "CSRC = fptype.c tcpdump.c\nLIBSRC = print.c @LOCALSRC@\nOBJ = $(CSRC:.c=.o)\n\
         LIBOBJ = $(LIBSRC:.c=.o) @LIBOBJS@\nPROG = tcpdump\nLIB = libnetdissect.a\nTERMCAP_LIB = @TERMCAP_LIB@\n\
         all: $(PROG)\n\
         $(PROG): $(OBJ) @V_PCAPDEP@ $(LIB)\n\t@rm -f $@\n\
         \t$(CC) $(CFLAGS) -o $@ $(OBJ) $(LIB) $(LIBS) $(TERMCAP_LIB) $(LIBUTIL)\n\
         extra: extra.o $(LIB)\n\t$(CC) $(CFLAGS) -o $@ extra.o $(LIB)\n\
         $(LIB): $(LIBOBJ)\n\t$(AR) cr $@ $(LIBOBJ)\n\t$(RANLIB) $@\n\
         strlcpy.o: $(srcdir)/missing/strlcpy.c\n\t$(CC) $(CFLAGS) -o $@ -c $(srcdir)/missing/strlcpy.c\n\
         install: $(PROG)\n\t$(INSTALL_PROGRAM) $(PROG) $(DESTDIR)$(sbindir)/$(PROG)\n\
         clean:\n\trm -f *.o\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("missing")).unwrap();
    for name in ["fptype.c", "tcpdump.c", "print.c", "missing/strlcpy.c", "extra.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = project_state();
    state.config_targets = strs(&["config"]);
    state.header_libraries = strs(&[":config_headers"]);
    state.literal_substs = IndexMap::from([(s("LOCALSRC"), s(""))]);
    // AC_REPLACE_FUNCS(strlcpy): the object is in @LIBOBJS@, its source where the rule says.
    state.libobj_names = IndexMap::from([(s("GL_COND_OBJ_STRLCPY"), s("strlcpy"))]);
    state.src_conditions = IndexMap::from([(
        s("GL_COND_OBJ_STRLCPY"),
        vec![df::neg(Cond::truthy("ac_cv_func_strlcpy"))],
    )]);
    state.produced_results = set(&["ac_cv_func_strlcpy"]);
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes);
    let rules = rules_by_name(&package);
    assert_eq!(rules["netdissect"].kind, "cc_library");
    assert!(
        strings(rules["netdissect"].attrs.get("srcs"))
            .unwrap()
            .contains(&s("print.c"))
    );
    assert_eq!(rules["tcpdump"].kind, "cc_binary");
    assert_eq!(rules["tcpdump"].attrs["srcs"], av_list(&["fptype.c", "tcpdump.c"]));
    assert!(
        strings(rules["tcpdump"].attrs.get("deps"))
            .unwrap()
            .contains(&s(":netdissect"))
    );
    // The install rule ships the program alone: it is public, the library is the module's own
    // (the visibility pass confines what no builder marked).
    assert_eq!(rules["tcpdump"].attrs["visibility"], av_list(&["//visibility:public"]));
    assert!(!rules["netdissect"].attrs.contains_key("visibility"));
    assert!(!notes.iter().any(|n| n.contains("@LIBOBJS@")), "{notes:?}");
    assert!(notes.iter().any(|n| n.contains("@V_PCAPDEP@")));
    let conditional = package
        .after
        .iter()
        .find_map(|st| match st {
            Statement::Rule(r) if r.kind == "autoconf_srcs" => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(format!("{:?}", conditional.attrs["srcs"]).contains("missing/strlcpy.c"));
    // The link line's configure substitution is a link variable, through the shared linkopts
    // target; `$(LIBUTIL)`, which the Makefile never defines, is empty under make and nothing here.
    assert_eq!(rules["linkopts"].attrs["vars"], av_list(&["TERMCAP_LIB"]));
    assert!(
        strings(rules["tcpdump"].attrs.get("deps"))
            .unwrap()
            .contains(&s(":linkopts"))
    );
    // `extra` has a rule but `all` does not reach it (readline's rlptytest, in OTHEREXE alone):
    // no target, and the note names the decision that builds it.
    assert!(!rules.contains_key("extra"));
    assert!(
        notes
            .iter()
            .any(|n| n.contains("extra is not among the programs configure builds") && n.contains("program:extra"))
    );
    for (text, built) in [
        ("\"program:extra\": NEVER", false),
        ("\"program:extra\": [\"@platforms//os:linux\"]", true),
    ] {
        let mut package = Package::new("", "");
        let mut decided = decisions_text(&format!("DECISIONS = {{{text}}}"));
        programs_tree(&mut package, root, &mut decided, &mut state, &mut Vec::new());
        let rules = rules_by_name(&package);
        assert_eq!(rules.contains_key("extra"), built);
        if built {
            let gate = &as_raw(&rules["extra"].attrs["target_compatible_with"]).text;
            assert!(gate.contains("\"@platforms//os:linux\": []"));
        }
        assert_eq!(decided.unused(), Vec::<String>::new());
    }
}

/// tftp-hpa: no Makefile.am / Makefile.in; plain Makefiles `-include ../config/MCONFIG` (an
/// AC_CONFIG_FILES output whose MCONFIG.in gives `O = @OBJEXT@`, `X = @EXEEXT@`) and build with
/// literal lists: `common/libcommon.a` is a library, `tftp$(X)` a program linking it through the
/// link line's `$(TFTP_LIBS)`.
#[test]
fn test_plain_makefiles_including_a_configured_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for d in ["config", "common", "tftp"] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("Makefile"),
        "SUB = common tftp\nall: $(patsubst %, %.build, $(SUB))\n",
    )
    .unwrap();
    std::fs::write(
        root.join("config/MCONFIG.in"),
        "O = @OBJEXT@\nX = @EXEEXT@\nCC = @CC@\nTFTP_LIBS = ../common/libcommon.a @TFTP_LIBS@\n",
    )
    .unwrap();
    std::fs::write(root.join("MRULES"), ".c.o:\n\t$(CC) $(CFLAGS) -c $<\n").unwrap();
    std::fs::write(
        root.join("common/Makefile"),
        "-include ../config/MCONFIG\ninclude ../MRULES\nOBJS = tftpsubs.$(O) signal.$(O)\nLIB = libcommon.a\n\
         all: $(LIB)\n$(LIB): $(OBJS)\n\t$(AR) $(LIB) $(OBJS)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tftp/Makefile"),
        "-include ../config/MCONFIG\ninclude ../MRULES\nOBJS = tftp.$(O) main.$(O)\nall: tftp$(X)\n\
         tftp$(X): $(OBJS) $(filter %.a,$(TFTP_LIBS))\n\t$(CC) $(CFLAGS) -o tftp$(X) $(OBJS) $(TFTP_LIBS)\n",
    )
    .unwrap();
    for name in ["common/tftpsubs.c", "common/signal.c", "tftp/tftp.c", "tftp/main.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = project_state();
    state.config_targets = strs(&["config"]);
    state.header_libraries = strs(&[":config_headers"]);
    state.config_files = strs(&["config/MCONFIG"]);
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes);
    let rules = rules_by_name(&package);
    assert_eq!(rules["common/common"].kind, "cc_library");
    assert_eq!(
        rules["common/common"].attrs["srcs"],
        av_list(&["common/signal.c", "common/tftpsubs.c"])
    );
    assert_eq!(rules["tftp/tftp"].kind, "cc_binary");
    assert_eq!(
        rules["tftp/tftp"].attrs["srcs"],
        av_list(&["tftp/main.c", "tftp/tftp.c"])
    );
    assert!(
        strings(rules["tftp/tftp"].attrs.get("deps"))
            .unwrap()
            .contains(&s(":common/common"))
    );
    assert!(notes.iter().any(|n| n.contains("@TFTP_LIBS@")), "{notes:?}");
}

/// tftp-hpa's PA_SEARCH_LIBS_AND_ADD: `AC_SEARCH_LIBS([daemon], [], [...], [AC_LIBOBJ(daemon)
/// pa_add_daemon=true])`: the not-found action's AC_LIBOBJ is translated under the search's
/// failure and the assignment is seen by the test after it.
#[test]
fn test_search_libs_actions_seen_through() {
    let mut lines = vec![
        s("#! /bin/sh"),
        marker("CALL", &["id=2", "macro=AC_SEARCH_LIBS"]),
        marker("ARG", &["id=2", "n=1", "daemon"]),
        marker("ARG", &["id=2", "n=2", ""]),
        marker("ARG", &["id=2", "n=3", "pa_add_daemon=false"]),
        marker("ARG", &["id=2", "n=4", "AC_LIBOBJ(daemon)"]),
        s("#RCCAC|    pa_add_daemon=true"),
        s("if test \"$ac_cv_search_daemon\" != no"),
        s("then :"),
        s("  pa_add_daemon=false"),
        s("else"),
    ];
    lines.extend(call(3, "AC_LIBOBJ", &["daemon"]));
    lines.extend(strs(&["pa_add_daemon=true", "fi"]));
    lines.push(marker("ENDCALL", &["id=2", "macro=AC_SEARCH_LIBS"]));
    lines.extend(strs(&["if test \"$pa_add_daemon\" = true", "then :"]));
    lines.extend(call(4, "AC_DEFINE", &["NEED_DAEMON", "1", "x"]));
    lines.push(s("fi"));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = calls_of(&target);
    assert_eq!(&fn_names(&calls)[..1], ["checks.AC_SEARCH_LIBS"]);
    let define = calls
        .iter()
        .find(|c| c.fn_name == "checks.AC_DEFINE" && c.args[0] == AttrValue::from("NEED_DAEMON"))
        .unwrap();
    assert_eq!(define.kwargs.get("requires"), Some(&av_list(&["!ac_cv_search_daemon"])));
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    let state = translator.state_ref();
    assert!(state.libobj_names.values().any(|v| v == "daemon"));
}

/// `copts:.` / `cxxopts:.` decisions: COPTS is NO_WARNINGS plus the flags and replaces it in every
/// cc target's copts; CXXOPTS becomes the attribute.
#[test]
fn test_module_flags_decisions() {
    let mut package = Package::new("", "");
    package.before.push(Statement::Assign(no_warnings_statement()));
    let mut x = Rule::new("cc_library", "x");
    x.attrs.insert(s("srcs"), av_list(&["x.c"]));
    x.attrs.insert(
        s("copts"),
        AttrValue::Raw(Raw::new(format!("{NO_WARNINGS} + [\"-DX\"]"))),
    );
    package.after.push(Statement::Rule(x));
    let mut y = Rule::new("cc_binary", "y");
    y.attrs.insert(s("srcs"), av_list(&["y.c"]));
    package.after.push(Statement::Rule(y));
    let notes = module_flags(
        &mut package,
        &mut decisions_of(&[
            (
                "copts:.",
                DecisionValue::List(vec![DecisionValue::Str(s("-Wno-error=incompatible-pointer-types"))]),
            ),
            (
                "cxxopts:.",
                DecisionValue::List(vec![DecisionValue::Str(s("-std=c++17"))]),
            ),
        ]),
        ".",
    );
    let names: Vec<&str> = package
        .before
        .iter()
        .filter_map(|st| match st {
            Statement::Assign(a) => Some(a.name.as_str()),
            _ => None,
        })
        .collect();
    let at = names.iter().position(|n| *n == NO_WARNINGS).unwrap();
    assert_eq!(&names[at..at + 3], [NO_WARNINGS, "COPTS", "CXXOPTS"]);
    let copts_constant = package
        .before
        .iter()
        .find_map(|st| match st {
            Statement::Assign(a) if a.name == "COPTS" => Some(a),
            _ => None,
        })
        .unwrap();
    let copts = as_raw(&copts_constant.value);
    assert_eq!(copts.text, "NO_WARNINGS + [\"-Wno-error=incompatible-pointer-types\"]");
    let [Statement::Rule(x), Statement::Rule(y)] = package.after.as_slice() else {
        panic!("two rules");
    };
    assert_eq!(as_raw(&x.attrs["copts"]).text, "COPTS + [\"-DX\"]");
    assert_eq!(as_raw(&y.attrs["copts"]).text, "COPTS");
    assert_eq!(as_raw(&x.attrs["cxxopts"]).text, "CXXOPTS");
    // The -std= in cxxopts is noted: a standard belongs in a `standard:` decision the checks share.
    assert_eq!(notes.len(), 3);
    assert!(notes[2].contains("standard:.:<C|CXX>"));
}

/// A `standard:.:C` decision, for a script that pins no mode: C_STD_OPTS as a macro's pin
/// renders it, on the cc targets and the autoconf target alike (gawk's gnu11, which a -std= on
/// the hand-written targets alone kept from the checks).
#[test]
fn test_standard_decision_pins_every_target_and_check() {
    let mut package = Package::new("", "");
    package.before.push(Statement::Assign(no_warnings_statement()));
    let mut x = Rule::new("cc_library", "x");
    x.attrs.insert(s("srcs"), av_list(&["x.c"]));
    package.after.push(Statement::Rule(x));
    package.targets.push(Target::new("autoconf"));
    let mut state = project_state();
    let notes = standard_decisions(
        &mut state,
        &mut decisions_of(&[("standard:.:C", DecisionValue::Str(s("gnu11")))]),
        ".",
    );
    standard_flags(&mut package, &state);
    assert_eq!(
        notes,
        strs(&["standard:.:C: every target and check compiles in gnu11 mode"])
    );
    let pin = package
        .before
        .iter()
        .find_map(|st| match st {
            Statement::Assign(a) if a.name == "C_STD_OPTS" => Some(a),
            _ => None,
        })
        .unwrap();
    assert!(as_raw(&pin.value).text.contains("\"-std=gnu11\""));
    assert!(as_raw(&pin.value).text.contains("\"/std:c11\""));
    assert!(pin.comments.contains(&s(
        "decisions.bzl: standard:.:C: every target and check compiles in gnu11 mode."
    )));
    let [Statement::Rule(x)] = package.after.as_slice() else {
        panic!("one rule");
    };
    assert_eq!(as_raw(&x.attrs["conlyopts"]).text, "C_STD_OPTS");
    assert_eq!(as_raw(&package.targets[0].attrs["conlyopts"]).text, "C_STD_OPTS");

    // The value must be a standard of the key's language.
    assert!(
        decisions_of(&[("standard:.:C", DecisionValue::Str(s("c++17")))])
            .optional("standard:.:C", "standard")
            .is_err()
    );
    assert!(
        decisions_of(&[("standard:.:CXX", DecisionValue::Str(s("latest")))])
            .optional("standard:.:CXX", "standard")
            .is_err()
    );

    // A -std= in a flags decision is pointed at the standard decision: the checks would not see it.
    let mut package = Package::new("", "");
    package.before.push(Statement::Assign(no_warnings_statement()));
    let notes = module_flags(
        &mut package,
        &mut decisions_of(&[(
            "conlyopts:.",
            DecisionValue::List(vec![DecisionValue::Str(s("-std=gnu11"))]),
        )]),
        ".",
    );
    assert!(notes.iter().any(|note| note.contains("standard:.:<C|CXX>")));
}

/// A local check whose define or subst a port dependency already provides goes (gzip's
/// AC_CHECK_FUNCS([fchown]) next to gl_FUNC_CHOWN; libtool's OBJDUMP next to a port that substs it).
#[test]
fn test_port_provided_names_drop_local_checks() {
    let mut chown = Port::new("gnulib/m4/chown");
    chown.targets = set(&["gl_FUNC_CHOWN"]);
    chown.defines = set(&["HAVE_FCHOWN"]);
    let mut socket = Port::new("gnulib/m4/sys_socket_h");
    socket.targets = set(&["gl_SYS_SOCKET_H"]);
    socket.defines = set(&["HAVE_SHUTDOWN"]);
    socket.substs = set(&["OBJDUMP"]);
    let index = PortIndex::new(vec![chown, socket]);
    let mut main = Target::new("autoconf");
    main.checks = vec![
        Call::new("macros.AC_CHECK_FUNCS")
            .arg(av_list(&["fchown", "fchmod"]))
            .into(),
        Call::new("checks.AC_SUBST").arg("OBJDUMP").arg("objdump").into(),
        Call::new("checks.AC_SUBST").arg("OBJDUMP").arg("objdump").into(),
        Call::new("checks.AC_SUBST").arg("NM").arg("nm").into(),
        Call::new("checks.AC_TRY_LINK")
            .kwarg("name", "ac_cv_func_shutdown")
            .kwarg("define", "HAVE_SHUTDOWN")
            .kwarg("code", "x")
            .into(),
        // a define next to a port's *subst* of the same name: different namespaces, both stay
        Call::new("checks.AC_DEFINE").arg("OBJDUMP").arg(1).into(),
        Call::new("checks.AC_SUBST").arg("HAVE_SHUTDOWN").arg("1").into(),
    ];
    main.add_dep("@rules_cc_autoconf//gnulib/m4/chown:gl_FUNC_CHOWN", None);
    main.add_dep("//gnulib/m4/sys_socket_h", None);
    main.add_dep(":package", None);
    let notes = drop_duplicate_defines(&mut main, &mut [], Some(&index), &[], None).unwrap();
    // fchown's cache variable stays as a define-less probe (gnulib.mk conditions read it)
    let got: Vec<(String, Vec<AttrValue>)> = as_calls(&main.checks)
        .into_iter()
        .map(|c| (c.fn_name, c.args))
        .collect();
    assert_eq!(
        got,
        vec![
            (s("macros.AC_CHECK_FUNCS"), vec![av_list(&["fchmod"])]),
            (s("checks.AC_CHECK_FUNC"), vec![AttrValue::from("fchown")]),
            (s("checks.AC_SUBST"), vec![AttrValue::from("NM"), AttrValue::from("nm")]),
            (
                s("checks.AC_DEFINE"),
                vec![AttrValue::from("OBJDUMP"), AttrValue::from(1)]
            ),
            (
                s("checks.AC_SUBST"),
                vec![AttrValue::from("HAVE_SHUTDOWN"), AttrValue::from("1")]
            ),
        ]
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("gl_FUNC_CHOWN already provides HAVE_FCHOWN") || n.contains("fchown")),
        "{notes:?}"
    );
}

/// A define a port dependency reaches through its own deps is provided too, where the target
/// it names always produces it (bash's HAVE_INTMAX_T, from //gnulib/m4/intmax_t through the
/// printf ports).  What the rest of that package defines is not: the dependency names one target.
#[test]
fn test_port_provided_through_a_port_dependency() {
    let mut printf = Port::new("gnulib/m4/printf-gnu");
    printf.targets = set(&["printf-gnu"]);
    printf.target_deps = [(s("printf-gnu"), set(&["gnulib/m4/intmax_t:intmax_t"]))]
        .into_iter()
        .collect();
    let mut intmax = Port::new("gnulib/m4/intmax_t");
    intmax.targets = set(&["intmax_t", "other"]);
    intmax.defines = set(&["HAVE_INTMAX_T", "HAVE_OTHER"]);
    intmax.target_defines = [
        (s("intmax_t"), set(&["HAVE_INTMAX_T"])),
        (s("other"), set(&["HAVE_OTHER"])),
    ]
    .into_iter()
    .collect();
    let index = PortIndex::new(vec![printf, intmax]);
    let mut main = Target::new("autoconf");
    main.checks = vec![
        Call::new("checks.AC_DEFINE")
            .arg("HAVE_INTMAX_T")
            .arg(1)
            .kwarg("requires", av_list(&["gt_cv_c_intmax_t"]))
            .into(),
        Call::new("checks.AC_DEFINE").arg("HAVE_OTHER").arg(1).into(),
    ];
    main.add_dep("@rules_cc_autoconf//gnulib/m4/printf-gnu", None);
    let notes = drop_duplicate_defines(&mut main, &mut [], Some(&index), &[], None).unwrap();
    let got: Vec<AttrValue> = as_calls(&main.checks).into_iter().map(|c| c.args[0].clone()).collect();
    assert_eq!(got, vec![AttrValue::from("HAVE_OTHER")]);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("//gnulib/m4/intmax_t already provides HAVE_INTMAX_T")),
        "{notes:?}"
    );
}

/// `define:` values become the config header's `substitutions`: a dict, or a select() of dicts with
/// an empty default arm, each rewriting the `#undef` line the resolver would otherwise fill.
#[test]
fn test_pinned_defines() {
    let (pinned, notes) = pinned_defines(
        &mut decisions_text(
            "DECISIONS = {\"define:NL_LANGINFO_MTSAFE\": select({\"@platforms//os:macos\": 1}), \
             \"define:Y\": decision.IGNORE}",
        ),
        ".",
    );
    let pinned = must(pinned);
    let text = as_raw(&pinned).text.replace(['\n', ' '], "");
    assert_eq!(
        text,
        "select({\"@platforms//os:macos\":{\"#undefNL_LANGINFO_MTSAFE\":\"#defineNL_LANGINFO_MTSAFE1\",},\
         \"//conditions:default\":{},})"
    );
    assert!(notes.iter().any(|n| n.contains("NL_LANGINFO_MTSAFE")));
    let (pinned, _notes) = pinned_defines(&mut decisions_text("DECISIONS = {\"define:X\": 2}"), ".");
    assert_eq!(
        pinned,
        Some(AttrValue::Dict(IndexMap::from([(
            s("#undef X"),
            AttrValue::from("#define X 2")
        )])))
    );
    assert_eq!(pinned_defines(&mut Decisions::default(), ".").0, None);
    // A package scope: `.` is the root, another path pins only that package's header.
    let mut scoped = decisions_text("DECISIONS = {\"define:.:A\": 1, \"define:ext:B\": 2, \"define:C\": 3}");
    assert_eq!(
        pinned_defines(&mut scoped, "").0,
        Some(AttrValue::Dict(IndexMap::from([
            (s("#undef A"), AttrValue::from("#define A 1")),
            (s("#undef C"), AttrValue::from("#define C 3")),
        ])))
    );
    assert_eq!(
        pinned_defines(&mut scoped, "ext").0,
        Some(AttrValue::Dict(IndexMap::from([
            (s("#undef B"), AttrValue::from("#define B 2")),
            (s("#undef C"), AttrValue::from("#define C 3")),
        ])))
    );
}

/// `mingw*` alone (a gnulib before 2024) is the Windows constraint; a pattern set that tells
/// MinGW from MSVC (`windows*` without `mingw*`) is not a platform condition.
#[test]
fn test_platform_labels_mingw_is_windows() {
    assert_eq!(
        platform_labels(Some(&Cond::host_os(&["mingw*"]))),
        Some(strs(&["@platforms//os:windows"]))
    );
    assert_eq!(
        platform_labels(Some(&Cond::host_os(&["mingw*", "windows*"]))),
        Some(strs(&["@platforms//os:windows"]))
    );
    assert_eq!(platform_labels(Some(&Cond::host_os(&["windows*"]))), None);
}

/// gl_FILE_LIST names the m4 files gnulib-tool copied in: their macros are gnulib's whatever
/// the snapshot called the file.
#[test]
fn test_gnulib_file_list() {
    let comp = "AC_DEFUN([gl_INIT], [\n  gl_FUNC_PRINTF_POSIX\n])\n\
                AC_DEFUN([gl_FILE_LIST], [\n  build-aux/config.rpath\n  lib/printf.c\n  \
                m4/printf-posix-rpl.m4\n  m4/printf-posix.m4\n])\n";
    assert_eq!(
        gnulib_file_list(&m4_sources(&[
            ("m4/gnulib-comp.m4", comp),
            ("m4/own.m4", "AC_DEFUN([gl_FILE_LIST], [m4/no.m4])"),
        ])),
        set(&["printf-posix-rpl.m4", "printf-posix.m4"])
    );
}

/// gnulib.mk's `test $HAVE_WCWIDTH = 0`: the port's probe by its cache variable, where the
/// bare name would reach the header's default; a name a port's own AC_SUBST produces stays.
#[test]
fn test_gnulib_conditions_spell_probes() {
    let state = ProjectState {
        port_probes: IndexMap::from([
            (s("HAVE_WCWIDTH"), s("ac_cv_func_wcwidth")),
            (s("HAVE_FSEEKO"), s("ac_cv_func_fseeko")),
            (s("HAVE_POSIX_SPAWN"), s("ac_cv_func_posix_spawn")),
        ]),
        port_plain_substs: set(&["HAVE_FSEEKO"]),
        port_ambiguous: set(&["HAVE_FSEEKO"]),
        port_result_substs: set(&["HAVE_FSEEKO", "HAVE_POSIX_SPAWN"]),
        ..Default::default()
    };
    let spell = gnulib_names(&state);
    assert_eq!(
        spell(&Cond::eq_by_value("HAVE_WCWIDTH", "0")),
        df::neg(Cond::truthy("ac_cv_func_wcwidth"))
    );
    assert_eq!(
        spell(&Cond::eq_by_value("HAVE_WCWIDTH", "1")),
        Cond::truthy("ac_cv_func_wcwidth")
    );
    assert_eq!(
        spell(&Cond::eq_by_value("HAVE_FSEEKO", "0")),
        Cond::eq("ac_cv_subst_HAVE_FSEEKO", "0")
    );
    // spawn_h substitutes HAVE_POSIX_SPAWN on every platform (a constant where the probe does
    // not run): the bare name is that result.
    assert_eq!(
        spell(&Cond::eq_by_value("HAVE_POSIX_SPAWN", "0")),
        Cond::eq_by_value("HAVE_POSIX_SPAWN", "0")
    );
}

/// make's `AS_CASE([$host], [*-*-mingw32], [AC_DEFINE([HAVE_DOS_PATHS])])` next to the probe-driven
/// define of the same name in a split body: one producer, the probe's; a different value stays.
#[test]
fn test_platform_arm_constant_beside_probe_define() {
    let mut body = Target::new("autoconf_1");
    body.checks = vec![
        Call::new("checks.AC_TRY_COMPILE")
            .kwarg("name", "ac_cv_dos_paths")
            .kwarg("code", "x")
            .into(),
        Call::new("checks.AC_DEFINE_UNQUOTED")
            .arg("HAVE_DOS_PATHS")
            .arg(1)
            .kwarg("requires", av_list(&["ac_cv_dos_paths"]))
            .into(),
        Call::new("checks.AC_DEFINE")
            .arg("PATH_SEPARATOR_CHAR")
            .arg("':'")
            .kwarg("requires", av_list(&["!ac_cv_dos_paths"]))
            .into(),
    ];
    let mut main = Target::new("autoconf");
    main.arm("@platforms//os:windows", None).extend([
        CheckItem::from(Call::new("checks.AC_DEFINE").arg("WINDOWS32").arg(1)),
        CheckItem::from(Call::new("checks.AC_DEFINE").arg("HAVE_DOS_PATHS").arg(1)),
        CheckItem::from(Call::new("checks.AC_DEFINE").arg("PATH_SEPARATOR_CHAR").arg("';'")),
    ]);
    let mut bodies = [body];
    let notes = drop_duplicate_defines(&mut main, &mut bodies, Some(&PortIndex::new(vec![])), &[], None).unwrap();
    assert_eq!(
        as_calls(main.arm("@platforms//os:windows", None))
            .iter()
            .map(|c| c.args[0].clone())
            .collect::<Vec<_>>(),
        vec![AttrValue::from("WINDOWS32"), AttrValue::from("PATH_SEPARATOR_CHAR")]
    );
    assert_eq!(bodies[0].checks.len(), 3);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("HAVE_DOS_PATHS is defined by a platform arm of autoconf and by a probe of autoconf_1")),
        "{notes:?}"
    );
}

/// lib-link's probe defines HAVE_LIBSSL and `AC_SUBST([HAVE_LIBSSL])` substitutes it: not one
/// result twice, so a select() arm keeps both.
#[test]
fn test_produced_keys_keep_namespaces_apart() {
    let keys = |items: &[(&str, &str)]| -> IndexSet<(String, String)> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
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
        keys(&[("cache", "ac_cv_libssl"), ("define", "HAVE_LIBSSL")])
    );
    assert_eq!(produced_keys(&subst), keys(&[("subst", "HAVE_LIBSSL")]));
    let dual = Call::new("checks.AC_CHECK_FUNC")
        .arg("openat")
        .kwarg("define", "HAVE_OPENAT")
        .kwarg("subst", true);
    assert_eq!(
        produced_keys(&dual),
        keys(&[
            ("cache", "ac_cv_func_openat"),
            ("define", "HAVE_OPENAT"),
            ("subst", "HAVE_OPENAT")
        ])
    );
}

/// bison names one cache variable per language with m4: the C and C++ spellings.
#[test]
fn test_m4_cache_name() {
    let name = "bison_cv_[]_AC_LANG_ABBREV[]_supports_posixly_correct";
    assert_eq!(m4_cache_name(name, "c"), "bison_cv_c_supports_posixly_correct");
    assert_eq!(m4_cache_name(name, "cpp"), "bison_cv_cxx_supports_posixly_correct");
    assert_eq!(
        m4_cache_name("ac_cv_[]_AC_LANG_PREFIX[]_works", "cpp"),
        "ac_cv_CXX_works"
    );
}

/// AC_CHECK_TOOL(VAR, prog, not-found): the program, not the not-found value (libtool's
/// `AC_CHECK_TOOL(OBJDUMP, objdump, false)` must not substitute "false").
#[test]
fn test_check_tool_substitutes_the_program() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(2, "AC_CHECK_TOOL", &["OBJDUMP", "objdump", "false"]));
    lines.extend(call(3, "AC_CHECK_PROG", &["HAVE_GPERF", "gperf", "yes", "no"]));
    lines.extend(call(4, "AC_PATH_PROG", &["PERL", "perl"]));
    let tree = parse(&lines);
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        None,
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        calls_of(&main)
            .iter()
            .filter(|c| c.fn_name == "checks.AC_SUBST")
            .map(|c| c.args.clone())
            .collect::<Vec<_>>(),
        vec![
            vec![AttrValue::from("OBJDUMP"), AttrValue::from("objdump")],
            vec![AttrValue::from("HAVE_GPERF"), AttrValue::from("yes")],
            vec![AttrValue::from("PERL"), AttrValue::from("perl")],
        ]
    );
}

/// gmp's `want_cxx=no`, a project macro expanded in place setting `want_cxx=yes` under a probe,
/// then AM_CONDITIONAL(WANT_CXX, test $want_cxx = yes): the conditional is the probe's.
#[test]
fn test_am_conditional_reads_inlined_macro_assignment() {
    let mut lines = strs(&["#! /bin/sh", "want_cxx=no"]);
    lines.extend(call(2, "AC_CHECK_FUNCS", &["bar"]));
    lines.extend([
        marker("BEGIN", &["id=3", "name=GMP_PROG_CXX_WORKS", "loc=acinclude.m4:5"]),
        s("if test $ac_cv_func_bar = yes; then"),
        s("  want_cxx=yes"),
        s("fi"),
        marker("END", &["id=3", "name=GMP_PROG_CXX_WORKS"]),
    ]);
    lines.extend(call(4, "AM_CONDITIONAL", &["WANT_CXX", "test $want_cxx = yes"]));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac", "acinclude.m4"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    translator.translate_root("autoconf", "configure.ac").unwrap();
    let state = translator.state_ref();
    assert_eq!(describe(&state.am_conditionals["WANT_CXX"]), "ac_cv_func_bar");
}

/// gnulib-comp.m4 carries the stdckdint-h module's code inline: the header check, the
/// STDCKDINT_H assignment and gl_CONDITIONAL_HEADER; GL_GENERATE_STDCKDINT_H follows.
#[test]
fn test_inline_conditional_header() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(2, "AC_CHECK_HEADERS_ONCE", &["stdckdint.h"]));
    lines.extend(strs(&[
        "if test $ac_cv_header_stdckdint_h = yes; then",
        "  GL_GENERATE_STDCKDINT_H=false",
        "else",
        "  GL_GENERATE_STDCKDINT_H=true",
        "fi",
    ]));
    lines.extend(call(3, "gl_CONDITIONAL_HEADER", &["stdckdint.h"]));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    translator.translate_root("autoconf", "configure.ac").unwrap();
    let state = translator.state_ref();
    assert!(state.header_conditions.contains_key("GL_GENERATE_STDCKDINT_H"));
    assert_eq!(
        describe(&state.header_conditions["GL_GENERATE_STDCKDINT_H"]),
        "!ac_cv_header_stdckdint_h"
    );
}

/// gl_MODULE_INDICATOR_INIT_VARIABLE([GNULIB_STDIO_H_SIGPIPE], [1]) and
/// gl_MODULE_INDICATOR_SET_VARIABLE turn a wrapper header's @GNULIB_X@ on; a 0 is the default.
#[test]
fn test_indicator_variables() {
    let mut lines = strs(&["#! /bin/sh"]);
    // m4_require hoists the stdlib_h port's `_MODULE_INDICATOR_DEFAULTS` body out of gl_INIT: a default
    lines.extend(call_body(
        8,
        "gl_MODULE_INDICATOR_INIT_VARIABLE",
        &["GNULIB_MDA_GCVT", "1"],
        "GL_GNULIB_MDA_GCVT=1",
    ));
    lines.push(marker("BEGIN", &["id=1", "name=gl_INIT", "loc=m4/gnulib-comp.m4:385"]));
    lines.extend(call_body(
        2,
        "gl_MODULE_INDICATOR_INIT_VARIABLE",
        &["GNULIB_STDIO_H_SIGPIPE", "1"],
        "GL_GNULIB_STDIO_H_SIGPIPE=1",
    ));
    lines.extend(call_body(
        3,
        "gl_MODULE_INDICATOR_INIT_VARIABLE",
        &["GNULIB_UNISTD_H_GETOPT", "0"],
        "GL_GNULIB_UNISTD_H_GETOPT=0",
    ));
    lines.extend(call_body(
        4,
        "gl_MODULE_INDICATOR_INIT_VARIABLE",
        &["GNULIB_SIGNAL_H_SIGPIPE"],
        "GL_GNULIB_SIGNAL_H_SIGPIPE=0",
    ));
    lines.extend(call_body(
        5,
        "gl_MODULE_INDICATOR_SET_VARIABLE",
        &["GNULIB_UNISTD_H_NONBLOCKING"],
        "GL_GNULIB_UNISTD_H_NONBLOCKING=1",
    ));
    lines.extend(call(9, "AC_CHECK_FUNCS", &["getopt_long"]));
    lines.push(s("if test $ac_cv_func_getopt_long = no; then"));
    lines.extend(call_body(
        6,
        "gl_MODULE_INDICATOR_SET_VARIABLE",
        &["GNULIB_UNISTD_H_GETOPT"],
        "GL_GNULIB_UNISTD_H_GETOPT=1",
    ));
    lines.push(s("fi"));
    lines.push(marker("END", &["id=1", "name=gl_INIT"]));
    let tree = parse(&lines);
    let state = ProjectState {
        flatten_files: set(&["gnulib-comp.m4"]),
        ..Default::default()
    };
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let state = translator.state_ref();
    assert_eq!(
        state.indicator_substs,
        strs(&["GNULIB_STDIO_H_SIGPIPE", "GNULIB_UNISTD_H_NONBLOCKING"])
    );
    assert!(state.indicator_test_substs.is_empty());
    let getopt = calls_of(&target)
        .into_iter()
        .find(|c| c.args.first() == Some(&AttrValue::from("GNULIB_UNISTD_H_GETOPT")))
        .unwrap();
    assert_eq!(
        (
            getopt.fn_name.as_str(),
            getopt.args.clone(),
            getopt.kwargs.get("requires")
        ),
        (
            "checks.AC_SUBST",
            vec![AttrValue::from("GNULIB_UNISTD_H_GETOPT"), AttrValue::from(1)],
            Some(&av_list(&["!ac_cv_func_getopt_long"])),
        )
    );
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
}

/// Shell variables in a probe's program: a literal of the body is expanded, `$ac_includes_default`
/// is the rules' constant, and `$srcdir` makes the probe a decision (a value defines SIZEOF_* too).
#[test]
fn test_program_shell_references() {
    let translate = |decisions: Decisions| -> (Translator, Vec<Call>) {
        let mut lines = strs(&[
            "#! /bin/sh",
            "FOO=7",
            // gnulib's stat-prog.m4: a multi-line string with the default includes inside
            "statvfs_includes=\"\\",
            "$ac_includes_default",
            "#include <sys/statvfs.h>",
            "\"",
        ]);
        lines.extend(call_body(
            2,
            "AC_COMPILE_IFELSE",
            &[
                "AC_LANG_PROGRAM([[#define NAILS $FOO]], [[return NAILS;]])",
                "ok=yes",
                "ok=no",
            ],
            "if ac_fn_c_try_compile; then :; fi",
        ));
        lines.extend(call(
            3,
            "AC_CHECK_SIZEOF",
            &["mp_limb_t", "", "#include \"$srcdir/gmp-h.in\""],
        ));
        lines.extend(call(
            4,
            "AC_CHECK_HEADER",
            &["sys/mount.h", "", "", "$ac_includes_default\n#include <sys/param.h>"],
        ));
        lines.extend(call(
            5,
            "AC_CHECK_MEMBER",
            &["struct statvfs.f_basetype", "", "", "$statvfs_includes"],
        ));
        // libtool: the macro's name, quoted, where the others spell the variable.
        lines.extend(call(6, "AC_CHECK_HEADERS", &["dlfcn.h", "", "", "AC_INCLUDES_DEFAULT"]));
        let tree = parse(&lines);
        let mut translator = new_translator(
            tree,
            Some(index()),
            &["configure.ac"],
            &[],
            Some(project_state()),
            Some(decisions),
        );
        translator.translate().unwrap();
        let target = translator.translate_root("autoconf", "configure.ac").unwrap();
        let calls = calls_of(&target);
        (translator, calls)
    };

    let (translator, calls) = translate(Decisions::default());
    let probe = calls.iter().find(|c| c.fn_name == "checks.AC_TRY_COMPILE").unwrap();
    assert_eq!(
        as_call(&probe.kwargs["code"]).args,
        vec![av_list(&["#define NAILS 7"]), av_list(&["return NAILS;"])]
    );
    let header = calls.iter().find(|c| c.fn_name == "checks.AC_CHECK_HEADER").unwrap();
    assert_eq!(
        header.kwargs["includes"],
        AttrValue::List(vec![
            AttrValue::Raw(Raw::new("utils.AC_INCLUDES_DEFAULT")),
            AttrValue::from("#include <sys/param.h>"),
        ])
    );
    let member = calls.iter().find(|c| c.fn_name == "checks.AC_CHECK_MEMBER").unwrap();
    assert_eq!(
        member.kwargs["includes"],
        AttrValue::List(vec![
            AttrValue::Raw(Raw::new("utils.AC_INCLUDES_DEFAULT")),
            AttrValue::from("#include <sys/statvfs.h>"),
        ])
    );
    let headers = calls.iter().find(|c| c.fn_name == "macros.AC_CHECK_HEADERS").unwrap();
    assert_eq!(
        headers.kwargs["includes"],
        AttrValue::List(vec![AttrValue::Raw(Raw::new("utils.AC_INCLUDES_DEFAULT"))])
    );
    assert!(!calls.iter().any(|c| c.fn_name == "checks.AC_CHECK_SIZEOF"));
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        vec!["probe:ac_cv_sizeof_mp_limb_t"]
    );
    let request = &translator.decisions.pending["probe:ac_cv_sizeof_mp_limb_t"];
    assert!(request.summary.contains("$srcdir"));
    assert_eq!(
        request.context["shell_variables"],
        ContextValue::from(strs(&["srcdir"]))
    );

    let (translator, calls) = translate(decisions_of(&[("probe:ac_cv_sizeof_mp_limb_t", DecisionValue::Int(8))]));
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    let got: Vec<(String, Vec<AttrValue>)> = calls
        .iter()
        .filter(|c| {
            let text = format!("{:?}", c.args);
            text.contains("mp_limb_t") || text.contains("SIZEOF")
        })
        .map(|c| (c.fn_name.clone(), c.args.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                s("checks.M4_VARIABLE"),
                vec![AttrValue::from("ac_cv_sizeof_mp_limb_t"), AttrValue::from(8)]
            ),
            (
                s("checks.AC_DEFINE"),
                vec![AttrValue::from("SIZEOF_MP_LIMB_T"), AttrValue::from(8)]
            ),
        ]
    );
}

/// PKG_CHECK_MODULES as pkg_stub.m4 expands it: the converter picks the found action when the
/// registry provides every package at a satisfying version (the variables substituted, the
/// action's assignment folded in, the module registered as a dep of `$(X_LIBS)`), the
/// not-found action otherwise; nothing is probed.
#[test]
fn test_pkg_check_modules_verdict() {
    fn pkg(start: u32, var: &str, specs: &str, found: &str, missing: &str) -> Vec<String> {
        let mut lines = vec![
            marker(
                "BEGIN",
                &[
                    &format!("id={start}"),
                    "name=PKG_CHECK_MODULES",
                    "loc=rccac_m4/pkg.m4:20",
                ],
            ),
            marker("ARG", &[&format!("id={start}"), "n=1", var]),
            marker("ARG", &[&format!("id={start}"), "n=2", specs]),
            marker(
                "BEGIN",
                &[
                    &format!("id={}", start + 1),
                    "name=RCCAC_PKG_FOUND",
                    "loc=rccac_m4/pkg.m4:16",
                ],
            ),
            marker("ARG", &[&format!("id={}", start + 1), "n=1", var]),
            marker("ARG", &[&format!("id={}", start + 1), "n=2", specs]),
            format!("{var}_CFLAGS=\"\""),
            format!("{var}_LIBS=\"\""),
            s(found),
        ];
        lines.extend(call(start + 2, "AC_SUBST", &[&format!("{var}_CFLAGS")]));
        lines.extend(call(start + 3, "AC_SUBST", &[&format!("{var}_LIBS")]));
        lines.extend([
            marker("END", &[&format!("id={}", start + 1), "name=RCCAC_PKG_FOUND"]),
            marker(
                "BEGIN",
                &[
                    &format!("id={}", start + 4),
                    "name=RCCAC_PKG_MISSING",
                    "loc=rccac_m4/pkg.m4:17",
                ],
            ),
            marker("ARG", &[&format!("id={}", start + 4), "n=1", var]),
            marker("ARG", &[&format!("id={}", start + 4), "n=2", specs]),
            s(missing),
            marker("END", &[&format!("id={}", start + 4), "name=RCCAC_PKG_MISSING"]),
            marker("END", &[&format!("id={start}"), "name=PKG_CHECK_MODULES"]),
        ]);
        lines
    }

    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(pkg(
        2,
        "ZLIB",
        "zlib >= 1.2",
        "ZLIB_CFLAGS=\"$ZLIB_CFLAGS -DHAVE_Z=1\"",
        "have_z=no",
    ));
    lines.extend(pkg(8, "GLIB", "glib-2.0 >= 2.0", "have_glib=yes", "have_glib=no"));
    lines.push(s("if test \"$have_glib\" = no; then"));
    lines.extend(call(14, "AC_DEFINE", &["NO_GLIB", "1", "x"]));
    lines.push(s("fi"));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls: IndexMap<(String, String), Call> = calls_of(&target)
        .into_iter()
        .map(|c| ((c.fn_name.clone(), as_str(&c.args[0]).to_string()), c))
        .collect();
    let key = |fn_name: &str, arg: &str| (s(fn_name), s(arg));
    assert_eq!(
        calls[&key("checks.AC_SUBST", "ZLIB_CFLAGS")].args[1],
        AttrValue::from("-DHAVE_Z=1")
    );
    assert_eq!(calls[&key("checks.AC_SUBST", "ZLIB_LIBS")].args[1], AttrValue::from(""));
    assert!(!calls.contains_key(&key("checks.AC_SUBST", "GLIB_CFLAGS"))); // glib-2.0 is not in the registry
    assert!(calls.contains_key(&key("checks.AC_DEFINE", "NO_GLIB"))); // the not-found action's assignment held
    assert!(
        !calls[&key("checks.AC_DEFINE", "NO_GLIB")]
            .kwargs
            .contains_key("requires")
    );
    let state = translator.state_ref();
    assert_eq!(state.pkg_libs, IndexMap::from([(s("ZLIB_LIBS"), strs(&["@zlib//:z"]))]));
    assert_eq!(state.pkg_cc_deps, set(&["@zlib//:z"]));
    assert_eq!(state.external_modules, IndexMap::from([(s("zlib"), s("1.3.2.bcr.3"))]));
    let notes = translator.report.notes.join("\n");
    assert!(notes.contains("pkg-config [zlib >= 1.2]: the registry's zlib 1.3.2 provides it; taken as found"));
    assert!(notes.contains("`library:.:zlib` IGNORE leaves it out"));
    assert!(notes.contains("pkg-config [glib-2.0 >= 2.0]: no registry module provides glib-2.0; taken as not found"));

    // `library:.:zlib` IGNORE: the not-found action runs and nothing of zlib reaches the output.
    let state = project_state();
    let decisions = decisions_text("DECISIONS = {\"library:.:zlib\": decision.IGNORE}");
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(decisions),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let remaining: IndexSet<(String, String)> = calls_of(&target)
        .into_iter()
        .map(|c| (c.fn_name.clone(), as_str(&c.args[0]).to_string()))
        .collect();
    assert!(!remaining.contains(&key("checks.AC_SUBST", "ZLIB_CFLAGS")));
    let state = translator.state_ref();
    assert_eq!(
        (&state.pkg_libs, &state.pkg_cc_deps, &state.external_modules),
        (&IndexMap::new(), &IndexSet::new(), &IndexMap::new())
    );
    assert!(
        translator
            .report
            .notes
            .join("\n")
            .contains("pkg-config [zlib >= 1.2]: library:.:zlib is IGNORE; taken as not found")
    );
}

/// libssh2: gettext's AC_LIB_HAVE_LINKFLAGS is a link probe against the libraries, with
/// HAVE_LIBSSL defined and the LIBSSL / LTLIBSSL words substituted; the registry's openssl
/// is the dependency, as for AC_CHECK_LIB.
#[test]
fn test_lib_have_linkflags() {
    let lines = vec![
        s("#! /bin/sh"),
        marker(
            "BEGIN",
            &["id=2", "name=AC_LIB_HAVE_LINKFLAGS", "loc=rccac_m4/lib-link.m4:40"],
        ),
        marker("ARG", &["id=2", "n=1", "ssl"]),
        marker("ARG", &["id=2", "n=2", "crypto"]),
        marker("ARG", &["id=2", "n=3", "[#include <openssl/ssl.h>]"]),
        marker("ARG", &["id=2", "n=4", "[SSL_new(0)]"]),
        s("ac_cv_libssl=yes"),
        marker("END", &["id=2", "name=AC_LIB_HAVE_LINKFLAGS"]),
    ];
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = calls_of(&target);
    assert_eq!(
        fn_names(&calls),
        [
            "checks.AC_TRY_LINK",
            "checks.AC_SUBST",
            "checks.AC_SUBST",
            "checks.AC_SUBST"
        ]
    );
    assert_eq!(calls[0].kwargs["name"], AttrValue::from("ac_cv_libssl"));
    assert_eq!(calls[0].kwargs["linkopts"], av_list(&["-lssl", "-lcrypto"]));
    assert_eq!(calls[0].kwargs["define"], AttrValue::from("HAVE_LIBSSL"));
    assert!(as_str(&calls[0].kwargs["code"]).contains("#include <openssl/ssl.h>"));
    assert_eq!(
        calls[1..].iter().map(|c| c.args[0].clone()).collect::<Vec<_>>(),
        vec![
            AttrValue::from("HAVE_LIBSSL"),
            AttrValue::from("LIBSSL"),
            AttrValue::from("LTLIBSSL")
        ]
    );
    assert_eq!(
        calls[2].kwargs,
        kwargs(&[
            ("condition", AttrValue::from("ac_cv_libssl")),
            ("if_true", AttrValue::from("-lssl -lcrypto")),
            ("if_false", AttrValue::from("")),
        ])
    );
    assert!(translator.state_ref().external_modules.contains_key("openssl"));
}

/// nasm's PA_ADD_CFLAGS: `AC_CACHE_VAL([cache], ...)` (an AS_VAR_PUSHDEF alias the expansion spells
/// `pa_cv_CFLAGS__Wall`) around an empty-program probe is a compiler-option test: no probe, no decision,
/// and the define under `test "x$pa_cv_CFLAGS__Wall" = xyes` is left out (the toolchain owns the options).
#[test]
fn test_compiler_option_test_under_a_pushdef_alias() {
    let mut lines = vec![
        s("#! /bin/sh"),
        s("_orig=$CFLAGS"),
        marker("CALL", &["id=2", "macro=AC_CACHE_VAL"]),
        marker("ARG", &["id=2", "n=1", "cache"]),
        marker("ARG", &["id=2", "n=2", "AS_VAR_APPEND([flags],[' -Wall'])"]),
        s("if test ${pa_cv_CFLAGS__Wall+y}"),
        s("then :"),
        s("else"),
        s("  as_fn_append CFLAGS ' -Wall'"),
        s("  pa_cv_CFLAGS__Wall=yes"),
    ];
    lines.extend(call_body(
        3,
        "AC_COMPILE_IFELSE",
        &["AC_LANG_PROGRAM([[]],[[]])", "", "AS_VAR_SET([cache],[no])"],
        "if ac_fn_c_try_compile; then :; else pa_cv_CFLAGS__Wall=no; fi",
    ));
    lines.extend([
        s("  CFLAGS=$_orig"),
        s("fi"),
        marker("ENDCALL", &["id=2", "macro=AC_CACHE_VAL"]),
        s("if test \"x$pa_cv_CFLAGS__Wall\" = xyes"),
        s("then :"),
    ]);
    lines.extend(call(4, "AC_DEFINE", &["CFLAGS_WALL", "1", "wall"]));
    lines.push(s("fi"));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(fn_names(&calls_of(&target)), Vec::<&str>::new());
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|n| n.contains("compiler-option test") && n.contains("pa_cv_CFLAGS__Wall")),
        "{:?}",
        translator.report.notes
    );
}

/// nasm's PA_HAVE_FUNC: `AC_CACHE_CHECK([for f], [cache], [AC_LINK_IFELSE(..., [AS_VAR_SET([cache],[yes])],
/// [AS_VAR_SET([cache],[no])])])` is the canonical probe of the variable the alias stands for.
#[test]
fn test_pushdef_alias_in_probe_actions() {
    let mut lines = vec![
        s("#! /bin/sh"),
        marker("CALL", &["id=2", "macro=AC_CACHE_CHECK"]),
        marker("ARG", &["id=2", "n=1", "for __builtin_expect"]),
        marker("ARG", &["id=2", "n=2", "cache"]),
        marker(
            "ARG",
            &[
                "id=2",
                "n=3",
                "AC_LINK_IFELSE([AC_LANG_PROGRAM([],[(void)__builtin_expect(1,1);])],\
                 [AS_VAR_SET([cache],[yes])],[AS_VAR_SET([cache],[no])])",
            ],
        ),
        s("if test ${pa_cv_func___builtin_expect+y}"),
        s("then :"),
        s("else"),
    ];
    lines.extend(call_body(
        3,
        "AC_LINK_IFELSE",
        &[
            "AC_LANG_PROGRAM([],[(void)__builtin_expect(1,1);])",
            "AS_VAR_SET([cache],[yes])",
            "AS_VAR_SET([cache],[no])",
        ],
        "if ac_fn_c_try_link; then pa_cv_func___builtin_expect=yes; else pa_cv_func___builtin_expect=no; fi",
    ));
    lines.extend([
        s("fi"),
        marker("ENDCALL", &["id=2", "macro=AC_CACHE_CHECK"]),
        s("if test \"x$pa_cv_func___builtin_expect\" = xyes"),
        s("then :"),
    ]);
    lines.extend(call(4, "AC_DEFINE", &["HAVE___BUILTIN_EXPECT", "1", "expect"]));
    lines.push(s("fi"));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = calls_of(&target);
    assert_eq!(fn_names(&calls), ["checks.AC_TRY_LINK", "checks.AC_DEFINE"]);
    assert_eq!(calls[0].kwargs["name"], AttrValue::from("pa_cv_func___builtin_expect"));
    assert_eq!(
        calls[1].kwargs.get("requires"),
        Some(&av_list(&["pa_cv_func___builtin_expect"]))
    );
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
}

/// mpc: an anonymous link probe whose two arms substitute one name to constants becomes
/// one conditional AC_SUBST over the probe, not a decision.
#[test]
fn test_probe_arms_substituting_one_name() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        2,
        "AC_LINK_IFELSE",
        &[
            "AC_LANG_PROGRAM([[#include <complex.h>]], [[return 0;]])",
            "AC_SUBST([MPC_HAVE_COMPLEX_H], [1])",
            "AC_SUBST([MPC_HAVE_COMPLEX_H], [0])",
        ],
    ));
    let tree = parse(&lines);
    let state = project_state();
    let decisions = Decisions::default();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(decisions),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = calls_of(&target);
    assert_eq!(fn_names(&calls), ["checks.AC_TRY_LINK", "checks.AC_SUBST"]);
    let probe_name = calls[0].kwargs["name"].clone();
    assert_eq!(calls[1].args, vec![AttrValue::from("MPC_HAVE_COMPLEX_H")]);
    assert_eq!(
        calls[1].kwargs,
        kwargs(&[
            ("condition", probe_name),
            ("if_true", AttrValue::from(1)),
            ("if_false", AttrValue::from(0)),
        ])
    );
    assert!(translator.decisions.pending.is_empty());
}

/// mpfr: the not-found action of the `_Float128` probe is a `__float128` probe whose found action
/// defines MPFR_WANT_FLOAT128 again (2, not 1) and mpfr_float128, and whose not-found action only
/// aborts configure.  The fallback follows the probe under its failure, and the define both produce
/// is one conditional define (the rules take one producer per define).
#[test]
fn test_fallback_probe_in_not_found_action() {
    let gnu_program = "AC_LANG_PROGRAM([[]], [[volatile __float128 x = 0x1.fp+16383q; return x == 0;]])";
    let gnu_yes = "AC_DEFINE([MPFR_WANT_FLOAT128],2,[fallback])\n AC_DEFINE([mpfr_float128],[__float128],[fallback])";
    let gnu_no = "if test \"$enable_float128\" = yes; then\n AC_MSG_ERROR([no float128])\n fi";
    let mut inner_body = strs(&["if test \"$enable_float128\" = yes; then"]);
    inner_body.extend(call(4, "AC_MSG_ERROR", &["no float128"]));
    inner_body.push(s("fi"));
    let inner = call_body(
        3,
        "AC_LINK_IFELSE",
        &[
            gnu_program,
            &format!("AC_MSG_RESULT(yes)\n {gnu_yes}"),
            &format!("AC_MSG_RESULT(no)\n {gnu_no}"),
        ],
        &inner_body.join("\n"),
    );
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call_body(
        2,
        "AC_LINK_IFELSE",
        &[
            "AC_LANG_PROGRAM([[]], [[volatile _Float128 x = 0x1.fp+16383f128; return x == 0;]])",
            "AC_MSG_RESULT(yes)\n AC_DEFINE([MPFR_WANT_FLOAT128],1,[Build float128 functions])",
            &format!(
                "AC_MSG_RESULT(no)\n AC_LINK_IFELSE([{gnu_program}],\n [AC_MSG_RESULT(yes)\n {gnu_yes}],\n \
                 [AC_MSG_RESULT(no)\n {gnu_no}])"
            ),
        ],
        &inner.join("\n"),
    ));
    let tree = parse(&lines);
    let decisions = Decisions::default();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(project_state()),
        Some(decisions),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    assert_eq!(
        fn_names(&calls),
        [
            "checks.AC_TRY_LINK",
            "checks.AC_TRY_LINK",
            "checks.AC_DEFINE",
            "checks.AC_DEFINE",
        ],
        "{:?} {:?}",
        calls,
        translator.report.notes
    );
    let [std, gnu, fallback_type, want] = calls.as_slice() else {
        panic!("four calls");
    };
    let (std_name, gnu_name) = (as_str(&std.kwargs["name"]), as_str(&gnu.kwargs["name"]));
    assert_ne!(std_name, gnu_name);
    assert!(!std.kwargs.contains_key("define") && !gnu.kwargs.contains_key("define"));
    assert_eq!(gnu.kwargs["requires"], av_list(&[&format!("!{std_name}")]));
    assert_eq!(fallback_type.args, vec![AttrValue::from("mpfr_float128")]);
    assert_eq!(
        fallback_type.kwargs,
        kwargs(&[
            ("value", AttrValue::from("__float128")),
            ("requires", av_list(&[gnu_name]))
        ])
    );
    assert_eq!(want.args, vec![AttrValue::from("MPFR_WANT_FLOAT128")]);
    assert_eq!(
        want.kwargs,
        kwargs(&[
            ("condition", AttrValue::from(std_name)),
            ("if_true", AttrValue::from(1)),
            ("if_false", AttrValue::from(2)),
            ("requires", av_list(&[&format!("{std_name} || {gnu_name}")])),
        ])
    );
    assert!(translator.decisions.pending.is_empty());
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|note| note.contains("only aborts configure")),
        "{:?}",
        translator.report.notes
    );
}

/// mpfr: `AC_LINK_IFELSE([gmp program], [AC_MSG_RESULT(yes)], [AC_MSG_RESULT(no) AC_MSG_ERROR(...)])`
/// records nothing, it stops configure; no check, no decision.
#[test]
fn test_sanity_probe_left_out() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call_body(
        2,
        "AC_LINK_IFELSE",
        &[
            "AC_LANG_PROGRAM([[#include <gmp.h>]], [[mpz_t x; mpz_init (x);]])",
            "AC_MSG_RESULT(yes)",
            "AC_MSG_RESULT(no)\n AC_MSG_ERROR([libgmp not found or uses a different ABI.])",
        ],
        &call(3, "AC_MSG_ERROR", &["libgmp not found or uses a different ABI."]).join("\n"),
    ));
    let tree = parse(&lines);
    let decisions = Decisions::default();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(project_state()),
        Some(decisions),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(as_calls(&target.checks), Vec::<Call>::new());
    assert!(translator.decisions.pending.is_empty());
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|note| note.contains("a sanity check")),
        "{:?}",
        translator.report.notes
    );
}

/// flex: AC_PATH_PROGS_FEATURE_CHECK inside AC_CACHE_CHECK, then AC_SUBST([M4], [$ac_cv_path_M4])
/// and AC_DEFINE_UNQUOTED([M4], ["$M4"]): the plain program name stands in.
#[test]
fn test_program_lookup_seeds_the_shell() {
    let inner = call(
        3,
        "AC_PATH_PROGS_FEATURE_CHECK",
        &["M4", "gm4 gnum4 m4", "test x = x", "false"],
    )
    .join("\n");
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call_body(
        2,
        "AC_CACHE_CHECK",
        &["for m4", "ac_cv_path_M4", &inner],
        &inner,
    ));
    lines.extend(call_body(4, "AC_SUBST", &["M4", "$ac_cv_path_M4"], "M4=$ac_cv_path_M4"));
    lines.extend(call(
        5,
        "AC_DEFINE_UNQUOTED",
        &["M4", "\"$M4\"", "Define to the m4 executable name."],
    ));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls: Vec<(String, Vec<AttrValue>)> = calls_of(&main).into_iter().map(|c| (c.fn_name, c.args)).collect();
    assert!(
        calls.contains(&(s("checks.AC_SUBST"), vec![AttrValue::from("M4"), AttrValue::from("m4")])),
        "{:?} {:?}",
        calls,
        translator.report.notes
    );
    assert!(
        calls.contains(&(
            s("checks.AC_DEFINE"),
            vec![AttrValue::from("M4"), AttrValue::from("\"m4\"")]
        )),
        "{:?} {:?}",
        calls,
        translator.report.notes
    );
}

/// AC_CONFIG_SUBDIRS: literal directories are recorded, computed ones reported.
#[test]
fn test_config_subdirs() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(2, "AC_CONFIG_SUBDIRS", &["libs utils $extra"]));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(translator.state_ref().config_subdirs, strs(&["libs", "utils"]));
    assert!(translator.report.notes.iter().any(|n| n.contains("$extra")));
}

/// A library's hdrs are the headers automake installs; a dependency only the sources
/// use is an implementation dep, one a public header includes stays a dep.
#[test]
fn test_public_headers_and_implementation_deps() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = include lib\n").unwrap();
    std::fs::create_dir(root.join("include")).unwrap();
    std::fs::write(root.join("include/Makefile.am"), "include_HEADERS = bar_api.h\n").unwrap();
    std::fs::write(root.join("include/bar_api.h"), "#include <stddef.h>\n").unwrap();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::write(
        root.join("lib/Makefile.am"),
        "lib_LIBRARIES = libbar.a\nlibbar_a_SOURCES = a.c\ninclude_HEADERS = bar.h\nnoinst_HEADERS = priv.h\n",
    )
    .unwrap();
    std::fs::write(root.join("lib/a.c"), "").unwrap();
    std::fs::write(root.join("lib/priv.h"), "").unwrap();
    for includes in ["#include \"priv.h\"\n", "#include \"config.h\"\n#include \"priv.h\"\n"] {
        std::fs::write(root.join("lib/bar.h"), includes).unwrap();
        let mut package = Package::new("", "");
        let mut state = project_state();
        state.config_targets = strs(&["config"]);
        state.config_headers = strs(&["config.h"]);
        state.header_libraries = strs(&[":config_headers"]);
        programs_tree(
            &mut package,
            root,
            &mut Decisions::default(),
            &mut state,
            &mut Vec::new(),
        );
        let rules = rules_by_name(&package);
        let bar = &rules["lib/bar"];
        // The tree's one installed library also carries include/'s headers.
        assert_eq!(bar.attrs["hdrs"], av_list(&["include/bar_api.h", "lib/bar.h"]));
        assert_eq!(bar.attrs["includes"], av_list(&["include", "lib"]));
        // The non-installed headers: a private headers library (lib/bar.h excluded from its glob).
        let private = &rules["lib/bar_private_headers"];
        assert!(as_raw(&private.attrs["hdrs"]).text.contains("\"lib/bar.h\""));
        assert_eq!(private.attrs["visibility"], av_list(&["//:__subpackages__"]));
        // bar.h includes priv.h, so consumers need the private headers: a public dep.
        if includes.contains("config.h") {
            assert_eq!(
                bar.attrs["deps"],
                av_list(&[":config_headers", ":lib/bar_private_headers"])
            );
            assert!(!bar.attrs.contains_key("implementation_deps"));
        } else {
            assert_eq!(bar.attrs["deps"], av_list(&[":lib/bar_private_headers"]));
            assert_eq!(bar.attrs["implementation_deps"], av_list(&[":config_headers"]));
        }
    }
}

/// AX_CXX_COMPILE_STDCXX / AC_PROG_CC_C99 / CFLAGS=-std=: the mode configure switches the compiler
/// into is pinned on the package and recorded by a check that does not stop the build (autoconf's
/// macros do not stop either).  A macro's pin is the first one's; the script's CFLAGS come later
/// on the compile line and override it.
#[test]
fn test_language_standards() {
    // The configure.ac top level (project mode): no DEFUN markers around the calls.
    let mut lines = strs(&["#! /bin/sh", "CFLAGS=\"$CFLAGS -std=gnu11\""]);
    lines.extend(call(2, "AX_CXX_COMPILE_STDCXX", &["17", "noext", "mandatory"]));
    lines.extend(call(3, "AC_PROG_CC_C99", &[]));
    let tree = parse(&lines);
    let state = project_state();
    let mut translator = new_translator(
        tree,
        Some(index()),
        &["configure.ac"],
        &[],
        Some(state),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let mut main = translator.translate_root("autoconf", "configure.ac").unwrap();
    let mut state = translator.project.take().unwrap();
    assert_eq!(state.c_standard.as_deref(), Some("gnu11"));
    assert_eq!(state.cxx_standard, None);
    assert_eq!(
        calls_of(&main)
            .into_iter()
            .map(|c| (c.fn_name, c.args, c.kwargs))
            .collect::<Vec<_>>(),
        vec![
            (
                s("checks.AX_CXX_COMPILE_STDCXX"),
                vec![AttrValue::from("17"), AttrValue::from("noext")],
                IndexMap::new()
            ),
            (
                s("checks.AC_LANG_STANDARD"),
                vec![AttrValue::from("c99")],
                IndexMap::new()
            ),
        ]
    );
    assert_eq!(state.required_standards, set(&["c++17", "c99"]));
    assert_eq!(
        state.pinned_standards,
        IndexMap::from([(s("C"), s("gnu99")), (s("CXX"), s("c++17"))])
    );
    let mut notes: Vec<String> = Vec::new();
    require_standards(&mut main, &mut state, &mut notes);
    assert_eq!(
        state.pinned_standards,
        IndexMap::from([(s("C"), s("gnu11")), (s("CXX"), s("c++17"))])
    );
    assert_eq!(state.standard_origins["C"], "CFLAGS: -std=gnu11");
    assert_eq!(
        calls_of(&main)
            .iter()
            .filter(|c| c.fn_name == "checks.AC_LANG_STANDARD")
            .map(|c| c.args.clone())
            .collect::<Vec<_>>(),
        vec![vec![AttrValue::from("c99")], vec![AttrValue::from("gnu11")]]
    );
}

/// `AC_PROG_CC_C99` then `if test "$ac_cv_prog_cc_c99" = no; then AC_MSG_ERROR(...)`: the macro's
/// cache variable is the standard check's result, and the script's own abort, which the
/// expansion spells as `as_fn_error` in the shell, is the one fatal part, carried as the check's
/// `error` message; nothing is asked.
#[test]
fn test_standard_macro_error_is_the_scripts_own() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_PROG_CC_C99", &[]));
    lines.extend(strs(&[
        "if test \"$ac_cv_prog_cc_c99\" = \"no\"; then",
        "  as_fn_error $? \"a C99 compiler is required\" \"$LINENO\" 5",
        "fi",
    ]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[],
        Some(project_state()),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        as_calls(&main.checks)
            .into_iter()
            .map(|c| (c.fn_name, c.args, c.kwargs))
            .collect::<Vec<_>>(),
        vec![(
            s("checks.AC_LANG_STANDARD"),
            vec![AttrValue::from("c99")],
            kwargs(&[("error", AttrValue::from("a C99 compiler is required"))])
        )]
    );
    assert!(translator.decisions.pending.is_empty());
}

/// BIND's `AC_TRY_COMPILE(..., [X="#define X 1"], [X="#undef X"])` then `AC_SUBST(X)`: the
/// probe is its success and the substitution follows it; a decision for the probe is still
/// taken where the file has one.
#[test]
fn test_anonymous_probe_assigning_literals_is_seen_through() {
    let program = "AC_LANG_PROGRAM([[#include <sys/socket.h>]], [[struct sockaddr sa; sa.sa_len = 0;]])";
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_COMPILE_IFELSE",
        &[
            program,
            "AC_MSG_RESULT(yes)\nHAVESALEN=\"#define HAVESALEN 1\"",
            "AC_MSG_RESULT(no)\nHAVESALEN=\"#undef HAVESALEN\"",
        ],
    ));
    lines.extend(call(2, "AC_SUBST", &["HAVESALEN"]));
    let translate = |decisions: Decisions| {
        let mut translator = new_translator(
            parse(&lines),
            Some(index()),
            &["configure.ac"],
            &[("configure.ac", "AC_TRY_COMPILE([\n#include <sys/socket.h>],\n")],
            Some(project_state()),
            Some(decisions),
        );
        translator.translate().unwrap();
        let main = translator.translate_root("autoconf", "configure.ac").unwrap();
        let pending: Vec<String> = translator.decisions.pending.keys().cloned().collect();
        (as_calls(&main.checks), pending)
    };
    let (calls, pending) = translate(Decisions::default());
    assert_eq!(pending, Vec::<String>::new());
    assert_eq!(
        calls.iter().map(|c| c.fn_name.clone()).collect::<Vec<_>>(),
        vec![s("checks.AC_TRY_COMPILE"), s("checks.AC_SUBST")]
    );
    assert_eq!(
        calls[0].kw("name"),
        Some(&AttrValue::from("autoconf_probe_configure_1"))
    );
    assert_eq!(calls[1].args, vec![AttrValue::from("HAVESALEN")]);
    assert_eq!(
        calls[1].kwargs,
        kwargs(&[
            ("condition", AttrValue::from("autoconf_probe_configure_1")),
            ("if_false", AttrValue::from("#undef HAVESALEN")),
            ("if_true", AttrValue::from("#define HAVESALEN 1")),
        ])
    );
}

/// An AC_EGREP_CPP whose token stands under one `#ifdef`: the grep is a compile probe of the
/// macro, and its literal assignments follow the probe like any other's.
#[test]
fn test_egrep_under_ifdef_is_a_compile_probe() {
    let program = "\n#include <netinet/tcp.h>\n#ifdef TCP_FASTOPEN\nint has_tfo() { return (0); }\n#endif\n";
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_EGREP_CPP",
        &[
            "has_tfo",
            program,
            "AC_MSG_RESULT(yes)\nHAVETFO=\"#define HAVETFO 1\"",
            "AC_MSG_RESULT(no)\nHAVETFO=\"#undef HAVETFO\"",
        ],
    ));
    lines.extend(call(2, "AC_SUBST", &["HAVETFO"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_EGREP_CPP(has_tfo, [\n")],
        Some(project_state()),
        None,
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    let pending: Vec<String> = translator.decisions.pending.keys().cloned().collect();
    assert_eq!(pending, Vec::<String>::new());
    let calls = as_calls(&main.checks);
    assert_eq!(
        calls.iter().map(|c| c.fn_name.clone()).collect::<Vec<_>>(),
        vec![s("checks.AC_TRY_COMPILE"), s("checks.AC_SUBST")]
    );
    let name = must(calls[0].kw("name")).clone();
    assert_eq!(
        calls[1].kwargs,
        kwargs(&[
            ("condition", name),
            ("if_true", AttrValue::from("#define HAVETFO 1")),
            ("if_false", AttrValue::from("#undef HAVETFO")),
        ])
    );
    let AttrValue::Call(code) = must(calls[0].kw("code")) else {
        panic!("the probe's code is an AC_LANG_PROGRAM");
    };
    assert_eq!(
        code.args[0],
        AttrValue::strings([
            "#include <netinet/tcp.h>",
            "#ifndef TCP_FASTOPEN",
            "#error \"TCP_FASTOPEN is not defined\"",
            "#endif",
        ])
    );
}

/// A plural check over several headers whose actions assign literals: configure loops over the
/// headers, so the last one's result decides the variable, and no `actions:` decision is asked.
#[test]
fn test_plural_check_assigning_literals_is_seen_through() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_CHECK_HEADERS",
        &[
            "sys/devpoll.h devpoll.h",
            "HAVEDEVPOLL=\"#define HAVEDEVPOLL 1\"",
            "HAVEDEVPOLL=\"#undef HAVEDEVPOLL\"",
        ],
    ));
    lines.extend(call(2, "AC_SUBST", &["HAVEDEVPOLL"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_CHECK_HEADERS(sys/devpoll.h devpoll.h,\n")],
        Some(project_state()),
        None,
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    let pending: Vec<String> = translator.decisions.pending.keys().cloned().collect();
    assert_eq!(pending, Vec::<String>::new());
    let calls = as_calls(&main.checks);
    let subst = must(calls.iter().find(|c| c.fn_name == "checks.AC_SUBST"));
    assert_eq!(subst.args, vec![AttrValue::from("HAVEDEVPOLL")]);
    assert_eq!(
        subst.kwargs,
        kwargs(&[
            ("condition", AttrValue::from("ac_cv_header_devpoll_h")),
            ("if_true", AttrValue::from("#define HAVEDEVPOLL 1")),
            ("if_false", AttrValue::from("#undef HAVEDEVPOLL")),
        ])
    );
}

/// A runtime probe without a cache variable whose actions assign literals: the decision that
/// answers it picks the action, so the substitution that follows has its value.
#[test]
fn test_decided_run_probe_takes_its_action() {
    let program = "AC_LANG_PROGRAM([[#include <sys/epoll.h>]], [[return epoll_create(1) < 0;]])";
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_RUN_IFELSE",
        &[
            program,
            "AC_MSG_RESULT(yes)\nHAVEEPOLL=\"#define HAVEEPOLL 1\"",
            "AC_MSG_RESULT(no)\nHAVEEPOLL=\"#undef HAVEEPOLL\"",
            "AC_MSG_RESULT(no)\nHAVEEPOLL=\"#undef HAVEEPOLL\"",
        ],
    ));
    lines.extend(call(2, "AC_SUBST", &["HAVEEPOLL"]));
    let translate = |answer: &str| {
        let mut translator = new_translator(
            parse(&lines),
            Some(index()),
            &["configure.ac"],
            &[("configure.ac", "AC_TRY_RUN([\n#include <sys/epoll.h>],\n")],
            Some(project_state()),
            Some(decisions_text(&format!(
                "DECISIONS = {{\"probe:autoconf:run_configure_1\": {answer}}}"
            ))),
        );
        translator.translate().unwrap();
        let main = translator.translate_root("autoconf", "configure.ac").unwrap();
        let pending: Vec<String> = translator.decisions.pending.keys().cloned().collect();
        assert_eq!(pending, Vec::<String>::new());
        let calls = as_calls(&main.checks);
        must(calls.iter().find(|c| c.fn_name == "checks.AC_SUBST")).args.clone()
    };
    assert_eq!(
        translate("\"yes\""),
        vec![AttrValue::from("HAVEEPOLL"), AttrValue::from("#define HAVEEPOLL 1")]
    );
    assert_eq!(
        translate("\"no\""),
        vec![AttrValue::from("HAVEEPOLL"), AttrValue::from("#undef HAVEEPOLL")]
    );
    assert_eq!(
        translate("decision.ACCEPT"),
        vec![AttrValue::from("HAVEEPOLL"), AttrValue::from("#undef HAVEEPOLL")]
    );
}

/// BIND's AES probe: the found action assigns a literal, the other runs a check of its own.  A
/// plain answer needs only the action it picks.
#[test]
fn test_decided_run_probe_with_one_assigning_action() {
    let program = "AC_LANG_PROGRAM([[#include <openssl/evp.h>]], [[return EVP_aes_128_ecb() == 0;]])";
    let mut lines = strs(&["#! /bin/sh", "have_aes=no"]);
    lines.extend(call(
        1,
        "AC_RUN_IFELSE",
        &[
            program,
            "AC_MSG_RESULT(yes)\nhave_aes=\"evp\"",
            "AC_CHECK_FUNC(AES_encrypt, [have_aes=\"yes\"], [AC_MSG_RESULT(no)])",
            "have_aes=\"evp\"",
        ],
    ));
    lines.push("HAVE_AES=$have_aes".to_string());
    lines.extend(call(2, "AC_SUBST", &["HAVE_AES"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_TRY_RUN([\n#include <openssl/evp.h>],\n")],
        Some(project_state()),
        Some(decisions_text(
            "DECISIONS = {\"probe:autoconf:run_configure_1\": \"yes\"}",
        )),
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    let calls = as_calls(&main.checks);
    assert_eq!(
        must(calls.iter().find(|c| c.fn_name == "checks.AC_SUBST")).args,
        vec![AttrValue::from("HAVE_AES"), AttrValue::from("evp")]
    );
}

/// `decision.attrs()` on a `variable:` decision: what is added produces the variable, so no
/// check is emitted and each value joins its attribute, a select as written.  A `deps` label of
/// the package that is not an `autoconf` rule of the hand-written BUILD file is an error; a
/// plain string stays the variable's value.
#[test]
fn test_variable_decision_adds_to_attributes() {
    let lines = {
        let mut lines = strs(&["#! /bin/sh", "USEASM=`./detect-asm.sh`"]);
        lines.extend(call(1, "AC_SUBST", &["USEASM"]));
        lines
    };
    let translate = |answer: &str| {
        let mut state = project_state();
        for name in ["asm", "noasm"] {
            state.hand_targets.insert(name.to_string(), "autoconf".to_string());
        }
        state.hand_targets.insert("other".to_string(), "cc_library".to_string());
        let mut translator = new_translator(
            parse(&lines),
            Some(index()),
            &["configure.ac"],
            &[("configure.ac", "USEASM=`./detect-asm.sh`\nAC_SUBST(USEASM)\n")],
            Some(state),
            Some(decisions_text(&format!(
                "DECISIONS = {{\"variable:USEASM\": {answer}}}"
            ))),
        );
        translator.translate().unwrap();
        translator
            .translate_root("autoconf", "configure.ac")
            .map_err(|error| error.to_string())
    };
    let labels = |main: &Target| main.deps.iter().map(|d| d.label.clone()).collect::<Vec<_>>();

    // One label is a list of it.
    for answer in ["decision.attrs(deps = \":asm\")", "decision.attrs(deps = [\":asm\"])"] {
        let main = translate(answer).unwrap();
        assert!(main.checks.is_empty());
        assert!(labels(&main).contains(&s(":asm")));
        assert_eq!(main.deps_suffix, Vec::<String>::new());
    }

    let main = translate(
        "decision.attrs(deps = select({\":threads_enabled\": [\":asm\"], \"//conditions:default\": \":noasm\"}))",
    )
    .unwrap();
    assert!(main.checks.is_empty());
    assert!(!labels(&main).contains(&s(":asm")));
    assert_eq!(
        main.deps_suffix,
        vec![s(
            "select({\":threads_enabled\": [\":asm\"], \"//conditions:default\": [\":noasm\"]})"
        )]
    );

    // Several attributes at once; a dict attribute takes a dict, and renders as a union.
    let main = translate(
        "decision.attrs(deps = [\"//platform:asm\"], build_settings = {\":asm_flag\": \"USEASM\"}, copts = [\"-O\"])",
    )
    .unwrap();
    assert!(main.checks.is_empty());
    assert!(labels(&main).contains(&s("//platform:asm")));
    assert_eq!(
        main.appended,
        IndexMap::from([
            (s("build_settings"), (true, vec![s("{\":asm_flag\": \"USEASM\"}")])),
            (s("copts"), (false, vec![s("[\"-O\"]")])),
        ])
    );
    let mut with_setting = main.clone();
    with_setting.attrs.insert(
        s("build_settings"),
        AttrValue::Dict(IndexMap::from([(s(":other_flag"), AttrValue::from("OTHER"))])),
    );
    let rendered = crate::emit::render_target(&with_setting);
    assert!(rendered.contains("} | {\":asm_flag\": \"USEASM\"},"), "{rendered}");
    assert!(rendered.contains("copts = [\"-O\"],"), "{rendered}");

    // A plain string is the variable's value, whatever it looks like.
    let main = translate("\":asm\"").unwrap();
    assert_eq!(main.checks.len(), 1);
    assert!(!labels(&main).contains(&s(":asm")));

    assert!(
        translate("decision.attrs(deps = [\":other\"])")
            .unwrap_err()
            .contains("adds :other to deps, which is a cc_library rule")
    );
    assert!(
        translate("decision.attrs(deps = [\":missing\"])")
            .unwrap_err()
            .contains("adds :missing to deps, which the hand-written BUILD file does not define")
    );
}

/// `flag:<option>: NEVER` is the option the build does not offer: the script reads as run with
/// `--without-x`, the checks under the option's other values are gone, and no flag is declared.
#[test]
fn test_flag_never_reads_as_the_option_given_no() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_ARG_WITH",
        &[
            "gss",
            "AS_HELP_STRING([--with-gss], [gss])",
            "use_gss=$withval",
            "use_gss=auto",
        ],
    ));
    lines.push(s("if test \"$use_gss\" != no; then"));
    lines.extend(call(2, "AC_DEFINE", &["HAVE_GSS", "1", "gss"]));
    lines.push(s("fi"));
    lines.push(s("if test \"$use_gss\" = no; then"));
    lines.extend(call(3, "AC_DEFINE", &["NO_GSS", "1", "no gss"]));
    lines.push(s("fi"));
    let translate = |decisions: Decisions| {
        let mut translator = new_translator(
            parse(&lines),
            Some(index()),
            &["configure.ac"],
            &[("configure.ac", "AC_ARG_WITH(gss)\n")],
            Some(project_state()),
            Some(decisions),
        );
        translator.translate().unwrap();
        let main = translator.translate_root("autoconf", "configure.ac").unwrap();
        let flags: Vec<String> = must(translator.project.as_ref()).flags.keys().cloned().collect();
        (main, flags)
    };
    let (main, flags) = translate(Decisions::default());
    assert_eq!(flags, vec![s("gss")]);
    assert!(main.checks.is_empty());
    assert!(!main.selects.is_empty());

    let (main, flags) = translate(decisions_text("DECISIONS = {\"flag:gss\": decision.NEVER}"));
    assert_eq!(flags, Vec::<String>::new());
    assert!(main.selects.is_empty());
    let calls = as_calls(&main.checks);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].args[0], AttrValue::from("NO_GSS"));
}

/// What only an option the build does not offer reaches is not there: a check under it asks no
/// `actions:` decision, and a substituted variable assigned only under it takes the value a
/// `variable:` decision in the file gives it (none is asked for).
#[test]
fn test_never_option_leaves_its_block_out() {
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(
        1,
        "AC_ARG_WITH",
        &[
            "gss",
            "AS_HELP_STRING([--with-gss], [gss])",
            "use_gss=$withval",
            "use_gss=auto",
        ],
    ));
    lines.push(s("if test \"$use_gss\" != no; then"));
    lines.extend(call(
        2,
        "AC_CHECK_HEADERS",
        &[
            "gssapi.h gssapi/gssapi.h",
            "GSSHEADER=\"#define GSSHEADER <$ac_header>\"",
        ],
    ));
    lines.push(s("GSSINC=\"-I/usr/include/gssapi\""));
    lines.push(s("fi"));
    lines.extend(call(3, "AC_SUBST", &["GSSINC"]));
    let translate = |decisions: &str| {
        let mut translator = new_translator(
            parse(&lines),
            Some(index()),
            &["configure.ac"],
            &[("configure.ac", "AC_ARG_WITH(gss)\n")],
            Some(project_state()),
            Some(decisions_text(decisions)),
        );
        translator.translate().unwrap();
        let main = translator.translate_root("autoconf", "configure.ac").unwrap();
        let pending: Vec<String> = translator.decisions.pending.keys().cloned().collect();
        assert_eq!(pending, Vec::<String>::new());
        assert!(main.selects.is_empty());
        as_calls(&main.checks)
    };
    assert!(translate("DECISIONS = {\"flag:gss\": decision.NEVER}").is_empty());
    let calls = translate("DECISIONS = {\"flag:gss\": decision.NEVER, \"variable:GSSINC\": \"\"}");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].fn_name, "checks.AC_SUBST");
    assert_eq!(calls[0].args, vec![AttrValue::from("GSSINC"), AttrValue::from("")]);
}

/// A check under hosts of two dimensions where no Bazel platform is one of them (BIND's
/// `mips-sgi-irix*` beside `*-linux*`): what is left is one dimension, and nothing is asked.
#[test]
fn test_guard_over_hosts_without_a_constraint_is_one_dimension() {
    let mut lines = strs(&[
        "#! /bin/sh",
        "case \"$host\" in",
        "mips-sgi-irix*) ;;",
        "*-linux*) ;;",
        "*)",
    ]);
    lines.extend(call(1, "AC_DEFINE", &["NEED_SOCKET_LIB", "1"]));
    lines.extend(strs(&[";;", "esac"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_DEFINE(NEED_SOCKET_LIB, 1)\n")],
        Some(project_state()),
        None,
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    let shape: Vec<(&String, Vec<(&String, usize)>)> = main
        .selects
        .iter()
        .map(|(family, arms)| {
            (
                family,
                arms.iter()
                    .map(|(label, checks)| (label, as_calls(checks).len()))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        format!("{shape:?}"),
        r#"[("@platforms//os:", [("@platforms//os:linux", 0), ("//conditions:default", 1)])]"#
    );
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|note| note.contains("names hosts no Bazel platform matches")),
        "{:?}",
        translator.report.notes
    );
}

/// A host pattern no Bazel constraint matches holds on no platform of the build: an assignment
/// under it is not made, so a variable set there and to something else everywhere else has one
/// value.
#[test]
fn test_hosts_without_a_constraint_are_never() {
    use crate::lower::on_known_hosts;
    let osf = df::Cond::host_os(&["osf*"]);
    assert_eq!(on_known_hosts(&osf), df::Cond::FALSE);
    assert_eq!(on_known_hosts(&df::neg(osf)), df::Cond::TRUE);
    assert_eq!(
        on_known_hosts(&df::Cond::host_os(&["osf*", "linux*"])),
        df::Cond::host_os(&["linux*"])
    );

    let lines = strs(&[
        "#! /bin/sh",
        "case \"$host_os\" in",
        "  cygwin*|msys*) TILDE_LIB= ;;",
        "  *) TILDE_LIB=-ltilde ;;",
        "esac",
    ]);
    let mut lines = lines;
    lines.extend(call(1, "AC_SUBST", &["TILDE_LIB"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_SUBST(TILDE_LIB)\n")],
        Some(project_state()),
        None,
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert!(main.selects.is_empty());
    let calls = as_calls(&main.checks);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].args,
        vec![AttrValue::from("TILDE_LIB"), AttrValue::from("-ltilde")]
    );

    // tcpdump: appended to on `darwin9.*` and `darwin10.*` only, unless an option says no.  No
    // platform of the build is either, so the option decides nothing and nothing is asked.
    let mut lines = strs(&[
        "#! /bin/sh",
        "case \"$host_os\" in",
        "darwin*)",
        "  if __RCCAC_FLAG_universal__; then",
        "    enable_universal=$__rccac_optval_universal",
        "  else",
        "    enable_universal=",
        "  fi",
        "  if test \"$enable_universal\" != \"no\"; then",
        "    case \"$host_os\" in",
        "    darwin9.*) V_CCOPT=\"$V_CCOPT -arch i386 -arch ppc\" ;;",
        "    darwin10.*) V_CCOPT=\"$V_CCOPT -arch x86_64 -arch i386\" ;;",
        "    esac",
        "  fi",
        "  ;;",
        "esac",
    ]);
    lines.extend(call(1, "AC_SUBST", &["V_CCOPT"]));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AC_SUBST(V_CCOPT)\n")],
        Some(project_state()),
        None,
    );
    translator.translate().unwrap();
    translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|note| note.starts_with("V_CCOPT: assigned only on hosts no Bazel platform matches")),
        "{:?}",
        translator.report.notes
    );
}

/// BIND's getnameinfo prototypes: the not-found action is an obsolete `AC_TRY_COMPILE`, which is
/// recorded as the `AC_COMPILE_IFELSE` it expands to, and it defines the names on both of its
/// outcomes.  Three outcomes with two values are one conditional define.
#[test]
fn test_fallback_chain_defines_every_outcome() {
    let inner = call_body(
        3,
        "AC_COMPILE_IFELSE",
        &[
            "AC_LANG_PROGRAM([[#include <netdb.h>]], [[return second();]])",
            "AC_DEFINE(LEN_T, size_t)\n AC_DEFINE(FLAGS_T, int)",
            "AC_DEFINE(LEN_T, socklen_t)\n AC_DEFINE(FLAGS_T, unsigned int)",
        ],
        "",
    );
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call_body(
        2,
        "AC_COMPILE_IFELSE",
        &[
            "AC_LANG_PROGRAM([[#include <netdb.h>]], [[return first();]])",
            "AC_MSG_RESULT(first)\n AC_DEFINE(LEN_T, socklen_t, [the length type])\n AC_DEFINE(FLAGS_T, int, [the \
             flags type])",
            "AC_TRY_COMPILE([#include <netdb.h>], [return second();],\n [AC_MSG_RESULT(second)\n AC_DEFINE(LEN_T, \
             size_t)\n AC_DEFINE(FLAGS_T, int)],\n [AC_MSG_RESULT(neither)\n AC_DEFINE(LEN_T, socklen_t)\n \
             AC_DEFINE(FLAGS_T, unsigned int)])",
        ],
        &inner.join("\n"),
    ));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[],
        Some(project_state()),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    assert_eq!(
        fn_names(&calls),
        [
            "checks.AC_TRY_COMPILE",
            "checks.AC_TRY_COMPILE",
            "checks.AC_DEFINE",
            "checks.AC_DEFINE",
        ],
        "{:?} {:?}",
        calls,
        translator.report.notes
    );
    let [first, second, len, flags] = calls.as_slice() else {
        panic!("four calls");
    };
    let (first_name, second_name) = (as_str(&first.kwargs["name"]), as_str(&second.kwargs["name"]));
    assert_eq!(second.kwargs["requires"], av_list(&[&format!("!{first_name}")]));
    assert_eq!(len.args, vec![AttrValue::from("LEN_T")]);
    assert_eq!(
        len.kwargs,
        kwargs(&[
            ("condition", AttrValue::from(second_name)),
            ("if_true", AttrValue::from("size_t")),
            ("if_false", AttrValue::from("socklen_t")),
        ])
    );
    assert_eq!(flags.args, vec![AttrValue::from("FLAGS_T")]);
    assert_eq!(
        flags.kwargs,
        kwargs(&[
            (
                "condition",
                AttrValue::from(format!("{first_name} || {second_name}").as_str())
            ),
            ("if_true", AttrValue::from("int")),
            ("if_false", AttrValue::from("unsigned int")),
        ])
    );
    assert!(translator.decisions.pending.is_empty());
}

/// BIND's `CPPFLAGS="$CPPFLAGS -D_GNU_SOURCE"` under `case "$host" in *-linux*)`: the checks
/// compile with the define on Linux, as configure's later probes do; one appended on a host no
/// constraint names is dropped, and one under an option is reported.
#[test]
fn test_cppflags_defines_reach_the_checks() {
    let mut package = Package::new("", "");
    package.targets.push(Target::new("autoconf"));
    let mut state = project_state();
    state.probe_defines.insert(s("-DALWAYS"), vec![Cond::TRUE]);
    state
        .probe_defines
        .insert(s("-D_GNU_SOURCE"), vec![Cond::host_os(&["linux*"])]);
    state
        .probe_defines
        .insert(s("-D_XPG4_2"), vec![Cond::host_os(&["hpux*"])]);
    state.probe_defines.insert(s("-DOPTION"), vec![Cond::truthy("with_x")]);
    let notes = probe_defines(&mut package, &state);
    assert_eq!(
        notes,
        strs(&[
            "CPPFLAGS: -DOPTION is appended under a condition that is not the host OS; the checks compile without it",
            "CPPFLAGS: every check compiles with -DALWAYS (appended by configure)",
            "CPPFLAGS: every check compiles with -D_GNU_SOURCE on @platforms//os:linux (appended by configure)",
        ])
    );
    let (is_dict, appended) = &package.targets[0].appended["copts"];
    assert!(!is_dict);
    assert_eq!(
        appended,
        &strs(&[
            "[\"-DALWAYS\"]",
            "select({\n        \"@platforms//os:linux\": [\"-D_GNU_SOURCE\"],\n        \
             \"//conditions:default\": [],\n    })",
        ])
    );
}

/// A decision's `select()` is read as Bazel reads it: an arm it does not name, opened by another
/// condition of the same family, takes the decision's default.
#[test]
fn test_decided_select_fills_the_arms_it_does_not_name() {
    let subst = |value: &str| {
        CheckItem::Call(Call {
            fn_name: s("checks.AC_SUBST"),
            args: vec![AttrValue::from("CRYPTO"), AttrValue::from(value)],
            ..Default::default()
        })
    };
    let mut target = Target::new("autoconf");
    target.arm(":openssl_enabled", Some("openssl")).push(subst("-DOPENSSL"));
    target.arm(crate::ir::DEFAULT_ARM, Some("openssl")).push(subst(""));
    target.arm(":openssl_auto", Some("openssl"));
    target.decided.push((
        s("openssl"),
        vec![s(":openssl_enabled"), s(crate::ir::DEFAULT_ARM)],
        vec![subst("")],
    ));
    target.settle_decided();
    let arms = &target.selects["openssl"];
    assert_eq!(arms[":openssl_auto"], vec![subst("")]);
    assert_eq!(arms[":openssl_enabled"], vec![subst("-DOPENSSL")]);
    assert_eq!(arms[crate::ir::DEFAULT_ARM], vec![subst("")]);

    // A word under two arms of one select is one condition, `L1,L2`.
    let arms = crate::sources::arm_dict(":a,:b", &[s("x.c")]);
    assert_eq!(
        arms,
        IndexMap::from([
            (s(":a"), vec![s("x.c")]),
            (s(":b"), vec![s("x.c")]),
            (s(crate::ir::DEFAULT_ARM), Vec::new()),
        ])
    );
}

/// An option a macro declares is the script's own where the script reads its variable: ppp's
/// `test "x${with_openssl}" != "xno"` after AX_CHECK_OPENSSL keys on the option, with no
/// `guard:` decision for a variable "no check produces".
#[test]
fn test_option_declared_in_a_macro_is_read_by_the_caller() {
    let mut lines = strs(&["#! /bin/sh"]);
    let option = call(
        2,
        "AC_ARG_WITH",
        &["ssl", "AS_HELP_STRING([--without-ssl], [no ssl])", "", "with_ssl=yes"],
    )
    .join("\n");
    lines.push(marker("BEGIN", &["id=1", "name=AX_CHECK_SSL"]));
    lines.push(option);
    lines.push(marker("END", &["id=1", "name=AX_CHECK_SSL"]));
    lines.push(s("if test \"x${with_ssl}\" != \"xno\"; then"));
    lines.extend(call(3, "AC_DEFINE", &["WITH_SSL", "1", "ssl"]));
    lines.push(s("fi"));
    let mut translator = new_translator(
        parse(&lines),
        Some(index()),
        &["configure.ac"],
        &[("configure.ac", "AX_CHECK_SSL\n")],
        Some(project_state()),
        Some(Decisions::default()),
    );
    translator.translate().unwrap();
    let main = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        translator.decisions.pending.keys().cloned().collect::<Vec<_>>(),
        Vec::<String>::new()
    );
    assert!(main.checks.is_empty());
    // On unless `--without-ssl`: the flag's off state.
    let arms = &main.selects[":ssl"];
    assert_eq!(as_calls(&arms[":ssl_enabled"])[0].args[0], AttrValue::from("WITH_SSL"));
    assert!(arms["//conditions:default"].is_empty());
}

/// The `license` and `package_metadata` targets are public whatever the confinement pass
/// would give them: a consumer or an SBOM rule names them from outside the module, as the
/// registry's hand-written entries allow.
#[test]
fn test_license_metadata_targets_are_public() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("COPYING"), "custom notice\n").unwrap();
    let mut package = Package::new("", "");
    let mut notes: Vec<String> = Vec::new();
    let mut decisions = decisions_of(&[("license:COPYING", DecisionValue::Str(s("GPL-3.0-or-later")))]);
    assert_eq!(
        license_rules(&mut package, tmp.path(), &mut decisions, "", &mut notes, false),
        set(&["package_metadata"])
    );
    let rules: IndexMap<String, Rule> = package
        .before
        .iter()
        .filter_map(|st| match st {
            Statement::Rule(rule) => Some((rule.name.clone(), rule.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        rules["license_COPYING"].attrs["visibility"],
        av_list(&["//visibility:public"])
    );
    assert_eq!(
        rules["package_metadata"].attrs["visibility"],
        av_list(&["//visibility:public"])
    );
}

/// REPO.bazel: the license metadata as every package's default, and the pinned standard as the
/// toolchain feature it will be, commented out with the rules_cc change it waits for; nothing
/// when there is neither.
#[test]
fn test_repo_bazel_carries_the_module_defaults() {
    let mut state = project_state();
    assert_eq!(repo_bazel(&state, false), None);
    state.pinned_standards = IndexMap::from([(s("C"), s("gnu99")), (s("CXX"), s("gnu++17"))]);
    state.standard_origins = IndexMap::from([(s("C"), s("AC_PROG_CC_C99")), (s("CXX"), s("AX_CXX_COMPILE_STDCXX"))]);
    let text = must(repo_bazel(&state, true));
    assert!(text.starts_with(&format!("# @gener{}", "ated")));
    assert!(text.contains("default_package_metadata = [\"//:package_metadata\"],"));
    assert!(text.contains("# features = [\"gnu99\", \"gnu++17\"],"));
    assert!(text.contains("TODO(bazelbuild/rules_cc#936)"));
    assert!(!text.replace("# features", "").contains("features = "));
}

/// The pinned standard is one `C_STD_OPTS` select per package, appended to the `conlyopts` of
/// every cc target and autoconf target (`/std:c11` on MSVC and clang-cl, `-std=gnu99` elsewhere),
/// with the toolchain-feature follow-up noted.
#[test]
fn test_standard_flags_pin_every_target() {
    let mut package = Package::new("", "");
    package.before.push(Statement::Assign(no_warnings_statement()));
    let mut x = Rule::new("cc_library", "src/x");
    x.attrs.insert(s("copts"), AttrValue::Raw(Raw::new(NO_WARNINGS)));
    package.after.push(Statement::Rule(x));
    let mut tool = Rule::new("cc_binary", "tool");
    tool.attrs.insert(s("conlyopts"), av_list(&["-fno-builtin"]));
    package.after.push(Statement::Rule(tool));
    package.targets.push(Target::new("autoconf"));
    let mut state = project_state();
    state.pinned_standards = IndexMap::from([(s("C"), s("gnu99"))]);
    state.standard_origins = IndexMap::from([(s("C"), s("AC_PROG_CC_C99"))]);
    standard_flags(&mut package, &state);
    assert_eq!(
        package
            .before
            .iter()
            .filter_map(|st| match st {
                Statement::Assign(a) => Some(a.name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [NO_WARNINGS, "C_STD_OPTS"]
    );
    let rules = rules_by_name(&package);
    assert_eq!(as_raw(&rules["src/x"].attrs["conlyopts"]).text, "C_STD_OPTS");
    assert_eq!(
        as_raw(&rules["tool"].attrs["conlyopts"]).text,
        "[\"-fno-builtin\"] + C_STD_OPTS"
    );
    assert_eq!(as_raw(&package.targets[0].attrs["conlyopts"]).text, "C_STD_OPTS");
    let text = render_statement(&package.before[1]);
    assert!(
        text.contains("\"-std=gnu99\"")
            && text.contains("\"/std:c11\"")
            && text.contains("TODO(bazelbuild/rules_cc#936)")
    );
}

/// `subst:X: IGNORE` leaves out a substitution a dependency already provides.
#[test]
fn test_subst_decision_drops_local_copy() {
    let mut lines = vec![
        s("#! /bin/sh"),
        marker("BEGIN", &["id=1", "name=gl_W", "loc=m4/w.m4:1"]),
        s("GNULIBHEADERS_OVERRIDE_WINT_T=0\nOTHER=1"),
    ];
    lines.extend(call(2, "AC_SUBST", &["GNULIBHEADERS_OVERRIDE_WINT_T"]));
    lines.extend(call(3, "AC_SUBST", &["OTHER"]));
    lines.push(marker("END", &["id=1", "name=gl_W"]));
    let tree = parse(&lines);
    let m4 = "AC_DEFUN([gl_W], [AC_SUBST([GNULIBHEADERS_OVERRIDE_WINT_T]) AC_SUBST([OTHER])])\n";

    let names = |decisions: Decisions| -> Vec<String> {
        let mut translator = new_translator(
            tree.clone(),
            Some(index()),
            &["m4/w.m4"],
            &[("m4/w.m4", m4)],
            None,
            Some(decisions),
        );
        let packages = translator.translate().unwrap();
        assert_eq!(packages.len(), 1);
        calls_of(&packages[0].targets[0])
            .iter()
            .map(|c| as_str(&c.args[0]).to_string())
            .collect()
    };

    assert_eq!(
        names(Decisions::default()),
        strs(&["GNULIBHEADERS_OVERRIDE_WINT_T", "OTHER"])
    );
    let decided = decisions_text("DECISIONS = {\"subst:GNULIBHEADERS_OVERRIDE_WINT_T\": IGNORE}");
    assert_eq!(names(decided), strs(&["OTHER"]));
}

/// `define:HAVE_NL_LANGINFO: IGNORE` drops nl_langinfo from AC_CHECK_FUNCS, as `check:` by its
/// cache variable does: the rules' duplicate-producer error names the define.
#[test]
fn test_define_decision_drops_list_member() {
    let mut lines = vec![
        s("#! /bin/sh"),
        marker("BEGIN", &["id=1", "name=gl_F", "loc=m4/f.m4:1"]),
    ];
    lines.extend(call(2, "AC_CHECK_FUNCS", &["nl_langinfo setrlimit"]));
    lines.push(marker("END", &["id=1", "name=gl_F"]));
    let tree = parse(&lines);
    let m4 = "AC_DEFUN([gl_F], [AC_CHECK_FUNCS([nl_langinfo setrlimit])])\n";

    let subjects = |decisions: Decisions| -> Vec<Vec<String>> {
        let mut translator = new_translator(
            tree.clone(),
            Some(index()),
            &["m4/f.m4"],
            &[("m4/f.m4", m4)],
            None,
            Some(decisions),
        );
        let packages = translator.translate().unwrap();
        assert_eq!(packages.len(), 1);
        calls_of(&packages[0].targets[0])
            .iter()
            .map(|c| strings(Some(&c.args[0])).unwrap())
            .collect()
    };

    assert_eq!(
        subjects(Decisions::default()),
        vec![strs(&["nl_langinfo", "setrlimit"])]
    );
    for text in [
        "{\"define:HAVE_NL_LANGINFO\": IGNORE}",
        "{\"check:ac_cv_func_nl_langinfo\": IGNORE}",
    ] {
        assert_eq!(
            subjects(decisions_text(&format!("DECISIONS = {text}"))),
            vec![strs(&["setrlimit"])],
            "{text}"
        );
    }
}

// ---- the ports' entry points as the Python tests call them ----
//
// The Python functions raise on a decisions-file error; the ports return a `Result`, which
// these unwrap, so the test bodies read as the Python's.

/// `automake._programs_tree`, which the Python tests call without a decisions error.
fn programs_tree(
    package: &mut Package,
    root: &Path,
    decisions: &mut Decisions,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
) {
    crate::automake::programs_tree(package, root, decisions, state, notes).expect("no decisions error");
}

/// `project._module_flags`, which the Python tests call without a decisions error.
fn module_flags(package: &mut Package, decisions: &mut Decisions, path: &str) -> Vec<String> {
    crate::project::module_flags(package, decisions, path).expect("no decisions error")
}

/// `project._standard_decisions`, which the Python tests call without a decisions error.
fn standard_decisions(state: &mut ProjectState, decisions: &mut Decisions, path: &str) -> Vec<String> {
    crate::project::standard_decisions(state, decisions, path).expect("no decisions error")
}

/// `project._pinned_defines`, which the Python tests call without a decisions error.
fn pinned_defines(decisions: &mut Decisions, package: &str) -> (Option<AttrValue>, Vec<String>) {
    crate::project::pinned_defines(decisions, package).expect("no decisions error")
}

/// `project._license_rules`, which the Python tests call without a decisions or file error.
fn license_rules(
    package: &mut Package,
    root: &Path,
    decisions: &mut Decisions,
    path: &str,
    notes: &mut Vec<String>,
    repo_defaults: bool,
) -> IndexSet<String> {
    crate::project::license_rules(package, root, decisions, path, notes, repo_defaults).expect("no error")
}

/// `sources._require_standards`.
fn require_standards(main: &mut Target, state: &mut ProjectState, notes: &mut Vec<String>) {
    crate::sources::require_standards(main, state, notes);
}
