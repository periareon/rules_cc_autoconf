//! Test runner for `gnu_autoconf_conformance_test`.
//!
//! Pipeline (each step fails fast):
//!
//! 1. Stage `configure.ac`, templates, aux files and candidate m4 files.
//! 2. `aclocal -I m4` with the bundled automake macros only.
//! 3. `autoconf`, with `m4_pattern_forbid` so unexpanded gnulib macros are errors.
//! 4. `configure` with the compiler, flags and environment of the Bazel C++ toolchain (as
//!    computed by the `autoconf` rule itself).
//! 5. Compare the rendered headers with the Bazel-generated ones.
//!
//! Everything needed to review a result is written to `TEST_UNDECLARED_OUTPUTS_DIR`: `gnu/` (the
//! configure work tree: config.h, subst.h, config.log, tool logs, environment), `bazel/` (the
//! Bazel headers), `<name>.diff` for every comparison that differs, `versions.json` and
//! `fingerprint.json`.  The staged inputs that come from pinned repositories (the m4 files, the
//! aux scripts) and `autom4te.cache` are removed once configure has run; `aclocal.m4` still
//! names the m4 files that were pulled in.
//!
//! The checks run in the order unittest ran the Python methods (by name) and the output keeps
//! unittest's framing; the exit code is non-zero on any failure or error.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use autotools::diff::diff;
use autotools::{
    Autotools, CompletedProcess, IS_WINDOWS, paths, posix, py_repr, rlocation, run_command, splitlines,
    universal_newlines,
};
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::Value;

/// The copts placeholder the toolchain description carries.
const COPTS_MARKER: &str = "{rules_cc_autoconf:copts}";
/// The linkopts placeholder the toolchain description carries.
const LINKOPTS_MARKER: &str = "{rules_cc_autoconf:linkopts}";
/// Where the toolchain description's link flags put a link's inputs.
const LINK_INPUTS_MARKER: &str = "{rules_cc_autoconf:link_inputs}";

/// Variables that are allowed to be missing from the templates.  These are produced by
/// autoconf/automake machinery rather than by the m4 macro under test.
const SKIPPED_OUTPUT_VARIABLES: &[&str] = &[
    "ECHO_C",
    "ECHO_N",
    "ECHO_T",
    "CXX",
    "CXXDEPMODE",
    "CXX_CHOICE",
    "DEPDIR",
    "CXXFLAGS",
    "PROTOTYPES",
    "LIBDL",
    "IGNORE_UNUSED_LIBRARIES_CFLAGS",
    "__PROTOTYPES",
    "ac_ct_CXX",
    "ac_ct_CC",
    "CC",
    "CFLAGS",
    "CPP",
    "CPPFLAGS",
    "DEFS",
    "EXEEXT",
    "LDFLAGS",
    "EGREP",
    "GREP",
    "LIBOBJS",
    "LIBS",
    "LTLIBOBJS",
    "OBJEXT",
    "PATH_SEPARATOR",
    "SHELL",
    "AWK",
    "LIB_ACL",
    "LIB_CLOCK_GETTIME",
    "LIB_DUPLOCALE",
    "LIB_EACCESS",
    "LIB_EXECINFO",
    "LIB_GETHRXTIME",
    "LIB_GETLOGIN",
    "LIB_MBRTOWC",
    "LIB_NANOSLEEP",
    "LIB_NL_LANGINFO",
    "LIB_POLL",
    "LIB_POSIX_SPAWN",
    "LIB_PTHREAD",
    "LIB_SCHED_YIELD",
    "LIB_SELECT",
    "LIB_SEMAPHORE",
    "LIB_SETLOCALE_NULL",
    "LIB_TIMER_TIME",
    "LIB_XATTR",
    "LIBICONV",
    "LIBREADLINE",
    "LIBSOCKET",
    "OBJDUMP",
    "LIBTERMCAP",
    // LIBSTDTHREAD: gl_STDTHREADLIB_BODY's AC_SUBST is expanded inside gl_THREADLIB_BODY's
    // `isoc` branch, which the default gl_use_threads=yes never executes, so GNU registers
    // the variable empty wherever only gl_THREADLIB runs; the ports reach the body through
    // the threadlib umbrella and compute it (`-lpthread` on a host without <threads.h>),
    // and GNU's executed value there is "$LIBPMULTITHREAD $SCHED_YIELD_LIB" with its space.
    // Compared again once the ports depend on the macros they AC_REQUIRE and a
    // three-valued substitution can be written.
    "LIBSTDTHREAD",
    "LIBTHREADLOCAL",
    "am__fastdepCXX_FALSE",
    "am__fastdepCXX_TRUE",
    "PRAGMA_COLUMNS",
    "GPGRT_CONFIG",
    "GETTEXT_MACRO_VERSION",
    "LIB_CRYPTO",
    "LTLIBGCRYPT",
    "LIBGMP",
    "LIBTEXTSTYLE",
    "LTLIBGMP",
    "LTLIBSIGSEGV",
    "LIBTEXTSTYLE_PREFIX",
    "LTLIBTEXTSTYLE",
    "SED",
    "MKDIR_P",
    "SET_MAKE",
    "POSUB",
    "INTL_MACOSX_LIBS",
    "YFLAGS",
    "INTLLIBS",
    "LIBINTL",
    "USE_NLS",
    "AM_VALGRINDFLAGS",
    "DEFAULT_VALGRINDFLAGS",
    "LOG_VALGRIND",
    "PARSE_DATETIME_BISON",
];

/// Prefixes of variables that are allowed to be missing from the templates.
const SKIPPED_VARIABLE_PREFIXES: &[&str] = &[
    "MSGMERGE",
    "PACKAGE_",
    "VALGRIND",
    "GL_MODULE_INDICATOR_PREFIX_",
    "GNULIB_TEST_",
    "LIBGCRYPT",
    "GL_GENERATE_",
    "ANSICXX",
    "RELOCATABLE",
    "LIBSIGSEGV",
    "AMDEP",
    "LIB_",
    "INSTALL",
    "LTLIB",
    "BISON",
    "HAVE_LD_OUTPUT_DEF",
    "HAVE_LD_VERSION_SCRIPT",
    "LDD",
    "ac_ct_",
    "GMSGFMT",
    "MSGFMT",
    "XGETTEXT",
    "am_",
    "YACC",
    "LOCALE_",
];

/// Suffixes of variables that are allowed to be missing from the templates.
const SKIPPED_VARIABLE_SUFFIXES: &[&str] = &["_LIBM"];

/// Variables kept although a prefix or suffix rule would skip them.
const KEEP_VARIABLES: &[&str] = &["HAVE_LIBM"];

/// Prepended to configure.ac so that an unexpanded gnulib macro aborts autoconf rather than
/// becoming a silent shell `command not found` at configure time.
const PATTERN_FORBID: &str = "m4_pattern_forbid([^gl_[A-Z]])\n\
                              m4_pattern_allow([^gl_ES$])\n\
                              m4_pattern_allow([^gl_LIBOBJS$])\n\
                              m4_pattern_allow([^gl_LTLIBOBJS$])\n";

fn should_skip_variable(name: &str) -> bool {
    if SKIPPED_OUTPUT_VARIABLES.contains(&name) {
        return true;
    }
    let kept = KEEP_VARIABLES.contains(&name);
    if SKIPPED_VARIABLE_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) && !kept {
        return true;
    }
    if SKIPPED_VARIABLE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) && !kept {
        return true;
    }
    // Lowercase names are internal autoconf variables.
    name.to_lowercase() == name
}

/// `#undef NAME` placeholders of a config.h.in.
static UNDEF_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#\s*undef\s+([A-Za-z_][A-Za-z0-9_]*)").expect("the pattern is valid"));

/// `@NAME@` placeholders of a subst template.
static SUBST_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Za-z_][A-Za-z0-9_]*)@").expect("the pattern is valid"));

fn parse_undef_placeholders(content: &str) -> IndexSet<String> {
    UNDEF_PLACEHOLDER
        .captures_iter(content)
        .map(|c| c[1].to_string())
        .collect()
}

fn parse_subst_placeholders(content: &str) -> IndexSet<String> {
    SUBST_PLACEHOLDER
        .captures_iter(content)
        .map(|c| c[1].to_string())
        .collect()
}

/// A `## ---- ##` banner line, as config.log separates its sections.
static SECTION_BANNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n## -+ ##").expect("the pattern is valid"));

/// The body of the config.log section titled `section_name`, stripped: from its three-line
/// banner to the next banner (or the end of the file).
fn extract_config_log_section(content: &str, section_name: &str) -> Option<String> {
    let header = Regex::new(&format!("## -+ ##\n## {} ##\n## -+ ##\n", regex::escape(section_name)))
        .expect("an escaped title keeps the pattern valid");
    let start = header.find(content)?.end();
    let rest = &content[start..];
    // NOTE(port): the Python's lazy `(.*?)(?=\n## -+ ##|\Z)` stops at the first banner after
    // the header, which is the same cut.
    let end = SECTION_BANNER.find(rest).map(|m| m.start()).unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}

/// `#define NAME` at the start of a confdefs.h line.
static CONFDEF_DEFINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#define\s+([\w\d_]+)").expect("the pattern is valid"));

/// The include-guard lines of confdefs.h.
static CONFDEF_GUARD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:#ifndef |#endif)").expect("the pattern is valid"));

/// Variable names from the `Output variables` and `confdefs.h` sections.
fn parse_expected_variables(config_log: &Path) -> Result<(IndexSet<String>, IndexSet<String>), String> {
    let content = read_text_replace(config_log)?;

    let mut output_vars: IndexSet<String> = IndexSet::new();
    let mut confdef_vars: IndexSet<String> = IndexSet::new();

    let section = extract_config_log_section(&content, "Output variables.")
        .ok_or_else(|| "ValueError: Unable to find `Output variables` section in config.log".to_string())?;
    for line in splitlines(&section) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let name = line.split_once('=').map(|(name, _)| name).unwrap_or(line).trim();
        if !name.is_empty() && !should_skip_variable(name) {
            output_vars.insert(name.to_string());
        }
    }

    let section = extract_config_log_section(&content, "confdefs.h.")
        .ok_or_else(|| "ValueError: Unable to find `confdefs.h` section in config.log".to_string())?;
    for line in splitlines(&section) {
        let line = line.trim();
        if line.starts_with("/* confdefs.h") {
            continue;
        }
        if line.is_empty() {
            break;
        }
        let Some(captures) = CONFDEF_DEFINE.captures(line) else {
            if CONFDEF_GUARD.is_match(line) {
                continue;
            }
            return Err(format!("ValueError: Unexpected confdefs.h value: `{line}`"));
        };
        if !should_skip_variable(&captures[1]) {
            confdef_vars.insert(captures[1].to_string());
        }
    }

    Ok((output_vars, confdef_vars))
}

/// `name=value` pairs from the `Cache variables` section of config.log.
fn parse_cache_variables(config_log: &Path) -> Result<IndexMap<String, String>, String> {
    let content = read_text_replace(config_log)?;
    let mut values: IndexMap<String, String> = IndexMap::new();
    let Some(section) = extract_config_log_section(&content, "Cache variables.").filter(|s| !s.is_empty()) else {
        return Ok(values);
    };
    for line in splitlines(&section) {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let mut value = value.trim();
        if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
            value = &value[1..value.len() - 1];
        }
        values.insert(name.trim().to_string(), value.to_string());
    }
    Ok(values)
}

/// Python's truth value of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python's `str()` of a JSON value, for the strings and scalars a result file holds.
fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python's `repr()` of a JSON value (`None`, `True`, a quoted string, a number).
fn py_repr_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => py_repr(s),
        Some(other) => py_str(other),
    }
}

/// Normalise a Bazel or GNU cache value for a loose comparison.
fn loose(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "no".to_string();
    };
    if let Value::Bool(b) = value {
        return if *b { "yes" } else { "no" }.to_string();
    }
    if value.is_null() {
        return "no".to_string();
    }
    let text = py_str(value);
    let text = text.trim();
    match text {
        "1" | "true" | "True" => "yes".to_string(),
        "0" | "false" | "False" | "" => "no".to_string(),
        other => other.to_string(),
    }
}

/// cl.exe has no #include_next.  GNU gnulib then puts the header's absolute path into NEXT_*_H
/// (empty here, as gl_ABSOLUTE_HEADER cannot read cl's preprocessor output) and `include` into
/// INCLUDE_NEXT, while the Bazel port inlines the system header into NEXT_*_H and leaves
/// INCLUDE_NEXT empty so the directive becomes a null directive.  The two designs cannot agree,
/// so the include-next family is not compared on MSVC.
static MSVC_INCLUDE_NEXT_VARIABLES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[A-Za-z0-9]+_)*(?:INCLUDE_NEXT(?:_AS_FIRST_DIRECTIVE)?|NEXT(?:_AS_FIRST_DIRECTIVE)?_[A-Z0-9_]+_H)$",
    )
    .expect("the pattern is valid")
});

/// What the divergence note says about the MSVC exclusion.
const MSVC_INCLUDE_NEXT_NOTE: &str = "INCLUDE_NEXT and NEXT_*_H are not compared on MSVC: cl has no #include_next, \
                                      GNU falls back to absolute header paths and Bazel inlines the header.";

/// The name a `#define` or `#undef` line (possibly inside a comment) defines.
static DEFINED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:/\*\s*)?#\s*(?:define|undef)\s+([A-Za-z_][A-Za-z0-9_]*)").expect("the pattern is valid")
});

/// The include guard opening an inlined system header.
static INLINED_HEADER_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#ifndef (_RCCAC_GL_NEXT_INLINED_\w+)$").expect("the pattern is valid"));

/// A `#define NAME` line.
static DEFINE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*#\s*define\s+\w+").expect("the pattern is valid"));

/// Group each line with the continuation of a multi-line value.
///
/// A system header the Bazel port inlined into NEXT_*_H on MSVC follows its `#define` line,
/// bracketed by an `_RCCAC_GL_NEXT_INLINED_*` include guard.  The value ends with a newline, so
/// the template's closing quote (or, in an unquoted template, an empty line) trails the guard.
fn logical_lines(lines: &[String]) -> Vec<&[String]> {
    let mut groups: Vec<&[String]> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let mut end = i;
        let start = lines.get(i + 1).and_then(|next| INLINED_HEADER_START.captures(next));
        if let Some(start) = start
            && DEFINE_LINE.is_match(&lines[i])
        {
            let closing = format!("#endif /* {} */", &start[1]);
            end = i + 1;
            while end < lines.len() && lines[end] != closing {
                end += 1;
            }
            if end + 1 < lines.len() && (lines[end + 1] == "\"" || lines[end + 1].is_empty()) {
                end += 1;
            }
        }
        groups.push(&lines[i..(end + 1).min(lines.len())]);
        i = end + 1;
    }
    groups
}

/// configure builds library variables by concatenation (gl_FILE_HAS_ACL's "$FILE_HAS_ACL_LIB
/// $LIB_SELINUX"), which can leave whitespace at either end of a value; it separates nothing
/// there.
static SUBST_EDGE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^(#define SUBST_\S+ )"\s*(.*?)\s*"$"#).expect("the pattern is valid"));

fn strip_subst_edge_whitespace(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| SUBST_EDGE_WHITESPACE.replace_all(&line, "${1}\"${2}\"").into_owned())
        .collect()
}

/// A header split on `\n` only.
///
/// `str.splitlines` folds `\r\n` into `\n` and forgets whether the file ended with a newline,
/// so the comparison keeps both.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Header {
    /// The lines, without their `\n`.
    lines: Vec<String>,
    /// Whether the file ended with a newline.
    final_newline: bool,
}

impl Header {
    fn read(path: &Path) -> Result<Header, String> {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let text = String::from_utf8(bytes).map_err(|e| format!("UnicodeDecodeError: {}: {e}", path.display()))?;
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let final_newline = lines.last().is_some_and(String::is_empty);
        if final_newline {
            lines.pop();
        }
        Ok(Header { lines, final_newline })
    }

    fn display(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.lines.iter().map(|line| line.replace('\r', "\\r")).collect();
        if !self.final_newline {
            lines.push("\\ No newline at end of file".to_string());
        }
        lines
    }
}

/// Whether `line` mentions one of `names` as a whole word: no `[A-Za-z0-9]` right before it
/// (a prefix such as `SUBST_` is allowed) and no `[A-Za-z0-9_]` right after it.
fn mentions(line: &str, names: &[String]) -> bool {
    let bytes = line.as_bytes();
    let before_ok = |p: usize| p == 0 || !bytes[p - 1].is_ascii_alphanumeric();
    let after_ok = |p: usize| p >= bytes.len() || !(bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_');
    for name in names {
        if name.is_empty() {
            continue;
        }
        for (p, _) in line.char_indices() {
            if line[p..].starts_with(name.as_str()) && before_ok(p) && after_ok(p + name.len()) {
                return true;
            }
        }
    }
    false
}

/// Drop lines mentioning any of `names` as a whole word or defining a name matching `patterns`.
///
/// A multi-line string value goes with its `#define` line.
fn mask(lines: &[String], names: &[String], patterns: &[&Regex]) -> Vec<String> {
    if names.is_empty() && patterns.is_empty() {
        return lines.to_vec();
    }
    let hidden = |first: &str| -> bool {
        if mentions(first, names) {
            return true;
        }
        DEFINED_NAME
            .captures(first)
            .is_some_and(|m| patterns.iter().any(|p| p.is_match(&m[1])))
    };
    let mut kept: Vec<String> = Vec::new();
    for group in logical_lines(lines) {
        if !hidden(&group[0]) {
            kept.extend(group.iter().cloned());
        }
    }
    kept
}

/// Mirror `CheckRunner::filter_error_flags` from the Bazel checker.
///
/// The checker strips warning-as-error promotions (and clang's
/// `-Wincompatible-library-redeclaration`, which breaks autoconf's K&R function probes) before
/// running probes, so the oracle must too.
fn filter_flags(flags: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    for flag in flags {
        let flag = flag.as_str();
        if flag == COPTS_MARKER || flag == LINKOPTS_MARKER || flag == LINK_INPUTS_MARKER {
            continue;
        }
        if flag == "-Werror" || flag == "-Werror=all" || flag == "/WX" || flag.starts_with("-Werror=") {
            continue;
        }
        if let Some(rest) = flag.strip_prefix("/we")
            && rest.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            continue;
        }
        if flag == "-Wincompatible-library-redeclaration" {
            continue;
        }
        kept.push(flag.to_string());
    }
    kept
}

fn normalise_cpu(machine: &str) -> String {
    match machine {
        "arm64" => "aarch64",
        "AMD64" | "amd64" => "x86_64",
        other => other,
    }
    .to_string()
}

/// `platform.system().lower()`.
fn platform_system() -> String {
    match env::consts::OS {
        "macos" => "darwin".to_string(),
        other => other.to_string(),
    }
}

// ------------------------------------------------------------------------------------- helpers

/// `Path.read_text(encoding="utf-8")`: strict UTF-8 with universal newlines.
fn read_text(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(universal_newlines(&text))
}

/// `Path.read_text(encoding="utf-8", errors="replace")`.
fn read_text_replace(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(universal_newlines(&String::from_utf8_lossy(&bytes)))
}

/// `Path.write_text(text, encoding="utf-8")`.
fn write_text(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// `shutil.copy2(src, dst)` as far as the comparison cares: the bytes and the mode.
fn copy(src: &Path, dst: &Path) -> Result<(), String> {
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|e| format!("{} -> {}: {e}", src.display(), dst.display()))
}

/// `shutil.rmtree(path, ignore_errors=True)`.
fn rmtree(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

/// `Path.name`.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `json.dumps(mapping, indent=2, sort_keys=True) + "\n"`.
fn json_sorted(mapping: &IndexMap<String, String>) -> String {
    let sorted: BTreeMap<&String, &String> = mapping.iter().collect();
    format!(
        "{}\n",
        serde_json::to_string_pretty(&sorted).expect("a map of strings serializes")
    )
}

/// `assert cond, message` of the Python: an `AssertionError` with that message.
fn assert(condition: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(format!("AssertionError: {}", message()))
    }
}

/// The first executable named `name` on `PATH` (`shutil.which`).
fn which(name: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|paths| env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file()))
}

/// The process's own environment, for a subprocess that inherits it.
fn inherited_environment() -> IndexMap<String, String> {
    env::vars().collect()
}

// -------------------------------------------------------------------------------------- tester

/// What the Python test class holds: the located inputs and the GNU run's results.
struct Tester {
    /// Whether the toolchain is cl.exe (or clang-cl).
    msvc: bool,
    /// The `configure.ac` under test.
    configure_ac: PathBuf,
    /// The `#undef` template.
    config_h_in: PathBuf,
    /// The `@VAR@` template, when any.
    subst_h_in: Option<PathBuf>,
    /// Bazel's rendered config.h, when any.
    bazel_config_h: Option<PathBuf>,
    /// Bazel's rendered subst header, when any.
    bazel_subst_h: Option<PathBuf>,
    /// The cache manifest (name -> result rlocationpath), when any.
    cache_manifest: Option<PathBuf>,
    /// The toolchain description (`cc_env_dict`).
    cc_env_file: PathBuf,
    /// Variable name -> reason, masked from the comparison.
    known_divergences: IndexMap<String, String>,
    /// Extra `./configure` arguments.
    configure_args: Vec<String>,
    /// The candidate m4 files.
    m4_files: Vec<PathBuf>,
    /// Aux files copied to the work directory root.
    aux_files: Vec<PathBuf>,
    /// `config.guess`, `config.sub` and friends.
    build_aux_files: Vec<PathBuf>,
    /// Where everything a reviewer needs is written.
    outputs_dir: PathBuf,
    /// The configure work tree (`outputs_dir/gnu`).
    work_dir: PathBuf,
    /// The pinned autotools.
    autotools: Autotools,
    /// The toolchain's `compiler_type`.
    compiler_type: String,
    /// The C compiler's path.
    cc_path: String,
    /// The environment configure ran with.
    configure_env: IndexMap<String, String>,
    /// GNU's config.h without its first (generated-from) line.
    gnu_config: Header,
    /// GNU's subst header, when a template was given.
    gnu_subst: Option<Header>,
}

/// How one test method ended.
enum Outcome {
    /// `.`
    Pass,
    /// `s` with the reason.
    Skip(String),
    /// `F` with the assertion message.
    Fail(String),
    /// `E` with the error message.
    Error(String),
}

impl Tester {
    fn set_up_class() -> Result<Tester, String> {
        let mut this = Tester::locate()?;
        let run = this
            .stage()
            .and_then(|()| this.run_autotools())
            .and_then(|()| this.run_configure());
        // Also on failure: the failed-test artifacts CI collects should hold the evidence, not
        // another copy of the pinned inputs.
        this.prune_work_dir();
        run?;
        this.fingerprint()?;
        this.copy_bazel_headers()?;
        Ok(this)
    }

    // ------------------------------------------------------------------ setup

    fn locate() -> Result<Tester, String> {
        let get_path = |rloc: &str| -> Result<PathBuf, String> {
            rlocation(rloc)
                .filter(|p| p.exists())
                .ok_or_else(|| format!("FileNotFoundError: Failed to locate: {rloc}"))
        };
        let required = |var: &str| -> Result<PathBuf, String> {
            let rloc = env::var(var).map_err(|_| format!("KeyError: {var}"))?;
            get_path(&rloc)
        };
        let optional = |var: &str| -> Result<Option<PathBuf>, String> {
            match env::var(var).ok().filter(|v| !v.is_empty()) {
                Some(rloc) => get_path(&rloc).map(Some),
                None => Ok(None),
            }
        };
        let json_env = |var: &str, default: &str| -> Result<Value, String> {
            let text = env::var(var).unwrap_or_else(|_| default.to_string());
            serde_json::from_str(&text).map_err(|e| format!("{var}: {e}"))
        };

        let configure_ac = required("TEST_CONFIGURE_AC")?;
        let config_h_in = required("TEST_CONFIG_H_IN")?;
        let subst_h_in = optional("TEST_SUBST_H_IN")?;
        let bazel_config_h = optional("TEST_BAZEL_CONFIG_H")?;
        let bazel_subst_h = optional("TEST_BAZEL_SUBST_H")?;
        let cache_manifest = optional("TEST_CACHE_MANIFEST")?;
        let cc_env_file = required("TEST_CC_ENV")?;
        let known_divergences: IndexMap<String, String> =
            serde_json::from_value(json_env("TEST_KNOWN_DIVERGENCES", "{}")?)
                .map_err(|e| format!("TEST_KNOWN_DIVERGENCES: {e}"))?;
        let configure_args: Vec<String> = serde_json::from_value(json_env("TEST_CONFIGURE_ARGS", "[]")?)
            .map_err(|e| format!("TEST_CONFIGURE_ARGS: {e}"))?;

        let m4_list = required("TEST_M4_LIST")?;
        let m4_files = splitlines(&read_text(&m4_list)?)
            .into_iter()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(get_path)
            .collect::<Result<Vec<PathBuf>, String>>()?;
        let listed = |var: &str| -> Result<Vec<PathBuf>, String> {
            env::var(var)
                .unwrap_or_default()
                .split_whitespace()
                .map(get_path)
                .collect()
        };
        let aux_files = listed("TEST_AUX_FILES")?;
        let build_aux_files = listed("TEST_BUILD_AUX_FILES")?;

        let tmp = env::var_os("TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let outputs_dir = env::var_os("TEST_UNDECLARED_OUTPUTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| tmp.clone());
        let work_dir = outputs_dir.join("gnu");
        if work_dir.exists() {
            fs::remove_dir_all(&work_dir).map_err(|e| format!("{}: {e}", work_dir.display()))?;
        }
        fs::create_dir_all(&work_dir).map_err(|e| format!("{}: {e}", work_dir.display()))?;

        let tooldir = tmp.join("autotools");
        if tooldir.exists() {
            fs::remove_dir_all(&tooldir).map_err(|e| format!("{}: {e}", tooldir.display()))?;
        }
        let shell = env::var("CONFIG_SHELL").ok();
        let autotools = Autotools::new(&tooldir, shell.as_deref()).map_err(|e| e.to_string())?;

        Ok(Tester {
            msvc: false,
            configure_ac,
            config_h_in,
            subst_h_in,
            bazel_config_h,
            bazel_subst_h,
            cache_manifest,
            cc_env_file,
            known_divergences,
            configure_args,
            m4_files,
            aux_files,
            build_aux_files,
            outputs_dir,
            work_dir,
            autotools,
            compiler_type: String::new(),
            cc_path: String::new(),
            configure_env: IndexMap::new(),
            gnu_config: Header {
                lines: Vec::new(),
                final_newline: true,
            },
            gnu_subst: None,
        })
    }

    fn stage(&self) -> Result<(), String> {
        for aux in self.aux_files.iter().chain(&self.build_aux_files) {
            copy(aux, &self.work_dir.join(file_name(aux)))?;
        }

        let m4_dir = self.work_dir.join("m4");
        fs::create_dir(&m4_dir).map_err(|e| format!("{}: {e}", m4_dir.display()))?;
        for m4_file in &self.m4_files {
            copy(m4_file, &m4_dir.join(file_name(m4_file)))?;
        }

        let mut content = read_text(&self.configure_ac)?;
        if !content.contains("AC_CONFIG_MACRO_DIRS") {
            content = content.replace(
                "AC_CONFIG_HEADERS([config.h])",
                "AC_CONFIG_HEADERS([config.h])\nAC_CONFIG_MACRO_DIRS([m4])",
            );
        }
        // Every real configure.ac runs AC_PROG_CC before any gnulib macro (gnulib-tool requires
        // it before gl_EARLY).  Some gnulib macros rely on that ordering rather than
        // AC_REQUIRE-ing the compiler themselves: gl_WCHAR_H_INLINE_OK links
        // `conftest1.$ac_objext` and fails when $ac_objext is still unset.
        if !content.contains("AC_PROG_CC") {
            content = content.replace(
                "AC_CONFIG_HEADERS([config.h])",
                "AC_CONFIG_HEADERS([config.h])\nAC_PROG_CC",
            );
        }
        write_text(
            &self.work_dir.join("configure.ac"),
            &format!("{PATTERN_FORBID}{content}"),
        )?;

        copy(&self.config_h_in, &self.work_dir.join(file_name(&self.config_h_in)))?;
        if let Some(subst_h_in) = &self.subst_h_in {
            copy(subst_h_in, &self.work_dir.join(file_name(subst_h_in)))?;
        }

        write_text(
            &self.work_dir.join("Makefile.in"),
            "# Minimal Makefile.in for autoconf testing\nall:\n\t@echo ok\n",
        )
    }

    fn run_autotools(&self) -> Result<(), String> {
        static MISSING_MACRO: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"macro '([^']+)' not found in library").expect("the pattern is valid"));

        let aclocal = self
            .autotools
            .run(
                "aclocal",
                &["-I".to_string(), "m4".to_string()],
                &self.work_dir,
                None,
                false,
            )
            .map_err(|e| e.to_string())?;
        write_text(&self.work_dir.join("aclocal.log"), &aclocal.stdout)?;
        assert(aclocal.returncode == 0, || {
            format!("aclocal failed:\n{}", aclocal.stdout)
        })?;
        let mut missing: Vec<String> = MISSING_MACRO
            .captures_iter(&aclocal.stdout)
            .map(|c| c[1].to_string())
            .collect();
        missing.sort();
        missing.dedup();
        assert(missing.is_empty(), || {
            let listed: Vec<String> = missing.iter().map(|m| py_repr(m)).collect();
            format!(
                "aclocal could not find macros [{}]; is the module's m4 file (and its dependencies) in `m4_files`?",
                listed.join(", ")
            )
        })?;
        // aclocal writes nothing when configure.ac needs no third-party macros.

        let autoconf = self
            .autotools
            .run("autoconf", &[], &self.work_dir, None, false)
            .map_err(|e| e.to_string())?;
        write_text(&self.work_dir.join("autoconf.log"), &autoconf.stdout)?;
        assert(autoconf.returncode == 0, || {
            format!("autoconf failed:\n{}", autoconf.stdout)
        })?;
        assert(self.work_dir.join("configure").exists(), || {
            "configure script was not generated".to_string()
        })
    }

    /// CC/CXX/CFLAGS/... from the Bazel C++ toolchain.
    fn compiler_environment(&mut self) -> Result<IndexMap<String, String>, String> {
        let text = read_text(&self.cc_env_file)?;
        let cc: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", self.cc_env_file.display()))?;
        let string = |key: &str| -> Result<String, String> {
            cc.get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("KeyError: {key}"))
        };
        let strings = |key: &str| -> Result<Vec<String>, String> {
            cc.get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("KeyError: {key}"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{key}: not a string: {v}"))
                })
                .collect()
        };

        let resolve = |tool: &str| -> Result<String, String> {
            if Path::new(tool).is_absolute() {
                return Ok(tool.to_string());
            }
            let found = rlocation(tool)
                .filter(|p| p.exists())
                .ok_or_else(|| format!("FileNotFoundError: Compiler not found in runfiles: {tool}"))?;
            // NOTE(port): the Python's `Path.resolve()` also follows the runfiles symlink; paths
            // are never canonicalized here.
            Ok(paths::absolute(&found).display().to_string())
        };

        self.compiler_type = string("compiler_type")?;
        let c_compiler = string("c_compiler")?;
        let lowered = c_compiler.to_lowercase();
        let msvc = self.compiler_type.starts_with("msvc") || lowered.ends_with("cl") || lowered.ends_with("cl.exe");
        self.msvc = msvc;

        let dashed = |values: &[String]| -> Vec<String> {
            let kept = filter_flags(values);
            if msvc {
                // cl.exe accepts `-X` for every `/X`; the dash form survives bash and gnulib's
                // `compile` wrapper untouched.
                return kept
                    .into_iter()
                    .map(|f| match f.strip_prefix('/') {
                        Some(rest) => format!("-{rest}"),
                        None => f,
                    })
                    .collect();
            }
            kept
        };
        let flags = |values: &[String]| dashed(values).join(" ");
        let link_flags = |values: &[String]| -> String {
            let mut kept = dashed(values);
            if msvc {
                // cl.exe reads a bare `-DEFAULTLIB:x` as the macro definition `-D EFAULTLIB:x`.
                // The checker hands link flags to link.exe in a trailing `/link` block; `-Wl,`
                // makes the compile wrapper do the same.
                kept = kept.into_iter().map(|f| format!("-Wl,{f}")).collect();
            }
            kept.join(" ")
        };

        self.cc_path = resolve(&c_compiler)?;
        let cxx_path = resolve(&string("cpp_compiler")?)?;
        let (cc_cmd, cxx_cmd) = if msvc {
            // configure speaks `-o`/`-c`; gnulib's compile wrapper translates for cl.exe.  Wrap
            // cl in a script so paths with spaces survive the word splitting configure applies
            // to $CC.
            let compile_wrapper = self.work_dir.join("compile");
            assert(compile_wrapper.exists(), || {
                "gnulib build-aux/compile is required for MSVC".to_string()
            })?;
            let cl = self.shell_wrapper("cl", &self.cc_path)?;
            let cc_cmd = format!("{} {}", posix(&compile_wrapper), posix(&cl));
            (cc_cmd.clone(), cc_cmd)
        } else {
            (self.cc_path.clone(), cxx_path)
        };
        let mut env: IndexMap<String, String> = IndexMap::new();
        env.insert("CC".to_string(), cc_cmd);
        env.insert("CXX".to_string(), cxx_cmd);
        env.insert("CFLAGS".to_string(), flags(&strings("c_flags")?));
        env.insert("CXXFLAGS".to_string(), flags(&strings("cpp_flags")?));
        env.insert("LDFLAGS".to_string(), link_flags(&strings("c_link_flags")?));
        let linker = cc.get("linker").and_then(Value::as_str).unwrap_or("");
        if msvc && !linker.is_empty() {
            // gnulib's AC_LIB_PROG_LD searches PATH for `ld` and aborts configure without one.
            // cl drives link.exe; name it explicitly.
            let wrapper = self.shell_wrapper("msvc-link", &resolve(linker)?)?;
            env.insert("LD".to_string(), posix(&wrapper));
        }
        if let Some(extra) = cc.get("env").and_then(Value::as_object) {
            for (key, value) in extra {
                env.insert(key.clone(), py_str(value));
            }
        }
        Ok(env)
    }

    /// A `#!/bin/sh` script that execs `target` with all arguments.
    fn shell_wrapper(&self, name: &str, target: &str) -> Result<PathBuf, String> {
        let wrapper = self.autotools.bindir.join(name);
        write_text(&wrapper, &format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", posix(target)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("{}: {e}", wrapper.display()))?;
        }
        Ok(wrapper)
    }

    fn run_configure(&mut self) -> Result<(), String> {
        let shell = self.autotools.shell.clone();
        let mut cc_env = self.compiler_environment()?;
        // The C++ toolchain may carry its own PATH (MSVC does); merge it instead of letting it
        // replace the autotools and shell directories.
        let tool_path = cc_env.shift_remove("PATH");
        let mut env = self.autotools.environment(tool_path.as_deref());
        env.insert("FORCE_UNSAFE_CONFIGURE".to_string(), "1".to_string());
        for (key, value) in cc_env {
            env.insert(key, value);
        }
        write_text(&self.work_dir.join("environment.json"), &json_sorted(&env))?;
        self.configure_env = env;

        let mut argv = vec![shell, "./configure".to_string()];
        argv.extend(self.configure_args.iter().cloned());
        let result = run_command(&argv, &self.work_dir, &self.configure_env).map_err(|e| e.to_string())?;
        write_text(&self.work_dir.join("configure.log"), &result.stdout)?;
        assert(result.returncode == 0, || {
            format!("configure failed:\n{}", result.stdout)
        })?;
        assert(!result.stdout.contains("command not found"), || {
            format!("configure hit an unexpanded macro:\n{}", result.stdout)
        })?;

        let gnu_config_h = self.work_dir.join("config.h");
        assert(gnu_config_h.exists(), || "configure did not write config.h".to_string())?;
        // Drop the `/* config.h.  Generated from config.h.in by configure.  */` line.
        let gnu_config = Header::read(&gnu_config_h)?;
        self.gnu_config = Header {
            lines: gnu_config.lines.into_iter().skip(1).collect(),
            final_newline: gnu_config.final_newline,
        };

        self.gnu_subst = None;
        if self.subst_h_in.is_some() {
            let gnu_subst_h = self.work_dir.join("subst.h");
            assert(gnu_subst_h.exists(), || "configure did not write subst.h".to_string())?;
            self.gnu_subst = Some(Header::read(&gnu_subst_h)?);
        }
        Ok(())
    }

    /// Drop staged inputs and caches that add nothing to a review.
    ///
    /// The m4 files are the pinned gnulib checkout, the aux scripts come from the pinned
    /// automake/gnulib, and `autom4te.cache` is autoconf's scratch space; together they are
    /// several MB per test.  What configure produced (config.h, subst.h, config.log, the logs,
    /// the environment) and the generated `configure`, which config.log cites by line, stay.
    fn prune_work_dir(&self) {
        for name in ["m4", "autom4te.cache"] {
            rmtree(&self.work_dir.join(name));
        }
        for staged in self.aux_files.iter().chain(&self.build_aux_files) {
            let _ = fs::remove_file(self.work_dir.join(file_name(staged)));
        }
    }

    fn fingerprint(&self) -> Result<(), String> {
        let first_line = |argv: &[String], env: Option<&IndexMap<String, String>>| -> String {
            let inherited;
            let env = match env {
                Some(env) => env,
                None => {
                    inherited = inherited_environment();
                    &inherited
                }
            };
            let Ok(CompletedProcess { stdout, .. }) = run_command(argv, &self.work_dir, env) else {
                return String::new();
            };
            let out = stdout.trim();
            if out.is_empty() {
                String::new()
            } else {
                splitlines(out).first().copied().unwrap_or("").to_string()
            }
        };

        let mut sdk_version = String::new();
        if env::consts::OS == "macos" && which("xcrun").is_some() {
            sdk_version = first_line(&["xcrun".to_string(), "--show-sdk-version".to_string()], None);
        } else if IS_WINDOWS {
            sdk_version = env::var("WindowsSDKVersion")
                .ok()
                .or_else(|| self.configure_env.get("WindowsSDKVersion").cloned())
                .unwrap_or_default()
                .trim_matches('\\')
                .to_string();
        }

        let mut versions = self.autotools.versions(&self.work_dir).map_err(|e| e.to_string())?;
        versions.insert(
            "shell".to_string(),
            self.configure_env
                .get("CONFIG_SHELL")
                .cloned()
                .ok_or_else(|| "KeyError: 'CONFIG_SHELL'".to_string())?,
        );
        let compiler = if self.compiler_type.starts_with("msvc") {
            // cl.exe prints its banner (with the version) to stderr when run bare.
            first_line(std::slice::from_ref(&self.cc_path), Some(&self.configure_env))
        } else {
            first_line(
                &[self.cc_path.clone(), "--version".to_string()],
                Some(&self.configure_env),
            )
        };
        versions.insert("compiler".to_string(), compiler.clone());
        write_text(&self.outputs_dir.join("versions.json"), &json_sorted(&versions))?;

        let fingerprint: IndexMap<String, String> = [
            ("os", platform_system()),
            ("cpu", normalise_cpu(env::consts::ARCH)),
            ("compiler_type", self.compiler_type.clone()),
            ("compiler_version", compiler),
            ("sdk_version", sdk_version),
            ("autoconf_version", self.autotools.autoconf_version.clone()),
            ("automake_version", self.autotools.automake_version.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        write_text(&self.outputs_dir.join("fingerprint.json"), &json_sorted(&fingerprint))
    }

    /// Keep the Bazel side of every comparison next to the GNU side.
    fn copy_bazel_headers(&self) -> Result<(), String> {
        let bazel_dir = self.outputs_dir.join("bazel");
        fs::create_dir_all(&bazel_dir).map_err(|e| format!("{}: {e}", bazel_dir.display()))?;
        if let Some(bazel_config_h) = &self.bazel_config_h {
            copy(bazel_config_h, &bazel_dir.join("config.h"))?;
        }
        if let Some(bazel_subst_h) = &self.bazel_subst_h {
            copy(bazel_subst_h, &bazel_dir.join("subst.h"))?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- helpers

    /// Cache variables that differ between GNU and Bazel (diagnostic only).
    fn cache_report(&self) -> Result<String, String> {
        let Some(cache_manifest) = &self.cache_manifest else {
            return Ok(String::new());
        };
        let manifest: Value = serde_json::from_str(&read_text(cache_manifest)?)
            .map_err(|e| format!("{}: {e}", cache_manifest.display()))?;
        let manifest = manifest
            .as_object()
            .ok_or_else(|| format!("{}: not an object", cache_manifest.display()))?;
        let gnu = parse_cache_variables(&self.work_dir.join("config.log"))?;
        let mut names: Vec<&String> = manifest.keys().collect();
        names.sort();
        let mut rows: Vec<String> = Vec::new();
        for name in names {
            let Some(gnu_value) = gnu.get(name) else {
                continue;
            };
            let Some(result_path) = rlocation(&py_str(&manifest[name])).filter(|p| p.exists()) else {
                continue;
            };
            let result: Value = serde_json::from_str(&read_text(&result_path)?)
                .map_err(|e| format!("{}: {e}", result_path.display()))?;
            let success = result.get("success").is_some_and(truthy);
            let bazel_value = if success { result.get("value") } else { None };
            let gnu_json = Value::String(gnu_value.clone());
            if loose(bazel_value) != loose(Some(&gnu_json)) {
                rows.push(format!(
                    "  {name}: gnu={} bazel={}",
                    py_repr(gnu_value),
                    py_repr_value(bazel_value)
                ));
            }
        }
        if rows.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "\nCache variables that differ (GNU config.log vs Bazel results):\n{}",
            rows.join("\n")
        ))
    }

    fn divergence_note(&self) -> String {
        let mut items: Vec<(&String, &String)> = self.known_divergences.iter().collect();
        items.sort();
        let mut lines: Vec<String> = items.iter().map(|(k, v)| format!("  {k}: {v}")).collect();
        if self.msvc {
            lines.push(format!("  {MSVC_INCLUDE_NEXT_NOTE}"));
        }
        if lines.is_empty() {
            return String::new();
        }
        format!("\nKnown divergences masked from the comparison:\n{}", lines.join("\n"))
    }

    /// Compare a GNU header with its Bazel counterpart: Ok(None) when they agree after masking,
    /// Ok(Some(message)) with the failure message otherwise.
    fn compare_with_bazel(&self, gnu: &Header, bazel: &Path, label: &str) -> Result<Option<String>, String> {
        let mut masked: Vec<String> = self.known_divergences.keys().cloned().collect();
        masked.sort();
        let patterns: Vec<&Regex> = if self.msvc {
            vec![&*MSVC_INCLUDE_NEXT_VARIABLES]
        } else {
            Vec::new()
        };

        let normalize = |header: &Header| -> Header {
            Header {
                lines: strip_subst_edge_whitespace(mask(&header.lines, &masked, &patterns)),
                final_newline: header.final_newline,
            }
        };

        let expected = normalize(gnu);
        let actual = normalize(&Header::read(bazel)?);
        let mut output = String::new();
        if expected != actual {
            let expected_lines = expected.display();
            let actual_lines = actual.display();
            output = diff(
                &expected_lines.iter().map(String::as_str).collect::<Vec<&str>>(),
                &actual_lines.iter().map(String::as_str).collect::<Vec<&str>>(),
                Some(&format!("gnu/{label}")),
                Some(&format!("bazel/{label}")),
            );
            // A literal `\r` or no-newline marker in a header displays like the real thing.
            if output.is_empty() {
                output = format!("gnu/{label}: {expected:?}\nbazel/{label}: {actual:?}");
            }
        }
        let note = self.divergence_note();
        if !note.is_empty() {
            eprintln!("{note}");
        }
        let diff_file = self.outputs_dir.join(format!("{label}.diff"));
        if output.is_empty() {
            return Ok(None);
        }
        write_text(&diff_file, &format!("{output}\n"))?;
        let divider = "=".repeat(70);
        Ok(Some(format!(
            "GNU autoconf and Bazel disagree on {label}\n{divider}\n```diff\n{output}\n```{}{note}",
            self.cache_report()?
        )))
    }

    // ------------------------------------------------------------------ tests

    /// The templates must mention every variable configure produced.
    fn test_template_files_have_all_variables(&self) -> Result<Outcome, String> {
        if env::var("VERIFY_VARIABLES").map(|v| v.is_empty()).unwrap_or(true) {
            return Ok(Outcome::Skip("Verification was not requested".to_string()));
        }

        let config_log = self.work_dir.join("config.log");
        assert(config_log.exists(), || "config.log not found".to_string())?;

        let (output_variables, confdef_variables) = parse_expected_variables(&config_log)?;
        let mut all_variables: Vec<String> = output_variables.union(&confdef_variables).cloned().collect();
        all_variables.sort();
        write_text(
            &self.outputs_dir.join("parsed_variables.json"),
            &serde_json::to_string_pretty(&all_variables).expect("a list of strings serializes"),
        )?;

        let define_vars = parse_undef_placeholders(&read_text(&self.config_h_in)?);
        let missing_in_config: Vec<&String> = all_variables.iter().filter(|v| !define_vars.contains(*v)).collect();
        let mut missing_in_subst: Vec<&String> = Vec::new();
        if let Some(subst_h_in) = &self.subst_h_in {
            let subst_vars = parse_subst_placeholders(&read_text(subst_h_in)?);
            missing_in_subst = all_variables.iter().filter(|v| !subst_vars.contains(*v)).collect();
        }

        let mut expected_config = vec!["/* config.h.in */".to_string()];
        expected_config.extend(all_variables.iter().map(|v| format!("#undef {v}")));
        expected_config.push(String::new());
        write_text(
            &self.outputs_dir.join("expected_config.h.in"),
            &expected_config.join("\n"),
        )?;
        let mut expected_subst = vec!["/* subst.h.in */".to_string()];
        expected_subst.extend(all_variables.iter().map(|v| format!("#define SUBST_{v} \"@{v}@\"")));
        expected_subst.push(String::new());
        write_text(
            &self.outputs_dir.join("expected_subst.h.in"),
            &expected_subst.join("\n"),
        )?;

        let mut errors: Vec<String> = Vec::new();
        let target = env::var("TEST_TARGET").unwrap_or_default();
        let listed =
            |names: &[&String]| -> String { names.iter().map(|v| format!("  - {v}")).collect::<Vec<_>>().join("\n") };
        if !missing_in_config.is_empty() {
            errors.push(format!(
                "({target}) config.log has {} defines not found in `config.h.in`:\n{}",
                missing_in_config.len(),
                listed(&missing_in_config)
            ));
        }
        if !missing_in_subst.is_empty() {
            errors.push(format!(
                "({target}) config.log has {} substs not found in `subst.h.in`:\n{}",
                missing_in_subst.len(),
                listed(&missing_in_subst)
            ));
        }
        if !errors.is_empty() {
            return Ok(Outcome::Fail(errors.join("\n\n")));
        }
        Ok(Outcome::Pass)
    }

    /// Bazel's config.h must equal GNU autoconf's config.h.
    fn test_config_h_matches_bazel(&self) -> Result<Outcome, String> {
        let Some(bazel_config_h) = &self.bazel_config_h else {
            return Ok(Outcome::Skip("No Bazel config.h provided".to_string()));
        };
        Ok(
            match self.compare_with_bazel(&self.gnu_config, bazel_config_h, "config.h")? {
                Some(message) => Outcome::Fail(message),
                None => Outcome::Pass,
            },
        )
    }

    /// Bazel's subst header must equal GNU autoconf's.
    fn test_subst_h_matches_bazel(&self) -> Result<Outcome, String> {
        let (Some(bazel_subst_h), Some(gnu_subst)) = (&self.bazel_subst_h, &self.gnu_subst) else {
            return Ok(Outcome::Skip("No Bazel subst header provided".to_string()));
        };
        Ok(match self.compare_with_bazel(gnu_subst, bazel_subst_h, "subst.h")? {
            Some(message) => Outcome::Fail(message),
            None => Outcome::Pass,
        })
    }
}

/// One test method: its name, its docstring and the method.
type Test = (&'static str, &'static str, fn(&Tester) -> Result<Outcome, String>);

/// The test methods in the order unittest runs them (by name).
const TESTS: [Test; 3] = [
    (
        "test_config_h_matches_bazel",
        "Bazel's config.h must equal GNU autoconf's config.h.",
        Tester::test_config_h_matches_bazel,
    ),
    (
        "test_subst_h_matches_bazel",
        "Bazel's subst header must equal GNU autoconf's.",
        Tester::test_subst_h_matches_bazel,
    ),
    (
        "test_template_files_have_all_variables",
        "The templates must mention every variable configure produced.",
        Tester::test_template_files_have_all_variables,
    ),
];

/// unittest's summary tail: `FAILED (failures=1, errors=1, skipped=1)` or `OK (skipped=1)`.
fn summary(failures: usize, errors: usize, skipped: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if failures > 0 {
        parts.push(format!("failures={failures}"));
    }
    if errors > 0 {
        parts.push(format!("errors={errors}"));
    }
    if skipped > 0 {
        parts.push(format!("skipped={skipped}"));
    }
    let verdict = if failures + errors > 0 { "FAILED" } else { "OK" };
    if parts.is_empty() {
        verdict.to_string()
    } else {
        format!("{verdict} ({})", parts.join(", "))
    }
}

fn main() -> ExitCode {
    const CLASS: &str = "__main__.GnuAutoconfConformanceTest";
    let divider = "-".repeat(70);
    let banner = "=".repeat(70);
    let tester = match Tester::set_up_class() {
        Ok(tester) => tester,
        Err(error) => {
            eprintln!(
                "{banner}\nERROR: setUpClass ({CLASS})\n{divider}\n{error}\n\n{divider}\nRan 0 tests\n\nFAILED (errors=1)"
            );
            return ExitCode::FAILURE;
        }
    };
    let mut reports: Vec<String> = Vec::new();
    let (mut failures, mut errors, mut skipped) = (0, 0, 0);
    for (name, doc, test) in TESTS {
        let outcome = match test(&tester) {
            Ok(outcome) => outcome,
            Err(error) => Outcome::Error(error),
        };
        match outcome {
            Outcome::Pass => eprint!("."),
            Outcome::Skip(reason) => {
                skipped += 1;
                eprint!("s");
                // unittest only names the reason in verbose mode; it is worth a line here.
                reports.push(format!(
                    "SKIP: {name} ({CLASS}.{name}) ... skipped {}",
                    py_repr(&reason)
                ));
            }
            Outcome::Fail(message) => {
                failures += 1;
                eprint!("F");
                reports.push(format!(
                    "{banner}\nFAIL: {name} ({CLASS}.{name})\n{doc}\n{divider}\nAssertionError: {message}\n"
                ));
            }
            Outcome::Error(message) => {
                errors += 1;
                eprint!("E");
                reports.push(format!(
                    "{banner}\nERROR: {name} ({CLASS}.{name})\n{doc}\n{divider}\n{message}\n"
                ));
            }
        }
    }
    eprintln!();
    for report in &reports {
        eprintln!("{report}");
    }
    eprintln!("{divider}\nRan {} tests\n", TESTS.len());
    eprintln!("{}", summary(failures, errors, skipped));
    if failures + errors > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn skip_variable_rules() {
        assert!(should_skip_variable("CC"));
        assert!(should_skip_variable("PACKAGE_NAME"));
        assert!(should_skip_variable("POW_LIBM"));
        assert!(!should_skip_variable("HAVE_LIBM"));
        assert!(should_skip_variable("ac_cv_foo"));
        assert!(!should_skip_variable("HAVE_STDIO_H"));
    }

    #[test]
    fn config_log_sections() {
        let log = "## ----------------- ##\n## Output variables. ##\n## ----------------- ##\n\nCC='gcc'\nFOO='bar'\n\n\
                   ## ----------- ##\n## confdefs.h. ##\n## ----------- ##\n\n/* confdefs.h */\n#define PACKAGE_NAME \"x\"\n\
                   #define HAVE_FOO 1\n\nconfigure: exit 0\n";
        assert_eq!(
            extract_config_log_section(log, "Output variables.").as_deref(),
            Some("CC='gcc'\nFOO='bar'")
        );
        assert_eq!(extract_config_log_section(log, "Cache variables."), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.log");
        fs::write(&path, log).unwrap();
        let (output, confdef) = parse_expected_variables(&path).unwrap();
        assert_eq!(output.into_iter().collect::<Vec<_>>(), vec!["FOO"]);
        assert_eq!(confdef.into_iter().collect::<Vec<_>>(), vec!["HAVE_FOO"]);
    }

    #[test]
    fn cache_variables_unquote() {
        let log = "## ---------------- ##\n## Cache variables. ##\n## ---------------- ##\n\nac_cv_a='yes'\nac_cv_b=no\n\n\
                   ## ----------------- ##\n## Output variables. ##\n## ----------------- ##\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.log");
        fs::write(&path, log).unwrap();
        let values = parse_cache_variables(&path).unwrap();
        assert_eq!(values["ac_cv_a"], "yes");
        assert_eq!(values["ac_cv_b"], "no");
    }

    #[test]
    fn loose_values() {
        assert_eq!(loose(None), "no");
        assert_eq!(loose(Some(&Value::Bool(true))), "yes");
        assert_eq!(loose(Some(&Value::from(1))), "yes");
        assert_eq!(loose(Some(&Value::from(" 0 "))), "no");
        assert_eq!(loose(Some(&Value::from("-lm"))), "-lm");
    }

    #[test]
    fn mask_whole_words_and_patterns() {
        let lines = strings(&[
            "#define HAVE_FOO 1",
            "#define HAVE_FOOBAR 1",
            "#define SUBST_HAVE_FOO \"1\"",
            "/* #undef NEXT_STDIO_H */",
            "#define XHAVE_FOO 1",
        ]);
        let masked = mask(&lines, &strings(&["HAVE_FOO"]), &[&*MSVC_INCLUDE_NEXT_VARIABLES]);
        assert_eq!(masked, strings(&["#define HAVE_FOOBAR 1", "#define XHAVE_FOO 1"]));
        assert_eq!(mask(&lines, &[], &[]), lines);
    }

    #[test]
    fn logical_lines_keep_inlined_headers_together() {
        let lines = strings(&[
            "#define NEXT_STDIO_H \"",
            "#ifndef _RCCAC_GL_NEXT_INLINED_STDIO",
            "int x;",
            "#endif /* _RCCAC_GL_NEXT_INLINED_STDIO */",
            "\"",
            "#define OTHER 1",
        ]);
        let groups = logical_lines(&lines);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 5);
        assert_eq!(groups[1], &lines[5..]);
    }

    #[test]
    fn subst_edge_whitespace_is_stripped() {
        let lines = strings(&[
            "#define SUBST_LIBS \" -lm \"",
            "#define SUBST_X \"a b\"",
            "#define Y \" z \"",
        ]);
        assert_eq!(
            strip_subst_edge_whitespace(lines),
            strings(&[
                "#define SUBST_LIBS \"-lm\"",
                "#define SUBST_X \"a b\"",
                "#define Y \" z \""
            ])
        );
    }

    #[test]
    fn header_display_marks_missing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h");
        fs::write(&path, "a\r\nb").unwrap();
        let header = Header::read(&path).unwrap();
        assert!(!header.final_newline);
        assert_eq!(
            header.display(),
            strings(&["a\\r", "b", "\\ No newline at end of file"])
        );
    }

    #[test]
    fn flags_are_filtered() {
        let flags = strings(&[
            "-O2",
            "-Werror",
            "-Werror=foo",
            "/WX",
            "/we4013",
            "/wd1",
            COPTS_MARKER,
            "-Wall",
        ]);
        assert_eq!(filter_flags(&flags), strings(&["-O2", "/wd1", "-Wall"]));
    }

    #[test]
    fn summary_text() {
        assert_eq!(summary(0, 0, 0), "OK");
        assert_eq!(summary(0, 0, 1), "OK (skipped=1)");
        assert_eq!(summary(1, 1, 1), "FAILED (failures=1, errors=1, skipped=1)");
    }
}
