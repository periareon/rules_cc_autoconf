//! The instrumented expansion against the bundled autoconf.
//!
//! Pins the claims the converter is built on: AC_DEFUN bodies are delimited and located,
//! AC_REQUIRE'd bodies are hoisted ahead of the requirer and never nested in it, direct calls
//! nest, argument and program payloads round-trip, and autom4te accepts the markers.  Runs
//! under `autotools_test`, which provides the pinned autotools.

use std::process::ExitCode;

use convert::autotools::{Autotools, scratch_dir};
use convert::expand::{Expansion, expand};
use convert::markers::{Kind, NodeRef, Tree, parse};

const RT_M4: &str = r#"# Fixture macros.
AC_DEFUN([RT_A],
[
  AC_REQUIRE([RT_B])
  AC_CHECK_HEADERS([stdio.h stdlib.h])
  AC_DEFINE([A_DEF], [1], [Defined by RT_A.])
  if test "$ac_cv_header_stdio_h" = yes; then
    AC_SUBST([A_VAR], [yes])
  fi
])

AC_DEFUN_ONCE([RT_B],
[
  AC_CHECK_FUNCS_ONCE([malloc])
  AC_SUBST([B_VAR], [x])
])

AC_DEFUN([RT_C],
[
  RT_D([arg1], [arg 2])
  AC_CACHE_CHECK([whether it runs], [rt_cv_runs],
    [AC_RUN_IFELSE(
       [AC_LANG_PROGRAM([[#include <stdio.h>
         int a@<:@2@:>@;]], [[return a[0];]])],
       [rt_cv_runs=yes],
       [rt_cv_runs=no],
       [case "$host_os" in
          mingw* | windows*) rt_cv_runs="guessing yes" ;;
          *)                 rt_cv_runs="guessing no" ;;
        esac
       ])])
])

AC_DEFUN([RT_D],
[
  AC_CHECK_TYPE([size_t])
  AC_MSG_WARN([$1 and $2])
])
"#;

const CONFIGURE_AC: &str = "AC_INIT([fixture], [1.2.3], [bugs@example.org])
AC_CONFIG_MACRO_DIRS([m4])
AC_CONFIG_HEADERS([config.h])
AC_PROG_CC
RT_A
RT_C
AC_OUTPUT
";

/// A failed check: the test's name and what was wrong.
struct Failure(&'static str, String);

/// One check over the shared fixture.
type Test = fn(&Fixture) -> Result<(), Failure>;

/// The fixture expanded once, shared by the checks.
struct Fixture {
    /// The expansion.
    expansion: Expansion,
    /// Its marker tree.
    tree: Tree,
}

macro_rules! check {
    ($test:expr, $cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(Failure($test, format!($($msg)+)));
        }
    };
}

fn set_up() -> Result<Fixture, String> {
    let autotools =
        Autotools::new(&scratch_dir("autotools").map_err(|e| e.to_string())?, None).map_err(|e| e.to_string())?;
    let src = scratch_dir("fixture-src").map_err(|e| e.to_string())?;
    std::fs::create_dir_all(src.join("m4")).map_err(|e| e.to_string())?;
    std::fs::write(src.join("m4/rt.m4"), RT_M4).map_err(|e| e.to_string())?;
    std::fs::write(src.join("configure.ac"), CONFIGURE_AC).map_err(|e| e.to_string())?;
    let work = scratch_dir("fixture-work").map_err(|e| e.to_string())?;
    let expansion = expand(&autotools, &src, &work, None, &[], false).map_err(|e| e.to_string())?;
    let text = expansion.read().map_err(|e| e.to_string())?;
    let tree = parse(&text).map_err(|e| e.to_string())?;
    Ok(Fixture { expansion, tree })
}

fn names(tree: &Tree, nodes: &[NodeRef]) -> Vec<String> {
    nodes.iter().map(|n| tree[*n].name.clone()).collect()
}

fn args(tree: &Tree, nodes: &[NodeRef]) -> Vec<Vec<String>> {
    nodes.iter().map(|n| tree[*n].args.clone()).collect()
}

fn one(tree: &Tree, test: &'static str, nodes: Vec<NodeRef>, what: &str) -> Result<NodeRef, Failure> {
    match nodes.as_slice() {
        [node] => Ok(*node),
        _ => Err(Failure(
            test,
            format!("expected one {what}, got {:?}", names(tree, &nodes)),
        )),
    }
}

fn test_autom4te_accepted_the_markers(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_autom4te_accepted_the_markers";
    check!(T, f.tree.warnings.is_empty(), "tree warnings: {:?}", f.tree.warnings);
    let forbidden: Vec<&String> = f
        .expansion
        .warnings
        .iter()
        .filter(|w| w.contains("possibly undefined macro"))
        .collect();
    check!(T, forbidden.is_empty(), "{forbidden:?}\n{}", f.expansion.autom4te_log);
    check!(
        T,
        !f.expansion.warnings.join("\n").contains("autom4te exited"),
        "{}",
        f.expansion.autom4te_log
    );
    check!(
        T,
        f.expansion.m4_files == ["m4/rt.m4"],
        "m4 files: {:?}",
        f.expansion.m4_files
    );
    Ok(())
}

fn test_defuns_are_located_and_ordered(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_defuns_are_located_and_ordered";
    let tree = &f.tree;
    let defuns = tree.defuns(false);
    let defun_names = names(tree, &defuns);
    let index = |name: &str| defun_names.iter().position(|n| n == name);
    // RT_B is required by RT_A: hoisted ahead of it, not nested in it.
    check!(
        T,
        index("RT_B") < index("RT_A") && index("RT_B").is_some(),
        "{defun_names:?}"
    );
    let rt_a = one(tree, T, tree.find("RT_A"), "RT_A")?;
    check!(
        T,
        !names(tree, &rt_a.walk(tree)).iter().any(|n| n == "RT_B"),
        "RT_B nested in RT_A"
    );
    check!(
        T,
        tree[rt_a].loc_file().as_deref() == Some("m4/rt.m4"),
        "loc_file {:?}",
        tree[rt_a].loc_file()
    );
    check!(
        T,
        tree[rt_a].loc_line() == Some(2),
        "loc_line {:?}",
        tree[rt_a].loc_line()
    );
    let rt_b = one(tree, T, tree.find("RT_B"), "RT_B")?;
    check!(
        T,
        tree[rt_b].loc_line() == Some(12),
        "RT_B loc_line {:?}",
        tree[rt_b].loc_line()
    );
    // RT_D is called directly by RT_C: nested, with its arguments.
    let rt_c = one(tree, T, tree.find("RT_C"), "RT_C")?;
    let rt_d = one(
        tree,
        T,
        rt_c.children(tree)
            .into_iter()
            .filter(|c| tree[*c].name == "RT_D")
            .collect(),
        "RT_D child of RT_C",
    )?;
    check!(
        T,
        tree[rt_d].args == ["arg1", "arg 2"],
        "RT_D args {:?}",
        tree[rt_d].args
    );
    check!(
        T,
        tree[rt_d].loc_line() == Some(34),
        "RT_D loc_line {:?}",
        tree[rt_d].loc_line()
    );
    // Internal registrations created by *_ONCE are visible but flagged.
    let internal: Vec<String> = tree
        .defuns(true)
        .into_iter()
        .filter(|n| tree[*n].is_internal())
        .map(|n| tree[n].name.clone())
        .collect();
    check!(
        T,
        internal.iter().any(|n| n == "_AC_Func_malloc"),
        "internal defuns: {internal:?}"
    );
    check!(
        T,
        !defun_names.iter().any(|n| n == "_AC_Func_malloc"),
        "internal defun listed: {defun_names:?}"
    );
    Ok(())
}

fn test_leaf_calls_and_arguments(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_leaf_calls_and_arguments";
    let tree = &f.tree;
    let rt_a = one(tree, T, tree.find("RT_A"), "RT_A")?;
    // The body's own AC_REQUIRE; the ones nested in AC_CHECK_HEADERS' expansion
    // (AC_CHECK_INCLUDES_DEFAULT) belong to that call.
    let direct = args(tree, &rt_a.direct_calls(tree, Some("AC_REQUIRE")));
    check!(T, direct == [vec!["RT_B".to_string()]], "direct AC_REQUIREs {direct:?}");
    let all = args(tree, &rt_a.calls(tree, Some("AC_REQUIRE")));
    check!(
        T,
        all.contains(&vec!["AC_CHECK_INCLUDES_DEFAULT".to_string()]),
        "AC_REQUIREs {all:?}"
    );
    let headers = one(tree, T, rt_a.calls(tree, Some("AC_CHECK_HEADERS")), "AC_CHECK_HEADERS")?;
    check!(
        T,
        tree[headers].args == ["stdio.h stdlib.h"],
        "{:?}",
        tree[headers].args
    );
    // AC_CHECK_HEADERS expands to AC_DEFINEs of its own (HAVE_STDIO_H...); the body's
    // AC_DEFINE is the one direct child.
    let define = one(tree, T, rt_a.direct_calls(tree, Some("AC_DEFINE")), "direct AC_DEFINE")?;
    check!(
        T,
        tree[define].args == ["A_DEF", "1", "Defined by RT_A."],
        "{:?}",
        tree[define].args
    );
    let defines = args(tree, &headers.calls(tree, Some("AC_DEFINE")));
    check!(
        T,
        defines == [vec!["HAVE_STDIO_H".to_string()], vec!["HAVE_STDLIB_H".to_string()]],
        "{defines:?}"
    );
    // The residual shell between markers keeps the control flow.
    let shell = tree[rt_a].shell();
    check!(
        T,
        shell.contains("if test \"$ac_cv_header_stdio_h\" = yes; then"),
        "shell:\n{shell}"
    );
    let subst = one(tree, T, rt_a.direct_calls(tree, Some("AC_SUBST")), "direct AC_SUBST")?;
    check!(T, tree[subst].args == ["A_VAR", "yes"], "{:?}", tree[subst].args);
    let rt_b = one(tree, T, tree.find("RT_B"), "RT_B")?;
    let funcs_once = one(
        tree,
        T,
        rt_b.direct_calls(tree, Some("AC_CHECK_FUNCS_ONCE")),
        "AC_CHECK_FUNCS_ONCE",
    )?;
    check!(T, tree[funcs_once].args == ["malloc"], "{:?}", tree[funcs_once].args);
    Ok(())
}

fn test_run_ifelse_payloads(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_run_ifelse_payloads";
    let tree = &f.tree;
    let rt_c = one(tree, T, tree.find("RT_C"), "RT_C")?;
    let cache = one(tree, T, rt_c.calls(tree, Some("AC_CACHE_CHECK")), "AC_CACHE_CHECK")?;
    check!(
        T,
        tree[cache].args[..2] == ["whether it runs", "rt_cv_runs"],
        "{:?}",
        tree[cache].args
    );
    let run = one(tree, T, rt_c.calls(tree, Some("AC_RUN_IFELSE")), "AC_RUN_IFELSE")?;
    let run_args = &tree[run].args;
    check!(T, run_args.len() == 4, "{run_args:?}");
    check!(T, run_args[0].starts_with("AC_LANG_PROGRAM("), "{}", run_args[0]);
    check!(T, run_args[1] == "rt_cv_runs=yes", "{}", run_args[1]);
    check!(
        T,
        run_args[3].contains("mingw* | windows*) rt_cv_runs=\"guessing yes\" ;;"),
        "{}",
        run_args[3]
    );
    // The program is read back from the conftest heredoc of the expansion, fully expanded and
    // with the quadrigraph brackets restored.
    let shell = tree[run].shell();
    let program = run.program(tree);
    check!(T, program.is_some(), "no program:\n{shell}");
    let program = program.unwrap_or_default();
    check!(T, program.contains("int a[2];"), "{program}");
    check!(T, program.contains("return a[0];"), "{program}");
    check!(T, shell.contains("if test \"$cross_compiling\" = yes"), "{shell}");
    Ok(())
}

fn test_configure_ac_level_markers(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_configure_ac_level_markers";
    let tree = &f.tree;
    let init = one(tree, T, tree.find("AC_INIT"), "AC_INIT")?;
    check!(
        T,
        tree[init].args == ["fixture", "1.2.3", "bugs@example.org"],
        "{:?}",
        tree[init].args
    );
    let headers = one(
        tree,
        T,
        tree.find("AC_CONFIG_HEADERS")
            .into_iter()
            .filter(|n| tree[*n].kind == Kind::Call)
            .collect(),
        "AC_CONFIG_HEADERS call",
    )?;
    check!(T, tree[headers].args == ["config.h"], "{:?}", tree[headers].args);
    // Library macros are not instrumented: no range for AC_PROG_CC.
    check!(T, tree.find("AC_PROG_CC").is_empty(), "AC_PROG_CC has markers");
    Ok(())
}

fn main() -> ExitCode {
    let fixture = match set_up() {
        Ok(fixture) => fixture,
        Err(error) => {
            eprintln!("ERROR: setUpClass\n{error}");
            return ExitCode::FAILURE;
        }
    };
    let tests: [Test; 5] = [
        test_autom4te_accepted_the_markers,
        test_defuns_are_located_and_ordered,
        test_leaf_calls_and_arguments,
        test_run_ifelse_payloads,
        test_configure_ac_level_markers,
    ];
    let mut failures = 0;
    for test in tests {
        match test(&fixture) {
            Ok(()) => print!("."),
            Err(Failure(name, message)) => {
                failures += 1;
                println!("F\nFAIL: {name}\n{message}");
            }
        }
    }
    println!("\nRan {} tests", tests.len());
    if failures == 0 {
        println!("OK");
        ExitCode::SUCCESS
    } else {
        println!("FAILED (failures={failures})");
        ExitCode::FAILURE
    }
}
