//! translate_test.py, second half: from `test_builtin_without_port` to the end of the file.
//!
//! The shared fixtures of the Python file (`marker`, `call`, `INDEX`, `as_calls`, ...) and the
//! helpers of `tests/helpers.py` the tests here use are ported privately, as part_a.rs does.
//! Tests over modules the crate does not have yet (`gnulib_lib`'s remaining ones, `cli`) keep their ported body under a `#[cfg(any())]` block, which is parsed
//! but not compiled, and are `#[ignore]`d; enabling one is removing the `cfg`, the `ignore` and
//! the closing `panic!`.  The names those bodies use for the pending modules follow the
//! conventions (`_option_rules` -> `crate::project::option_rules`) and are to be reconciled
//! with the ports when they land.

use indexmap::{IndexMap, IndexSet};

use crate::dataflow as df;
use crate::dataflow::{Cond, Value};
use crate::decisions::Decisions;
use crate::index::{PortIndex, parse_build};
use crate::ir::{AttrValue, Call, CheckItem, Package, Raw, Rule, Statement, Target};
use crate::markers;
use crate::translate::*;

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
    items
        .iter()
        .map(|item| match item {
            CheckItem::Call(call) => call.clone(),
            CheckItem::Raw(raw) => panic!("{raw:?}"),
        })
        .collect()
}

/// `value`, which the test expects a lookup to have found: fails on None (helpers.py's `must`).
fn must<T>(value: Option<T>) -> T {
    value.expect("the test expects the lookup to have found a value")
}

/// An attribute value the test expects to be a Raw expression (helpers.py's `as_raw`).
fn as_raw(value: &AttrValue) -> &Raw {
    match value {
        AttrValue::Raw(raw) => raw,
        other => panic!("{other:?}"),
    }
}

/// The Python file's `INDEX`, built per test (a `Translator` takes the index by value).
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

fn set(items: &[&str]) -> IndexSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn sources(items: &[(&str, &str)]) -> IndexMap<String, String> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn parse(lines: &[String]) -> markers::Tree {
    markers::parse(&(lines.join("\n") + "\n")).unwrap()
}

fn decisions(text: &str) -> Decisions {
    Decisions::from_text(text, "<decisions>").unwrap()
}

/// A string argument.
fn s(text: &str) -> AttrValue {
    AttrValue::Str(text.to_string())
}

/// A list-of-strings argument.
fn l(items: &[&str]) -> AttrValue {
    AttrValue::strings(items.iter().copied())
}

/// The Python test's `(c.fn, c.args, c.kwargs)` view of a call.
type Signature = (String, Vec<AttrValue>, IndexMap<String, AttrValue>);

fn signatures(calls: &[Call]) -> Vec<Signature> {
    calls
        .iter()
        .map(|c| (c.fn_name.clone(), c.args.clone(), c.kwargs.clone()))
        .collect()
}

fn signature(fn_name: &str, args: Vec<AttrValue>, kwargs: &[(&str, AttrValue)]) -> Signature {
    (
        fn_name.to_string(),
        args,
        kwargs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
    )
}

/// The `checks.AC_SUBST` calls of `target` whose first argument is `name`, as `(args, kwargs)`.
fn substs_of(target: &Target, name: &str) -> Vec<(Vec<AttrValue>, IndexMap<String, AttrValue>)> {
    as_calls(&target.checks)
        .iter()
        .filter(|c| c.fn_name == "checks.AC_SUBST" && c.args.first() == Some(&s(name)))
        .map(|c| (c.args.clone(), c.kwargs.clone()))
        .collect()
}

/// A project-mode translator over `lines` (the configure.ac top level), as the tests at the end
/// of the Python file build one.
fn root_translator(lines: &[String], decided: Decisions, selected: &[&str]) -> Translator {
    Translator::new(
        parse(lines),
        Some(index()),
        &set(selected),
        &IndexMap::new(),
        Options::default(),
        Some(<ProjectState as Default>::default()),
        Some(decided),
    )
}

#[test]
fn test_builtin_without_port() {
    // AC_HEADER_DIRENT has a fixed translation; AC_FUNC_MMAP is a decision.
    let mut lines = vec![
        "#! /bin/sh".to_string(),
        marker("BEGIN", &["id=1", "name=gl_B", "loc=m4/b.m4:1"]),
    ];
    lines.extend(call(2, "AC_HEADER_DIRENT", &[], ""));
    lines.extend(call(3, "AC_FUNC_MMAP", &[], ""));
    lines.extend(call(4, "AC_PROG_SED", &[], ""));
    lines.push(marker("END", &["id=1", "name=gl_B"]));
    let tree = parse(&lines);
    let mut translator = Translator::new(
        tree,
        Some(index()),
        &set(&["m4/b.m4"]),
        &sources(&[(
            "m4/b.m4",
            "AC_DEFUN([gl_B], [AC_HEADER_DIRENT AC_FUNC_MMAP AC_PROG_SED])",
        )]),
        Options::default(),
        None,
        Some(Decisions::default()),
    );
    let packages = translator.translate().unwrap();
    let [package] = packages.as_slice() else {
        panic!("{packages:?}");
    };
    let checks: Vec<&Call> = package.targets[0]
        .checks
        .iter()
        .filter_map(CheckItem::as_call)
        .collect();
    let [check] = checks[..] else {
        panic!("{checks:?}");
    };
    assert_eq!(
        (check.fn_name.as_str(), check.args.clone()),
        ("macros.AC_CHECK_HEADERS", vec![l(&["dirent.h"])])
    );
    assert_eq!(
        translator.decisions.pending.keys().collect::<Vec<_>>(),
        ["macro:AC_FUNC_MMAP"]
    );
    assert!(
        translator
            .report
            .notes
            .iter()
            .any(|n| n.contains("AC_PROG_SED") && n.contains("dropped"))
    );
}

#[test]
fn test_project_helpers() {
    use crate::common::platform_labels;

    assert_eq!(default_tarname("GNU M4"), "m4");
    assert_eq!(default_tarname("gzip"), "gzip");
    assert_eq!(default_tarname("GNU Libtool Plus"), "libtool-plus");
    let windows = Cond::host_os(&["mingw*", "windows*"]);
    assert_eq!(platform_labels(Some(&windows)), Some(strs(&["@platforms//os:windows"])));
    assert_eq!(
        platform_labels(Some(&df::disj([windows.clone(), Cond::host_os(&["darwin*"])]))),
        Some(strs(&["@platforms//os:windows", "@platforms//os:macos"]))
    );
    assert_eq!(platform_labels(Some(&df::neg(windows.clone()))), None); // holds on the default arm too
    assert_eq!(
        platform_labels(Some(&df::conj([windows, Cond::truthy("gl_cv_x")]))),
        None
    );
    assert_eq!(platform_labels(Some(&Cond::truthy("gl_cv_x"))), None);
}

#[test]
fn test_case_conditions() {
    let tree = markers::parse("#! /bin/sh\n").unwrap();
    let mut translator = Translator::new(
        tree,
        Some(index()),
        &IndexSet::new(),
        &IndexMap::new(),
        Options::default(),
        None,
        None,
    );
    assert_eq!(
        translator.test_condition(
            "case \"$host_os\" in mingw* | windows*) true;; *) false;; esac",
            None,
            &Cond::TRUE
        ),
        Cond::host_os(&["mingw*", "windows*"])
    );
    assert_eq!(
        translator.test_condition(
            "case \"$host_os\" in darwin*) false ;; *) true ;; esac",
            None,
            &Cond::TRUE
        ),
        df::neg(Cond::host_os(&["darwin*"]))
    );
    assert!(matches!(
        translator.test_condition(
            "case \"$host_os\" in darwin*) true ;; *) true ;; esac",
            None,
            &Cond::TRUE
        ),
        Cond::Unknown { .. }
    ));
}

#[test]
fn test_never_set_cache_variable_is_empty_in_project_mode() {
    // `if test "$am_cv_func_iconv" = yes` when nothing sets it: configure reads an empty
    // variable, so the guarded check never applies (project mode); a single m4 file cannot
    // know and keeps the requires.
    let mut lines = vec![
        "#! /bin/sh".to_string(),
        marker("BEGIN", &["id=1", "name=gl_U", "loc=m4/u.m4:1"]),
    ];
    lines.push("if test \"$am_cv_func_iconv\" = yes; then".to_string());
    lines.extend(call(2, "AC_CHECK_FUNCS", &["locale_charset"], ""));
    lines.push("fi".to_string());
    lines.push(marker("END", &["id=1", "name=gl_U"]));
    let tree = parse(&lines);
    let m4 = "AC_DEFUN([gl_U], [if test \"$am_cv_func_iconv\" = yes; then AC_CHECK_FUNCS([locale_charset]) fi])";

    let checks = |project: Option<ProjectState>| -> Vec<Call> {
        let layout = if project.is_some() { "package" } else { "per-file" };
        let mut translator = Translator::new(
            tree.clone(),
            Some(index()),
            &set(&["m4/u.m4"]),
            &sources(&[("m4/u.m4", m4)]),
            Options {
                layout: layout.to_string(),
                ..Options::default()
            },
            project.clone(),
            None,
        );
        let packages = translator.translate().unwrap();
        let target = if project.is_some() {
            // project mode: the project's macros expand into the configure.ac target
            translator.translate_root("autoconf", "configure.ac").unwrap()
        } else {
            let [package] = packages.as_slice() else {
                panic!("{packages:?}");
            };
            package.targets[0].clone()
        };
        target.checks.iter().filter_map(CheckItem::as_call).cloned().collect()
    };

    assert_eq!(checks(Some(<ProjectState as Default>::default())), []);
    let found = checks(None);
    let [kept] = found.as_slice() else {
        panic!("{found:?}");
    };
    assert_eq!(kept.kwargs.get("requires"), Some(&l(&["am_cv_func_iconv"])));
}

#[test]
fn test_confdefs_segments_and_compile_defines() {
    // A probe whose preamble tests HAVE_SYS_TIME_H needs that result from a dependency: the
    // checks before it become an earlier target and the probe lists the define; declaration
    // checks list the extension macros when AC_USE_SYSTEM_EXTENSIONS is a dependency.
    use crate::ir::Dep;
    use crate::results::confdefs;

    let mut main = Target::new("autoconf");
    main.deps
        .push(Dep::new("@rules_cc_autoconf//autoconf/macros/AC_USE_SYSTEM_EXTENSIONS"));
    main.checks.push(CheckItem::Call(
        Call::new("macros.AC_CHECK_HEADERS").arg(l(&["sys/time.h"])),
    ));
    main.checks.push(CheckItem::Call(
        Call::new("checks.AC_TRY_COMPILE")
            .kwarg("name", "bash_cv_struct_timeval")
            .kwarg(
                "code",
                Call::new("utils.AC_LANG_PROGRAM")
                    .arg(l(&["#if HAVE_SYS_TIME_H", "#include <sys/time.h>", "#endif"]))
                    .arg(l(&["struct timeval x;"])),
            ),
    ));
    main.checks
        .push(CheckItem::Call(Call::new("macros.AC_CHECK_DECLS").arg(l(&["execvpe"]))));
    let (earlier, extensions) = confdefs(&mut main, &IndexSet::new());
    assert!(extensions);
    assert_eq!(
        earlier.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["autoconf_1"]
    );
    let first = as_calls(&earlier[0].checks);
    assert_eq!(
        first.iter().map(|c| c.fn_name.as_str()).collect::<Vec<_>>(),
        ["macros.AC_CHECK_HEADERS"]
    );
    let main_calls = as_calls(&main.checks);
    let [probe, decls] = main_calls.as_slice() else {
        panic!("{main_calls:?}");
    };
    assert_eq!(
        as_raw(&probe.kwargs["compile_defines"]).text,
        "SYSTEM_EXTENSIONS + [\"HAVE_SYS_TIME_H\"]"
    );
    assert_eq!(as_raw(&decls.kwargs["compile_defines"]).text, "SYSTEM_EXTENSIONS");
    assert!(!first[0].kwargs.contains_key("compile_defines")); // header existence: no feature macros
    assert_eq!(main.deps.last().map(|d| d.label.as_str()), Some(":autoconf_1"));
}

#[test]
fn test_confdefs_lists_a_port_dependency_define() {
    // bash's sys/time.h check is dropped for the one //gnulib/m4/sys_time_h makes, reached
    // through stat-time: the probe testing HAVE_SYS_TIME_H lists it without a new segment, and
    // a port define the probe does not name is left out.
    use crate::results::confdefs;

    let mut main = Target::new("autoconf");
    main.checks.push(CheckItem::Call(
        Call::new("checks.AC_TRY_COMPILE")
            .kwarg("name", "bash_cv_struct_timeval")
            .kwarg(
                "code",
                Call::new("utils.AC_LANG_PROGRAM")
                    .arg(l(&["#if HAVE_SYS_TIME_H", "#include <sys/time.h>", "#endif"]))
                    .arg(l(&["struct timeval x;"])),
            ),
    ));
    let port_defines: IndexSet<String> = strs(&["HAVE_SYS_TIME_H", "HAVE_UNISTD_H"]).into_iter().collect();
    let (earlier, extensions) = confdefs(&mut main, &port_defines);
    assert!(!extensions);
    assert!(earlier.is_empty());
    let main_calls = as_calls(&main.checks);
    assert_eq!(
        main_calls[0].kwargs.get("compile_defines"),
        Some(&l(&["HAVE_SYS_TIME_H"]))
    );
}

#[test]
fn test_other_compiler_makefile_emits_nothing() {
    // A Makefile.am that sets CC to another compiler (grub-core's `CC=$(TARGET_CC)`) builds
    // firmware, not host code: its programs and libraries are left out and reported.
    use crate::makefiles::parse_tree_makefile;

    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let text = "CC=$(TARGET_CC)\nCPP=$(TARGET_CC)\nplatform_PROGRAMS = kernel.exec disk.module\n\
                kernel_exec_SOURCES = kern/main.c\ndisk_module_SOURCES = lib/disk.c\n\
                noinst_LIBRARIES = libgnu.a\nlibgnu_a_SOURCES = x.c\nnoinst_HEADERS = kern/x.h\n";
    let mut notes: Vec<String> = Vec::new();
    let mk = parse_tree_makefile(
        "grub-core",
        &tmp_path.join("Makefile.am"),
        text,
        Some(tmp_path),
        None,
        Some(&mut notes),
    );
    assert!(mk.programs.is_empty(), "{:?}", mk.programs);
    assert!(mk.libraries.is_empty(), "{:?}", mk.libraries);
    assert_eq!(
        mk.private_headers.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
        ["kern/x.h"]
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("grub-core/Makefile.am: CC = $(TARGET_CC): its 2 programs and 1 libraries"),
        "{notes:?}"
    );
    // The host side's `CC = @CC@`-style assignments do not count.
    let host = parse_tree_makefile(
        "",
        &tmp_path.join("Makefile.am"),
        "CC = $(CC)\nbin_PROGRAMS = x\nx_SOURCES = x.c\n",
        None,
        None,
        Some(&mut notes),
    );
    assert_eq!(host.programs.keys().collect::<Vec<_>>(), ["x"]);
}

#[test]
fn test_flag_classes_and_link_order() {
    // Flag variables are expanded through the Makefile's own variables (grub's
    // conf/Makefile.common classes), `-f` options are kept, a configure-only variable is
    // reported; archives depend on the ones every LDADD lists after them; a registry library is
    // an implementation dep unless a public header includes it.
    use crate::automake::{programs_tree, split_deps};
    use crate::ir::strings;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "CPPFLAGS_DEFAULT = -I$(top_srcdir)/include -DGRUB_UTIL=1\n\
         CFLAGS_POSIX = -fno-builtin\nCFLAGS_GCRY = -Wno-sign-compare $(CFLAGS_POSIX) -O2\n\
         AM_CPPFLAGS = $(HOST_CPPFLAGS) $(CPPFLAGS_DEFAULT)\n\
         noinst_LIBRARIES = libmods.a libkern.a libgcry.a\n\
         libmods_a_SOURCES = mods.c\nlibkern_a_SOURCES = kern.c\nlibgcry_a_SOURCES = gcry.c\n\
         libgcry_a_CPPFLAGS = $(AM_CPPFLAGS) $(CPPFLAGS_LIBRARY)\nlibgcry_a_CFLAGS = $(AM_CFLAGS) $(CFLAGS_GCRY)\n\
         bin_PROGRAMS = tool\ntool_SOURCES = tool.c\ntool_LDADD = libmods.a libkern.a libgcry.a\n\
         noinst_PROGRAMS = tests/t\ntests_t_SOURCES = tests/t.c\ntests_t_CPPFLAGS = -I$(top_srcdir)\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    for name in ["mods.c", "kern.c", "gcry.c", "tool.c", "tests/t.c", "tests/shim.h"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        tarname: "grub".to_string(),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    let gcry = &rules["gcry"];
    assert_eq!(gcry.attrs["includes"], l(&["include"]));
    assert_eq!(gcry.attrs["local_defines"], l(&["HAVE_CONFIG_H", "GRUB_UTIL=1"]));
    assert_eq!(as_raw(&gcry.attrs["copts"]).text, "NO_WARNINGS + [\"-fno-builtin\"]"); // not -Wno-..., not -O2
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.contains("$(HOST_CPPFLAGS)"))
            .collect::<Vec<_>>(),
        [
            "./Makefile.am: $(HOST_CPPFLAGS) in the flag variables: a value only configure computes; \
             its options are left out (a `variable:` decision gives the substitution, not these flags)"
        ]
    );
    // mods links before kern, kern before gcry: each depends on the next.
    let deps = |rule: &Rule| -> Vec<String> {
        let mut linked = strings(rule.attrs.get("deps")).unwrap();
        linked.extend(strings(rule.attrs.get("implementation_deps")).unwrap());
        linked
    };
    assert!(deps(&rules["mods"]).contains(&":kern".to_string()));
    assert!(deps(&rules["kern"]).contains(&":gcry".to_string()));
    assert!(!deps(&rules["gcry"]).contains(&":mods".to_string()));
    assert!(!deps(&rules["gcry"]).contains(&":kern".to_string()));
    // A root program compiled with -I$(top_srcdir): its directory's headers come through a
    // library rooted at the repository, not through an `includes` entry of its own.
    let t = &rules["tests/t"];
    assert_eq!(t.attrs["includes"], l(&["include"])); // the Makefile's -I stays
    assert!(
        strings(t.attrs.get("deps"))
            .unwrap()
            .contains(&":tests_headers".to_string())
    );
    assert_eq!(rules["tests_headers"].attrs["strip_include_prefix"], s("/"));
    assert!(
        as_raw(&rules["tests_headers"].attrs["hdrs"])
            .text
            .contains("\"tests/**/*.h\"")
    );
    assert_eq!(t.attrs["srcs"], l(&["tests/t.c"]));
    let exports: IndexMap<String, IndexSet<String>> =
        IndexMap::from([(":config_headers".to_string(), set(&["config.h"]))]);
    assert_eq!(
        split_deps(&strs(&[":config_headers", "@xz//:lzma"]), &exports, &set(&["stdio.h"])),
        (vec![], strs(&[":config_headers", "@xz//:lzma"]))
    );
    assert_eq!(
        split_deps(&strs(&[":config_headers", "@xz//:lzma"]), &exports, &set(&["lzma.h"])),
        (strs(&["@xz//:lzma"]), strs(&[":config_headers"]))
    );
    // The table's headers, where the label would not suggest them: a public header including
    // curses.h keeps ncurses a dep; without it, the library is an implementation detail.
    assert_eq!(
        split_deps(&strs(&["@ncurses//:ncurses"]), &exports, &set(&["curses.h"])),
        (strs(&["@ncurses//:ncurses"]), vec![])
    );
    assert_eq!(
        split_deps(&strs(&["@ncurses//:ncurses"]), &exports, &set(&["stdio.h"])),
        (vec![], strs(&["@ncurses//:ncurses"]))
    );
}

#[test]
fn test_replace_lowers_to_nonzero_and_src_condition_override() {
    // gnulib's REPLACE_* are zero or non-zero: `= 1` lowers to `!= 0` (its negation to `== 0`);
    // other values and HAVE_* stay literal.  An unasked `src_condition:` key overrides a derived
    // condition.
    use crate::lower;

    let eq = |name: &str, value: &str| Cond::eq_by_value(name, value);
    assert_eq!(
        lower::expression(&eq("REPLACE_REALLOC_FOR_REALLOC_POSIX", "1"))
            .expr
            .as_deref(),
        Some("REPLACE_REALLOC_FOR_REALLOC_POSIX!=0")
    );
    assert_eq!(
        lower::expression(&df::neg(eq("REPLACE_FSTAT", "1"))).expr.as_deref(),
        Some("REPLACE_FSTAT==0")
    );
    assert_eq!(
        lower::expression(&eq("ac_cv_subst_REPLACE_FCNTL", "1")).expr.as_deref(),
        Some("ac_cv_subst_REPLACE_FCNTL!=0")
    );
    assert_eq!(
        lower::expression(&eq("REPLACE_X", "2")).expr.as_deref(),
        Some("REPLACE_X==2")
    );
    assert_eq!(
        lower::expression(&eq("HAVE_GETDELIM", "1")).expr.as_deref(),
        Some("HAVE_GETDELIM==1")
    );
    use crate::gnulibmk::Source;
    use crate::sources::conditional_sources;

    let mut state = ProjectState {
        src_conditions: IndexMap::from([(
            "GL_COND_OBJ_REALLOC".to_string(),
            vec![eq("REPLACE_REALLOC_FOR_REALLOC_POSIX", "1")],
        )]),
        ..Default::default()
    };
    let sources = vec![Source {
        path: "realloc.c".to_string(),
        condition: Some("GL_COND_OBJ_REALLOC".to_string()),
        module: None,
        extra: false,
    }];
    let mut notes: Vec<String> = Vec::new();
    let (included, arms, probe, _probe_arms) = conditional_sources(
        &sources,
        &mut state,
        &mut Decisions::default(),
        "lib/Makefile.am",
        "libgnu.a",
        "",
        "lib/",
        &mut notes,
    )
    .unwrap();
    assert_eq!(
        (included, arms, probe),
        (
            vec![],
            IndexMap::new(),
            IndexMap::from([(
                "lib/realloc.c".to_string(),
                "REPLACE_REALLOC_FOR_REALLOC_POSIX!=0".to_string()
            )])
        )
    );
    let mut decided = decisions("DECISIONS = {\"src_condition:GL_COND_OBJ_REALLOC\": ALWAYS}");
    let (included, arms, probe, _probe_arms) = conditional_sources(
        &sources,
        &mut state,
        &mut decided,
        "lib/Makefile.am",
        "libgnu.a",
        "",
        "lib/",
        &mut notes,
    )
    .unwrap();
    assert_eq!(
        (
            included.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            arms,
            probe
        ),
        (vec!["realloc.c"], IndexMap::new(), IndexMap::new())
    );
    assert_eq!(decided.unused(), Vec::<String>::new()); // the override counts as used
}

#[test]
fn test_negated_and_compound_automake_conditionals() {
    // ppp's pppd/Makefile.am: crypto_ms.c under `if PPP_WITH_CHAPMS`, and in its `else` under
    // `if WITH_SRP` (`!PPP_WITH_CHAPMS && WITH_SRP`, NEVER through WITH_SRP's decision); tls.c
    // under `if PPP_WITH_EAPTLS` and `else if PPP_WITH_PEAP`: the union of the two options;
    // text2qos.c under the `else` of a conditional over a decided variable: a probe-conditioned
    // source.
    use crate::gnulibmk::Source;
    use crate::sources::{am_decision, conditional_sources, simplified_conditions};

    let source = |path: &str, condition: &str| Source {
        path: path.to_string(),
        condition: Some(condition.to_string()),
        module: None,
        extra: false,
    };
    let mut decided = decisions(
        "DECISIONS = {\"am_conditional:WITH_SRP\": NEVER, \"am_conditional:PPP_WITH_CHAPMS\": \":chapms_enabled\"}",
    );
    assert!(must(am_decision("!PPP_WITH_CHAPMS && WITH_SRP", &mut decided).unwrap()).never());
    assert!(must(am_decision("!WITH_SRP", &mut decided).unwrap()).always());
    assert_eq!(
        must(am_decision("!PPP_WITH_CHAPMS", &mut decided).unwrap())
            .arm
            .as_deref(),
        Some("!:chapms_enabled")
    );
    let sources = vec![
        source("tls.c", "PPP_WITH_EAPTLS"),
        source("tls.c", "!PPP_WITH_EAPTLS && PPP_WITH_PEAP"),
        source("crypto_ms.c", "PPP_WITH_CHAPMS"),
        source("crypto_ms.c", "!PPP_WITH_CHAPMS && WITH_SRP"),
    ];
    // crypto_ms.c too: under CHAPMS, else under SRP, is under CHAPMS or SRP.
    assert_eq!(
        simplified_conditions(&sources)
            .iter()
            .map(|s| s.condition.as_deref())
            .collect::<Vec<_>>(),
        [
            Some("PPP_WITH_EAPTLS"),
            Some("PPP_WITH_PEAP"),
            Some("PPP_WITH_CHAPMS"),
            Some("WITH_SRP")
        ]
    );
    let mut state = ProjectState {
        am_conditionals: IndexMap::from([("WITH_LIBATM".to_string(), Cond::eq_by_value("with_atm", "yes"))]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    let mut all = vec![source("text2qos.c", "!WITH_LIBATM")];
    all.extend(sources);
    let (included, arms, probe, _probe_arms) = conditional_sources(
        &all,
        &mut state,
        &mut decided,
        "pppd/Makefile.am",
        "pppd",
        "",
        "pppd/",
        &mut notes,
    )
    .unwrap();
    assert_eq!(
        probe,
        IndexMap::from([("pppd/text2qos.c".to_string(), "!with_atm==yes".to_string())])
    );
    assert_eq!(
        arms,
        IndexMap::from([(":chapms_enabled".to_string(), strs(&["pppd/crypto_ms.c"]))])
    );
    assert!(included.is_empty());
    assert!(notes.iter().any(|n| n.contains("tls.c")), "{notes:?}"); // EAPTLS / PEAP undecided here: left out, noted
}

#[test]
fn test_platform_arm_probe_sources_build_on_their_platform_alone() {
    // libpcap's pcap-netfilter-linux.c under `host_os = linux*` and `ac_cv_netfilter_can_compile`:
    // a probe-conditioned source of the Linux arm, whose `autoconf_srcs` target is `manual`.
    // Elsewhere its condition names a check only the Linux arm of the autoconf target runs, and
    // a wildcard build (`@libpcap//...` on macOS) would fail evaluating it; the owner reaches the
    // target only in that arm of its srcs and deps.  Not `target_compatible_with`, which would
    // spread to a consumer listing it unconditionally.  The platform-free target is a plain one.
    use crate::gnulibmk::Source;
    use crate::sources::{conditional_sources, probe_conditioned_srcs};

    let source = |path: &str, condition: &str| Source {
        path: path.to_string(),
        condition: Some(condition.to_string()),
        module: None,
        extra: false,
    };
    let mut state = ProjectState {
        src_conditions: IndexMap::from([
            (
                "NETFILTER".to_string(),
                vec![df::conj([
                    Cond::host_os(&["linux*"]),
                    Cond::truthy("ac_cv_netfilter_can_compile"),
                ])],
            ),
            ("HAVE_DAG".to_string(), vec![Cond::truthy("ac_cv_header_dagapi_h")]),
        ]),
        produced_results: set(&["ac_cv_netfilter_can_compile", "ac_cv_header_dagapi_h"]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    let (included, arms, probe, probe_arms) = conditional_sources(
        &[
            source("pcap-netfilter-linux.c", "NETFILTER"),
            source("pcap-dag.c", "HAVE_DAG"),
        ],
        &mut state,
        &mut Decisions::default(),
        "Makefile.am",
        "libpcap.a",
        "",
        "",
        &mut notes,
    )
    .unwrap();
    assert_eq!(
        (included, arms, probe.clone()),
        (
            vec![],
            IndexMap::new(),
            IndexMap::from([("pcap-dag.c".to_string(), "ac_cv_header_dagapi_h".to_string())])
        )
    );
    assert_eq!(
        probe_arms,
        IndexMap::from([(
            "@platforms//os:linux".to_string(),
            IndexMap::from([(
                "pcap-netfilter-linux.c".to_string(),
                "ac_cv_netfilter_can_compile".to_string()
            )])
        )])
    );
    let mut package = Package::new("", "");
    let (label, arm_labels) = probe_conditioned_srcs(&mut package, "pcap", &probe, Some(&probe_arms));
    assert_eq!(
        (label, arm_labels),
        (
            Some(":pcap_conditional_srcs".to_string()),
            IndexMap::from([(
                "@platforms//os:linux".to_string(),
                ":pcap_conditional_srcs_linux".to_string()
            )])
        )
    );
    let rules = rules_by_name(&package);
    assert!(!rules["pcap_conditional_srcs"].attrs.contains_key("tags"));
    assert_eq!(rules["pcap_conditional_srcs_linux"].attrs["tags"], l(&["manual"]));
    assert!(
        !rules["pcap_conditional_srcs_linux"]
            .attrs
            .contains_key("target_compatible_with")
    );
}

#[test]
fn test_header_globs_start_at_a_known_directory() {
    // A recursive header glob is fine under a named directory (`lib/**/*.h`), never from the
    // root: `**/*.h` walks the whole tree and, with the module as the root workspace (readline's
    // presubmit), follows the bazel-* convenience symlinks into bazel-out.  The root becomes
    // `*.h` plus one `<top>/**/*.h` per top-level directory holding a header; directories
    // without one, .git, bazel-* and symlinks are left out.  `.in.h` gives a gnulib library's
    // exclude.
    use crate::common::{header_patterns, headers_glob};

    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    for path in [
        "pppd/pppd.h",
        "include/net/ppp.h",
        "include/doc.txt",
        "scripts/run.sh",
        ".git/x.h",
        "bazel-out/y.h",
    ] {
        std::fs::create_dir_all(tmp_path.join(path).parent().unwrap()).unwrap();
        std::fs::write(tmp_path.join(path), "").unwrap();
    }
    std::fs::write(tmp_path.join("config.h"), "").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(tmp_path.join("pppd"), tmp_path.join("linked")).unwrap();
    assert_eq!(
        header_patterns(tmp_path, ["."], ".h"),
        strs(&["*.h", "include/**/*.h", "pppd/**/*.h"])
    );
    assert_eq!(
        header_patterns(tmp_path, ["pppd", "include/"], ".h"),
        strs(&["pppd/**/*.h", "include/**/*.h"])
    );
    assert_eq!(header_patterns(tmp_path, ["lib/"], ".in.h"), strs(&["lib/**/*.in.h"]));
    assert!(
        !headers_glob(header_patterns(tmp_path, ["."], ".h"), Vec::<&str>::new(), "    ")
            .text
            .contains("exclude")
    );
}

#[test]
fn test_gnulib_else_branch_source() {
    // gnulib.mk's `if GL_COND_OBJ_X ... else ... endif` (m4's localename-unsafe.c): the else
    // branch's source compiles under the negation of the conditional.
    use crate::gnulib_lib::gnulib_names;
    use crate::lower;

    let mut state = ProjectState {
        port_probes: IndexMap::from([("HAVE_X".to_string(), "ac_cv_func_x".to_string())]),
        ..<ProjectState as Default>::default()
    };
    state.src_conditions = IndexMap::from([(
        "GL_COND_OBJ_LIMITED".to_string(),
        vec![Cond::eq_by_value("HAVE_X", "0")],
    )]);
    let negated = lower::expression(&gnulib_names(&state)(&df::neg(df::disj(
        state.src_conditions["GL_COND_OBJ_LIMITED"].iter().cloned(),
    ))));
    assert_eq!(negated.expr.as_deref(), Some("ac_cv_func_x"));
}

#[test]
fn test_option_gated_program() {
    // A program whose every source sits under one conditional decided as a config setting
    // exists only when the setting is on: `target_compatible_with`, not a select() with an
    // empty default arm (grub-mount under COND_GRUB_MOUNT).
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "bin_PROGRAMS = always\nalways_SOURCES = always.c\n\
         if COND_MOUNT\nbin_PROGRAMS += mount\nendif\nmount_SOURCES = mount.c fuse.c\n",
    )
    .unwrap();
    for name in ["always.c", "mount.c", "fuse.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        tarname: "grub".to_string(),
        ..Default::default()
    };
    let mut decided = decisions("DECISIONS = {\"am_conditional:COND_MOUNT\": \":mount_enabled\"}");
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    let mount = &rules["mount"];
    assert_eq!(mount.attrs["srcs"], l(&["fuse.c", "mount.c"]));
    assert!(
        as_raw(&mount.attrs["target_compatible_with"])
            .text
            .contains("\":mount_enabled\": []")
    );
    assert!(
        as_raw(&mount.attrs["target_compatible_with"])
            .text
            .contains("\"//conditions:default\": [\"@platforms//:incompatible\"]")
    );
    assert!(!rules["always"].attrs.contains_key("target_compatible_with"));
    assert_eq!(rules["always"].attrs["srcs"], l(&["always.c"]));
}

#[test]
fn test_root_includes() {
    // `includes = ["."]` goes from every root target (gcc would drop the repository root from
    // the quote chain); a root library with headers gets `strip_include_prefix = "/"` (Bazel 9's
    // virtual include directory) with `include_prefix = "."` (Bazel 7 and 8 build that directory
    // for the generated config.h only with a prefix); a library with a prefix of its own keeps
    // it.
    use crate::project::root_includes;

    let rule = |kind: &str, name: &str, attrs: &[(&str, AttrValue)]| {
        let mut rule = Rule::new(kind, name);
        rule.attrs = attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        Statement::Rule(rule)
    };
    let attrs = |pairs: &[(&str, AttrValue)]| -> IndexMap<String, AttrValue> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    };
    let mut package = Package::new("", "");
    package.after.extend([
        rule(
            "cc_library",
            "config_headers",
            &[("hdrs", l(&[":config"])), ("includes", l(&[".", "lib"]))],
        ),
        rule(
            "cc_library",
            "prefixed",
            &[
                ("hdrs", l(&["x.h"])),
                ("includes", l(&["."])),
                ("include_prefix", s("foo")),
            ],
        ),
        rule("cc_binary", "tool", &[("srcs", l(&["t.c"])), ("includes", l(&["."]))]),
        rule(
            "cc_library",
            "lib/bar",
            &[("srcs", l(&["lib/a.c"])), ("includes", l(&["lib"]))],
        ),
        // pkgconf: tests include <libpkgconf/stdinc.h>, which -I$(top_srcdir) served.
        rule(
            "cc_library",
            "pkgconf",
            &[
                ("hdrs", l(&["libpkgconf/libpkgconf.h"])),
                ("includes", l(&["libpkgconf"])),
            ],
        ),
    ]);
    root_includes(&mut package);
    let rules = rules_by_name(&package);
    assert_eq!(
        rules["config_headers"].attrs,
        attrs(&[
            ("hdrs", l(&[":config"])),
            ("includes", l(&["lib"])),
            ("include_prefix", s(".")),
            ("strip_include_prefix", s("/")),
        ])
    );
    assert_eq!(
        rules["prefixed"].attrs,
        attrs(&[("hdrs", l(&["x.h"])), ("include_prefix", s("foo"))])
    ); // its own prefix stands
    assert_eq!(rules["tool"].attrs, attrs(&[("srcs", l(&["t.c"]))]));
    assert_eq!(
        rules["lib/bar"].attrs,
        attrs(&[("srcs", l(&["lib/a.c"])), ("includes", l(&["lib"]))])
    );
    assert_eq!(
        rules["pkgconf"].attrs,
        attrs(&[
            ("hdrs", l(&["libpkgconf/libpkgconf.h"])),
            ("includes", l(&["libpkgconf"])),
            ("include_prefix", s(".")),
            ("strip_include_prefix", s("/")),
        ])
    );
}

#[test]
fn test_library_under_automake_conditional() {
    // teckit: `lib_LTLIBRARIES` differs between the arms of `if OLD_LIB_NAMES`; the arm the
    // am_conditional decision selects is built, `+=` sources included, the other left out.
    use crate::automake::programs_tree;
    use crate::decisions::{DecisionValue, Word};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "if OLD_LIB_NAMES\nlib_LTLIBRARIES = libold.la\nlibold_la_SOURCES = old.c\nelse\n\
         lib_LTLIBRARIES = libnew.la\nlibnew_la_SOURCES = new.c\nlibnew_la_SOURCES += extra.c\nendif\n",
    )
    .unwrap();
    for name in ["old.c", "new.c", "extra.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        header_libraries: strs(&[":config_headers"]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    let mut decided = Decisions::new(IndexMap::from([(
        "am_conditional:OLD_LIB_NAMES".to_string(),
        DecisionValue::Word(Word::new("NEVER")),
    )]));
    programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    assert!(!rules.contains_key("old"));
    assert_eq!(rules["new"].attrs["srcs"], l(&["extra.c", "new.c"]));
    assert!(notes.iter().any(|n| n.contains("libold.la left out")), "{notes:?}");
}

/// A ProjectState in which configure lists `name` in @OPTIONAL_BIN_PROGS@ under a probe.
fn substituted_program_state(name: &str) -> ProjectState {
    ProjectState {
        header_libraries: strs(&[":config_headers"]),
        // Keyed by the automake variable configure assigns (coreutils' `bin_PROGRAMS=...`); the
        // names are bare, as configure spells them (`hostid`), whatever directory the Makefile
        // puts them in.
        program_lists: IndexMap::from([(
            "bin_PROGRAMS".to_string(),
            vec![ListedProgram {
                name: name.to_string(),
                cond: Cond::eq("ac_cv_func_gethostid", "yes"),
                source: "AC_CHECK_FUNCS([gethostid]) action-if-found".to_string(),
            }],
        )]),
        ..Default::default()
    }
}

#[test]
fn test_substituted_program_decided_by_its_makefile_path() {
    // coreutils: `bin_PROGRAMS = @OPTIONAL_BIN_PROGS@` with `EXTRA_PROGRAMS = src/hostid` is
    // tagged manual under its probe, and the report names the key that decides it;
    // `program:src/hostid` (the path the Makefile spells) and the older bare `program:hostid`
    // both decide it.
    use crate::automake::programs_tree;
    use crate::cli::manual_programs_section;
    use crate::decisions::{DecisionValue, Word};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Makefile.am"),
        "bin_PROGRAMS = @OPTIONAL_BIN_PROGS@\nEXTRA_PROGRAMS = src/hostid\nsrc_hostid_SOURCES = src/hostid.c\n",
    )
    .unwrap();
    std::fs::write(root.join("src/hostid.c"), "").unwrap();

    let convert = |mut decided: Decisions| -> (IndexMap<String, Rule>, ProjectState, Vec<String>) {
        let mut package = Package::new("", "");
        let mut state = substituted_program_state("hostid");
        let mut notes: Vec<String> = Vec::new();
        programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
        (rules_by_name(&package), state, notes)
    };
    let word = |key: &str, name: &str| {
        Decisions::new(IndexMap::from([(
            key.to_string(),
            DecisionValue::Word(Word::new(name)),
        )]))
    };

    let (rules, state, _) = convert(Decisions::default());
    assert_eq!(rules["src/hostid"].attrs["tags"], l(&["manual"]));
    assert!(
        rules["src/hostid"]
            .comments
            .iter()
            .any(|c| c.contains("decide program:src/hostid")),
        "{:?}",
        rules["src/hostid"].comments
    );
    assert_eq!(
        state
            .manual_programs
            .iter()
            .map(|(name, _why)| name.as_str())
            .collect::<Vec<_>>(),
        ["src/hostid"]
    );
    // The report's key is the one the lookup reads.  (The Python passes an ad-hoc
    // `Result`-shaped object with `state` and `manual_package = None`.)
    let report = manual_programs_section(Some(&state), None, "");
    assert!(report.join("\n").contains("`program:src/hostid`"));
    for key in ["program:src/hostid", "program:hostid"] {
        let (rules, state, _) = convert(word(key, "ALWAYS"));
        assert!(!rules["src/hostid"].attrs.contains_key("tags"), "{key}");
        assert_eq!(state.manual_programs, [], "{key}");
    }
    let (rules, _, notes) = convert(word("program:src/hostid", "NEVER"));
    assert!(!rules.contains_key("src/hostid"));
    assert!(
        notes.iter().any(|n| n.contains("program:src/hostid is NEVER")),
        "{notes:?}"
    );
    // MANUAL: the considered answer that the condition is not expressible; the same shape as
    // undecided.
    let (rules, state, _) = convert(word("program:src/hostid", "MANUAL"));
    assert_eq!(rules["src/hostid"].attrs["tags"], l(&["manual"]));
    assert_eq!(
        state.manual_programs,
        [("src/hostid".to_string(), "program:src/hostid is MANUAL".to_string())]
    );
    let (rules, _, _) = convert(Decisions::new(IndexMap::from([(
        "program:src/hostid".to_string(),
        DecisionValue::List(vec![DecisionValue::Str("@platforms//os:linux".to_string())]),
    )])));
    assert!(rules["src/hostid"].attrs.contains_key("target_compatible_with"));
}

#[test]
fn test_substituted_program_of_a_sub_makefile() {
    // A program of `src/Makefile.am` (`EXTRA_PROGRAMS = hostid`): the key the report prints must
    // be the key the lookup reads, so a reviewer can copy it from the report into decisions.bzl.
    use crate::automake::programs_tree;
    use crate::cli::manual_programs_section;
    use crate::decisions::{DecisionValue, Word};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = src\n").unwrap();
    std::fs::write(
        root.join("src/Makefile.am"),
        "bin_PROGRAMS = @OPTIONAL_BIN_PROGS@\nEXTRA_PROGRAMS = hostid\nhostid_SOURCES = hostid.c\n",
    )
    .unwrap();
    std::fs::write(root.join("src/hostid.c"), "").unwrap();

    let convert = |mut decided: Decisions| -> (IndexMap<String, Rule>, ProjectState) {
        let mut package = Package::new("", "");
        let mut state = substituted_program_state("hostid");
        let mut notes: Vec<String> = Vec::new();
        programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
        (rules_by_name(&package), state)
    };

    let (rules, state) = convert(Decisions::default());
    let tagged: Vec<&Rule> = rules
        .iter()
        .filter(|(name, r)| name.ends_with("hostid") && r.attrs.contains_key("tags"))
        .map(|(_, r)| r)
        .collect();
    let [rule] = tagged[..] else {
        panic!("{tagged:?}");
    };
    assert_eq!(rule.attrs["tags"], l(&["manual"]));
    let reported: Vec<String> = manual_programs_section(Some(&state), None, "")
        .into_iter()
        .filter(|line| line.starts_with("- `"))
        .collect();
    assert_eq!(reported.len(), 1, "{reported:?}");
    // the `program:...` the report tells the reader to decide (Python's `rsplit("`", 2)[-2]`)
    let key = reported[0].rsplit('`').nth(1).unwrap().to_string();
    assert!(key.starts_with("program:"), "{key}");
    let (rules, state) = convert(Decisions::new(IndexMap::from([(
        key.clone(),
        DecisionValue::Word(Word::new("ALWAYS")),
    )])));
    assert_eq!(
        state.manual_programs,
        [],
        "{key} from the report does not decide the program"
    );
    assert!(!rules.values().any(|r| r.attrs.contains_key("tags")), "{key}");
}

#[test]
fn test_sources_and_includes_under_else() {
    // make: `if WINDOWSENV` adds the w32 sources and `-I src/w32/include`, `else` adds
    // src/posixos.c; the conditional lowers to the Windows arm, so the else branch is every
    // other platform and the include directory is a select() arm of includes.
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "bin_PROGRAMS = make\nmake_SOURCES = src/main.c\nif WINDOWSENV\n  make_SOURCES += src/w32/w32os.c\n\
         \x20 AM_CPPFLAGS += -I $(top_srcdir)/src/w32/include\nelse\n  make_SOURCES += src/posixos.c\nendif\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("src/w32/include")).unwrap();
    for name in [
        "src/main.c",
        "src/w32/w32os.c",
        "src/posixos.c",
        "src/w32/include/w32err.h",
    ] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        header_libraries: strs(&[":config_headers"]),
        am_conditionals: IndexMap::from([("WINDOWSENV".to_string(), Cond::host_os(&["mingw32"]))]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let make = package
        .after
        .iter()
        .find_map(|statement| match statement {
            Statement::Rule(r) if r.name == "make" => Some(r),
            _ => None,
        })
        .unwrap();
    let squash = |text: &str| text.replace('\n', "").replace("  ", "").replace(",]", "]");
    let srcs = squash(&as_raw(&make.attrs["srcs"]).text);
    assert!(srcs.contains("\"@platforms//os:windows\": [\"src/w32/w32os.c\"]"));
    assert!(srcs.contains("\"//conditions:default\": [\"src/posixos.c\"]"));
    let includes = squash(&as_raw(&make.attrs["includes"]).text);
    assert!(includes.contains("\"@platforms//os:windows\": [\"src/w32/include\"]"));
    assert!(includes.contains("\"//conditions:default\": []"));
}

#[test]
fn test_root_relative_sources() {
    // teckit: `@top_builddir@/source/x.cpp` and `$(top_srcdir)/...` in a subdirectory's
    // `_SOURCES` and `_LDADD` name files of the tree, not generated files of the directory.
    use crate::automake::programs_tree;
    use crate::ir::strings;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = source bin\n").unwrap();
    std::fs::create_dir(root.join("source")).unwrap();
    std::fs::write(
        root.join("source/Makefile.am"),
        "noinst_LIBRARIES = libengine.a\nlibengine_a_SOURCES = @top_builddir@/source/Engine.cpp \
         $(top_srcdir)/source/Compiler.cpp\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("bin")).unwrap();
    std::fs::write(
        root.join("bin/Makefile.am"),
        "bin_PROGRAMS = teckit_compile\nteckit_compile_SOURCES = @top_builddir@/source/Sample-tools/Compile.cpp\n\
         teckit_compile_LDADD = @top_builddir@/source/libengine.a\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("source/Sample-tools")).unwrap();
    for name in [
        "source/Engine.cpp",
        "source/Compiler.cpp",
        "source/Sample-tools/Compile.cpp",
    ] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        header_libraries: strs(&[":config_headers"]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    assert_eq!(
        rules["source/engine"].attrs["srcs"],
        l(&["source/Compiler.cpp", "source/Engine.cpp"])
    );
    assert_eq!(
        rules["bin/teckit_compile"].attrs["srcs"],
        l(&["source/Sample-tools/Compile.cpp"])
    );
    assert!(
        strings(rules["bin/teckit_compile"].attrs.get("deps"))
            .unwrap()
            .contains(&":source/engine".to_string())
    );
    assert!(!notes.iter().any(|n| n.contains("generated")), "{notes:?}");
}

#[test]
fn test_automake_tree_and_programs() {
    // Programs in SUBDIRS get a cc_binary; LDADD names the library.
    use crate::makefiles::automake_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "SUBDIRS = lib src tests\nnoinst_LIBRARIES = libver.a libfoo.a\nlibver_a_SOURCES = version.c\n\
         libver_a_LIBADD = $(LIBINTL)\nlibfoo_a_SOURCES = foo.c\nbin_PROGRAMS = foo\nfoo_SOURCES = cli.c\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::write(
        root.join("lib/Makefile.am"),
        "noinst_LIBRARIES = libbar.a\nlibbar_a_SOURCES = a.c\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for name in [
        "version.c",
        "foo.c",
        "cli.c",
        "lib/a.c",
        "src/main.c",
        "src/util.c",
        "src/parse.y",
        "src/scan.l",
    ] {
        std::fs::write(root.join(name), "").unwrap();
    }
    std::fs::write(
        root.join("src/Makefile.am"),
        "bin_PROGRAMS = foo\nAM_YFLAGS = -d\nfoo_SOURCES = main.c util.c parse.y scan.l\n\
         pkgdatadir = $(datadir)/awk\nDEFPATH='\".$(PATH_SEPARATOR)$(pkgdatadir)\"'\n\
         DEFLIBPATH=\"\\\"$(pkgextensiondir)\\\"\"\n\
         DEFS = -DGAWK -DHAVE_CONFIG_H -DDEFPATH=$(DEFPATH) -DDEFLIBPATH=$(DEFLIBPATH) -DSHLIBEXT=$(SHLIBEXT) \
         -DLOCALEDIR='\"$(datadir)/locale\"' -I\"$(srcdir)/..\" -I$(top_srcdir)/lib\n\
         LDADD = ../lib/libbar.a ../libver.a $(LIBINTL) -lm\n\
         $(srcdir)/parse.c: parse.y\n\t$(YACC) -o $@ -p zz $<\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/Makefile.am"), "check_PROGRAMS = t\nt_SOURCES = t.c\n").unwrap();
    assert_eq!(
        automake_tree(root, &IndexSet::new(), &[])
            .unwrap()
            .iter()
            .map(|(d, _, _)| d.as_str())
            .collect::<Vec<_>>(),
        ["", "lib", "src"]
    );
    use crate::automake::programs_tree;

    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        tarname: "gawk".to_string(),
        literal_substs: IndexMap::from([("pkgextensiondir".to_string(), "${pkglibdir}".to_string())]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    // libfoo.a is `foo` so that the output is libfoo.a; at the top level a program takes
    // that name, so the library is `lib/foo` with the archive name as an alias. Without a
    // conflict (libver.a) there is no alias.
    assert_eq!(rules["lib/foo"].kind, "cc_library");
    assert_eq!(rules["lib/foo"].attrs["srcs"], l(&["foo.c"]));
    assert_eq!(rules["libfoo"].attrs["actual"], s(":lib/foo"));
    assert_eq!(rules["foo"].kind, "cc_binary");
    assert_eq!(rules["ver"].attrs["srcs"], l(&["version.c"]));
    // No installed headers: every dependency is an implementation detail.
    assert_eq!(
        rules["ver"].attrs["implementation_deps"],
        l(&[":config_headers", ":linkopts"])
    );
    assert!(!rules["ver"].attrs.contains_key("deps"));
    assert!(!rules["ver"].attrs.contains_key("hdrs"));
    assert_eq!(rules["lib/bar"].attrs["includes"], l(&["lib"]));
    assert_eq!(rules["src/headers"].attrs["deps"], l(&[":config_headers"]));
    assert!(!rules.contains_key("libver"));
    // yacc and lex sources become bison()/flex() rules whose outputs the program compiles;
    // the hand-written rule's -p zz carries over, -d not.
    assert_eq!(
        rules["src/bison/parse"].load_from.as_deref(),
        Some("@bison//:bison.bzl")
    );
    assert_eq!(
        rules["src/bison/parse"].attrs,
        IndexMap::from([
            ("srcs".to_string(), l(&["src/parse.y"])),
            ("outs".to_string(), l(&["src/bison/parse.c", "src/bison/parse.h"])),
            (
                "args".to_string(),
                l(&[
                    "-o",
                    "$(execpath src/bison/parse.c)",
                    "--defines=$(execpath src/bison/parse.h)",
                    "-Wnone",
                    "-p",
                    "zz",
                    "$(execpath src/parse.y)",
                ])
            ),
        ])
    );
    assert_eq!(
        rules["src/flex/scan"].attrs,
        IndexMap::from([
            ("srcs".to_string(), l(&["src/scan.l"])),
            ("outs".to_string(), l(&["src/flex/scan.c", "src/flex/scan.h"])),
            (
                "args".to_string(),
                l(&[
                    "-o",
                    "$(execpath src/flex/scan.c)",
                    "--header-file=$(execpath src/flex/scan.h)",
                    "--nowarn",
                    "$(execpath src/scan.l)",
                ])
            ),
        ])
    );
    let foo = &rules["src/foo"];
    assert_eq!(
        foo.attrs["srcs"],
        l(&[
            "src/bison/parse.c",
            "src/bison/parse.h",
            "src/flex/scan.c",
            "src/flex/scan.h",
            "src/main.c",
            "src/util.c",
        ])
    );
    assert_eq!(as_raw(&foo.attrs["copts"]).text, "NO_WARNINGS");
    // -I of CPPFLAGS and the generated grammar / scanner directories: package-relative
    // `includes` (Bazel adds both the source and the generated root of each).
    // `-I"$(srcdir)/.."` from src/ is the tree root, which a subdirectory's target reaches
    // through the repository-path headers library rather than `includes = ["."]`.
    assert_eq!(foo.attrs["includes"], l(&["lib", "src/bison", "src/flex"]));
    assert!(state.makefile_standards.is_empty());
    assert_eq!(
        foo.attrs["local_defines"],
        l(&[
            "HAVE_CONFIG_H",
            "GAWK",
            "DEFPATH=\"\\\".:/usr/local/share/awk\\\"\"",
            "DEFLIBPATH=\"\\\"/usr/local/lib/gawk\\\"\"",
            "LOCALEDIR=\"\\\"/usr/local/share/locale\\\"\"",
        ])
    );
    assert!(notes.iter().any(|n| n.contains("SHLIBEXT") && n.contains("left out")));
    assert_eq!(
        foo.attrs["deps"],
        l(&[":lib/bar", ":linkopts", ":src/headers", ":top_srcdir_headers", ":ver"])
    );
    assert_eq!(rules["top_srcdir_headers"].attrs["strip_include_prefix"], s("/"));
    assert_eq!(foo.attrs["linkopts"], l(&["-lm"]));
    assert_eq!(rules["linkopts"].attrs["vars"], l(&["LIBINTL"]));
}

#[test]
fn test_shared_libraries_and_aliases() {
    // Installed libtool libraries get a cc_shared_library; subdirectory targets a root alias.
    // A library whose LDFLAGS lack `-no-undefined` may reference symbols its users provide, as
    // libtool allows: its shared library links with `-undefined dynamic_lookup` on macOS and is
    // not built on Windows; one with `-no-undefined` carries neither.
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = lib src ext\n").unwrap();
    for (sub, text) in [
        (
            "lib",
            "lib_LTLIBRARIES = libbar.la libwhole.la\nlibbar_la_SOURCES = a.c\n\
             libwhole_la_SOURCES = w.c\nlibwhole_la_LDFLAGS = -version-info 1:0:0 -no-undefined\n",
        ),
        ("src", "bin_PROGRAMS = foo\nfoo_SOURCES = main.c\n"),
        (
            "ext",
            "pkgext_LTLIBRARIES = plug.la\nplug_la_SOURCES = p.c\nplug_la_LDFLAGS = -module\n\
             noinst_LTLIBRARIES = libhelper.la\nlibhelper_la_SOURCES = h.c\n",
        ),
    ] {
        std::fs::create_dir(root.join(sub)).unwrap();
        std::fs::write(root.join(sub).join("Makefile.am"), text).unwrap();
    }
    for name in ["lib/a.c", "lib/w.c", "src/main.c", "ext/p.c", "ext/h.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = <ProjectState as Default>::default();
    programs_tree(
        &mut package,
        root,
        &mut Decisions::default(),
        &mut state,
        &mut Vec::new(),
    )
    .unwrap();
    let rules = rules_by_name(&package);
    let shared = &rules["lib/bar_shared"];
    assert_eq!(shared.kind, "cc_shared_library");
    assert_eq!(shared.attrs["deps"], l(&[":lib/bar"]));
    assert!(
        as_raw(&shared.attrs["user_link_flags"])
            .text
            .contains("\"@platforms//os:macos\": [\"-Wl,-undefined,dynamic_lookup\"]")
    );
    assert!(
        as_raw(&shared.attrs["target_compatible_with"])
            .text
            .contains("\"@platforms//os:windows\": [\"@platforms//:incompatible\"]")
    );
    let whole = &rules["lib/whole_shared"];
    assert!(!whole.attrs.contains_key("user_link_flags") && !whole.attrs.contains_key("target_compatible_with"));
    assert!(
        as_raw(&shared.attrs["shared_lib_name"])
            .text
            .contains("\"lib/libbar.dylib\"")
    );
    assert!(
        as_raw(&shared.attrs["shared_lib_name"])
            .text
            .contains("\"@platforms//os:windows\": \"lib/bar.dll\"")
    );
    assert!(
        as_raw(&rules["ext/plug_shared"].attrs["shared_lib_name"])
            .text
            .contains("\"ext/plug.so\"")
    );
    assert!(!rules.contains_key("ext/helper_shared")); // noinst_: a convenience library
    assert_eq!(rules["foo"].attrs["actual"], s(":src/foo"));
    assert_eq!(rules["bar"].attrs["actual"], s(":lib/bar"));
    assert_eq!(rules["plug"].attrs["actual"], s(":ext/plug"));
    assert!(!rules.contains_key("headers"));
}

#[test]
fn test_project_decisions() {
    // What a Makefile.am leaves to the user: conditional library sources, files no translatable
    // recipe writes, -D values only configure knows, odd LDADD items.
    use crate::automake::programs_tree;
    use crate::ir::strings;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("Makefile.am"), "SUBDIRS = lib src\n").unwrap();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::write(
        root.join("lib/Makefile.am"),
        "noinst_LIBRARIES = libbar.a\nlibbar_a_SOURCES = a.c\nif WITH_X\nlibbar_a_SOURCES += x.c\nendif\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/Makefile.am"),
        "bin_PROGRAMS = foo\nfoo_SOURCES = main.c gen.c\nBUILT_SOURCES = tab.h\n\
         DEFS = -DSHLIBEXT=$(SHLIBEXT) -DHAVE_CONFIG_H -std=gnu99\nLDADD = ../lib/libbar.a ../other/libz.a\n\
         gen.c: gen.sh\n\t./gen.sh > $@\n",
    )
    .unwrap();
    for name in ["lib/a.c", "lib/x.c", "src/main.c", "src/gen.sh"] {
        std::fs::write(root.join(name), "").unwrap();
    }

    let mut states: Vec<ProjectState> = Vec::new();
    let mut convert = |decided: &mut Decisions| -> (Package, IndexMap<String, Rule>, Vec<String>) {
        let mut package = Package::new("", "");
        let mut state = ProjectState {
            config_targets: strs(&["config"]),
            header_libraries: strs(&[":config_headers"]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        programs_tree(&mut package, root, decided, &mut state, &mut notes).unwrap();
        states.push(state);
        let rules = rules_by_name(&package);
        (package, rules, notes)
    };

    let mut asked = Decisions::default();
    let (_package, rules, _notes) = convert(&mut asked);
    let mut pending: Vec<&String> = asked.pending.keys().collect();
    pending.sort();
    assert_eq!(
        pending,
        [
            "am_conditional:WITH_X",
            "cppflag:src:SHLIBEXT",
            "generated:src/gen.c",
            "generated:src/tab.h",
            "link:src/foo:../other/libz.a",
        ]
    );
    // lib/ has no header that is not installed: no private headers library.
    assert_eq!(rules["lib/bar"].attrs["srcs"], l(&["lib/a.c"]));
    assert!(!rules.contains_key("lib/bar_private_headers"));
    assert_eq!(rules["src/foo"].attrs["srcs"], l(&["src/main.c"])); // gen.c, tab.h: undecided, left out
    assert_eq!(rules["src/foo"].attrs["local_defines"], l(&["HAVE_CONFIG_H"]));
    assert_eq!(rules["src/foo"].attrs["deps"], l(&[":lib/bar", ":src/headers"]));

    let mut decided = decisions(
        "DECISIONS = {\n\
         \x20   \"am_conditional:WITH_X\": ALWAYS,\n\
         \x20   \"cppflag:src:SHLIBEXT\": \"\\\"so\\\"\",\n\
         \x20   \"generated:src/gen.c\": genrule(name = \"gen_c\", srcs = [\"src/gen.sh\"], outs = [\"src/gen.c\"], cmd = \"sh $< > $@\"),\n\
         \x20   \"generated:src/tab.h\": IGNORE,\n\
         \x20   \"link:src/foo:../other/libz.a\": \"@other//:z\",\n\
         }",
    );
    let (package, rules, _notes) = convert(&mut decided);
    assert!(
        strings(rules["lib/bar"].attrs.get("srcs"))
            .unwrap()
            .contains(&"lib/x.c".to_string())
    ); // the decided source
    assert_eq!(rules["src/foo"].attrs["srcs"], l(&["src/gen.c", "src/main.c"]));
    assert_eq!(
        rules["src/foo"].attrs["local_defines"],
        l(&["HAVE_CONFIG_H", "SHLIBEXT=\"\\\"so\\\"\""])
    );
    // A `-std=` of the Makefile's flags is not pinned on the target: it is recorded, and the
    // main target checks for it (_require_standards).
    assert_eq!(as_raw(&rules["src/foo"].attrs["copts"]).text, "NO_WARNINGS");
    assert!(!rules["src/foo"].attrs.contains_key("conlyopts"));
    assert_eq!(
        states.last().unwrap().makefile_standards,
        IndexMap::from([("C".to_string(), "gnu99".to_string())])
    );
    assert_eq!(
        rules["src/foo"].attrs["deps"],
        l(&[":lib/bar", ":src/headers", "@other//:z"])
    );
    assert!(package.after.iter().any(|statement| matches!(
        statement,
        Statement::Raw(raw) if raw.text.starts_with("genrule(")
    )));
    assert!(decided.pending.is_empty());
}

#[test]
fn test_written_sources() {
    // A source a Makefile.am writes with printf becomes a write_file, through an
    // autoconf_hdr(mode = "subst") when it carries configure's values.
    use crate::automake::programs_tree;
    use crate::sources::written_content;

    assert_eq!(
        written_content(&strs(&[
            "$(AM_V_GEN)rm -f $@",
            "printf 'a\\n' > $@t",
            "printf 'v = \"$(PACKAGE_VERSION)\";\\n' >> $@t",
            "mv $@t $@",
        ])),
        Some(strs(&["a", "v = @PACKAGE_VERSION@;", ""]))
    );
    assert_eq!(written_content(&strs(&["sed 's/x/y/' < $< > $@"])), None);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "noinst_LIBRARIES = libver.a\nnodist_libver_a_SOURCES = version.c version.h\n\
         version.c: Makefile\n\tprintf '#include \"version.h\"\\n' > $@t\n\
         \tprintf 'char const *Version = \"$(PACKAGE_VERSION)\";\\n' >> $@t\n\tmv $@t $@\n\
         version.h: Makefile\n\tprintf 'extern char const *Version;\\n' > $@t\n\tmv $@t $@\n",
    )
    .unwrap();
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    assert_eq!(rules["version_c_in"].kind, "write_file");
    assert_eq!(
        rules["version_c_in"].attrs["content"],
        l(&["#include \"version.h\"", "char const *Version = @PACKAGE_VERSION@;", ""])
    );
    assert_eq!(
        rules["version_c"].attrs,
        IndexMap::from([
            ("out".to_string(), s("version.c")),
            ("mode".to_string(), s("subst")),
            ("template".to_string(), s("version.c.in")),
            ("deps".to_string(), l(&[":autoconf"])),
        ])
    );
    assert_eq!(rules["version_h"].kind, "write_file");
    assert_eq!(
        rules["version_h"].attrs["content"],
        l(&["extern char const *Version;", ""])
    );
    assert_eq!(rules["ver"].attrs["srcs"], l(&["version.c", "version.h"]));
    assert_eq!(notes, Vec::<String>::new());
}

#[test]
fn test_template_indicators() {
    // The @GNULIB_X@ a wrapper template reads, for the ones no port defaults.
    use crate::gnulib_lib::template_indicators;

    let tmp = tempfile::tempdir().unwrap();
    let template = tmp.path().join("stdio.in.h");
    std::fs::write(
        &template,
        "#if @GNULIB_VAPRINTF@\n#endif\n#if @GNULIB_PRINTF@ || @HAVE_DECL_X@\n",
    )
    .unwrap();
    assert_eq!(
        template_indicators(&[template, tmp.path().join("missing.in.h")]).unwrap(),
        set(&["GNULIB_VAPRINTF", "GNULIB_PRINTF"])
            .into_iter()
            .collect::<std::collections::BTreeSet<String>>()
    );
}

#[test]
fn test_literal_sed_substs() {
    // gnulib.mk's `@''GUARD_PREFIX''@|GL` is a literal, not a configure variable.
    use crate::gnulib_lib::literal_sed_substs;

    let text = "\t  -e 's|@''GUARD_PREFIX''@|GL|g' \\\n\t  -e 's|@''HAVE_STDDEF_H''@|$(HAVE_STDDEF_H)|g' \\\n\
                \t  -e 's|@''GUARD_PREFIX''@|GL|g'\n";
    assert_eq!(
        literal_sed_substs(text),
        IndexMap::from([("GUARD_PREFIX".to_string(), "GL".to_string())])
    );
}

#[test]
fn test_tool_modules() {
    // Parsers and scanners bring the BCR bison / flex modules, nothing else.
    use crate::modulebazel::{ModuleBazelOptions, module_bazel};

    let tools = |names: &[&str]| ModuleBazelOptions {
        tools: strs(names),
        ..ModuleBazelOptions::default()
    };
    let module = module_bazel("GNU awk", "5.4.0", "0.26.0", None, false, &tools(&["bison"]));
    assert!(
        module.contains("bazel_dep(name = \"bison\", version = \"3.8.2.bcr.11\")"),
        "{module}"
    );
    assert!(!module.contains("name = \"flex\""));
    assert!(!module.contains("rules_bison"));
    assert!(!module.contains("register_toolchains"));
    assert!(
        module_bazel("x", "1", "0.26.0", None, false, &tools(&["bison", "flex"]))
            .contains("bazel_dep(name = \"flex\", version = \"2.6.4.bcr.8\")")
    );
}

// ---- list_append_words: probe actions that only append to a shell list ----

#[test]
fn test_gl_add_prog_body() {
    let action = "{\n\
                  \x20         if test -z \"$optional_bin_progs\"; then\n\
                  \x20           optional_bin_progs=hostid\n\
                  \x20         else\n\
                  \x20           optional_bin_progs=\"$optional_bin_progs hostid\"\n\
                  \x20         fi\n\
                  \x20       }";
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
fn test_wrapper_header_appended_input() {
    // gnulib's assert.h is assembled from assert.in.h and then verify.h through a sed: the
    // second file becomes an autoconf_hdr rendering it with the sed as substitutions, spliced
    // into the wrapper at the template's closing comment through GNULIB_COND_HDR_INLINES.
    use crate::gnulibmk::parse as parse_mk;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::write(
        root.join("lib/assert.in.h"),
        "#@INCLUDE_NEXT@ @NEXT_ASSERT_H@\n\n/* The definition of static_assert is copied here.  */\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/verify.h"),
        "#ifndef _GL_VERIFY_H\n#define _GL_VERIFY_H\n#ifdef _GL_STATIC_ASSERT_H\n\
         # define _Static_assert(...) _GL_VERIFY (__VA_ARGS__, \"failed\", -)\n#endif\n\
         template <int w> struct _gl_verify_type {};\n\
         /* @assert.h omit start@  */\n#define verify(R) _GL_VERIFY (R, \"verify\", -)\n\
         /* @assert.h omit end@  */\n#endif\n",
    )
    .unwrap();
    std::fs::write(root.join("lib/alloca.in.h"), "#if @HAVE_ALLOCA_H@\n#endif\n").unwrap();
    let mk_text = "noinst_LIBRARIES += libgnu.a\n\
                   libgnu_a_SOURCES = x.c\n\
                   if GL_GENERATE_ALLOCA_H\n\
                   alloca.h: alloca.in.h $(top_builddir)/config.status\n\
                   \t$(gl_V_at)$(SED_HEADER_STDOUT) -e 's|@''HAVE_ALLOCA_H''@|$(HAVE_ALLOCA_H)|g' $(srcdir)/alloca.in.h > $@-t\n\
                   \t$(AM_V_at)mv $@-t $@\n\
                   endif\n\
                   if GL_GENERATE_ASSERT_H\n\
                   assert.h: assert.in.h verify.h $(top_builddir)/config.status\n\
                   \t$(gl_V_at){ $(SED_HEADER_STDOUT) \\\n\
                   \t      -e 's|@''NEXT_ASSERT_H''@|$(NEXT_ASSERT_H)|g' \\\n\
                   \t      < $(srcdir)/assert.in.h && \\\n\
                   \t  sed -e '/@assert.h omit start@/,/@assert.h omit end@/d' \\\n\
                   \t      -e 's|_gl_verify|_gl_static_assert|g' \\\n\
                   \t      -e 's|_GL_VERIFY|_GL_STATIC_ASSERT|g' \\\n\
                   \t      -e 's|_GL\\(_STATIC_ASSERT_H\\)|_GL_M4\\1|g' \\\n\
                   \t      < $(srcdir)/verify.h; \\\n\
                   \t} > $@-t\n\
                   \t$(AM_V_at)mv $@-t $@\n\
                   endif\n";
    let mk = parse_mk(mk_text);
    assert_eq!(
        mk.headers
            .iter()
            .map(|h| (h.out.as_str(), h.extra_inputs.clone()))
            .collect::<Vec<_>>(),
        [("alloca.h", vec![]), ("assert.h", strs(&["verify.h"]))]
    );

    use crate::gnulib_lib::wrapper_header_rules;

    let render = |mk_text: &str| -> (Package, Vec<String>) {
        let mut package = Package::new("", "");
        let mut notes: Vec<String> = Vec::new();
        wrapper_header_rules(
            &mut package,
            &parse_mk(mk_text),
            &root.join("lib/gnulib.mk"),
            root,
            "lib/",
            "gnu",
            "GNU",
            &mut <ProjectState as Default>::default(),
            &mut notes,
        )
        .unwrap();
        (package, notes)
    };

    let (package, notes) = render(mk_text);
    assert_eq!(notes, Vec::<String>::new());
    let rules = rules_by_name(&package);
    let half = &rules["lib_assert_h_verify"];
    assert_eq!(half.kind, "autoconf_hdr");
    let substitutions: IndexMap<String, AttrValue> = [
        ("#define _GL_VERIFY_H", "#define _GL_M4_STATIC_ASSERT_H"),
        ("#ifndef _GL_VERIFY_H", "#ifndef _GL_M4_STATIC_ASSERT_H"),
        ("/* @assert.h omit end@  */", "#endif /* @assert.h omit end@  */"),
        ("/* @assert.h omit start@  */", "#if 0 /* @assert.h omit start@  */"),
        ("_GL_STATIC_ASSERT_H", "_GL_M4_STATIC_ASSERT_H"),
        ("_GL_VERIFY", "_GL_STATIC_ASSERT"),
        ("_gl_verify", "_gl_static_assert"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), s(v)))
    .collect();
    assert_eq!(
        half.attrs,
        IndexMap::from([
            ("out".to_string(), s("_gnulib_cond/assert-verify.h")),
            ("mode".to_string(), s("subst")),
            ("substitutions".to_string(), AttrValue::Dict(substitutions)),
            ("template".to_string(), s("lib/verify.h")),
            ("deps".to_string(), l(&[":autoconf"])),
        ])
    );
    let inlines = package
        .after
        .iter()
        .find_map(|statement| match statement {
            Statement::Assign(a) if a.name == "GNULIB_COND_HDR_INLINES" => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        inlines.value,
        AttrValue::Dict(IndexMap::from([(
            "assert".to_string(),
            AttrValue::Dict(IndexMap::from([(
                "/* The definition of static_assert is copied here.  */".to_string(),
                s(":lib_assert_h_verify")
            )]))
        )]))
    );
    let comprehension_at = package
        .after
        .iter()
        .position(|statement| matches!(statement, Statement::Raw(raw) if raw.text.contains("_h_processed")))
        .unwrap();
    let Statement::Raw(comprehension) = &package.after[comprehension_at] else {
        unreachable!()
    };
    assert!(
        comprehension
            .text
            .contains("inlines = GNULIB_COND_HDR_INLINES.get(stem, {}),")
    );
    // The half is a rule of its own, before the comprehension that splices it.
    let half_at = package
        .after
        .iter()
        .position(|statement| matches!(statement, Statement::Rule(r) if r == half))
        .unwrap();
    assert!(half_at < comprehension_at);

    // A non-recursive gnulib.mk reads the inputs as `$(top_srcdir)/lib/verify.h`.
    let (package, _notes) = render(&mk_text.replace("$(srcdir)/verify.h", "$(top_srcdir)/lib/verify.h"));
    assert_eq!(
        rules_by_name(&package)["lib_assert_h_verify"].attrs["template"],
        s("lib/verify.h")
    );

    // A recipe that is not a sed (cat) is noted and the wrapper keeps the template alone.
    let (package, notes) = render(&mk_text.replace("sed -e '/@assert.h omit start@/,/@assert.h omit end@/d'", "cat"));
    assert_eq!(
        notes,
        ["lib/assert.h: also assembled from lib/verify.h, left out: its recipe is not a sed the converter follows"]
    );
    assert!(!rules_by_name(&package).contains_key("lib_assert_h_verify"));
    assert!(!package.after.iter().any(|statement| matches!(
        statement,
        Statement::Assign(a) if a.name == "GNULIB_COND_HDR_INLINES"
    )));
}

#[test]
fn test_option_flag_steps_aside_for_a_hand_target() {
    // flex: BUILD.bazel keeps an alias `libfl` (the archive's old label) while configure.ac has
    // --enable-libfl.  The bool_flag takes the name `libfl_option`, as it does beside a
    // generated target of that name (libpcap's `pcap`), and the config_setting keeps
    // `libfl_enabled`; the flag under the alias's name would be dropped as replaced and the
    // setting would read the alias as a flag (a dependency cycle).
    use crate::project::option_rules;

    let rules_of = |package: &Package, state: &mut ProjectState| -> IndexMap<String, Rule> {
        option_rules(package, state)
            .into_iter()
            .filter_map(|statement| match statement {
                Statement::Rule(rule) => Some((rule.name.clone(), rule)),
                _ => None,
            })
            .collect()
    };
    let flag_values = |label: &str| AttrValue::Dict(IndexMap::from([(label.to_string(), s("True"))]));

    let mut state = <ProjectState as Default>::default();
    state.flags.insert(
        "libfl".to_string(),
        FlagInfo {
            macro_: "AC_ARG_ENABLE".to_string(),
            option: "libfl".to_string(),
            help: "build libfl".to_string(),
            default: true,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        },
    );
    state
        .option_settings
        .insert(":libfl_enabled".to_string(), ("libfl".to_string(), "yes".to_string()));
    let mut package = Package::new("", "");
    package.after.push(Statement::Raw(Raw::new(
        "cc_library(name = \"src/fl\", target_compatible_with = select({\":libfl_enabled\": []}))",
    )));
    let rules = rules_of(&package, &mut state);
    assert_eq!(rules["libfl"].kind, "bool_flag");
    assert_eq!(rules["libfl_enabled"].attrs["flag_values"], flag_values(":libfl"));
    state.hand_targets.insert("libfl".to_string(), "alias".to_string());
    let rules = rules_of(&package, &mut state);
    assert!(!rules.contains_key("libfl"));
    assert_eq!(rules["libfl_option"].kind, "bool_flag");
    assert_eq!(
        rules["libfl_option"].attrs["build_setting_default"],
        AttrValue::Bool(true)
    );
    assert_eq!(
        rules["libfl_enabled"].attrs["flag_values"],
        flag_values(":libfl_option")
    );
    // A flag BUILD.bazel declares itself (libssh2's `crypto` string_flag) replaces the
    // generated one: the name stays, and the replacement step drops the generated flag.
    state.hand_targets.insert("libfl".to_string(), "bool_flag".to_string());
    let rules = rules_of(&package, &mut state);
    assert_eq!(rules["libfl"].kind, "bool_flag");
    assert_eq!(rules["libfl_enabled"].attrs["flag_values"], flag_values(":libfl"));
}

#[test]
fn test_options_without_a_flag_are_listed() {
    use crate::project::undeclared_options_note;

    let flag = |macro_: &str, option: &str| FlagInfo {
        macro_: macro_.to_string(),
        option: option.to_string(),
        help: String::new(),
        default: false,
        build_default: None,
        takes_value: false,
        value_default: String::new(),
    };
    let mut state = <ProjectState as Default>::default();
    assert_eq!(undeclared_options_note(&state), None);
    state
        .flags
        .insert("threads".to_string(), flag("AC_ARG_ENABLE", "threads"));
    state
        .flags
        .insert("openssl".to_string(), flag("AC_ARG_WITH", "openssl"));
    state.flags.insert("aes".to_string(), flag("AC_ARG_ENABLE", "aes"));
    state.option_names = vec!["aes".to_string()];
    assert_eq!(
        undeclared_options_note(&state).as_deref(),
        Some(
            "options without a flag (no select() in the output keys on them): --enable-threads \
             (`:threads_enabled`), --with-openssl (`:openssl_enabled`). A decision or the hand-written \
             BUILD.bazel that names an option's setting in a select() declares its flag"
        )
    );
    state
        .option_names
        .extend(["threads".to_string(), "openssl".to_string()]);
    assert_eq!(undeclared_options_note(&state), None);
}

/// An AC_MSG_ERROR the options alone decide becomes a check that fails in the same
/// combinations, with the script's message.
#[test]
fn test_error_decided_by_options_alone_fails_the_build() {
    use crate::translate::probes::ERROR_SETTING_PREFIX;

    let flag = |option: &str, default: bool| FlagInfo {
        macro_: "AC_ARG_ENABLE".to_string(),
        option: option.to_string(),
        help: String::new(),
        default,
        build_default: None,
        takes_value: false,
        value_default: String::new(),
    };
    let message = "SSL not found, run configure --disable-tls";
    let mut translator = Translator::new(
        parse(&strs(&["#! /bin/sh"])),
        Some(index()),
        &set(&["configure.ac"]),
        &sources(&[(
            "configure.ac",
            "AC_MSG_ERROR([SSL not found, run configure --disable-tls])\n",
        )]),
        Options::default(),
        Some(<ProjectState as Default>::default()),
        Some(Decisions::default()),
    );
    let state = must(translator.project.as_mut());
    state.flags.insert("ssl".to_string(), flag("ssl", true));
    state.flags.insert("tls".to_string(), flag("tls", true));
    // `--disable-ssl` without `--disable-tls`: a `Flag` atom is the option being given at all.
    let disabled = |name: &str| Cond::And {
        conds: vec![Cond::flag(name), Cond::flag_value(name, "no")],
    };
    let guard = Cond::And {
        conds: vec![
            disabled("ssl"),
            Cond::Not {
                cond: Box::new(disabled("tls")),
            },
        ],
    };
    let mut target = Target::new("autoconf");
    assert!(translator.option_abort(&guard, message, &mut target));
    let family = format!(":{ERROR_SETTING_PREFIX}1");
    let arms = &target.selects[&family];
    assert_eq!(
        arms.keys().collect::<Vec<_>>(),
        vec![":configure_error_1_1", "//conditions:default"]
    );
    let calls = as_calls(&arms[":configure_error_1_1"]);
    assert_eq!(calls[0].fn_name, "checks.AC_TRY_COMPILE");
    assert_eq!(calls[0].kw("error"), Some(&s(message)));
    assert!(arms["//conditions:default"].is_empty());
    let state = must(translator.project.as_ref());
    assert_eq!(
        state.error_settings["configure_error_1_1"],
        IndexMap::from([("ssl".to_string(), false), ("tls".to_string(), true)])
    );

    // A message a macro wrote for the script is not the script's own error.
    let mut other = Target::new("other");
    assert!(!translator.option_abort(&guard, "Package requirements (ssl) were not met", &mut other));
    // Something besides the options decides.
    let mixed = Cond::And {
        conds: vec![guard.clone(), Cond::truthy("ac_cv_header_ssl_h")],
    };
    assert!(!translator.option_abort(&mixed, message, &mut other));
    // An option that takes a value has more states than a bool_flag.
    must(translator.project.as_mut()).flags["tls"].takes_value = true;
    assert!(!translator.option_abort(&guard, message, &mut other));
    assert!(other.selects.is_empty());

    // The combination is one of flags the build has: with `ssl` keyed on by nothing else, the
    // arm goes and the report says so.
    use crate::project::{option_errors, option_rules};
    let mut state = translator.project.take().unwrap();
    must(state.flags.get_mut("tls")).takes_value = false;
    let mut package = Package::new("", "");
    target.arm(":tls_enabled", None);
    package.targets.push(target);
    let mut kept = state.clone();
    kept.option_names = vec!["ssl".to_string(), "tls".to_string()];
    let mut both = package.clone();
    assert_eq!(
        option_errors(&mut both, &kept),
        vec![format!(
            "AC_MSG_ERROR({message}): decided by --enable-ssl, --enable-tls alone; the build fails with the \
             message in the same combinations"
        )]
    );
    assert!(both.targets[0].selects.contains_key(&family));
    option_rules(&package, &mut state);
    assert!(state.error_settings.is_empty());
    assert_eq!(
        option_errors(&mut package, &state),
        vec![format!(
            "AC_MSG_ERROR({message}): decided by configure options alone, not all of them flags of the build; \
             not modeled"
        )]
    );
    assert!(!package.targets[0].selects.contains_key(&family));
}

#[test]
fn test_flag_decision_flips_the_generated_default_only() {
    // gawk's `flag:mpfr: False` on an option configure turns on by default: the bool_flag's
    // default flips, while the arms keep reading configure's own default, so the option still
    // gates the MPFR deps and checks (with the decision taken as configure's default, every
    // invocation agreed and the selects collapsed to unconditional deps).
    use crate::project::option_rules;

    let mut state = <ProjectState as Default>::default();
    state.flags.insert(
        "mpfr".to_string(),
        FlagInfo {
            macro_: "AC_ARG_ENABLE".to_string(),
            option: "mpfr".to_string(),
            help: String::new(),
            default: true,
            build_default: Some(false),
            takes_value: false,
            value_default: String::new(),
        },
    );
    assert!(state.default("mpfr")); // what lower.flag_arms splits on
    state
        .option_settings
        .insert(":mpfr_enabled".to_string(), ("mpfr".to_string(), "yes".to_string()));
    let mut package = Package::new("", "");
    package.after.push(Statement::Raw(Raw::new(
        "cc_library(name = \"x\", deps = select({\":mpfr_enabled\": [\"@mpfr\"]}))",
    )));
    let rules: IndexMap<String, Rule> = option_rules(&package, &mut state)
        .into_iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule)),
            _ => None,
        })
        .collect();
    assert_eq!(rules["mpfr"].attrs["build_setting_default"], AttrValue::Bool(false));
    assert_eq!(
        rules["mpfr_enabled"].attrs["flag_values"],
        AttrValue::Dict(IndexMap::from([(":mpfr".to_string(), s("True"))]))
    );
}

#[test]
fn test_string_flag_starts_in_the_state_of_the_option_not_given() {
    // BIND's `--with-eddsa` (`with_eddsa="auto"` when not given, then `case "$with_eddsa" in
    // yes|all) ... no) ... *)`): nothing compares the option against `auto`, so no setting matches
    // the word.  The option is on by default and its `yes` arm is the option not given: the flag
    // starts there, not in the default arm (`--without-eddsa`).  `--with-openssl` is compared
    // against `auto` and keeps the word.
    use crate::project::option_rules;

    let mut state = <ProjectState as Default>::default();
    for name in ["eddsa", "openssl"] {
        state.flags.insert(
            name.to_string(),
            FlagInfo {
                macro_: "AC_ARG_WITH".to_string(),
                option: name.to_string(),
                help: String::new(),
                default: true,
                build_default: None,
                takes_value: false,
                value_default: String::new(),
            },
        );
        state.flag_defaults.insert(name.to_string(), "auto".to_string());
        state
            .option_settings
            .insert(format!(":{name}_enabled"), (name.to_string(), "yes".to_string()));
    }
    state
        .option_settings
        .insert(":eddsa_all".to_string(), ("eddsa".to_string(), "all".to_string()));
    state
        .option_settings
        .insert(":openssl_auto".to_string(), ("openssl".to_string(), "auto".to_string()));
    for (name, value) in [("eddsa", "all"), ("openssl", "auto")] {
        state
            .flag_values
            .entry(name.to_string())
            .or_default()
            .insert(value.to_string());
    }
    let mut package = Package::new("", "");
    package.after.push(Statement::Raw(Raw::new(
        "cc_library(name = \"x\", deps = select({\":eddsa_all\": [], \":eddsa_enabled\": [], \":openssl_auto\": [], \":openssl_enabled\": []}))",
    )));
    let rules: IndexMap<String, Rule> = option_rules(&package, &mut state)
        .into_iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule)),
            _ => None,
        })
        .collect();
    assert_eq!(rules["eddsa"].kind, "string_flag");
    assert_eq!(rules["eddsa"].attrs["build_setting_default"], s("yes"));
    assert_eq!(
        rules["eddsa"].attrs["values"],
        AttrValue::strings(["all", "no", "yes"].map(String::from))
    );
    assert_eq!(rules["openssl"].attrs["build_setting_default"], s("auto"));
}

#[test]
fn test_sub_configure_shares_the_root_option() {
    // gawk's extension/configure.ac runs the same MPFR macro as the root: the sub-package keys
    // on the root's `//:mpfr_enabled` and declares no flag of its own, so one `--//:mpfr`
    // switches the whole module; its other options stay its own.
    use crate::project::option_rules;

    let mut state = ProjectState {
        package_path: "extension".to_string(),
        shared_options: set(&["mpfr"]),
        ..<ProjectState as Default>::default()
    };
    let flag = |macro_: &str, option: &str| FlagInfo {
        macro_: macro_.to_string(),
        option: option.to_string(),
        help: String::new(),
        default: true,
        build_default: None,
        takes_value: false,
        value_default: String::new(),
    };
    state.flags.insert("mpfr".to_string(), flag("AC_ARG_WITH", "mpfr"));
    state.flags.insert("pma".to_string(), flag("AC_ARG_ENABLE", "pma"));
    assert_eq!(state.label("mpfr", "yes"), "//:mpfr_enabled");
    assert_eq!(state.label("pma", "yes"), ":pma_enabled");
    let mut package = Package::new("extension", "");
    package.after.push(Statement::Raw(Raw::new(
        "cc_library(name = \"x\", deps = select({\"//:mpfr_enabled\": [\"@mpfr\"], \":pma_enabled\": []}))",
    )));
    let rules: IndexMap<String, Rule> = option_rules(&package, &mut state)
        .into_iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule)),
            _ => None,
        })
        .collect();
    assert!(!rules.contains_key("mpfr") && !rules.contains_key("mpfr_enabled"));
    assert_eq!(rules["pma"].kind, "bool_flag");
}

#[test]
fn test_value_option_becomes_a_string_flag_and_a_template_variable() {
    // ppp: `AS_IF([test -n "$with_runtime_dir"], [PPPD_RUNTIME_DIR="$with_runtime_dir"],
    // [PPPD_RUNTIME_DIR="${runstatedir}/pppd"])`.  The variable takes the option's value: a
    // string_flag named after the option with configure's default at the install directories'
    // defaults, no bool flag, and the variable a build setting of the main target.  A `-D` of
    // the variable reads the make variable, and the owner lists the main target in
    // `toolchains`.
    use crate::install_dirs::expand_install_dirs;

    let optval = Value::reference(&format!("{}runtime_dir", df::OPTVAL_PREFIX));
    let given = Cond::flag("runtime_dir");
    let assignment = |cond: Cond, value: Value, text: &str| df::Assignment {
        cond,
        value,
        text: text.to_string(),
    };
    let decided = vec![
        assignment(given.clone(), optval.clone(), "PPPD_RUNTIME_DIR=\"$with_runtime_dir\""),
        assignment(
            df::neg(given.clone()),
            Value::lit("${runstatedir}/pppd"),
            "PPPD_RUNTIME_DIR=\"${runstatedir}/pppd\"",
        ),
    ];
    let parts = value_option_parts(&decided);
    assert!(parts.is_some());
    let (name, rest) = parts.unwrap();
    assert_eq!(name, "runtime_dir");
    assert_eq!(
        rest.iter().map(|d| d.text.as_str()).collect::<Vec<_>>(),
        [decided[1].text.as_str()]
    );
    // Not that shape: the given arm assigns something else, or a platform is mixed in.
    assert_eq!(
        value_option_parts(&[assignment(given.clone(), Value::lit("yes"), ""), decided[1].clone()]),
        None
    );
    assert_eq!(
        value_option_parts(&[
            assignment(
                df::conj([given.clone(), Cond::host_os(&["linux*"])]),
                optval.clone(),
                ""
            ),
            decided[1].clone(),
        ]),
        None
    );
    assert_eq!(
        expand_install_dirs("${runstatedir}/pppd", None),
        "/usr/local/var/run/pppd"
    );
    assert_eq!(
        expand_install_dirs(
            "${libdir}/pppd/$VERSION",
            Some(&IndexMap::from([("VERSION".to_string(), "2.5.2".to_string())]))
        ),
        "/usr/local/lib/pppd/2.5.2"
    );
    assert_eq!(
        expand_install_dirs(
            "$(datadir)/$(PACKAGE)/x",
            Some(&IndexMap::from([("PACKAGE".to_string(), "ppp".to_string())]))
        ),
        "/usr/local/share/ppp/x"
    );
    assert_eq!(expand_install_dirs("${unknown}/y", None), "${unknown}/y");

    use crate::automake::template_var_toolchains;
    use crate::gnulibmk;
    use crate::project::option_rules;
    use crate::sources::preprocessor_flags;

    let mut state = <ProjectState as Default>::default();
    state.flags.insert(
        "runtime_dir".to_string(),
        FlagInfo {
            macro_: "AC_ARG_WITH".to_string(),
            option: "runtime-dir".to_string(),
            help: String::new(),
            default: false,
            build_default: None,
            takes_value: true,
            value_default: "/usr/local/var/run/pppd".to_string(),
        },
    );
    state.flags.insert(
        "pma".to_string(),
        FlagInfo {
            macro_: "AC_ARG_ENABLE".to_string(),
            option: "pma".to_string(),
            help: String::new(),
            default: true,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        },
    );
    state
        .option_settings
        .insert(":pma_enabled".to_string(), ("pma".to_string(), "yes".to_string()));
    let mut package = Package::new("", "");
    package.after.push(Statement::Raw(Raw::new(
        "cc_library(name = \"x\", deps = select({\":pma_enabled\": []}))",
    )));
    let rules: IndexMap<String, Rule> = option_rules(&package, &mut state)
        .into_iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule)),
            _ => None,
        })
        .collect();
    assert_eq!(rules["runtime_dir"].kind, "string_flag");
    assert_eq!(
        rules["runtime_dir"].attrs["build_setting_default"],
        s("/usr/local/var/run/pppd")
    );
    assert!(!rules["runtime_dir"].attrs.contains_key("values"));
    assert!(!rules.contains_key("runtime_dir_enabled"));
    assert_eq!(rules["pma"].kind, "bool_flag");

    // The Makefile's `-DPPPD_RUNTIME_DIR='"@PPPD_RUNTIME_DIR@"'`: the make variable, escaped
    // as a C string, and no cppflag decision asked.
    state.template_vars = IndexMap::from([("PPPD_RUNTIME_DIR".to_string(), "runtime_dir".to_string())]);
    let mk =
        gnulibmk::parse("pppd_CPPFLAGS = -DPPPD_RUNTIME_DIR='\"@PPPD_RUNTIME_DIR@\"' -DPPPD_VERSION='\"@VERSION@\"'\n");
    let mut asked = Decisions::default();
    let (defines, ..) = preprocessor_flags(&mk, "pppd", "pppd", &mut Vec::new(), &mut state, &mut asked).unwrap();
    assert!(defines.contains(&"PPPD_RUNTIME_DIR=\"\\\"$(PPPD_RUNTIME_DIR)\\\"\"".to_string()));
    assert_eq!(asked.pending.keys().collect::<Vec<_>>(), ["cppflag:pppd:PPPD_VERSION"]);
    assert_eq!(
        template_var_toolchains(&defines, &IndexMap::new(), &state),
        IndexMap::from([("toolchains".to_string(), l(&[":autoconf"]))])
    );
    assert_eq!(
        template_var_toolchains(&strs(&["HAVE_CONFIG_H"]), &IndexMap::new(), &state),
        IndexMap::new()
    );
}

#[test]
fn test_option_the_hand_written_build_file_keys_on_is_declared() {
    // libssh2: BUILD.bazel selects `src/ssh2`'s deps on `:libz_enabled`, while configure.ac's
    // only test of --with-libz every invocation answers alike, so no translated condition opens
    // an arm on it; the option is a flag all the same, declared for the hand-written file.
    use crate::project::option_rules;

    let mut state = <ProjectState as Default>::default();
    state.flags.insert(
        "libz".to_string(),
        FlagInfo {
            macro_: "AC_ARG_WITH".to_string(),
            option: "libz".to_string(),
            help: "use zlib".to_string(),
            default: false,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        },
    );
    let package = Package::new("", "");
    assert_eq!(option_rules(&package, &mut state), []);
    state.hand_build =
        "cc_library(name = \"src/ssh2\", deps = select({\":libz_enabled\": [\"@zlib//:z\"]}))".to_string();
    let rules: IndexMap<String, Rule> = option_rules(&package, &mut state)
        .into_iter()
        .filter_map(|statement| match statement {
            Statement::Rule(rule) => Some((rule.name.clone(), rule)),
            _ => None,
        })
        .collect();
    assert_eq!(rules["libz"].kind, "bool_flag");
    assert_eq!(
        rules["libz_enabled"].attrs["flag_values"],
        AttrValue::Dict(IndexMap::from([(":libz".to_string(), s("True"))]))
    );
}

#[test]
fn test_src_condition_overrides_derived_gnulib_condition() {
    // A `src_condition:` decision for a condition gl_INIT derived (bison's chdir-long.c, grub's
    // windows-*.c) overrides it: NEVER leaves the sources out with a note and keeps the name out
    // of the table, ALWAYS makes them plain, an expression replaces the derived one and its
    // negation serves the gnulib.mk `else` arm; the verror heuristic's GL_COND_OBJ_ERROR is
    // overridable too.
    use crate::gnulib_lib::{classify_sources, condition_table};
    use crate::gnulibmk::{Library, Source};

    let source = |path: &str, condition: Option<&str>| Source {
        path: path.to_string(),
        condition: condition.map(str::to_string),
        module: None,
        extra: false,
    };
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let mut state = ProjectState {
        src_conditions: ["A", "B", "C", "D", "ERROR"]
            .into_iter()
            .map(|suffix| {
                (
                    format!("GL_COND_OBJ_{suffix}"),
                    vec![df::neg(Cond::truthy(&format!("ac_cv_func_{}", suffix.to_lowercase())))],
                )
            })
            .collect(),
        ..Default::default()
    };
    let library = Library {
        name: "libgnu_a".to_string(),
        archive: "libgnu.a".to_string(),
        sources: vec![
            source("a.c", Some("GL_COND_OBJ_A")),
            source("a-else.c", Some("!GL_COND_OBJ_A")),
            source("b.c", Some("GL_COND_OBJ_B")),
            source("c.c", Some("GL_COND_OBJ_C")),
            source("c-else.c", Some("!GL_COND_OBJ_C")),
            source("d.c", Some("GL_COND_OBJ_D")),
            source("verror.c", None),
            source("error.c", Some("GL_COND_OBJ_ERROR")),
        ],
        libadd: Vec::new(),
        installed: false,
        include_prefix: None,
    };
    let mut decided = decisions(
        "DECISIONS = {\n\
         \x20   \"src_condition:GL_COND_OBJ_A\": NEVER,\n\
         \x20   \"src_condition:GL_COND_OBJ_B\": ALWAYS,\n\
         \x20   \"src_condition:GL_COND_OBJ_C\": \"REPLACE_C!=0\",\n\
         \x20   \"src_condition:GL_COND_OBJ_ERROR\": \"!ac_cv_func_error\",\n\
         }",
    );
    let mut notes: Vec<String> = Vec::new();
    let mk_path = tmp_path.join("lib/gnulib.mk");
    let (mut table, mut platforms, mut exceptions) =
        condition_table(&library, tmp_path, &mut state, &mut notes, &mut decided, &mk_path, "").unwrap();
    let pairs = |items: &[(&str, &str)]| -> IndexMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    assert_eq!(
        table,
        pairs(&[
            ("GL_COND_OBJ_A", "0"),
            ("GL_COND_OBJ_B", "1"),
            ("GL_COND_OBJ_C", "REPLACE_C!=0"),
            ("GL_COND_OBJ_D", "!ac_cv_func_d"),         // derived, no decision
            ("GL_COND_OBJ_ERROR", "!ac_cv_func_error"), // the decision, not the verror heuristic's `1`
        ])
    );
    assert!(platforms.is_empty() && exceptions.is_empty());
    assert_eq!(
        state.src_condition_exprs,
        pairs(&[
            ("GL_COND_OBJ_C", "REPLACE_C!=0"),
            ("GL_COND_OBJ_D", "!ac_cv_func_d"),
            ("GL_COND_OBJ_ERROR", "!ac_cv_func_error"),
        ])
    );
    assert!(notes.contains(&"GL_COND_OBJ_A: condition decided NEVER (gl_INIT's: !ac_cv_func_a)".to_string()));
    assert!(notes.contains(&"GL_COND_OBJ_C: condition decided REPLACE_C!=0 (gl_INIT's: !ac_cv_func_c)".to_string()));
    let (conditional, platform_srcs, excluded, extra, plain) = classify_sources(
        &library,
        tmp_path,
        "lib/",
        &mut state,
        &mut notes,
        &mut decided,
        &mk_path,
        "",
        &mut table,
        &mut platforms,
        &mut exceptions,
    )
    .unwrap();
    // a.c is out, its else arm is unconditional; c-else.c negates the decided expression.
    assert_eq!(
        conditional,
        pairs(&[
            ("lib/c.c", "GL_COND_OBJ_C"),
            ("lib/c-else.c", "!GL_COND_OBJ_C"),
            ("lib/d.c", "GL_COND_OBJ_D"),
            ("lib/error.c", "GL_COND_OBJ_ERROR"),
        ])
    );
    assert_eq!(table["!GL_COND_OBJ_C"], "!(REPLACE_C!=0)");
    assert_eq!(plain, strs(&["lib/a-else.c", "lib/b.c", "lib/verror.c"]));
    assert!(platform_srcs.is_empty() && excluded.is_empty() && extra.is_empty());
    assert!(notes.contains(&"a.c: left out (src_condition:GL_COND_OBJ_A is NEVER)".to_string()));
    assert_eq!(decided.unused(), Vec::<String>::new());
}

#[test]
fn test_extra_libobj_source_decided_conditional_reaches_the_rendered_table() {
    // coreutils' asprintf.c: an EXTRA source whose AC_LIBOBJ sits inside a ported macro and
    // whose HAVE_/REPLACE_ substs the port does not spell is a `src_condition:` decision.
    // Decided as an expression it joins SRC_CONDITIONS and the conditional-sources rule; once
    // those literals were rendered before the decision was read, the source silently
    // disappeared while the decision counted as used (seq failed to link rpl_asprintf on
    // macOS).
    use crate::gnulib_lib::emit_gnulib_library;

    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let lib = tmp_path.join("lib");
    std::fs::create_dir(&lib).unwrap();
    for name in ["asprintf.c", "vasprintf.c", "dummy.c"] {
        std::fs::write(lib.join(name), "").unwrap();
    }
    std::fs::write(lib.join("Makefile.am"), "include gnulib.mk\n").unwrap();
    std::fs::write(
        lib.join("gnulib.mk"),
        "noinst_LIBRARIES += libgnu.a\nlibgnu_a_SOURCES =\nEXTRA_libgnu_a_SOURCES =\n\n\
         ## begin gnulib module dummy\nlibgnu_a_SOURCES += dummy.c\n## end   gnulib module dummy\n\n\
         ## begin gnulib module vasprintf\nEXTRA_DIST += asprintf.c vasprintf.c\n\
         EXTRA_libgnu_a_SOURCES += asprintf.c vasprintf.c\n## end   gnulib module vasprintf\n",
    )
    .unwrap();

    let emit = |decided: &mut Decisions| -> (Package, Vec<String>) {
        let mut package = Package::new("", "");
        let mut state = ProjectState {
            gnulib_packages: ["gnulib/m4/vasprintf", "gnulib/m4/dummy"]
                .into_iter()
                .map(|p| (p.to_string(), format!("@rules_cc_autoconf//{p}")))
                .collect(),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        emit_gnulib_library(
            &mut package,
            &lib.join("gnulib.mk"),
            tmp_path,
            &mut state,
            &strs(&["config"]),
            &mut notes,
            decided,
        )
        .unwrap();
        (package, notes)
    };

    let mut asked = Decisions::default();
    emit(&mut asked);
    for key in [
        "src_condition:GL_COND_OBJ_ASPRINTF",
        "src_condition:GL_COND_OBJ_VASPRINTF",
    ] {
        assert!(asked.pending.contains_key(key), "{key}");
    }
    let mut decided = decisions(
        "DECISIONS = {\"src_condition:GL_COND_OBJ_ASPRINTF\": \"REPLACE_VASPRINTF==1\", \
         \"src_condition:GL_COND_OBJ_VASPRINTF\": NEVER}",
    );
    let (package, notes) = emit(&mut decided);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("vasprintf.c") && n.contains("left out"))
    );
    let table = package
        .after
        .iter()
        .find_map(|statement| match statement {
            Statement::Assign(a) if a.name == "SRC_CONDITIONS" => Some(a),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        table.value,
        AttrValue::Dict(IndexMap::from([(
            "GL_COND_OBJ_ASPRINTF".to_string(),
            s("REPLACE_VASPRINTF==1")
        )]))
    );
    let conditional = package
        .after
        .iter()
        .find_map(|statement| match statement {
            Statement::Rule(r) if r.kind == "autoconf_srcs" => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(
        as_raw(&conditional.attrs["srcs"])
            .text
            .contains("\"lib/asprintf.c\": \"GL_COND_OBJ_ASPRINTF\"")
    );
    assert!(!as_raw(&conditional.attrs["srcs"]).text.contains("lib/vasprintf.c"));
    assert_eq!(decided.unused(), Vec::<String>::new());
}

#[test]
fn test_library_linked_under_option_brings_private_headers_into_the_arm() {
    // A program links a library only under an option (`if WITH_X` / `tool_LDADD = libbar.a
    // lib/libgnu.a`): the library and the gnulib archive sit in that option's select() arm, and
    // so do their private headers libraries, not the unconditional deps, so the headers are
    // visible exactly when the archives are linked.
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("bar")).unwrap();
    std::fs::write(
        root.join("Makefile.am"),
        "noinst_LIBRARIES = libbar.a\nlibbar_a_SOURCES = bar/bar.c\n\
         bin_PROGRAMS = tool\ntool_SOURCES = tool.c\n\
         if WITH_X\ntool_LDADD = libbar.a lib/libgnu.a\nendif\n",
    )
    .unwrap();
    for name in ["bar/bar.c", "bar/bar.h", "tool.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        ..Default::default()
    };
    state.gnulib_libraries.push(GnulibLibrary {
        directory: "lib".to_string(),
        label: ":lib/gnu".to_string(),
        archive: "lib/libgnu.a".to_string(),
        private_headers_label: ":lib/gnu_private_headers".to_string(),
    });
    let mut decided = decisions("DECISIONS = {\"am_conditional:WITH_X\": \":x_enabled\"}");
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    assert!(rules.contains_key("bar_private_headers")); // bar/bar.h is not installed
    let deps = as_raw(&rules["tool"].attrs["deps"]).text.clone();
    let (unconditional, arms) = deps.split_once(" + ").unwrap_or((&deps, ""));
    for label in [":bar", ":bar_private_headers", ":lib/gnu", ":lib/gnu_private_headers"] {
        assert!(!unconditional.contains(label), "{label}");
        assert!(arms.contains(&format!("\"{label}\"")), "{label}");
    }
    assert!(arms.contains("\":x_enabled\": ["));
}

#[test]
fn test_pkg_config_libs_under_conditional_ldadd() {
    // `tool_LDADD += $(ZLIB_LIBS)` under `if WITH_Z`, the variable being a pkg-config package
    // the registry provides: the registry library goes into that option's select() arm.  The
    // libraries configure found (LIBS) are in the unconditional deps already and must not be
    // repeated in the arm, which Bazel would reject as a duplicated label.
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "bin_PROGRAMS = tool\ntool_SOURCES = tool.c\ntool_LDADD =\nif WITH_Z\ntool_LDADD += $(ZLIB_LIBS)\nendif\n",
    )
    .unwrap();
    std::fs::write(root.join("tool.c"), "").unwrap();
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        pkg_libs: IndexMap::from([("ZLIB_LIBS".to_string(), strs(&["@zlib//:z"]))]),
        configure_libs: IndexMap::from([("gmp".to_string(), "@gmp//:gmp".to_string())]),
        ..Default::default()
    };
    let mut decided = decisions("DECISIONS = {\"am_conditional:WITH_Z\": \":z_enabled\"}");
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut decided, &mut state, &mut notes).unwrap();
    let deps = as_raw(&rules_by_name(&package)["tool"].attrs["deps"]).text.clone();
    let (unconditional, arms) = deps.split_once(" + ").unwrap_or((&deps, ""));
    assert_eq!(unconditional.matches("@gmp//:gmp").count(), 1);
    assert!(!arms.contains("@gmp//:gmp"));
    assert!(!unconditional.contains("@zlib//:z"));
    assert!(arms.contains("\":z_enabled\": [") && arms.contains("\"@zlib//:z\""));
    assert!(!notes.iter().any(|n| n.contains("linked unconditionally")));
}

#[test]
fn test_registry_library_probed_under_an_option_is_linked_in_its_arm() {
    // gawk: configure probes `-lmpfr -lgmp` only under --enable-mpfr (`library_arms`), so the
    // program and the tree library depend on both registry libraries in the `:mpfr_enabled`
    // arm, not unconditionally (a `gawk_minimal` with the flag off then pulls neither).  A
    // library an LDADD line links by hand (`-lgmp`) is unconditional, and not repeated in the
    // arm.
    use crate::automake::programs_tree;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("support")).unwrap();
    std::fs::write(
        root.join("Makefile.am"),
        "noinst_LIBRARIES = libsupport.a\nlibsupport_a_SOURCES = support/s.c\n\
         bin_PROGRAMS = tool other\ntool_SOURCES = tool.c\ntool_LDADD = libsupport.a\n\
         other_SOURCES = other.c\nother_LDADD = -lgmp\n",
    )
    .unwrap();
    for name in ["support/s.c", "tool.c", "other.c"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut package = Package::new("", "");
    let mut state = ProjectState {
        config_targets: strs(&["config"]),
        header_libraries: strs(&[":config_headers"]),
        configure_libs: IndexMap::from([
            ("gmp".to_string(), "@gmp//:gmp".to_string()),
            ("mpfr".to_string(), "@mpfr//:mpfr".to_string()),
        ]),
        library_arms: IndexMap::from([
            ("@gmp//:gmp".to_string(), ":mpfr_enabled".to_string()),
            ("@mpfr//:mpfr".to_string(), ":mpfr_enabled".to_string()),
        ]),
        ..Default::default()
    };
    let mut notes: Vec<String> = Vec::new();
    programs_tree(&mut package, root, &mut Decisions::default(), &mut state, &mut notes).unwrap();
    let rules = rules_by_name(&package);
    let split = |text: &str| -> (String, String) {
        let (unconditional, arms) = text.split_once(" + ").unwrap_or((text, ""));
        (unconditional.to_string(), arms.to_string())
    };
    let (unconditional, arms) = split(&as_raw(&rules["tool"].attrs["deps"]).text);
    assert!(!unconditional.contains("@gmp//:gmp") && !unconditional.contains("@mpfr//:mpfr"));
    assert!(
        arms.contains("\":mpfr_enabled\": [") && arms.contains("\"@gmp//:gmp\"") && arms.contains("\"@mpfr//:mpfr\"")
    );
    // The tree library: the registry libraries are implementation details, in the same arm.
    assert!(
        !rules["support"].attrs.contains_key("deps")
            || !format!("{:?}", rules["support"].attrs["deps"]).contains("@gmp//:gmp")
    );
    let (unconditional, arms) = split(&as_raw(&rules["support"].attrs["implementation_deps"]).text);
    assert!(!unconditional.contains("@gmp//:gmp"));
    assert!(
        arms.contains("\":mpfr_enabled\": [") && arms.contains("\"@gmp//:gmp\"") && arms.contains("\"@mpfr//:mpfr\"")
    );
    // `-lgmp` on the LDADD line: gmp unconditional, once; mpfr still in the arm.
    let (unconditional, arms) = split(&as_raw(&rules["other"].attrs["deps"]).text);
    assert_eq!(unconditional.matches("@gmp//:gmp").count(), 1);
    assert!(!arms.contains("@gmp//:gmp"));
    assert!(arms.contains("\":mpfr_enabled\": [") && arms.contains("\"@mpfr//:mpfr\""));
}

#[test]
fn test_subdir_gates() {
    // gawk enters extension/ only when its dlfcn.h probe made `$enable_extensions` yes, and the
    // Makefile lists it under `if ENABLE_EXTENSIONS`: a target cannot follow a probe, so the
    // `subdir:` decision is asked and the package builds everywhere meanwhile.  Decided, the
    // labels become the package's `target_compatible_with` (`!a,b`: everywhere but those).unwrap();
    // NEVER drops the directory.  A host-OS condition, or an automake conditional decided to a
    // config_setting, needs no decision.
    use crate::project::{SubdirGate, subdir_gates};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Makefile.am"),
        "SUBDIRS = support .\nif ENABLE_EXTENSIONS\nSUBDIRS += extension\nendif\nSUBDIRS += doc\n",
    )
    .unwrap();
    let mut state = ProjectState {
        subdir_conditions: IndexMap::from([
            ("extension".to_string(), Cond::eq("enable_extensions", "yes")),
            ("doc".to_string(), Cond::TRUE),
            ("linuxonly".to_string(), df::host_condition("*-*-linux*")),
        ]),
        ..Default::default()
    };
    let mut decided = Decisions::default();
    let mut notes: Vec<String> = Vec::new();
    let (kept, gates) = subdir_gates(
        root,
        &mut state,
        &mut decided,
        &strs(&["extension", "doc", "linuxonly"]),
        &mut notes,
    )
    .unwrap();
    assert_eq!(kept, strs(&["extension", "doc", "linuxonly"]));
    assert!(decided.pending.contains_key("subdir:extension"));
    assert!(!gates.contains_key("doc"));
    // Undecided: defined but manual, as a probe-conditioned program is.
    assert_eq!(gates["extension"].compatible_with, None);
    assert!(
        must(gates["extension"].manual_reason.as_deref()).starts_with("subdir:extension undecided: AC_CONFIG_SUBDIRS")
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("tagged manual until subdir:extension is decided")),
        "{notes:?}"
    );
    let linux = must(gates["linuxonly"].compatible_with.as_ref()).text.clone();
    assert!(
        linux.contains("\"@platforms//os:linux\": []")
            && linux.contains("\"//conditions:default\": [\"@platforms//:incompatible\"]")
    );
    let mut decided = decisions(
        "DECISIONS = {\"subdir:extension\": [\"!@rules_cc//cc/compiler:msvc-cl,//:extensions_off\"], \
             \"subdir:doc\": decision.NEVER}",
    );
    let (kept, gates) = subdir_gates(
        root,
        &mut state,
        &mut decided,
        &strs(&["extension", "doc"]),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(kept, strs(&["extension"]));
    let text = must(gates["extension"].compatible_with.as_ref()).text.clone();
    assert!(text.contains("\"@rules_cc//cc/compiler:msvc-cl\": [\"@platforms//:incompatible\"]"));
    assert!(text.contains("\"//:extensions_off\": [\"@platforms//:incompatible\"]"));
    assert!(text.contains("\"//conditions:default\": []"));
    assert!(decided.pending.is_empty());
    let mut decided = decisions("DECISIONS = {\"subdir:extension\": decision.MANUAL}");
    let (kept, gates) = subdir_gates(root, &mut state, &mut decided, &strs(&["extension"]), &mut Vec::new()).unwrap();
    assert_eq!(kept, strs(&["extension"]));
    assert_eq!(
        gates["extension"],
        SubdirGate {
            compatible_with: None,
            manual_reason: Some("subdir:extension is MANUAL".to_string()),
        }
    );
    state.subdir_conditions = IndexMap::new();
    let mut decided = decisions("DECISIONS = {\"am_conditional:ENABLE_EXTENSIONS\": \":extensions_on\"}");
    let (kept, gates) = subdir_gates(root, &mut state, &mut decided, &strs(&["extension"]), &mut Vec::new()).unwrap();
    assert_eq!(kept, strs(&["extension"]));
    assert!(
        must(gates["extension"].compatible_with.as_ref())
            .text
            .contains("\":extensions_on\": []")
    );
    assert!(decided.pending.is_empty());
}

#[test]
fn test_gate_package() {
    // A sub-configure's gate lands on every C/C++ rule of its package that has none of its own.
    use crate::project::{SubdirGate, gate_package};

    let rule = |kind: &str, name: &str, attrs: &[(&str, AttrValue)], load_from: Option<&str>| {
        let mut rule = Rule::new(kind, name);
        rule.attrs = attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        rule.load_from = load_from.map(str::to_string);
        Statement::Rule(rule)
    };
    let mut package = Package::new("extension", "");
    let gate = Raw::new("select({})");
    package.after.extend([
        rule(
            "cc_library",
            "a",
            &[("srcs", l(&["a.c"]))],
            Some("@rules_cc//cc:cc_library.bzl"),
        ),
        rule(
            "cc_shared_library",
            "a_shared",
            &[("deps", l(&[":a"]))],
            Some("@rules_cc//cc:cc_shared_library.bzl"),
        ),
        rule(
            "cc_library",
            "b",
            &[("target_compatible_with", l(&["x"])), ("tags", l(&["t"]))],
            Some("@rules_cc//cc:cc_library.bzl"),
        ),
        rule("filegroup", "f", &[("srcs", l(&[":a"]))], None),
    ]);
    let mut notes: Vec<String> = Vec::new();
    gate_package(
        &mut package,
        &SubdirGate {
            compatible_with: Some(gate.clone()),
            manual_reason: None,
        },
        &mut notes,
    );
    let rules = rules_by_name(&package);
    // (Python asserts identity, `is gate`; the port compares the value.)
    assert_eq!(rules["a"].attrs["target_compatible_with"], AttrValue::Raw(gate.clone()));
    assert_eq!(
        rules["a_shared"].attrs["target_compatible_with"],
        AttrValue::Raw(gate.clone())
    );
    assert_eq!(rules["b"].attrs["target_compatible_with"], l(&["x"]));
    assert!(!rules["f"].attrs.contains_key("target_compatible_with"));
    assert_eq!(
        notes,
        ["2 target(s) build where the parent configure enters this directory (its subdir: gate)"]
    );
    // A manual gate tags every C/C++ rule, keeping the tags a rule has; the filegroup is
    // left alone.
    let mut notes: Vec<String> = Vec::new();
    gate_package(
        &mut package,
        &SubdirGate {
            compatible_with: None,
            manual_reason: Some("subdir:extension is MANUAL".to_string()),
        },
        &mut notes,
    );
    let rules = rules_by_name(&package);
    assert_eq!(rules["a"].attrs["tags"], l(&["manual"]));
    assert_eq!(rules["b"].attrs["tags"], l(&["t", "manual"]));
    assert!(!rules["f"].attrs.contains_key("tags"));
    assert_eq!(
        notes,
        ["3 target(s) tagged manual, out of `//...` (subdir:extension is MANUAL)"]
    );
}

#[test]
fn test_conditional_flag_variable_spelled_out_into_the_arm() {
    // `tool_CFLAGS = $(AM_CFLAGS) $(ZLIB_CFLAGS)` under `if WITH_Z`, decided as a select() arm:
    // the Makefile's own variable and the one-literal substitution configure sets (a pkg-config
    // found action's `-D`) are spelled out as for an unconditional line, and the define and the
    // code-generation option go into that arm; warnings are dropped, as unconditionally; a
    // variable only configure computes is reported once, not as a word left out.
    use crate::gnulibmk::parse as parse_mk;
    use crate::sources::preprocessor_flags;

    let mk = parse_mk(
        "AM_CFLAGS = -Wall -fno-builtin\nbin_PROGRAMS = tool\ntool_SOURCES = tool.c\n\
         if WITH_Z\ntool_CFLAGS = $(AM_CFLAGS) $(ZLIB_CFLAGS) $(HOST_CFLAGS)\nendif\n",
    );
    let mut state = ProjectState {
        literal_substs: IndexMap::from([("ZLIB_CFLAGS".to_string(), "-DZ_API=32".to_string())]),
        ..Default::default()
    };
    let mut decided = decisions("DECISIONS = {\"am_conditional:WITH_Z\": \":z_enabled\"}");
    let mut notes: Vec<String> = Vec::new();
    let (defines, copts, standards, includes, copt_arms, define_arms, include_arms) =
        preprocessor_flags(&mk, "tool", "", &mut notes, &mut state, &mut decided).unwrap();
    // AM_CFLAGS applies to every target unconditionally; its expansion under the
    // conditional adds nothing to the arm.
    assert_eq!(
        (defines, copts, standards, includes),
        (vec![], strs(&["-fno-builtin"]), vec![], vec![])
    );
    assert_eq!(
        define_arms,
        IndexMap::from([(":z_enabled".to_string(), strs(&["Z_API=32"]))])
    );
    assert!(copt_arms.is_empty() && include_arms.is_empty());
    assert!(!notes.iter().any(|n| n.contains("left out") && n.contains("ALWAYS")));
    assert!(
        notes
            .iter()
            .any(|n| n.contains("$(HOST_CFLAGS)") && n.contains("only configure"))
    );
}

#[test]
fn test_lower_decisions_last_assignment_under_one_condition_wins() {
    // Two assignments under the same condition (`X=""` then `X="$X -flag"` in one branch) lower
    // to one check with the later value, under that condition; the earlier literal is not a
    // second arm that would make the list inexpressible.  Likewise an assignment the later ones
    // cover on every path (`X=$enableval` under the option, then `X=yes` or `X=no` by a check's
    // outcome): its value, literal or not, is never the final one.
    let tree = markers::parse("#! /bin/sh\n").unwrap();
    let mut translator = Translator::new(
        tree,
        Some(index()),
        &set(&["configure.ac"]),
        &IndexMap::new(),
        Options::default(),
        Some(<ProjectState as Default>::default()),
        Some(Decisions::default()),
    );
    let assignment = |cond: &Cond, value: Value, text: &str| df::Assignment {
        cond: cond.clone(),
        value,
        text: text.to_string(),
    };
    let cond = Cond::truthy("gl_cv_fuse");
    let assignments: Vec<(Cond, df::Assignment)> = vec![
        (cond.clone(), assignment(&cond, Value::lit(""), "FUSE_CFLAGS=\"\"")),
        (
            cond.clone(),
            assignment(
                &cond,
                Value::lit(" -DFUSE_USE_VERSION=32"),
                "FUSE_CFLAGS=\"$FUSE_CFLAGS -DFUSE_USE_VERSION=32\"",
            ),
        ),
    ];
    let (check, dropped) = translator.lower_decisions("FUSE_CFLAGS", &assignments, "checks.AC_SUBST", false);
    assert_eq!(dropped, []);
    assert_eq!(
        check,
        Some(
            Call::new("checks.AC_SUBST")
                .arg("FUSE_CFLAGS")
                .arg("-DFUSE_USE_VERSION=32")
                .kwarg("requires", l(&["gl_cv_fuse"]))
        )
    );
    // The same two values under different conditions stay two arms, as before.
    let other = Cond::truthy("gl_cv_other");
    let (check, _dropped) = translator.lower_decisions(
        "X",
        &[
            (cond.clone(), assignments[0].1.clone()),
            (other, assignments[1].1.clone()),
        ],
        "checks.AC_SUBST",
        false,
    );
    assert_eq!(check, None);
    let given = Cond::flag("mount");
    let covered: Vec<(Cond, df::Assignment)> = vec![
        (
            given.clone(),
            assignment(
                &given,
                Value::reference("__rccac_optval_mount"),
                "enable_mount=$enableval",
            ),
        ),
        (cond.clone(), assignment(&cond, Value::lit("yes"), "enable_mount=yes")),
        (
            df::neg(cond.clone()),
            assignment(&df::neg(cond.clone()), Value::lit("no"), "enable_mount=no"),
        ),
    ];
    let (check, dropped) = translator.lower_decisions("enable_mount", &covered, "checks.AC_SUBST", false);
    assert_eq!(dropped, []);
    assert_eq!(
        check,
        Some(
            Call::new("checks.AC_SUBST")
                .arg("enable_mount")
                .kwarg("condition", "gl_cv_fuse")
                .kwarg("if_true", "yes")
                .kwarg("if_false", "no")
        )
    );
}

#[test]
fn test_probe_decision_answers_a_library_or_header_check() {
    // `probe:ac_cv_lib_tasn1_asn1_write_value: "no"`: the library check is not emitted, the
    // value stands in for it (the project built as on a host without the library) and the
    // script's test of the cache variable compares it by value; a header answered "yes" also
    // gets its define.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_CHECK_LIB", &["tasn1", "asn1_write_value"], ""));
    lines.extend(call(2, "AC_CHECK_HEADER", &["foo.h"], ""));
    lines.extend(strs(&[
        "if test \"$ac_cv_lib_tasn1_asn1_write_value\" = yes; then",
        "  enable_protect=yes",
        "else",
        "  enable_protect=no",
        "fi",
    ]));
    lines.extend(call(3, "AC_SUBST", &["enable_protect"], ""));
    let mut translator = root_translator(
        &lines,
        decisions(
            "DECISIONS = {\"probe:ac_cv_lib_tasn1_asn1_write_value\": \"no\", \"probe:ac_cv_header_foo_h\": \"yes\"}",
        ),
        &["configure.ac"],
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = signatures(&as_calls(&target.checks));
    assert!(!calls.contains(&signature(
        "checks.AC_CHECK_LIB",
        vec![s("tasn1"), s("asn1_write_value")],
        &[]
    )));
    assert!(!calls.contains(&signature("checks.AC_CHECK_HEADER", vec![s("foo.h")], &[])));
    assert!(
        calls.contains(&signature(
            "checks.M4_VARIABLE",
            vec![s("ac_cv_lib_tasn1_asn1_write_value"), s("no")],
            &[]
        )),
        "{calls:?}"
    );
    assert!(
        calls.contains(&signature(
            "checks.M4_VARIABLE",
            vec![s("ac_cv_header_foo_h"), s("yes")],
            &[]
        )),
        "{calls:?}"
    );
    assert!(
        calls.contains(&signature(
            "checks.AC_DEFINE",
            vec![s("HAVE_FOO_H"), AttrValue::Int(1)],
            &[]
        )),
        "{calls:?}"
    );
    assert!(
        calls.contains(&signature(
            "checks.AC_SUBST",
            vec![s("enable_protect")],
            &[
                ("condition", s("ac_cv_lib_tasn1_asn1_write_value==yes")),
                ("if_true", s("yes")),
                ("if_false", s("no")),
            ]
        )),
        "{calls:?}"
    );
    assert!(
        translator.decisions.pending.is_empty(),
        "{:?}",
        translator.decisions.pending.keys()
    );
}

#[test]
fn test_system_library_searches_reach_every_link() {
    // `AC_SEARCH_LIBS([dlopen], [dl])` and `AC_CHECK_LIB(m, log10)` with the default action both
    // put the library's `-l` flag in LIBS, which every link of the Makefile carries: for a
    // system library (not a registry module) the flag becomes a substitution the shared
    // linkopts target lists, the search's own value or a sibling of the library check.  A check
    // with its own action-if-found, a registry library (a dep already) and a search with no
    // candidate get none.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_SEARCH_LIBS", &["dlopen", "dl"], ""));
    lines.extend(call(2, "AC_CHECK_LIB", &["m", "log10"], ""));
    lines.extend(call(
        3,
        "AC_CHECK_LIB",
        &["pthread", "pthread_mutex_lock", "LIBPTHREAD=-lpthread"],
        "",
    ));
    lines.extend(call(4, "AC_SEARCH_LIBS", &["daemon", ""], ""));
    lines.extend(call(5, "AC_CHECK_LIB", &["gmp", "__gmpz_init"], ""));
    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = signatures(&as_calls(&target.checks));
    assert!(
        calls.contains(&signature(
            "checks.AC_SEARCH_LIBS",
            vec![s("dlopen"), l(&["dl"])],
            &[("subst", s("ac_cv_search_dlopen_LIBS"))]
        )),
        "{calls:?}"
    );
    assert!(
        calls.contains(&signature(
            "checks.AC_SUBST",
            vec![s("ac_cv_lib_m_log10_LIBS")],
            &[
                ("condition", s("ac_cv_lib_m_log10")),
                ("if_true", s("-lm")),
                ("if_false", s("")),
            ]
        )),
        "{calls:?}"
    );
    assert!(
        calls.contains(&signature("checks.AC_SEARCH_LIBS", vec![s("daemon"), l(&[])], &[])),
        "{calls:?}"
    );
    let substs: Vec<String> = calls
        .iter()
        .filter(|c| c.0 == "checks.AC_SUBST")
        .map(|c| format!("{:?}", c.1[0]))
        .collect();
    assert_eq!(
        substs
            .iter()
            .filter(|name| name.contains("pthread") || name.contains("gmp"))
            .collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    assert_eq!(
        translator.state_ref().configure_link_vars,
        strs(&["ac_cv_search_dlopen_LIBS", "ac_cv_lib_m_log10_LIBS"])
    );
}

#[test]
fn test_option_compared_against_no_opens_no_select() {
    // An option off by default whose only test is against `no` (`if test x"$enable_mount" =
    // xno; then excuse="explicitly disabled"`, the tool's settings under `test x"$excuse" = x`):
    // the `--enable-mount` and not-given invocations agree, and `--disable-mount` has no flag
    // value, so the settings are plain checks, not select() arms, and the option is not
    // registered.
    let mut lines = strs(&[
        "#! /bin/sh",
        "if __RCCAC_FLAG_mount__; then",
        "  enable_mount=$__rccac_optval_mount",
        "else",
        "  enable_mount=",
        "fi",
        "if test x\"$enable_mount\" = xno; then",
        "  mount_excuse=\"explicitly disabled\"",
        "fi",
        "if test x\"$mount_excuse\" = x; then",
        "  FOO_CFLAGS=\"-DFOO_API=2\"",
        "fi",
    ]);
    lines.extend(call(2, "AC_SUBST", &["FOO_CFLAGS"], ""));
    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        substs_of(&target, "FOO_CFLAGS"),
        [(vec![s("FOO_CFLAGS"), s("-DFOO_API=2")], IndexMap::new())]
    );
    assert!(target.selects.is_empty(), "{:?}", target.selects);
    assert!(translator.state_ref().option_settings.is_empty());
    assert!(
        translator.decisions.pending.is_empty(),
        "{:?}",
        translator.decisions.pending.keys()
    );
}

#[test]
fn test_variable_assigned_only_under_a_condition_is_empty_elsewhere() {
    // `excuse="need foo.h"` under one condition, then `if test x"$excuse" = x` around a tool's
    // settings: nothing bound the variable before the script, so where the assignment does not
    // hold it is empty, as an unset shell variable is to `test`, and the setting requires the
    // assigning condition not to hold, without a decision.  A name configure's own prelude owns
    // (`ac_*`), or one another macro's expansion assigns (`target_cpu`, which
    // AC_CANONICAL_TARGET sets and the script renames), may hold a value before the body: its
    // emptiness stays undecided, and the value a decision.
    let translate = |excuse: &str, macro_sets: &str| -> Translator {
        let mut lines = strs(&["#! /bin/sh"]);
        lines.extend(call(1, "AC_CHECK_HEADERS", &["foo.h"], ""));
        lines.extend(call(3, "AC_CANONICAL_HOST", &[], macro_sets));
        lines.extend([
            "if test \"$ac_cv_header_foo_h\" = no; then".to_string(),
            format!("  {excuse}=\"need foo.h\""),
            "fi".to_string(),
            format!("if test x\"${excuse}\" = x; then"),
            "  FOO_CFLAGS=\"-DFOO_API=2\"".to_string(),
            "fi".to_string(),
        ]);
        lines.extend(call(2, "AC_SUBST", &["FOO_CFLAGS"], ""));
        let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac"]);
        translator.translate().unwrap();
        translator
    };

    let mut translator = translate("foo_excuse", "");
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        substs_of(&target, "FOO_CFLAGS"),
        [(
            vec![s("FOO_CFLAGS"), s("-DFOO_API=2")],
            IndexMap::from([("requires".to_string(), l(&["ac_cv_header_foo_h"]))])
        )]
    );
    assert!(
        translator.decisions.pending.is_empty(),
        "{:?}",
        translator.decisions.pending.keys()
    );
    let mut translator = translate("ac_foo_excuse", "");
    translator.translate_root("autoconf", "configure.ac").unwrap();
    assert!(translator.decisions.pending.contains_key("variable:FOO_CFLAGS"));
    let mut translator = translate("foo_excuse", "foo_excuse=guessed");
    translator.translate_root("autoconf", "configure.ac").unwrap();
    assert!(translator.decisions.pending.contains_key("variable:FOO_CFLAGS"));
}

#[test]
fn test_probe_a_decision_answers_is_not_an_unset_variable() {
    // `AC_CACHE_CHECK(..., [my_cv_x], [... my_cv_x=yes ...])` under one condition, `my_cv_x=no`
    // in the else, the probe IGNOREd by a decision: the cache variable is the probe's to set,
    // not the body's, so where the probe would run it is not empty but unknown; a test of it
    // afterwards stays a decision rather than reading the else branch as the only assignment.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_CHECK_HEADERS", &["foo.h"], ""));
    lines.push("if test \"$ac_cv_header_foo_h\" = yes; then".to_string());
    lines.extend(call(
        3,
        "AC_CACHE_CHECK",
        &["whether x works", "my_cv_x", "my_cv_x=yes"],
        "my_cv_x=yes",
    ));
    lines.extend(strs(&[
        "else",
        "  my_cv_x=no",
        "fi",
        "if test \"$my_cv_x\" != no; then",
        "  FOO_CFLAGS=\"-DFOO_API=2\"",
        "fi",
    ]));
    lines.extend(call(4, "AC_SUBST", &["FOO_CFLAGS"], ""));
    let mut translator = root_translator(
        &lines,
        decisions("DECISIONS = {\"probe:my_cv_x\": decision.IGNORE}"),
        &["configure.ac"],
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert!(substs_of(&target, "FOO_CFLAGS").is_empty());
    assert!(!translator.decisions.pending.is_empty());
}

#[test]
fn test_variable_decision_gives_a_variable_set_elsewhere_its_word() {
    // libtool's `pic_mode` is set inside LT_INIT, which the body does not see through: a
    // `variable:pic_mode` decision says what it holds, and every test of it folds.  Without
    // one, the check under the test is a `guard:` decision.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend([
        marker("BEGIN", &["id=1", "name=LT_INIT", "loc=libtool.m4:5"]),
        "pic_mode=default".to_string(),
        marker("END", &["id=1", "name=LT_INIT"]),
    ]);
    lines.push("if test \"$pic_mode\" = no; then".to_string());
    lines.extend(call(2, "AC_DEFINE", &["WITHOUT_PIC", "1"], ""));
    lines.push("else".to_string());
    lines.extend(call(3, "AC_DEFINE", &["WITH_DLOPEN", "1"], ""));
    lines.push("fi".to_string());
    let defines = |target: &Target| -> Vec<String> {
        as_calls(&target.checks)
            .iter()
            .filter(|call| call.fn_name == "checks.AC_DEFINE")
            .map(|call| format!("{:?} {:?}", call.args[0], call.kwargs.get("requires")))
            .collect()
    };
    let mut translator = root_translator(
        &lines,
        decisions("DECISIONS = {\"variable:pic_mode\": \"default\"}"),
        &["configure.ac", "libtool.m4"],
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(defines(&target), ["Str(\"WITH_DLOPEN\") None"]);
    assert!(translator.decisions.pending.is_empty());

    let mut translator = root_translator(
        &lines,
        decisions("DECISIONS = {\"variable:pic_mode\": \"no\"}"),
        &["configure.ac", "libtool.m4"],
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(defines(&target), ["Str(\"WITHOUT_PIC\") None"]);

    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac", "libtool.m4"]);
    translator.translate().unwrap();
    translator.translate_root("autoconf", "configure.ac").unwrap();
    assert!(!translator.decisions.pending.is_empty());
}

#[test]
fn test_inlined_macro_sees_the_callers_conditional_literal() {
    // Two macros expanded in one branch, the first setting `X=""`, the second appending to `$X`
    // (pkg-config's own `X_CFLAGS=` and the found action's `X_CFLAGS="$X_CFLAGS -D..."`): each
    // body is analysed on its own, the second seeded with the literal the first settled on that
    // path, so its value is a literal and the two assignments under the one condition lower to
    // the later.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_CHECK_HEADERS", &["foo.h"], ""));
    lines.push("if test \"$ac_cv_header_foo_h\" = yes; then".to_string());
    lines.extend([
        marker("BEGIN", &["id=2", "name=MY_PKG", "loc=acinclude.m4:5"]),
        "FOO_CFLAGS=\"\"".to_string(),
        marker("END", &["id=2", "name=MY_PKG"]),
        marker("BEGIN", &["id=3", "name=MY_FOUND", "loc=acinclude.m4:9"]),
        "FOO_CFLAGS=\"$FOO_CFLAGS -DFOO_API=2\"".to_string(),
        marker("END", &["id=3", "name=MY_FOUND"]),
    ]);
    lines.push("fi".to_string());
    lines.extend(call(4, "AC_SUBST", &["FOO_CFLAGS"], ""));
    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac", "acinclude.m4"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    assert_eq!(
        substs_of(&target, "FOO_CFLAGS"),
        [(
            vec![s("FOO_CFLAGS"), s("-DFOO_API=2")],
            IndexMap::from([("requires".to_string(), l(&["ac_cv_header_foo_h"]))])
        )]
    );
    assert!(
        translator.decisions.pending.is_empty(),
        "{:?}",
        translator.decisions.pending.keys()
    );
}

/// `AC_CACHE_CHECK([...], [cc_cv_have_clz], [AC_LINK_IFELSE([<program>], [..=yes], [..=no])])` as
/// the markers record it, the probe's expansion writing `conftest` to the heredoc.
fn cached_link_probe(program: &str, conftest: &str) -> Vec<String> {
    let probe = format!("AC_LINK_IFELSE([{program}], [cc_cv_have_clz=yes], [cc_cv_have_clz=no])");
    let mut lines = strs(&["#! /bin/sh"]);
    lines.push(marker("CALL", &["id=2", "macro=AC_CACHE_CHECK"]));
    for (index, arg) in ["if compiler has clz", "cc_cv_have_clz", &probe].iter().enumerate() {
        let mut parts = arg.split('\n');
        lines.push(marker(
            "ARG",
            &["id=2", &format!("n={}", index + 1), parts.next().unwrap_or("")],
        ));
        lines.extend(parts.map(|line| format!("#RCCAC|{line}")));
    }
    lines.extend(strs(&["if test ${cc_cv_have_clz+y}", "then :", "else"]));
    lines.extend(call(
        3,
        "AC_LINK_IFELSE",
        &[program, "cc_cv_have_clz=yes", "cc_cv_have_clz=no"],
        &format!(
            "cat confdefs.h - <<_ACEOF >conftest.$ac_ext\n/* end confdefs.h.  */\n{conftest}\n_ACEOF\n\
             if ac_fn_c_try_link; then cc_cv_have_clz=yes; else cc_cv_have_clz=no; fi"
        ),
    ));
    lines.extend([s_line("fi"), marker("ENDCALL", &["id=2", "macro=AC_CACHE_CHECK"])]);
    lines
}

fn s_line(text: &str) -> String {
    text.to_string()
}

#[test]
fn test_program_calling_m4_is_read_expanded() {
    // kmod's CC_CHECK_FUNC_BUILTIN: the statement is picked by `m4_case([$1], ...)`, which the
    // recorded argument still spells out; the conftest text has the arm m4 chose.
    let lines = cached_link_probe(
        "AC_LANG_PROGRAM([], [\n  m4_case([__builtin_clz],\n    [__builtin_clz], [__builtin_clz(0)],\n    \
         [__builtin_expect], [__builtin_clz(0, 0)]\n  )])",
        "\nint\nmain (void)\n{\n\n  __builtin_clz(0)\n  ;\n  return 0;\n}",
    );
    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    let [probe] = calls.as_slice() else { panic!("{calls:?}") };
    assert_eq!(probe.fn_name, "checks.AC_TRY_LINK");
    let AttrValue::Str(code) = &probe.kwargs["code"] else {
        panic!("{:?}", probe.kwargs["code"])
    };
    assert!(code.contains("__builtin_clz(0)"), "{code}");
    assert!(!code.contains("m4_case"), "{code}");
}

#[test]
fn test_probe_decision_replaces_a_translated_cache_check() {
    // The probe has a translation, so nothing is asked; a decision given anyway stands in for it.
    let lines = cached_link_probe(
        "AC_LANG_PROGRAM([], [__builtin_clz(0)])",
        "\nint\nmain (void)\n{\n__builtin_clz(0)\n  ;\n  return 0;\n}",
    );
    let replacement = "DECISIONS = {\"probe:cc_cv_have_clz\": checks.AC_TRY_LINK(name = \"cc_cv_have_clz\", \
                       code = \"int main(void) { return __builtin_clz(1); }\")}";
    let mut translator = root_translator(&lines, decisions(replacement), &["configure.ac"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    let [probe] = calls.as_slice() else { panic!("{calls:?}") };
    assert_eq!(probe.fn_name, "checks.AC_TRY_LINK");
    assert_eq!(probe.kwargs["code"], s("int main(void) { return __builtin_clz(1); }"));

    let mut translator = root_translator(
        &lines,
        decisions("DECISIONS = {\"probe:cc_cv_have_clz\": \"no\"}"),
        &["configure.ac"],
    );
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    let [variable] = calls.as_slice() else {
        panic!("{calls:?}")
    };
    assert_eq!(variable.fn_name, "checks.M4_VARIABLE");
    assert_eq!(variable.args, vec![s("cc_cv_have_clz"), s("no")]);
}

#[test]
fn test_quoted_elements_of_a_comma_list() {
    // `AC_CHECK_DECLS([[basename], strndup])`: m4 strips the element's own quotes.
    let mut lines = strs(&["#! /bin/sh"]);
    lines.extend(call(1, "AC_CHECK_DECLS", &["[basename], strndup"], ""));
    let mut translator = root_translator(&lines, Decisions::default(), &["configure.ac"]);
    translator.translate().unwrap();
    let target = translator.translate_root("autoconf", "configure.ac").unwrap();
    let calls = as_calls(&target.checks);
    let [decls] = calls.as_slice() else { panic!("{calls:?}") };
    assert_eq!(decls.fn_name, "macros.AC_CHECK_DECLS");
    assert_eq!(decls.args, vec![l(&["basename", "strndup"])]);
}
