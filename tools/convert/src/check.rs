//! `check`: run GNU configure on a project with the Bazel C++ toolchain and compare its config
//! header with one Bazel built from the converted BUILD.
//!
//! This is the oracle the migration guide's conformance tests use, applied to a whole project:
//! `aclocal`, `autoconf` and `./configure` run with the pinned autotools and with the compiler,
//! flags and environment of the current C++ toolchain (`CONVERT_CC_ENV`, written by
//! `autotools_cc_binary`).  The GNU results are left in `<out>/gnu/` (config headers,
//! config.log, the output variables); when `--bazel-config-h` is given the two headers are
//! diffed.

use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::Deserialize;
use similar::{Algorithm, ChangeTag, DiffOp, capture_diff_slices, group_diff_ops};
use thiserror::Error;

use crate::autotools::{Autotools, AutotoolsError, IS_WINDOWS, posix, rlocation, space_free};
use crate::expand::{self, ExpandError};

/// The conformance tests' cache presets (keep configure in the language mode Bazel compiles
/// in), plus no automake dependency tracking: its bootstrap needs GNU make, which the oracle
/// does not (and Windows hosts lack).
pub const DEFAULT_CONFIGURE_ARGS: [&str; 3] = [
    "ac_cv_prog_cc_c23=no",
    "ac_cv_prog_cc_c11=",
    "--disable-dependency-tracking",
];
/// Directory names never staged into the work directory.
const IGNORED_DIRS: [&str; 7] = [
    ".git",
    ".hg",
    ".svn",
    "bazel-bin",
    "bazel-out",
    "bazel-testlogs",
    "node_modules",
];
static CONFIG_HEADERS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AC_CONFIG_HEADERS?\(\[?([^\])]*)\]?\)").expect("valid regex"));
/// `re.fullmatch(r"/we\d+", flag)`: cl.exe's warning-as-error flags.
static MSVC_WARNING_ERROR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A/we\d+\z").expect("valid regex"));
/// The `## Output variables. ##` section of config.log, up to the next section banner.
static OUTPUT_VARIABLES_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?s)## -+ ##\n## Output variables\. ##\n## -+ ##\n(.*?)(?=\n## -+ ##|\z)")
        .expect("valid regex")
});

/// What the Python module raises: `RuntimeError`, `FileNotFoundError` and `TypeError` with the
/// message texts below, and what the modules it calls raise.
#[derive(Debug, Error)]
pub enum CheckError {
    /// A `RuntimeError` with its message.
    #[error("{0}")]
    Runtime(String),
    /// The `FileNotFoundError` of the rlocationpath resolver.
    #[error("compiler not found in runfiles: {0}")]
    CompilerNotFound(String),
    /// The `TypeError` for a toolchain description that is not a JSON object.
    #[error("{} is not a JSON object", py_str(.0))]
    NotObject(PathBuf),
    /// A failure of the expansion helpers (`find_configure`, `pin_version_commands`, ...).
    #[error(transparent)]
    Expand(#[from] ExpandError),
    /// A failure of the autotools environment.
    #[error(transparent)]
    Autotools(#[from] AutotoolsError),
    /// A file or directory operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The path the operation was on.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The toolchain description is not valid JSON, or not the shape `CcEnv` lists.
    #[error("{path}: {source}")]
    Json {
        /// The description file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: serde_json::Error,
    },
}

/// `CheckError::Io` for `path`.
fn io_error(path: &Path, source: io::Error) -> CheckError {
    CheckError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// An rlocationpath resolver: maps a tool's rlocationpath to an absolute path.
pub type Resolver<'a> = dyn Fn(&str) -> Result<String, CheckError> + 'a;

/// What one `check` run left behind (`run_check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// The staged copy of the sources configure ran in: config.log, the headers, the output
    /// variables.
    pub work_dir: PathBuf,
    /// The rendered config headers (in `work_dir`).
    pub headers: Vec<PathBuf>,
    /// configure's output variables, `NAME -> value`, from config.log.
    pub substs: IndexMap<String, String>,
    /// Header path (relative to `work_dir`) -> the unified diff against the Bazel-built header.
    pub differences: IndexMap<String, String>,
}

/// Drop warning-as-error flags and the rules' own markers (as the conformance test does).
pub fn filter_flags(values: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    for flag in values {
        if flag == "{rules_cc_autoconf:copts}" || flag == "{rules_cc_autoconf:linkopts}" {
            continue;
        }
        if flag.starts_with("-Werror") || flag == "/WX" || flag == "-Wincompatible-library-redeclaration" {
            continue;
        }
        if MSVC_WARNING_ERROR_RE.is_match(flag) {
            continue;
        }
        kept.push(flag.clone());
    }
    kept
}

/// The C++ toolchain description `autotools_cc_binary` writes (`cc_env.bzl`): the tools as
/// rlocationpaths (absolute paths when the toolchain names them so), their flags and the
/// environment the toolchain's actions run with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct CcEnv {
    /// The C compiler.
    pub c_compiler: String,
    /// Its compile flags.
    pub c_flags: Vec<String>,
    /// Its link flags.
    pub c_link_flags: Vec<String>,
    /// The toolchain's compiler kind (`gcc`, `clang`, `msvc-cl`, ...).
    pub compiler_type: String,
    /// The C++ compiler.
    pub cpp_compiler: String,
    /// Its compile flags.
    pub cpp_flags: Vec<String>,
    /// Its link flags.
    pub cpp_link_flags: Vec<String>,
    /// The environment the toolchain's actions run with.
    #[serde(default)]
    pub env: IndexMap<String, String>,
    /// The linker (`link.exe` for MSVC); empty when the toolchain names none.
    #[serde(default)]
    pub linker: String,
}

/// CC/CXX/CFLAGS/... for configure from the toolchain description.
///
/// `resolve` maps an rlocationpath to an absolute path.  Mirrors the conformance tester: `/X`
/// flags become `-X` for cl.exe, link flags are passed through `-Wl,`, and cl is driven through
/// gnulib's `compile` wrapper.
pub fn compiler_environment(
    cc: &CcEnv,
    autotools: &Autotools,
    work: &Path,
    resolve: &Resolver<'_>,
) -> Result<IndexMap<String, String>, CheckError> {
    let compiler_type = &cc.compiler_type;
    let lowered = cc.c_compiler.to_lowercase();
    let msvc = compiler_type.starts_with("msvc") || lowered.ends_with("cl") || lowered.ends_with("cl.exe");

    let dashed = |values: &[String]| -> Vec<String> {
        let kept = filter_flags(values);
        if msvc {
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

    let shell_wrapper = |name: &str, target: &str| -> Result<PathBuf, CheckError> {
        let wrapper = autotools.bindir.join(name);
        write_text(&wrapper, &format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", posix(target)))?;
        chmod_755(&wrapper)?;
        Ok(wrapper)
    };

    let cc_path = resolve(&cc.c_compiler)?;
    let cxx_path = resolve(&cc.cpp_compiler)?;
    let (cc_cmd, cxx_cmd) = if msvc {
        let compile_wrapper = [work.join("build-aux/compile"), work.join("compile")]
            .into_iter()
            .find(|p| p.exists())
            .ok_or_else(|| {
                CheckError::Runtime(
                    "configure with cl.exe needs gnulib's build-aux/compile wrapper in the project".to_string(),
                )
            })?;
        let cl = shell_wrapper("cl", &cc_path)?;
        let cc_cmd = format!("{} {}", posix(&compile_wrapper), posix(&cl));
        (cc_cmd.clone(), cc_cmd)
    } else {
        (cc_path, cxx_path)
    };
    let mut link = dashed(&cc.c_link_flags);
    if msvc {
        link = link.into_iter().map(|f| format!("-Wl,{f}")).collect();
    }
    let mut env: IndexMap<String, String> = IndexMap::new();
    env.insert("CC".to_string(), cc_cmd);
    env.insert("CXX".to_string(), cxx_cmd);
    env.insert("CFLAGS".to_string(), dashed(&cc.c_flags).join(" "));
    env.insert("CXXFLAGS".to_string(), dashed(&cc.cpp_flags).join(" "));
    env.insert("LDFLAGS".to_string(), link.join(" "));
    if msvc && !cc.linker.is_empty() {
        let linker = shell_wrapper("msvc-link", &resolve(&cc.linker)?)?;
        env.insert("LD".to_string(), posix(&linker));
    }
    for (key, value) in &cc.env {
        env.insert(key.clone(), value.clone());
    }
    Ok(env)
}

/// The output paths of AC_CONFIG_HEADERS (`out:template` -> `out`).
pub fn config_headers(configure_ac: &Path) -> Result<Vec<String>, CheckError> {
    let text = read_text(configure_ac)?;
    let mut out: Vec<String> = Vec::new();
    for captures in CONFIG_HEADERS_RE.captures_iter(&text) {
        for entry in captures[1].split_whitespace() {
            out.push(entry.split_once(':').map(|(head, _)| head).unwrap_or(entry).to_string());
        }
    }
    if out.is_empty() {
        out.push("config.h".to_string());
    }
    Ok(out)
}

/// `NAME -> value` from the `## Output variables. ##` section of config.log.
pub fn output_variables(config_log: &Path) -> Result<IndexMap<String, String>, CheckError> {
    let content = read_text(config_log)?;
    let mut values: IndexMap<String, String> = IndexMap::new();
    let Some(captures) = OUTPUT_VARIABLES_RE.captures(&content).ok().flatten() else {
        return Ok(values);
    };
    let section = captures.get(1).map(|m| m.as_str()).unwrap_or("");
    for line in splitlines(section) {
        if !line.contains('=') || line.starts_with('#') {
            continue;
        }
        let (name, value) = line.split_once('=').expect("the line contains `=`");
        let mut value = value.trim();
        if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
            value = &value[1..value.len() - 1];
        }
        values.insert(name.trim().to_string(), value.to_string());
    }
    Ok(values)
}

/// Stage `src` into `work`, run the GNU pipeline, compare headers.
///
/// `configure_args` replaces `DEFAULT_CONFIGURE_ARGS` when given; `bazel_headers` maps a
/// header's path (relative to the work directory) or its file name to the Bazel-built header
/// to diff against.  `regenerate` runs aclocal and autoconf even when the tree ships a
/// `configure` script (release tarballs do; checkouts do not).
#[allow(clippy::too_many_arguments)]
pub fn run_check(
    autotools: &Autotools,
    src: &Path,
    work: &Path,
    cc_env: &CcEnv,
    resolve: &Resolver<'_>,
    configure_args: Option<&[String]>,
    bazel_headers: Option<&IndexMap<String, PathBuf>>,
    regenerate: bool,
) -> Result<CheckResult, CheckError> {
    if work.exists() {
        fs::remove_dir_all(work).map_err(|e| io_error(work, e))?;
    }
    copytree(src, work, &|name| IGNORED_DIRS.contains(&name))?;
    // configure word-splits $CC and friends: the tree needs a spelling without spaces (the
    // 8.3 short name on Windows).
    let work = PathBuf::from(space_free(resolve_path(work)?)?);
    let configure_ac = expand::find_configure(&work)?;
    let (text, _) = expand::pin_version_commands(&read_text(&configure_ac)?, src)?;
    write_text(&configure_ac, &text)?;
    // The `test -r` file checks of AC_LIBSOURCES go through m4_syscmd, which runs under
    // cmd.exe with the Windows m4 and fails although the sources are present; they add
    // nothing here (see expand::ACINCLUDE_PRELUDE).
    let acinclude = work.join("acinclude.m4");
    let original = if acinclude.is_file() {
        read_text(&acinclude)?
    } else {
        String::new()
    };
    write_text(&acinclude, &format!("{}{original}", expand::ACINCLUDE_PRELUDE))?;

    // A checkout: generate configure as the project's maintainers would.  A release tarball
    // ships the configure its maintainers generated: that script, not one regenerated from
    // the m4 directory, is the oracle.
    if regenerate || !work.join("configure").is_file() {
        let mut include_args: Vec<String> = Vec::new();
        for directory in expand::macro_dirs(&configure_ac)? {
            if work.join(&directory).is_dir() {
                include_args.push("-I".to_string());
                include_args.push(directory);
            }
        }
        let aclocal = autotools.run("aclocal", &include_args, &work, None, false)?;
        if aclocal.returncode != 0 {
            return Err(CheckError::Runtime(format!(
                "aclocal failed ({}):\n{}",
                aclocal.returncode, aclocal.stdout
            )));
        }
        let autoconf = autotools.run("autoconf", &[], &work, None, false)?;
        if autoconf.returncode != 0 || !work.join("configure").exists() {
            return Err(CheckError::Runtime(format!(
                "autoconf failed ({}):\n{}",
                autoconf.returncode, autoconf.stdout
            )));
        }
    }

    let mut cc = compiler_environment(cc_env, autotools, &work, resolve)?;
    let tool_path = cc.shift_remove("PATH");
    let mut env = autotools.environment(tool_path.as_deref());
    env.insert("FORCE_UNSAFE_CONFIGURE".to_string(), "1".to_string());
    for (key, value) in cc {
        env.insert(key, value);
    }
    // NOTE(port): the Python writes this file without `newline="\n"`, so on Windows its line
    // breaks are `\r\n`.
    let environment_json = format!("{}\n", json_dumps_sorted(&env));
    let environment_json = if IS_WINDOWS {
        environment_json.replace('\n', "\r\n")
    } else {
        environment_json
    };
    fs::write(work.join("environment.json"), environment_json)
        .map_err(|e| io_error(&work.join("environment.json"), e))?;
    let mut argv: Vec<String> = vec![autotools.shell.clone(), "./configure".to_string()];
    match configure_args {
        Some(args) => argv.extend(args.iter().cloned()),
        None => argv.extend(DEFAULT_CONFIGURE_ARGS.iter().map(|a| a.to_string())),
    }
    let (returncode, stdout) = run_combined(&argv, &work, &env)?;
    write_text(&work.join("configure.out"), &stdout)?;
    if returncode != 0 {
        let lines = splitlines(&stdout);
        let tail = &lines[lines.len().saturating_sub(30)..];
        return Err(CheckError::Runtime(format!(
            "configure failed ({returncode}); see {}:\n{}",
            py_str(&work.join("config.log")),
            tail.join("\n")
        )));
    }

    let headers: Vec<PathBuf> = config_headers(&configure_ac)?
        .iter()
        .map(|h| work.join(h))
        .filter(|p| p.is_file())
        .collect();
    let substs = if work.join("config.log").is_file() {
        output_variables(&work.join("config.log"))?
    } else {
        IndexMap::new()
    };
    let mut sorted: Vec<(&String, &String)> = substs.iter().collect();
    sorted.sort();
    let listing: String = sorted.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    write_text(&work.join("output_variables.txt"), &listing)?;

    let mut differences: IndexMap<String, String> = IndexMap::new();
    for header in &headers {
        let relative = posix(header.strip_prefix(&work).unwrap_or(header));
        let name = header
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bazel = bazel_headers.and_then(|m| m.get(&relative).or_else(|| m.get(&name)));
        let Some(bazel) = bazel else {
            continue;
        };
        let gnu_text = read_text(header)?;
        let gnu_lines: Vec<&str> = splitlines(&gnu_text).into_iter().skip(1).collect();
        let bazel_text = read_text(bazel)?;
        let bazel_lines = splitlines(&bazel_text);
        let bazel_name = bazel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let delta = diff(
            &gnu_lines,
            &bazel_lines,
            Some(&format!("gnu/{relative}")),
            Some(&format!("bazel/{bazel_name}")),
        );
        if !delta.is_empty() {
            differences.insert(relative, delta);
        }
    }
    Ok(CheckResult {
        work_dir: work,
        headers,
        substs,
        differences,
    })
}

/// The toolchain description and an rlocationpath resolver.
///
/// `path` is the description's path or rlocationpath; `CONVERT_CC_ENV` when None or empty.
/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve_path(path: &Path) -> Result<PathBuf, CheckError> {
    Ok(crate::paths::absolute(path))
}

pub fn load_cc_env(path: Option<&str>) -> Result<(CcEnv, Box<Resolver<'static>>), CheckError> {
    // NOTE(port): the Python passes `source_repo="_main"` on Windows for the repo mapping;
    // the crate's `rlocation` looks the path up as given.
    let resolve = |tool: &str| -> Result<String, CheckError> {
        if Path::new(tool).is_absolute() {
            return Ok(tool.to_string());
        }
        let found = rlocation(tool).filter(|p| p.exists());
        let Some(found) = found else {
            return Err(CheckError::CompilerNotFound(tool.to_string()));
        };
        Ok(py_str(&resolve_path(&found)?))
    };

    let rloc = path
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| env::var("CONVERT_CC_ENV").ok())
        .filter(|p| !p.is_empty());
    let Some(rloc) = rloc else {
        return Err(CheckError::Runtime(
            "no C++ toolchain description: run through `bazel run //tools/convert` (autotools_cc_binary)".to_string(),
        ));
    };
    let cc_env_path = if Path::new(&rloc).is_file() {
        PathBuf::from(&rloc)
    } else {
        PathBuf::from(resolve(&rloc)?)
    };
    let text = fs::read_to_string(&cc_env_path).map_err(|e| io_error(&cc_env_path, e))?;
    let loaded: serde_json::Value = serde_json::from_str(&text).map_err(|source| CheckError::Json {
        path: cc_env_path.clone(),
        source,
    })?;
    if !loaded.is_object() {
        return Err(CheckError::NotObject(cc_env_path));
    }
    let cc_env: CcEnv = serde_json::from_value(loaded).map_err(|source| CheckError::Json {
        path: cc_env_path.clone(),
        source,
    })?;
    Ok((cc_env, Box::new(resolve)))
}

/// Compare two files and return the diff (`autoconf.tests.diff_tester.diff`): a unified diff
/// with three lines of context, `a/<file1>` against `b/<file2>`, lines joined by `\n` without
/// a trailing one, empty when the files are the same.
///
/// NOTE(port): the Python uses `difflib`'s matcher; this uses Myers' algorithm, so the hunks
/// may align an ambiguous change differently, with the same header and line format.
pub fn diff(
    file1_content: &[&str],
    file2_content: &[&str],
    file1_name: Option<&str>,
    file2_name: Option<&str>,
) -> String {
    let file1_name = file1_name.unwrap_or("file1");
    let file2_name = file2_name.unwrap_or("file2");
    let ops = capture_diff_slices(Algorithm::Myers, file1_content, file2_content);
    let mut lines: Vec<String> = Vec::new();
    for group in group_diff_ops(ops, 3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        if lines.is_empty() {
            lines.push(format!("--- a/{file1_name}"));
            lines.push(format!("+++ b/{file2_name}"));
        }
        let file1_range = format_range_unified(first.old_range().start, last.old_range().end);
        let file2_range = format_range_unified(first.new_range().start, last.new_range().end);
        lines.push(format!("@@ -{file1_range} +{file2_range} @@"));
        for op in &group {
            push_changes(&mut lines, op, file1_content, file2_content);
        }
    }
    lines.join("\n")
}

/// The lines of one opcode: ` ` for equal, `-` for deleted, `+` for inserted.
fn push_changes(lines: &mut Vec<String>, op: &DiffOp, old: &[&str], new: &[&str]) {
    for change in op.iter_changes(old, new) {
        let prefix = match change.tag() {
            ChangeTag::Equal => ' ',
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
        };
        lines.push(format!("{prefix}{}", change.value()));
    }
}

/// difflib's `_format_range_unified`: `start,length` with the 1-based start, the length
/// omitted when it is one and the start one less when it is zero.
fn format_range_unified(start: usize, stop: usize) -> String {
    let mut beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        beginning -= 1;
    }
    format!("{beginning},{length}")
}

/// `json.dumps(mapping, indent=2, sort_keys=True)` for a mapping of strings.
fn json_dumps_sorted(mapping: &IndexMap<String, String>) -> String {
    if mapping.is_empty() {
        return "{}".to_string();
    }
    let mut items: Vec<(&String, &String)> = mapping.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    let body: Vec<String> = items
        .iter()
        .map(|(k, v)| format!("  {}: {}", json_string(k), json_string(v)))
        .collect();
    format!("{{\n{}\n}}", body.join(",\n"))
}

/// Python's JSON string encoding with `ensure_ascii=True`: everything outside ` `..`~` is a
/// `\uXXXX` escape (a surrogate pair beyond the BMP), the usual short escapes first.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Run `argv` in `cwd` with exactly `env`, stderr folded into stdout (`subprocess.run(...,
/// stdout=PIPE, stderr=STDOUT, text=True, encoding="utf-8", errors="replace")`).
fn run_combined(argv: &[String], cwd: &Path, env: &IndexMap<String, String>) -> Result<(i32, String), CheckError> {
    let (mut reader, writer) = io::pipe().map_err(|e| io_error(cwd, e))?;
    let stderr = writer.try_clone().map_err(|e| io_error(cwd, e))?;
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|e| io_error(Path::new(&argv[0]), e))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(|e| io_error(cwd, e))?;
    let status = child.wait().map_err(|e| io_error(cwd, e))?;
    Ok((exit_code(status), universal_newlines(&String::from_utf8_lossy(&bytes))))
}

/// `CompletedProcess.returncode`: the exit code, or minus the signal number.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    -1
}

/// `Path.chmod(0o755)`; nothing to do on Windows.
fn chmod_755(path: &Path) -> Result<(), CheckError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| io_error(path, e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// `str(path)`: the platform's spelling (backslashes on Windows, whatever separators the path
/// was built with).
fn py_str(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text.into_owned()
    }
}

/// Python's `str.splitlines()`: every line break, not just `\n`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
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

/// Python's universal newline translation of decoded text: `\r\n` and `\r` become `\n`.
fn universal_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `Path.read_text(encoding="utf-8", errors="replace")`: lossy UTF-8 with universal newlines.
fn read_text(path: &Path) -> Result<String, CheckError> {
    let bytes = fs::read(path).map_err(|e| io_error(path, e))?;
    Ok(universal_newlines(&String::from_utf8_lossy(&bytes)))
}

/// `Path.write_text(text, encoding="utf-8", newline="\n")`.
fn write_text(path: &Path, text: &str) -> Result<(), CheckError> {
    fs::write(path, text).map_err(|e| io_error(path, e))
}

/// `shutil.copytree(source, target, ignore=...)`: a recursive copy that follows symlinks,
/// keeps permissions (`copy2`) and skips the names `ignored` accepts, at every level.
fn copytree(source: &Path, target: &Path, ignored: &dyn Fn(&str) -> bool) -> Result<(), CheckError> {
    fs::create_dir_all(target).map_err(|e| io_error(target, e))?;
    for entry in fs::read_dir(source).map_err(|e| io_error(source, e))? {
        let entry = entry.map_err(|e| io_error(source, e))?;
        let name = entry.file_name();
        if ignored(&name.to_string_lossy()) {
            continue;
        }
        let from = entry.path();
        let to = target.join(&name);
        let metadata = fs::metadata(&from).map_err(|e| io_error(&from, e))?;
        if metadata.is_dir() {
            copytree(&from, &to, ignored)?;
        } else {
            fs::copy(&from, &to).map_err(|e| io_error(&from, e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// An `Autotools` with only the wrapper directory set, enough for `compiler_environment`.
    fn fake_autotools(bindir: &Path) -> Autotools {
        Autotools {
            shell: "/bin/sh".to_string(),
            shell_for_env: "/bin/sh".to_string(),
            perl: PathBuf::new(),
            m4: PathBuf::new(),
            autoconf_root: PathBuf::new(),
            autoconf_lib: PathBuf::new(),
            automake_root: PathBuf::new(),
            automake_lib: PathBuf::new(),
            automake_acdir: PathBuf::new(),
            autoconf_version: String::new(),
            automake_version: String::new(),
            automake_api_version: String::new(),
            tooldir: bindir.to_path_buf(),
            bindir: bindir.to_path_buf(),
            home: PathBuf::new(),
            tmpdir: PathBuf::new(),
            system_acdir: PathBuf::new(),
            autom4te_cfg: PathBuf::new(),
            wrappers: IndexMap::new(),
            exec_wrappers: IndexMap::new(),
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn identity(tool: &str) -> Result<String, CheckError> {
        Ok(tool.to_string())
    }

    #[test]
    fn test_filter_flags() {
        let flags = strings(&[
            "-O2",
            "-Werror",
            "-Werror=format",
            "{rules_cc_autoconf:copts}",
            "{rules_cc_autoconf:linkopts}",
            "/WX",
            "/we4013",
            "/we",
            "-Wincompatible-library-redeclaration",
            "-Wall",
        ]);
        assert_eq!(filter_flags(&flags), strings(&["-O2", "/we", "-Wall"]));
    }

    #[test]
    fn test_config_headers() {
        let tmp = TempDir::new().unwrap();
        let configure_ac = tmp.path().join("configure.ac");
        fs::write(
            &configure_ac,
            "AC_INIT([x], [1])\nAC_CONFIG_HEADERS([config.h lib/other.h:other.hin])\n",
        )
        .unwrap();
        assert_eq!(
            config_headers(&configure_ac).unwrap(),
            strings(&["config.h", "lib/other.h"])
        );
        fs::write(
            &configure_ac,
            "AC_CONFIG_HEADER(ac_config.h)\nAC_CONFIG_HEADERS([second.h])\n",
        )
        .unwrap();
        assert_eq!(
            config_headers(&configure_ac).unwrap(),
            strings(&["ac_config.h", "second.h"])
        );
        fs::write(&configure_ac, "AC_INIT([x], [1])\n").unwrap();
        assert_eq!(config_headers(&configure_ac).unwrap(), strings(&["config.h"]));
    }

    #[test]
    fn test_output_variables() {
        let tmp = TempDir::new().unwrap();
        let config_log = tmp.path().join("config.log");
        fs::write(
            &config_log,
            "## ---------------- ##\n## Cache variables. ##\n## ---------------- ##\n\nac_cv_c=yes\n\n\
             ## ----------------- ##\n## Output variables. ##\n## ----------------- ##\n\n\
             CC='gcc'\nCFLAGS='-O2 -g'\nEMPTY=''\nBARE=x=y\n# a comment=1\nnoequals\nCC='cc'\n\n\
             ## ----------- ##\n## confdefs.h. ##\n## ----------- ##\n\n#define X=1\n",
        )
        .unwrap();
        let values = output_variables(&config_log).unwrap();
        let listed: Vec<(&str, &str)> = values.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            listed,
            vec![("CC", "cc"), ("CFLAGS", "-O2 -g"), ("EMPTY", ""), ("BARE", "x=y")]
        );
        fs::write(
            &config_log,
            "## ---- ##\n## Cache variables. ##\n## ---- ##\nCC='gcc'\n",
        )
        .unwrap();
        assert!(output_variables(&config_log).unwrap().is_empty());
    }

    #[test]
    fn test_output_variables_at_end_of_file() {
        let tmp = TempDir::new().unwrap();
        let config_log = tmp.path().join("config.log");
        fs::write(&config_log, "## -- ##\n## Output variables. ##\n## -- ##\nA='1'\nB=2").unwrap();
        let values = output_variables(&config_log).unwrap();
        assert_eq!(values.get("A").map(String::as_str), Some("1"));
        assert_eq!(values.get("B").map(String::as_str), Some("2"));
    }

    #[test]
    fn test_diff_identical_is_empty() {
        assert_eq!(diff(&["a", "b"], &["a", "b"], None, None), "");
        assert_eq!(diff(&[], &[], None, None), "");
    }

    #[test]
    fn test_diff_format() {
        // What `difflib.unified_diff(..., lineterm="")` prints for the same input.
        let old = [
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        ];
        let new = [
            "one", "two", "THREE", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        ];
        let expected = "--- a/gnu/config.h\n+++ b/bazel/config.h\n\
             @@ -1,6 +1,6 @@\n one\n two\n-three\n+THREE\n four\n five\n six\n\
             @@ -8,3 +8,4 @@\n eight\n nine\n ten\n+eleven";
        assert_eq!(diff(&old, &new, Some("gnu/config.h"), Some("bazel/config.h")), expected);
    }

    #[test]
    fn test_diff_default_names_and_empty_side() {
        assert_eq!(
            diff(&[], &["x"], None, None),
            "--- a/file1\n+++ b/file2\n@@ -0,0 +1 @@\n+x"
        );
        assert_eq!(
            diff(&["x"], &[], None, None),
            "--- a/file1\n+++ b/file2\n@@ -1 +0,0 @@\n-x"
        );
    }

    #[test]
    fn test_json_dumps_sorted() {
        let mut env = IndexMap::new();
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        env.insert("CC".to_string(), "C:\\tools\\cl.exe".to_string());
        env.insert("ODD".to_string(), "tab\t\"q\" \u{e9} \u{1f600} \x01".to_string());
        assert_eq!(
            json_dumps_sorted(&env),
            "{\n  \"CC\": \"C:\\\\tools\\\\cl.exe\",\n  \"ODD\": \"tab\\t\\\"q\\\" \\u00e9 \\ud83d\\ude00 \\u0001\",\n  \"PATH\": \"/usr/bin:/bin\"\n}"
        );
        assert_eq!(json_dumps_sorted(&IndexMap::new()), "{}");
    }

    #[test]
    fn test_compiler_environment_gcc() {
        let tmp = TempDir::new().unwrap();
        let cc = CcEnv {
            c_compiler: "/usr/bin/gcc".to_string(),
            c_flags: strings(&["-O2", "-Werror", "{rules_cc_autoconf:copts}"]),
            c_link_flags: strings(&["-lm", "{rules_cc_autoconf:linkopts}"]),
            compiler_type: "gcc".to_string(),
            cpp_compiler: "/usr/bin/g++".to_string(),
            cpp_flags: strings(&["-std=c++17"]),
            cpp_link_flags: vec![],
            env: IndexMap::from([
                ("PATH".to_string(), "/opt/bin".to_string()),
                ("CC".to_string(), "x".to_string()),
            ]),
            linker: String::new(),
        };
        let env = compiler_environment(&cc, &fake_autotools(tmp.path()), tmp.path(), &identity).unwrap();
        let listed: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            listed,
            vec![
                ("CC", "x"),
                ("CXX", "/usr/bin/g++"),
                ("CFLAGS", "-O2"),
                ("CXXFLAGS", "-std=c++17"),
                ("LDFLAGS", "-lm"),
                ("PATH", "/opt/bin"),
            ]
        );
    }

    #[test]
    fn test_compiler_environment_msvc() {
        let tmp = TempDir::new().unwrap();
        let bindir = tmp.path().join("bin");
        let work = tmp.path().join("work");
        fs::create_dir_all(&bindir).unwrap();
        fs::create_dir_all(work.join("build-aux")).unwrap();
        let cc = CcEnv {
            c_compiler: "external/msvc/VC/bin/CL.EXE".to_string(),
            c_flags: strings(&["/W3", "/WX", "/we4013", "-DX"]),
            c_link_flags: strings(&["/DEBUG"]),
            compiler_type: "msvc-cl".to_string(),
            cpp_compiler: "external/msvc/VC/bin/CL.EXE".to_string(),
            cpp_flags: vec![],
            cpp_link_flags: vec![],
            env: IndexMap::new(),
            linker: "external/msvc/VC/bin/link.exe".to_string(),
        };
        let resolve = |tool: &str| -> Result<String, CheckError> { Ok(format!("C:/{tool}")) };
        let error = compiler_environment(&cc, &fake_autotools(&bindir), &work, &resolve).unwrap_err();
        assert_eq!(
            error.to_string(),
            "configure with cl.exe needs gnulib's build-aux/compile wrapper in the project"
        );
        fs::write(work.join("build-aux/compile"), "#!/bin/sh\n").unwrap();
        let env = compiler_environment(&cc, &fake_autotools(&bindir), &work, &resolve).unwrap();
        let compile = posix(work.join("build-aux/compile"));
        let cl = posix(bindir.join("cl"));
        assert_eq!(env["CC"], format!("{compile} {cl}"));
        assert_eq!(env["CXX"], env["CC"]);
        assert_eq!(env["CFLAGS"], "-W3 -DX");
        assert_eq!(env["CXXFLAGS"], "");
        assert_eq!(env["LDFLAGS"], "-Wl,-DEBUG");
        assert_eq!(env["LD"], posix(bindir.join("msvc-link")));
        assert_eq!(
            fs::read_to_string(bindir.join("cl")).unwrap(),
            "#!/bin/sh\nexec \"C:/external/msvc/VC/bin/CL.EXE\" \"$@\"\n"
        );
        assert_eq!(
            fs::read_to_string(bindir.join("msvc-link")).unwrap(),
            "#!/bin/sh\nexec \"C:/external/msvc/VC/bin/link.exe\" \"$@\"\n"
        );
    }

    #[test]
    fn test_load_cc_env_from_file() {
        let tmp = TempDir::new().unwrap();
        // The compiler must exist: the Python raises FileNotFoundError otherwise.
        let cc = tmp.path().join("cc");
        fs::write(&cc, "").unwrap();
        let cc_text = cc.to_string_lossy().replace('\\', "/");
        let path = tmp.path().join("cc_env.json");
        fs::write(
            &path,
            format!(
                r#"{{"c_compiler": "{cc_text}", "c_flags": ["-O2"], "c_link_flags": [], "compiler_type": "clang",
                "cpp_compiler": "{cc_text}", "cpp_flags": [], "cpp_link_flags": [], "env": {{"A": "1"}},
                "linker": "{cc_text}"}}"#
            ),
        )
        .unwrap();
        let (cc_env, resolve) = load_cc_env(Some(path.to_str().unwrap())).unwrap();
        assert_eq!(cc_env.c_compiler, cc_text);
        assert_eq!(cc_env.c_flags, strings(&["-O2"]));
        assert_eq!(cc_env.env.get("A").map(String::as_str), Some("1"));
        assert_eq!(cc_env.linker, cc_text);
        // Absolute tools resolve to themselves.
        assert_eq!(resolve(&cc_text).unwrap(), cc_text);
    }

    #[test]
    fn test_load_cc_env_optional_keys_and_not_object() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("cc_env.json");
        fs::write(
            &path,
            r#"{"c_compiler": "cc", "c_flags": [], "c_link_flags": [], "compiler_type": "gcc",
                "cpp_compiler": "c++", "cpp_flags": [], "cpp_link_flags": []}"#,
        )
        .unwrap();
        let (cc, _) = load_cc_env(Some(path.to_str().unwrap())).unwrap();
        assert!(cc.env.is_empty());
        assert!(cc.linker.is_empty());
        fs::write(&path, "[1, 2]").unwrap();
        let error = match load_cc_env(Some(path.to_str().unwrap())) {
            Ok(_) => panic!("a JSON array is not a toolchain description"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), format!("{} is not a JSON object", path.display()));
    }

    #[test]
    fn test_splitlines() {
        assert_eq!(splitlines("a\nb\r\nc\rd\x0ce"), vec!["a", "b", "c", "d", "e"]);
        assert_eq!(splitlines("a\n"), vec!["a"]);
        assert!(splitlines("").is_empty());
    }

    #[test]
    fn test_format_range_unified() {
        assert_eq!(format_range_unified(0, 3), "1,3");
        assert_eq!(format_range_unified(4, 5), "5");
        assert_eq!(format_range_unified(4, 4), "4,0");
    }
}
