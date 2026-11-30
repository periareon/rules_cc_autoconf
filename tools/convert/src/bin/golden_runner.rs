//! Runner for `convert_golden_test` and `convert_project_golden_test`.
//!
//! `golden_test.bzl` drives it through the environment (`TEST_CONFIGURE_AC`, `TEST_M4_LIST`,
//! `TEST_ONLY`, `TEST_EXPECTED`, `TEST_EXPECTED_PATH`, `TEST_DECISIONS`,
//! `TEST_EXPECTED_DECISIONS`, `TEST_BUILDIFIER`, `TEST_ANNOTATE`, `TEST_PROJECT`, `TEST_SOURCES`,
//! `TEST_EXPECTED_MODULE`, ...); `--update` rewrites the expected files from a `bazel run`.
//! The Python is a `unittest.TestCase` with one test; this runs the same checks in the same
//! order, prints the failure the way the test would report it, and exits 1 on one.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use convert::autotools::{Autotools, rlocation, scratch_dir};
use convert::check::diff;
use convert::decisions::Decisions;
use convert::index::PortIndex;
use convert::markers;
use convert::project::{self as project_mod, ProjectOptions};
use convert::translate::{Options, Translator};
use convert::{bzl, emit, expand as expand_mod};
use indexmap::{IndexMap, IndexSet};

/// The rules_cc_autoconf version the goldens name: fixed, so a release does not change them.
const GOLDEN_VERSION: &str = "0.0.0";

/// `Decisions.skeleton`'s default title.
const SKELETON_TITLE: &str = "the rules_cc_autoconf converter";

/// How the test ends short of passing: `self.fail(...)` / a failed assertion (unittest's
/// `FAIL`), or an exception on the way (`ERROR`).
#[derive(Debug)]
enum Failure {
    /// An `AssertionError` with its message.
    Fail(String),
    /// Any other exception, with its message.
    Error(String),
}

impl<E: std::fmt::Display> From<E> for Failure {
    fn from(error: E) -> Self {
        Failure::Error(error.to_string())
    }
}

/// The test's `Result`.
type TestResult<T> = Result<T, Failure>;

/// `self.fail(message)`.
fn fail<T>(message: impl Into<String>) -> TestResult<T> {
    Err(Failure::Fail(message.into()))
}

/// The environment variable `name`, None when unset or empty (`os.environ.get(name)` read
/// as a condition).
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `os.environ[name]`: a `KeyError` when unset.
fn env_required(name: &str) -> TestResult<String> {
    std::env::var(name).map_err(|_| Failure::Error(format!("KeyError: '{name}'")))
}

/// The runfile `rloc` (`_rlocation`): `FileNotFoundError` when the runfiles lack it.
///
/// NOTE(port): the Python raised `RuntimeError("no runfiles: ...")` when the process had no
/// runfiles at all; the crate's `rlocation` answers None for both, so both read as not found.
fn rlocation_of(rloc: &str) -> TestResult<PathBuf> {
    match rlocation(rloc) {
        Some(found) if found.exists() => Ok(found),
        _ => Err(Failure::Error(format!("runfile not found: {rloc}"))),
    }
}

/// `Path.read_text(encoding="utf-8")`.
fn read_text(path: &Path) -> TestResult<String> {
    let text = std::fs::read_to_string(path).map_err(|error| Failure::Error(format!("{}: {error}", path.display())))?;
    Ok(universal_newlines(&text))
}

/// `Path.read_text(encoding="utf-8", errors="replace")`.
fn read_text_replace(path: &Path) -> TestResult<String> {
    let bytes = std::fs::read(path).map_err(|error| Failure::Error(format!("{}: {error}", path.display())))?;
    Ok(universal_newlines(&String::from_utf8_lossy(&bytes)))
}

/// `Path.write_text(text, encoding="utf-8", newline="\n")`.
fn write_text(path: &Path, text: &str) -> TestResult<()> {
    std::fs::write(path, text).map_err(|error| Failure::Error(format!("{}: {error}", path.display())))
}

/// Python's text-mode newline translation.
fn universal_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Python's `str.splitlines()`: every line break, not just `\n`, no trailing empty line.
fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Python's `repr()` of a string.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `repr(sorted(items))`.
fn sorted_repr<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    let mut sorted: Vec<&String> = items.into_iter().collect();
    sorted.sort();
    format!("[{}]", sorted.iter().map(|s| py_repr(s)).collect::<Vec<_>>().join(", "))
}

/// `Path(name).stem`.
fn stem(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(0) | None => base,
        Some(dot) => &base[..dot],
    }
}

/// The decisions file `TEST_DECISIONS` names, or none.
fn load_decisions() -> TestResult<Decisions> {
    match env_var("TEST_DECISIONS") {
        Some(rloc) => Ok(Decisions::load(Some(&rlocation_of(&rloc)?))?),
        None => Ok(Decisions::default()),
    }
}

/// What a conversion leaves for the checks: its outputs, the summary line, the decisions file
/// the converter would write for the input, and the decisions after the run (the Python
/// mutates the one it was given).
struct Converted {
    /// The BUILD text (per-file mode) or the autoconf.bzl text (project mode).
    build: String,
    /// The MODULE.bazel text (project mode only).
    module: String,
    /// The summary line printed.
    summary: String,
    /// The decisions skeleton for this input when run without a decisions file.
    skeleton: String,
    /// The decisions, with the requests the run made.
    decisions: Decisions,
}

/// Per-file mode: one gnulib module against the ports.
///
/// Returns (BUILD text, summary, the decisions file the converter would write
/// for this module when run without one).
fn convert_module(
    configure_ac: &Path,
    m4_files: &[PathBuf],
    only: &[String],
    decisions: Decisions,
) -> TestResult<Converted> {
    let autotools = Autotools::new(&scratch_dir("golden-autotools")?, None)?;
    let src = scratch_dir("golden-src")?;
    std::fs::copy(configure_ac, src.join("configure.ac"))?;
    let work = scratch_dir("golden-work")?;
    let expansion = expand_mod::expand(&autotools, &src, &work, Some(m4_files), &[], false)?;
    let tree = markers::parse(&expansion.read()?)?;
    let index = PortIndex::from_snapshot(None)?;
    let mut sources: IndexMap<String, String> = IndexMap::new();
    for relative in &expansion.m4_files {
        let path = work.join(relative);
        if path.is_file() {
            sources.insert(relative.clone(), read_text_replace(&path)?);
        }
    }
    let options = Options {
        repo: String::new(),
        in_repo: true,
        layout: "per-file".to_string(),
        package_prefix: "m4/".to_string(),
        gnulib_commit: None,
    };
    let selected: IndexSet<String> = only.iter().cloned().collect();
    let mut translator = Translator::new(
        tree,
        Some(index.clone()),
        &selected,
        &sources,
        options.clone(),
        None,
        Some(decisions),
    );
    let mut packages = translator.translate()?;
    let mut asking = Translator::new(
        markers::parse(&expansion.read()?)?,
        Some(index),
        &selected,
        &sources,
        options,
        None,
        Some(Decisions::default()),
    );
    asking.translate()?;
    let title = match only.first() {
        Some(first) => format!("converting {}", stem(first)),
        None => "converting".to_string(),
    };
    let skeleton = asking.decisions.skeleton(&title, GOLDEN_VERSION);
    if packages.len() != 1 {
        let paths: Vec<&String> = packages.iter().map(|p| &p.path).collect();
        return Err(Failure::Error(format!(
            "expected one package, got [{}]",
            paths.iter().map(|p| py_repr(p)).collect::<Vec<_>>().join(", ")
        )));
    }
    let package = &mut packages[0];
    if env_var("TEST_ANNOTATE").is_none() {
        emit::strip_annotations(package);
    }
    let text = emit::render_package(package, "", true);
    let summary = format!(
        "unresolved={} inlined={} pending={}",
        sorted_repr(translator.report.unresolved.iter()),
        sorted_repr(translator.report.inlined.iter()),
        sorted_repr(translator.decisions.pending.keys())
    );
    Ok(Converted {
        build: text,
        module: String::new(),
        summary,
        skeleton,
        decisions: translator.decisions,
    })
}

/// Project mode on a source tree recreated from runfiles.
///
/// Returns (autoconf.bzl, MODULE, summary, the decisions file the converter
/// would write for the project when run without one).
fn convert_project(listing: &Path, mut decisions: Decisions) -> TestResult<Converted> {
    let src = scratch_dir("golden-project-src")?;
    for line in splitlines(&read_text(listing)?) {
        if line.trim().is_empty() {
            continue;
        }
        let Some((rloc, relative)) = line.split_once('\t') else {
            return Err(Failure::Error(format!(
                "ValueError: not enough values to unpack (expected 2, got 1): {line}"
            )));
        };
        let target = src.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(rlocation_of(rloc)?, &target)?;
    }
    let autotools = Autotools::new(&scratch_dir("golden-autotools")?, None)?;
    let work = scratch_dir("golden-project-work")?;
    let index = PortIndex::from_snapshot(None)?;
    let wraps: Vec<String> = index
        .ports
        .iter()
        .filter(|p| p.package.starts_with("autoconf/macros/"))
        .map(|p| p.basename().to_string())
        .collect();
    let expansion = expand_mod::expand(&autotools, &src, &work, None, &wraps, true)?;
    let tree = markers::parse(&expansion.read()?)?;
    let options = ProjectOptions::default();
    let mut result = project_mod::convert_project(
        tree,
        &expansion,
        &src,
        Some(&index),
        "0.0.0",
        Some(&mut decisions),
        None,
        &options,
    )?;
    let mut asked = Decisions::default();
    project_mod::convert_project(
        markers::parse(&expansion.read()?)?,
        &expansion,
        &src,
        Some(&index),
        "0.0.0",
        Some(&mut asked),
        None,
        &options,
    )?;
    let title = format!("converting {} {}", result.name, result.version)
        .trim()
        .to_string();
    let skeleton = asked.skeleton(&title, GOLDEN_VERSION);
    if env_var("TEST_ANNOTATE").is_none() {
        emit::strip_annotations(&mut result.package);
    }
    let build = bzl::to_bzl(
        &emit::render_package(&result.package, bzl::RULES_REPO, false),
        &[],
        false,
    )?;
    let summary = format!(
        "notes={} warnings={} pending={}",
        result.notes.len(),
        expansion.warnings.len(),
        sorted_repr(decisions.pending.keys())
    );
    Ok(Converted {
        build,
        module: result.module_bazel,
        summary,
        skeleton,
        decisions,
    })
}

/// buildifier's findings for `text` as a file called `filename` ("" when clean).
///
/// Runs `buildifier -lint=warn -warnings=all -mode=check`: the converter's
/// output must be a fixed point of the formatter and free of every lint.
fn lint(text: &str, filename: &str) -> TestResult<String> {
    let buildifier = rlocation_of(&env_required("TEST_BUILDIFIER")?)?;
    let directory = scratch_dir("golden-lint")?;
    let path = directory.join(filename);
    write_text(&path, text)?;
    // buildifier_prebuilt's wrapper changes to BUILD_WORKING_DIRECTORY under
    // `bazel run`: give it an absolute path and no such directory.
    let (mut reader, writer) = std::io::pipe()?;
    let stderr = writer.try_clone()?;
    let mut child = Command::new(&buildifier)
        .args(["-lint=warn", "-warnings=all", "-mode=check"])
        .arg(&path)
        .current_dir(&directory)
        .env_remove("BUILD_WORKING_DIRECTORY")
        .env_remove("BUILD_WORKSPACE_DIRECTORY")
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(stderr))
        .spawn()?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    let status = child.wait()?;
    if status.success() {
        return Ok(String::new());
    }
    let stdout = universal_newlines(&String::from_utf8_lossy(&bytes));
    let findings = stdout.trim();
    Ok(if findings.is_empty() {
        format!("buildifier exited {}", status.code().unwrap_or(-1))
    } else {
        findings.to_string()
    })
}

/// The one test, `GoldenTest`.
struct GoldenTest {
    /// `--update` was given: the expected files are rewritten instead of compared.
    update: bool,
}

impl GoldenTest {
    /// Every request must be answered by the decisions file (no silent omissions).
    fn check_decided(&self, decisions: &Decisions) -> TestResult<()> {
        if !decisions.pending.is_empty() {
            if let Some(outputs) = env_var("TEST_UNDECLARED_OUTPUTS_DIR") {
                write_text(
                    &Path::new(&outputs).join("decisions.needed.bzl"),
                    &decisions.skeleton(SKELETON_TITLE, GOLDEN_VERSION),
                )?;
            }
            if self.update {
                println!(
                    "decisions needed:\n{}",
                    decisions.skeleton(SKELETON_TITLE, GOLDEN_VERSION)
                );
            }
            return fail(format!(
                "decisions required (add them to the decisions file):\n{}",
                decisions.report_lines().join("\n")
            ));
        }
        let unused = decisions.unused();
        if !unused.is_empty() {
            return fail(format!("{} != [] : unused decisions", sorted_repr(unused.iter())));
        }
        Ok(())
    }

    /// buildifier is clean on the generated `filename`.
    fn check_lint(&self, text: &str, filename: &str) -> TestResult<()> {
        let findings = lint(text, filename)?;
        if !findings.is_empty() {
            return fail(format!(
                "{} != '' : buildifier is not clean on the generated {filename}:\n{findings}",
                py_repr(&findings)
            ));
        }
        Ok(())
    }

    /// `actual` equals the expected file, or replaces it with `--update`.
    fn compare(&self, actual: &str, expected_rloc: &str, expected_path: &str, name: &str) -> TestResult<()> {
        if self.update {
            let Some(root) = env_var("BUILD_WORKSPACE_DIRECTORY") else {
                return fail("--update needs `bazel run`");
            };
            let target = Path::new(&root).join(expected_path);
            write_text(&target, actual)?;
            println!("updated {}", target.display());
            return Ok(());
        }
        let expected = read_text(&rlocation_of(expected_rloc)?)?.replace("\r\n", "\n");
        if let Some(outputs) = env_var("TEST_UNDECLARED_OUTPUTS_DIR") {
            write_text(&Path::new(&outputs).join(name), actual)?;
        }
        let delta = diff(
            &splitlines(&expected),
            &splitlines(actual),
            Some(expected_path),
            Some(name),
        );
        if !delta.is_empty() {
            return fail(format!(
                "converter output changed; run with `-- --update` to accept:\n```diff\n{delta}\n```"
            ));
        }
        Ok(())
    }

    /// The decisions file the converter writes for this input equals `expected_decisions`.
    fn check_skeleton(&self, skeleton: &str) -> TestResult<()> {
        let Some(expected) = env_var("TEST_EXPECTED_DECISIONS") else {
            return Ok(());
        };
        self.check_lint(skeleton, "decisions.bzl")?;
        self.compare(
            skeleton,
            &expected,
            &env_required("TEST_EXPECTED_DECISIONS_PATH")?,
            "actual.decisions.bzl",
        )
    }

    /// `test_matches_expected`.
    fn test_matches_expected(&self) -> TestResult<()> {
        let decisions = load_decisions()?;
        if env_var("TEST_PROJECT").is_some() {
            let listing = rlocation_of(&env_required("TEST_SOURCES")?)?;
            let converted = convert_project(&listing, decisions)?;
            println!("{}", converted.summary);
            self.check_decided(&converted.decisions)?;
            self.check_lint(&converted.build, bzl::BZL_NAME)?;
            self.check_lint(&converted.module, "MODULE.bazel")?;
            self.compare(
                &converted.build,
                &env_required("TEST_EXPECTED")?,
                &env_required("TEST_EXPECTED_PATH")?,
                "actual.autoconf.bzl",
            )?;
            self.compare(
                &converted.module,
                &env_required("TEST_EXPECTED_MODULE")?,
                &env_required("TEST_EXPECTED_MODULE_PATH")?,
                "actual.MODULE.bazel",
            )?;
            self.check_skeleton(&converted.skeleton)?;
            return Ok(());
        }
        let configure_ac = rlocation_of(&env_required("TEST_CONFIGURE_AC")?)?;
        let m4_list = rlocation_of(&env_required("TEST_M4_LIST")?)?;
        let mut m4_files: Vec<PathBuf> = Vec::new();
        for line in splitlines(&read_text(&m4_list)?) {
            if !line.trim().is_empty() {
                m4_files.push(rlocation_of(line.trim())?);
            }
        }
        let only: Vec<String> = env_required("TEST_ONLY")?
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let converted = convert_module(&configure_ac, &m4_files, &only, decisions)?;
        println!("{}", converted.summary);
        self.check_decided(&converted.decisions)?;
        self.check_lint(&converted.build, "BUILD.bazel")?;
        self.compare(
            &converted.build,
            &env_required("TEST_EXPECTED")?,
            &env_required("TEST_EXPECTED_PATH")?,
            "actual.BUILD",
        )?;
        self.check_skeleton(&converted.skeleton)
    }
}

/// Run the test; the exit status is unittest's: 0 when it passes, 1 on a failure or an error.
fn main() {
    let update = std::env::args().skip(1).any(|arg| arg == "--update");
    let test = GoldenTest { update };
    let rule = "-".repeat(70);
    let double = "=".repeat(70);
    match test.test_matches_expected() {
        Ok(()) => {
            eprintln!(".\n{rule}\nRan 1 test\n\nOK");
        }
        Err(failure) => {
            let (mark, kind, counted, message) = match failure {
                Failure::Fail(message) => ("F", "FAIL", "failures", format!("AssertionError: {message}")),
                Failure::Error(message) => ("E", "ERROR", "errors", message),
            };
            eprintln!(
                "{mark}\n{double}\n{kind}: test_matches_expected (__main__.GoldenTest.test_matches_expected)\n{rule}\n\
                 {message}\n\n{rule}\nRan 1 test\n\nFAILED ({counted}=1)"
            );
            std::process::exit(1);
        }
    }
}
