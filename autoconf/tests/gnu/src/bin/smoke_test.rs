//! Smoke test: the bundled autotools run end to end without host autotools.
//!
//! Runs under `autotools_test`, which provides the pinned autotools; prints unittest's framing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use autotools::{Autotools, run_command, scratch_dir};
use regex::Regex;

/// `m4_include([m4/local.m4])`; native perl on Windows joins the include path with a backslash.
static ACLOCAL_INCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"m4_include\(\[m4[/\\]local\.m4\]\)").expect("the pattern is valid"));

/// A failed check: the test's name and what was wrong.
struct Failure(&'static str, String);

/// One check over the shared fixture.
type Test = (&'static str, fn(&Fixture) -> Result<(), Failure>);

/// What `setUpClass` prepares.
struct Fixture {
    /// The installation under test.
    autotools: Autotools,
    /// The work tree the tools run in.
    work: PathBuf,
}

macro_rules! check {
    ($test:expr, $cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(Failure($test, format!($($msg)+)));
        }
    };
}

fn set_up_class() -> Result<Fixture, String> {
    let autotools =
        Autotools::new(&scratch_dir("autotools").map_err(|e| e.to_string())?, None).map_err(|e| e.to_string())?;
    let work = scratch_dir("smoke").map_err(|e| e.to_string())?;
    Ok(Fixture { autotools, work })
}

/// `Path.write_text(text, encoding="utf-8")`.
fn write_text(test: &'static str, path: &Path, text: &str) -> Result<(), Failure> {
    fs::write(path, text).map_err(|e| Failure(test, format!("{}: {e}", path.display())))
}

/// `Path.read_text(encoding="utf-8")`.
fn read_text(test: &'static str, path: &Path) -> Result<String, Failure> {
    fs::read_to_string(path).map_err(|e| Failure(test, format!("{}: {e}", path.display())))
}

fn test_versions(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_versions";
    let versions = f.autotools.versions(&f.work).map_err(|e| Failure(T, e.to_string()))?;
    let get = |tool: &str| versions.get(tool).map(String::as_str).unwrap_or("");
    check!(
        T,
        get("autoconf").contains(&f.autotools.autoconf_version),
        "{:?} not found in {:?} : {versions:?}",
        f.autotools.autoconf_version,
        get("autoconf")
    );
    check!(
        T,
        get("aclocal").contains(&f.autotools.automake_version),
        "{:?} not found in {:?} : {versions:?}",
        f.autotools.automake_version,
        get("aclocal")
    );
    check!(
        T,
        get("m4").contains("GNU M4"),
        "'GNU M4' not found in {:?} : {versions:?}",
        get("m4")
    );
    check!(
        T,
        get("perl").starts_with('v'),
        "perl version does not start with `v` : {versions:?}"
    );
    Ok(())
}

fn test_aclocal_autoconf_configure(f: &Fixture) -> Result<(), Failure> {
    const T: &str = "test_aclocal_autoconf_configure";
    let m4 = f.work.join("m4");
    fs::create_dir_all(&m4).map_err(|e| Failure(T, format!("{}: {e}", m4.display())))?;
    write_text(
        T,
        &m4.join("local.m4"),
        "AC_DEFUN([LOCAL_MACRO], [AC_SUBST([LOCAL_VALUE], [smoke])])\n",
    )?;
    write_text(
        T,
        &f.work.join("configure.ac"),
        "AC_INIT([smoke], [1.0])\n\
         AC_CONFIG_MACRO_DIRS([m4])\n\
         LOCAL_MACRO\n\
         AC_CONFIG_FILES([out.txt:out.txt.in])\n\
         AC_OUTPUT\n",
    )?;
    write_text(T, &f.work.join("out.txt.in"), "value=@LOCAL_VALUE@\n")?;

    let aclocal = f
        .autotools
        .run("aclocal", &["-I".to_string(), "m4".to_string()], &f.work, None, false)
        .map_err(|e| Failure(T, e.to_string()))?;
    check!(
        T,
        aclocal.returncode == 0,
        "{} != 0 : {}",
        aclocal.returncode,
        aclocal.stdout
    );
    let aclocal_m4 = read_text(T, &f.work.join("aclocal.m4"))?;
    check!(
        T,
        ACLOCAL_INCLUDE.is_match(&aclocal_m4),
        "Regex didn't match: {:?} not found in {aclocal_m4:?}",
        ACLOCAL_INCLUDE.as_str()
    );

    let autoconf = f
        .autotools
        .run("autoconf", &[], &f.work, None, false)
        .map_err(|e| Failure(T, e.to_string()))?;
    check!(
        T,
        autoconf.returncode == 0,
        "{} != 0 : {}",
        autoconf.returncode,
        autoconf.stdout
    );
    check!(
        T,
        f.work.join("configure").exists(),
        "configure script was not generated"
    );

    // `environment()` already carries CONFIG_SHELL in the space-free spelling configure needs
    // to re-exec itself.
    let env = f.autotools.environment(None);
    let argv = vec![f.autotools.shell.clone(), "./configure".to_string()];
    let configure = run_command(&argv, &f.work, &env).map_err(|e| Failure(T, e.to_string()))?;
    check!(
        T,
        configure.returncode == 0,
        "{} != 0 : {}",
        configure.returncode,
        configure.stdout
    );
    let out = read_text(T, &f.work.join("out.txt"))?;
    check!(T, out == "value=smoke\n", "{out:?} != 'value=smoke\\n'");
    Ok(())
}

fn main() -> ExitCode {
    let divider = "-".repeat(70);
    let banner = "=".repeat(70);
    let fixture = match set_up_class() {
        Ok(fixture) => fixture,
        Err(error) => {
            eprintln!(
                "{banner}\nERROR: setUpClass (__main__.AutotoolsSmokeTest)\n{divider}\n{error}\n\n{divider}\n\
                 Ran 0 tests\n\nFAILED (errors=1)"
            );
            return ExitCode::FAILURE;
        }
    };
    // unittest runs the methods in name order.
    let tests: [Test; 2] = [
        ("test_aclocal_autoconf_configure", test_aclocal_autoconf_configure),
        ("test_versions", test_versions),
    ];
    let mut failures: Vec<Failure> = Vec::new();
    for (name, test) in tests {
        match test(&fixture) {
            Ok(()) => eprint!("."),
            Err(failure) => {
                debug_assert_eq!(failure.0, name);
                eprint!("F");
                failures.push(failure);
            }
        }
    }
    eprintln!();
    for Failure(name, message) in &failures {
        eprintln!(
            "{banner}\nFAIL: {name} (__main__.AutotoolsSmokeTest.{name})\n{divider}\nAssertionError: {message}\n"
        );
    }
    eprintln!("{divider}\nRan {} tests\n", tests.len());
    if failures.is_empty() {
        eprintln!("OK");
        ExitCode::SUCCESS
    } else {
        eprintln!("FAILED (failures={})", failures.len());
        ExitCode::FAILURE
    }
}
