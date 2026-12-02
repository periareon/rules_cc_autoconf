//! Run-time environment for the pinned GNU autotools.
//!
//! The toolchain (see `toolchain.bzl`) publishes runfiles paths through `AUTOTOOLS_*`
//! environment variables.  This module turns them into a working autoconf and aclocal
//! installation rooted in a scratch directory, using only the environment overrides the tools
//! themselves provide, so no install-time paths are involved.
//!
//! Shared by the test runners of this package (the conformance tester, the smoke test, the
//! `bazel run` entry point) and by the converter under `tools/convert`; the runfiles resolver
//! (`rlocation`) and the path normalization (`paths`) live here for the same reason.

pub mod diff;
pub mod paths;

use std::collections::hash_map::RandomState;
use std::env;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use indexmap::IndexMap;
use thiserror::Error;

/// The perl scripts the installation wraps, in the order the wrappers are written.
const PERL_TOOLS: [(&str, &str); 5] = [
    ("aclocal", "aclocal"),
    ("autoconf", "autoconf"),
    ("autoheader", "autoheader"),
    ("autom4te", "autom4te"),
    ("autoreconf", "autoreconf"),
];

/// Whether the converter runs on a native Windows interpreter.
pub const IS_WINDOWS: bool = cfg!(windows);

/// The `os.pathsep` of the platform.
const PATHSEP: &str = if cfg!(windows) { ";" } else { ":" };

/// What the Python module raises: `OSError`, `FileNotFoundError`, `KeyError`, `ValueError` and
/// `RuntimeError` with the message texts below.
#[derive(Debug, Error)]
pub enum AutotoolsError {
    /// `Runfiles.Create()` found no runfiles tree or manifest.
    #[error("Failed to locate runfiles")]
    NoRunfiles,
    /// An `AUTOTOOLS_*` variable is not set (Python's `KeyError`).
    #[error("{0} is not set in the environment")]
    MissingEnv(String),
    /// An `AUTOTOOLS_*` runfile does not exist.
    #[error("{var}: failed to locate runfile `{rloc}`")]
    MissingRunfile {
        /// The environment variable naming the runfile.
        var: String,
        /// Its rlocation path.
        rloc: String,
    },
    /// `CONFIG_SHELL` does not exist on Windows.
    #[error("A POSIX shell is required on Windows (CONFIG_SHELL={} not found)", py_repr(.0))]
    NoShell(String),
    /// A path with spaces has no 8.3 spelling.
    #[error("No space-free spelling available for {}", py_repr(.0))]
    NoSpaceFreeSpelling(String),
    /// `command()` was asked for a tool the installation does not wrap.
    #[error("Unknown autotools tool: {0}")]
    UnknownTool(String),
    /// A tool run with `check` exited non-zero.
    #[error("`{command}` failed with exit code {returncode}:\n{stdout}")]
    Failed {
        /// The argv, space-joined.
        command: String,
        /// The exit code.
        returncode: i32,
        /// The combined output.
        stdout: String,
    },
    /// A file or directory operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The path the operation was on.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// `AutotoolsError::Io` for `path`.
fn io_error(path: &Path, source: io::Error) -> AutotoolsError {
    AutotoolsError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Python's `repr()` of a string.
pub fn py_repr(text: &str) -> String {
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

/// Python's `str.splitlines()`: every line break, not just `\n`.
pub fn splitlines(text: &str) -> Vec<&str> {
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
pub fn universal_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Python's text-mode read with strict UTF-8 decoding and universal newlines.
fn read_text_strict(path: &Path) -> Result<String, AutotoolsError> {
    let text = fs::read_to_string(path).map_err(|e| io_error(path, e))?;
    Ok(universal_newlines(&text))
}

/// Write `text` as UTF-8 with `\n` line endings, as the Python's `write_text(newline="\n")`.
fn write_text(path: &Path, text: &str) -> Result<(), AutotoolsError> {
    fs::write(path, text).map_err(|e| io_error(path, e))
}

/// `Path.mkdir(parents=True, exist_ok=True)`.
fn mkdir(path: &Path) -> Result<(), AutotoolsError> {
    fs::create_dir_all(path).map_err(|e| io_error(path, e))
}

/// `str(Path(text))`: the platform's spelling of a posix path (backslashes on Windows).
fn native(text: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(text.replace('/', "\\"))
    } else {
        PathBuf::from(text)
    }
}

/// `Path.parent`: the path itself at a root (Python), not None.
fn parent(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.to_path_buf())
}

/// Forward-slash form of a path (what bash and perl expect on Windows too).
///
/// `Path(path).as_posix()`: the path is normalised the way `pathlib` does (repeated and
/// trailing separators dropped, `.` segments removed) and, on Windows, backslashes become
/// slashes.
/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve(path: &Path) -> Result<PathBuf, AutotoolsError> {
    Ok(paths::absolute(path))
}

pub fn posix(path: impl AsRef<Path>) -> String {
    let text = path.as_ref().to_string_lossy();
    let text: String = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    };
    let (anchor, rest) = split_anchor(&text);
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if anchor.is_empty() && parts.is_empty() {
        return ".".to_string();
    }
    format!("{anchor}{}", parts.join("/"))
}

/// pathlib's drive and root (`C:/`, `//server/share/`, `//`, `/`) ahead of the relative part.
fn split_anchor(text: &str) -> (String, &str) {
    if cfg!(windows) {
        let bytes = text.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            let rest = &text[2..];
            if rest.starts_with('/') {
                return (format!("{}/", &text[..2]), rest.trim_start_matches('/'));
            }
            return (text[..2].to_string(), rest);
        }
        if let Some(unc) = text.strip_prefix("//")
            && !unc.starts_with('/')
        {
            let mut segments = unc.splitn(3, '/');
            let server = segments.next().unwrap_or("");
            let share = segments.next().unwrap_or("");
            let rest = segments.next().unwrap_or("");
            if !share.is_empty() {
                return (format!("//{server}/{share}/"), rest.trim_start_matches('/'));
            }
        }
    } else if text.starts_with("//") && !text.starts_with("///") {
        return ("//".to_string(), text.trim_start_matches('/'));
    }
    if text.starts_with('/') {
        return ("/".to_string(), text.trim_start_matches('/'));
    }
    (String::new(), text)
}

/// A spelling of `path` without spaces, for tools that word-split it.
///
/// autoconf's generated configure re-execs itself with an unquoted `$CONFIG_SHELL`, and perl
/// splits `PERL5SHELL` on whitespace, so a shell such as `C:/Program Files/Git/bin/bash.exe`
/// has to be passed as its 8.3 short name on Windows. Elsewhere the path is returned unchanged.
pub fn space_free(path: impl AsRef<Path>) -> Result<String, AutotoolsError> {
    let text = posix(&path);
    if !IS_WINDOWS || !text.contains(' ') {
        return Ok(text);
    }
    // NOTE(port): the Python calls `GetShortPathNameW` through ctypes; without FFI (no
    // `unsafe`) the same short name comes from cmd.exe's `%~s` expansion.
    if let Some(short) = short_path_name(path.as_ref())
        && !short.contains(' ')
    {
        return Ok(posix(short));
    }
    Err(AutotoolsError::NoSpaceFreeSpelling(text))
}

/// The 8.3 spelling of `path` from cmd.exe, None when it has none or cmd.exe is unavailable.
/// cmd.exe resolves short names for backslash spellings only, and the command line is handed
/// over verbatim: Rust's argument quoting would escape the inner quotes in a way cmd.exe does
/// not read.
#[cfg(windows)]
fn short_path_name(path: &Path) -> Option<String> {
    use std::os::windows::process::CommandExt as _;

    let spelled = path.to_string_lossy().replace('/', "\\");
    let output = Command::new("cmd.exe")
        .raw_arg(format!("/d /c for %I in (\"{spelled}\") do @echo %~sI"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    if line.is_empty() { None } else { Some(line.to_string()) }
}

/// Short names exist on Windows only.
#[cfg(not(windows))]
fn short_path_name(_path: &Path) -> Option<String> {
    None
}

/// Bazel's runfiles: a directory tree or a manifest of `rlocation path` lines.  Found once per
/// process: a manifest has tens of thousands of lines, and a golden test resolves a thousand
/// m4 files through it.
static RUNFILES: OnceLock<Option<Runfiles>> = OnceLock::new();

/// Bazel's runfiles: a directory tree or a manifest of `rlocation path` lines.
enum Runfiles {
    /// `RUNFILES_DIR` or `<argv0>.runfiles`.
    Directory(PathBuf),
    /// `RUNFILES_MANIFEST_FILE` or `<argv0>.runfiles/MANIFEST`, parsed.
    Manifest(IndexMap<String, String>),
}

impl Runfiles {
    /// The runfiles of this process, as `python.runfiles` finds them: `RUNFILES_MANIFEST_FILE`
    /// first (on Windows the directory beside it is not populated), then `RUNFILES_DIR`, then
    /// the `<argv0>.runfiles` manifest or tree; None outside Bazel.
    fn create() -> Option<Runfiles> {
        if let Some(manifest) = env::var_os("RUNFILES_MANIFEST_FILE") {
            let manifest = PathBuf::from(manifest);
            if manifest.is_file() {
                return Some(Runfiles::Manifest(parse_manifest(&manifest)?));
            }
        }
        if let Some(dir) = env::var_os("RUNFILES_DIR") {
            let dir = PathBuf::from(dir);
            if dir.is_dir() {
                return Some(Runfiles::Directory(dir));
            }
        }
        let argv0 = env::args_os().next()?;
        let argv0 = argv0.to_string_lossy();
        let dir = PathBuf::from(format!("{argv0}.runfiles"));
        for manifest in [
            dir.join("MANIFEST"),
            PathBuf::from(format!("{argv0}.runfiles_manifest")),
        ] {
            if manifest.is_file() {
                return Some(Runfiles::Manifest(parse_manifest(&manifest)?));
            }
        }
        if dir.is_dir() {
            return Some(Runfiles::Directory(dir));
        }
        None
    }

    /// The file system path of the runfile `path`, None when the manifest does not have it.
    fn rlocation(&self, path: &str) -> Option<PathBuf> {
        if Path::new(path).is_absolute() {
            return Some(PathBuf::from(path));
        }
        match self {
            Runfiles::Directory(dir) => Some(native(&dir.join(path).to_string_lossy())),
            Runfiles::Manifest(entries) => {
                if let Some(found) = entries.get(path) {
                    return Some(native(found));
                }
                // A directory entry covers the files under it.
                let mut prefix_end = path.len();
                loop {
                    prefix_end = path[..prefix_end].rfind('/')?;
                    if let Some(found) = entries.get(&path[..prefix_end]) {
                        return Some(native(&format!("{found}/{}", &path[prefix_end + 1..])));
                    }
                }
            }
        }
    }
}

/// The entries of a runfiles manifest: `rlocation path` per line, separated by a space (or
/// a tab); a line starting with a space is in Bazel's escaped form.
fn parse_manifest(manifest: &Path) -> Option<IndexMap<String, String>> {
    let text = fs::read_to_string(manifest).ok()?;
    let mut entries = IndexMap::new();
    for raw in text.lines() {
        if raw.is_empty() {
            continue;
        }
        let (line, escaped) = match raw.strip_prefix(' ') {
            Some(rest) => (rest, true),
            None => (raw, false),
        };
        let (rloc, target) = line.split_once([' ', '\t']).unwrap_or((line, ""));
        let (rloc, target) = if escaped {
            (unescape_manifest(rloc), unescape_manifest(target))
        } else {
            (rloc.to_string(), target.to_string())
        };
        let target = if target.is_empty() { rloc.clone() } else { target };
        entries.insert(rloc, target);
    }
    Some(entries)
}

/// Bazel's manifest escaping: `\s` is a space, `\n` a newline, `\b` a backslash.
fn unescape_manifest(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('b') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The file system path of the runfile `path` (`_main/tools/convert/instrument.m4`), None
/// when this process has no runfiles or the manifest lacks the entry.  The result may not
/// exist; callers check.
pub fn rlocation(path: &str) -> Option<PathBuf> {
    RUNFILES.get_or_init(Runfiles::create).as_ref()?.rlocation(path)
}

/// What `subprocess.run` returns: the argv, the exit code and the combined output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedProcess {
    /// The argv that ran.
    pub args: Vec<String>,
    /// The exit code; the negated signal number when a signal ended the process.
    pub returncode: i32,
    /// stdout and stderr, interleaved, decoded with replacement and newline-translated.
    pub stdout: String,
}

/// A ready to use autotools installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Autotools {
    /// POSIX shell used to run the wrappers (`CONFIG_SHELL`).
    pub shell: String,
    /// The spelling of `shell` handed to configure and perl, which word-split it.
    pub shell_for_env: String,
    /// The perl interpreter.
    pub perl: PathBuf,
    /// The m4 binary.
    pub m4: PathBuf,
    /// The autoconf tree (`bin/`, `lib/`).
    pub autoconf_root: PathBuf,
    /// autoconf's `lib/` (`autom4te.cfg` template, the m4 macro files, perl modules).
    pub autoconf_lib: PathBuf,
    /// The automake tree (`bin/`, `lib/`, `m4/`).
    pub automake_root: PathBuf,
    /// automake's `lib/` (perl modules).
    pub automake_lib: PathBuf,
    /// automake's `m4/`, the `--automake-acdir`.
    pub automake_acdir: PathBuf,
    /// `AUTOTOOLS_AUTOCONF_VERSION`.
    pub autoconf_version: String,
    /// `AUTOTOOLS_AUTOMAKE_VERSION`.
    pub automake_version: String,
    /// `AUTOTOOLS_AUTOMAKE_API_VERSION`.
    pub automake_api_version: String,
    /// The scratch directory for wrappers and configuration (resolved, space-free).
    pub tooldir: PathBuf,
    /// The wrapper directory, first on `PATH`.
    pub bindir: PathBuf,
    /// `HOME` for the tools.
    pub home: PathBuf,
    /// `TMPDIR` for the tools.
    pub tmpdir: PathBuf,
    /// An empty system acdir that keeps host `/usr/share/aclocal` macros out.
    pub system_acdir: PathBuf,
    /// The rendered `autom4te.cfg`.
    pub autom4te_cfg: PathBuf,
    /// The sh wrapper of every tool, by name.
    pub wrappers: IndexMap<String, PathBuf>,
    /// Wrappers that perl can exec() directly (autoconf runs autom4te with a list-form exec,
    /// which bypasses PERL5SHELL). On Windows that has to be a real executable or a .cmd file;
    /// everywhere else the sh wrapper is.
    pub exec_wrappers: IndexMap<String, PathBuf>,
}

impl Autotools {
    /// Set up the installation.
    ///
    /// Args:
    ///     tooldir: scratch directory for wrappers and configuration.
    ///     shell: POSIX shell used to run the wrappers (`CONFIG_SHELL`). Required on Windows,
    ///         where it is the MSYS2 bash from rules_shell; defaults to `/bin/sh` elsewhere.
    pub fn new(tooldir: &Path, shell: Option<&str>) -> Result<Autotools, AutotoolsError> {
        let runfiles = Runfiles::create().ok_or(AutotoolsError::NoRunfiles)?;

        let shell = shell
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .or_else(|| env::var("CONFIG_SHELL").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "/bin/sh".to_string());
        if IS_WINDOWS && !Path::new(&shell).exists() {
            return Err(AutotoolsError::NoShell(shell));
        }
        // The spelling handed to configure and perl, which word-split it.
        let shell_for_env = space_free(&shell)?;

        let locate = |var: &str| -> Result<PathBuf, AutotoolsError> {
            let rloc = env::var(var).map_err(|_| AutotoolsError::MissingEnv(var.to_string()))?;
            let path =
                runfiles
                    .rlocation(&rloc)
                    .filter(|p| p.exists())
                    .ok_or_else(|| AutotoolsError::MissingRunfile {
                        var: var.to_string(),
                        rloc: rloc.clone(),
                    })?;
            resolve(&path)
        };

        let perl = locate("AUTOTOOLS_PERL")?;
        let m4 = locate("AUTOTOOLS_M4")?;
        let autoconf_script = locate("AUTOTOOLS_AUTOCONF")?;
        let aclocal_script = locate("AUTOTOOLS_ACLOCAL")?;

        let autoconf_root = parent(&parent(&autoconf_script));
        let autoconf_lib = autoconf_root.join("lib");
        let automake_root = parent(&parent(&aclocal_script));
        let automake_lib = automake_root.join("lib");
        let automake_acdir = automake_root.join("m4");

        let version = |var: &str| env::var(var).map_err(|_| AutotoolsError::MissingEnv(var.to_string()));
        let autoconf_version = version("AUTOTOOLS_AUTOCONF_VERSION")?;
        let automake_version = version("AUTOTOOLS_AUTOMAKE_VERSION")?;
        let automake_api_version = version("AUTOTOOLS_AUTOMAKE_API_VERSION")?;

        mkdir(tooldir)?;
        // aclocal and autoconf run the wrappers through a shell as unquoted `$AUTOM4TE`-style
        // words, so the directory holding them must have a spelling without spaces (a
        // `bazel run` temp dir under a user profile such as `C:/Users/First Last` does not,
        // by default).
        let tooldir = native(&space_free(resolve(tooldir)?)?);
        let bindir = tooldir.join("bin");
        let home = tooldir.join("home");
        let tmpdir = tooldir.join("tmp");
        // An empty system acdir keeps host `/usr/share/aclocal` macros out.
        let system_acdir = tooldir.join("system-acdir");
        for directory in [&bindir, &home, &tmpdir, &system_acdir] {
            mkdir(directory)?;
        }

        let autom4te_cfg = tooldir.join("autom4te.cfg");
        let template = read_text_strict(&autoconf_lib.join("autom4te.in"))?;
        write_text(&autom4te_cfg, &template.replace("@pkgdatadir@", &posix(&autoconf_lib)))?;

        let mut this = Autotools {
            shell,
            shell_for_env,
            perl,
            m4,
            autoconf_root,
            autoconf_lib,
            automake_root,
            automake_lib,
            automake_acdir,
            autoconf_version,
            automake_version,
            automake_api_version,
            tooldir,
            bindir,
            home,
            tmpdir,
            system_acdir,
            autom4te_cfg,
            wrappers: IndexMap::new(),
            exec_wrappers: IndexMap::new(),
        };
        for (tool, script) in PERL_TOOLS {
            let script_path = if tool == "aclocal" {
                aclocal_script.clone()
            } else {
                this.autoconf_root.join("bin").join(script)
            };
            let wrapper = this.write_wrapper(tool, Some(&script_path))?;
            let exec_wrapper = if IS_WINDOWS {
                this.write_cmd_wrapper(tool, &script_path)?
            } else {
                wrapper.clone()
            };
            this.wrappers.insert(tool.to_string(), wrapper);
            this.exec_wrappers.insert(tool.to_string(), exec_wrapper);
        }
        let m4_wrapper = this.write_wrapper("m4", None)?;
        this.wrappers.insert("m4".to_string(), m4_wrapper);
        let perl_wrapper = this.write_wrapper("perl", None)?;
        this.wrappers.insert("perl".to_string(), perl_wrapper);
        Ok(this)
    }

    /// Write a tiny shell wrapper so other tools can exec the tool by path.
    fn write_wrapper(&self, name: &str, script: Option<&Path>) -> Result<PathBuf, AutotoolsError> {
        let path = self.bindir.join(name);
        let command = if name == "m4" {
            let mut command = format!("exec \"{}\" \"$@\"\n", posix(&self.m4));
            if IS_WINDOWS {
                // See `m4_command`: perl may hand us autom4te's shell-quoted file name
                // verbatim. Peel one layer of single quotes.
                command = format!(
                    "{}{command}",
                    concat!(
                        "for arg do\n",
                        "  case $arg in\n",
                        "    \\'*\\') arg=${arg#\\'}; arg=${arg%\\'} ;;\n",
                        "  esac\n",
                        "  set -- \"$@\" \"$arg\"\n",
                        "  shift\n",
                        "done\n",
                    )
                );
            }
            command
        } else if name == "perl" {
            format!("exec \"{}\" \"$@\"\n", posix(&self.perl))
        } else {
            let script = script.expect("every wrapped perl tool names its script");
            format!("exec \"{}\" \"{}\" \"$@\"\n", posix(&self.perl), posix(script))
        };
        write_text(&path, &format!("#!/bin/sh\n{command}"))?;
        chmod_755(&path)?;
        Ok(path)
    }

    /// A Windows .cmd wrapper, executable without a shell.
    fn write_cmd_wrapper(&self, name: &str, script: &Path) -> Result<PathBuf, AutotoolsError> {
        let path = self.bindir.join(format!("{name}.cmd"));
        write_text(
            &path,
            &format!("@\"{}\" \"{}\" %*\r\n", self.perl.display(), script.display()),
        )?;
        Ok(path)
    }

    /// Environment variables that make the tools find their pieces.
    ///
    /// Args:
    ///     tool_path: extra `PATH` entries a compiler toolchain needs (MSVC's `link.exe` and
    ///         DLL directories). They go right after the wrapper directory, ahead of the
    ///         shell's userland, so the toolchain's tools win over same-named commands such
    ///         as MSYS2's `link`.
    pub fn environment(&self, tool_path: Option<&str>) -> IndexMap<String, String> {
        let host_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let mut entries = vec![self.bindir.display().to_string()];
        if let Some(tool_path) = tool_path.filter(|p| !p.is_empty()) {
            entries.push(tool_path.to_string());
        }
        if IS_WINDOWS {
            // The shell's directory supplies sed, expr and the rest of the userland
            // configure needs; the Windows PATH has cl.exe and friends.
            entries.push(parent(&native(&posix(&self.shell))).display().to_string());
        }
        entries.push(host_path);
        let mut env: IndexMap<String, String> = IndexMap::new();
        let mut set = |key: &str, value: String| {
            env.insert(key.to_string(), value);
        };
        set("PATH", entries.join(PATHSEP));
        set("HOME", posix(&self.home));
        set("TMPDIR", posix(&self.tmpdir));
        set("LC_ALL", "C".to_string());
        set("LANG", "C".to_string());
        set("CONFIG_SHELL", self.shell_for_env.clone());
        // autoconf
        set("autom4te_perllibdir", posix(&self.autoconf_lib));
        set("AC_MACRODIR", posix(&self.autoconf_lib));
        set("AUTOM4TE_CFG", posix(&self.autom4te_cfg));
        set(
            "trailer_m4",
            posix(self.autoconf_lib.join("autoconf").join("trailer.m4")),
        );
        // autom4te runs `$M4` both through the shell and (on Windows) by splitting the
        // string itself; see `write_wrapper`.
        set("M4", self.m4_command());
        set("AUTOM4TE", posix(&self.exec_wrappers["autom4te"]));
        set("AUTOCONF", posix(&self.exec_wrappers["autoconf"]));
        set("AUTOHEADER", posix(&self.exec_wrappers["autoheader"]));
        // automake
        set("AUTOMAKE_UNINSTALLED", "1".to_string());
        set("AUTOMAKE_LIBDIR", posix(&self.automake_lib));
        set("ACLOCAL", posix(&self.exec_wrappers["aclocal"]));
        set("ACLOCAL_PATH", String::new());
        set(
            "PERL5LIB",
            format!("{}{PATHSEP}{}", posix(&self.automake_lib), posix(&self.autoconf_lib)),
        );
        if IS_WINDOWS {
            // Native perl runs system()/backticks/pipe-opens through cmd.exe by default;
            // autom4te and aclocal build POSIX command lines, so route them through the same
            // bash that runs configure. perl splits PERL5SHELL on whitespace, hence the
            // space-free spelling.
            set("PERL5SHELL", format!("{} -c", self.shell_for_env));
            // Don't let MSYS2 rewrite arguments such as `-I C:/...` or `/W3`.
            set("MSYS2_ARG_CONV_EXCL", "*".to_string());
            set("MSYS_NO_PATHCONV", "1".to_string());
            // The MSYS2 runtime re-parses the command line it receives from a native parent
            // (perl) through a glob/quote pass that truncates any single argument beyond
            // 8 KiB: the `-c` command aclocal hands bash for a large module (one `--trace`
            // per macro) is longer, and bash then fails with "unexpected EOF while looking
            // for matching `'`". `noglob` makes bash take the command line as given.
            let msys = env::var("MSYS").unwrap_or_default();
            let words: Vec<&str> = [msys.as_str(), "noglob"]
                .into_iter()
                .filter(|w| !w.is_empty())
                .collect();
            set("MSYS", words.join(" "));
            // config.guess derives the host triple from `uname -s`, which the MSYS2 runtime
            // in turn derives from MSYSTEM: unset, the raw bash reports MSYS_NT and
            // configure classifies the host as `x86_64-pc-msys`, a Cygwin-like environment
            // whose gnulib cases do not apply to cl.exe. Git's `bin/bash.exe` launcher (what
            // CI picks up) sets MINGW64; pin it so every machine gets `x86_64-pc-mingw64`
            // and gnulib's `mingw* | windows*` branches.
            set("MSYSTEM", "MINGW64".to_string());
        }
        env
    }

    /// The `M4` value for autom4te.
    ///
    /// Native perl runs a command string through PERL5SHELL only when it contains shell
    /// metacharacters. autom4te's pipe-open of `$M4 'traces.m4'` has none, so perl splits it
    /// on whitespace itself and the shell-quoted file name would reach m4.exe quotes and all.
    /// Going through the bash wrapper fixes that: the MSYS2 runtime dequotes arguments it
    /// receives from a native parent, and the wrapper peels any quotes that survive before it
    /// execs m4 with the plain path.
    fn m4_command(&self) -> String {
        if !IS_WINDOWS {
            return posix(&self.m4);
        }
        // The wrapper lives under the space-free tooldir, so `space_free` cannot fail here.
        let wrapper = space_free(&self.wrappers["m4"]).unwrap_or_else(|_| posix(&self.wrappers["m4"]));
        format!("{} {wrapper}", self.shell_for_env)
    }

    /// Options that pin aclocal to the bundled macro directories.
    pub fn aclocal_args(&self) -> Vec<String> {
        vec![
            format!("--automake-acdir={}", posix(&self.automake_acdir)),
            format!("--system-acdir={}", posix(&self.system_acdir)),
        ]
    }

    /// The argv prefix for a tool.
    pub fn command(&self, tool: &str) -> Result<Vec<String>, AutotoolsError> {
        match tool {
            "m4" => return Ok(vec![self.m4.display().to_string()]),
            "perl" => return Ok(vec![self.perl.display().to_string()]),
            _ => {}
        }
        let wrapper = self
            .wrappers
            .get(tool)
            .ok_or_else(|| AutotoolsError::UnknownTool(tool.to_string()))?;
        if IS_WINDOWS {
            // Shell scripts are not directly executable on Windows.
            return Ok(vec![self.shell.clone(), posix(wrapper)]);
        }
        Ok(vec![wrapper.display().to_string()])
    }

    /// The full argv and environment for running a tool.
    ///
    /// Args:
    ///     tool: tool name (`aclocal`, `autoconf`, `autom4te`, `m4`, ...).
    ///     args: the tool's own arguments.
    ///     env: extra environment entries layered over `environment()`.
    ///
    /// Returns:
    ///     `(argv, env)` ready for `Command`.
    pub fn invocation(
        &self,
        tool: &str,
        args: &[String],
        env: Option<&IndexMap<String, String>>,
    ) -> Result<(Vec<String>, IndexMap<String, String>), AutotoolsError> {
        let mut full_env = self.environment(None);
        if let Some(env) = env {
            for (key, value) in env {
                full_env.insert(key.clone(), value.clone());
            }
        }
        let mut argv = self.command(tool)?;
        if tool == "aclocal" {
            argv.extend(self.aclocal_args());
            if IS_WINDOWS {
                // aclocal only ever reaches autom4te through bash (its command lines carry
                // shell metacharacters), and a large module's trace command outgrows the
                // 8191 characters cmd.exe allows a `.cmd` wrapper. The shell wrapper has no
                // such limit.
                full_env.insert("AUTOM4TE".to_string(), posix(&self.wrappers["autom4te"]));
            }
        }
        argv.extend(args.iter().cloned());
        Ok((argv, full_env))
    }

    /// Run a tool, capturing combined output (stderr into stdout, as `stderr=STDOUT`).
    pub fn run(
        &self,
        tool: &str,
        args: &[String],
        cwd: &Path,
        env: Option<&IndexMap<String, String>>,
        check: bool,
    ) -> Result<CompletedProcess, AutotoolsError> {
        let (argv, full_env) = self.invocation(tool, args, env)?;
        let result = run_command(&argv, cwd, &full_env)?;
        if check && result.returncode != 0 {
            return Err(AutotoolsError::Failed {
                command: result.args.join(" "),
                returncode: result.returncode,
                stdout: result.stdout,
            });
        }
        Ok(result)
    }

    /// Report the version line of every tool in the environment.
    pub fn versions(&self, cwd: &Path) -> Result<IndexMap<String, String>, AutotoolsError> {
        let first_line = |tool: &str, args: &[&str]| -> Result<String, AutotoolsError> {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let result = self.run(tool, &args, cwd, None, false)?;
            let stripped = result.stdout.trim();
            Ok(if stripped.is_empty() {
                String::new()
            } else {
                splitlines(stripped).first().copied().unwrap_or("").to_string()
            })
        };
        let mut versions = IndexMap::new();
        versions.insert("autoconf".to_string(), first_line("autoconf", &["--version"])?);
        versions.insert("aclocal".to_string(), first_line("aclocal", &["--version"])?);
        versions.insert("m4".to_string(), first_line("m4", &["--version"])?);
        versions.insert("perl".to_string(), first_line("perl", &["-e", "print $^V"])?);
        Ok(versions)
    }
}

/// `subprocess.run(argv, cwd=cwd, env=env, stdout=PIPE, stderr=STDOUT, text=True,
/// errors="replace")`: the process runs with exactly `env`, both streams share one pipe, and
/// the output is decoded with replacement and newline-translated.
pub fn run_command(
    argv: &[String],
    cwd: &Path,
    env: &IndexMap<String, String>,
) -> Result<CompletedProcess, AutotoolsError> {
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
    Ok(CompletedProcess {
        args: argv.to_vec(),
        returncode: exit_code(status),
        stdout: universal_newlines(&String::from_utf8_lossy(&bytes)),
    })
}

/// `Path.chmod(0o755)`; nothing to do on Windows.
fn chmod_755(path: &Path) -> Result<(), AutotoolsError> {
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

/// A fresh scratch directory under Bazel's test or run temporary space.
pub fn scratch_dir(name: &str) -> Result<PathBuf, AutotoolsError> {
    let base = env::var("TEST_TMPDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("TMPDIR").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "/tmp".to_string());
    let path = Path::new(&base).join(name);
    if path.exists() {
        fs::remove_dir_all(&path).map_err(|e| io_error(&path, e))?;
    }
    fs::create_dir_all(&path).map_err(|e| io_error(&path, e))?;
    Ok(path)
}

/// `tempfile.mkdtemp(prefix=prefix, dir=base)`: a new directory with a random eight-character
/// name after `prefix`, mode 0o700, retried while the name is taken.  Returns an absolute path.
pub fn mkdtemp(base: &Path, prefix: &str) -> Result<PathBuf, AutotoolsError> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let state = RandomState::new();
    for attempt in 0u64..10_000 {
        let mut hasher = state.build_hasher();
        hasher.write_u64(attempt);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        hasher.write_u32(std::process::id());
        let mut bits = hasher.finish();
        let mut name = String::from(prefix);
        for _ in 0..8 {
            name.push(ALPHABET[(bits % ALPHABET.len() as u64) as usize] as char);
            bits /= ALPHABET.len() as u64;
        }
        let path = base.join(name);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return std::path::absolute(&path).map_err(|e| io_error(&path, e)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_error(&path, e)),
        }
    }
    Err(io_error(
        base,
        io::Error::new(io::ErrorKind::AlreadyExists, "No usable temporary directory name found"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_normalises_like_pathlib() {
        assert_eq!(posix("a//b/./c/"), "a/b/c");
        assert_eq!(posix("/usr/bin"), "/usr/bin");
        assert_eq!(posix(""), ".");
        assert_eq!(posix("."), ".");
        if !cfg!(windows) {
            assert_eq!(posix("//net/share"), "//net/share");
            assert_eq!(posix("///x"), "/x");
        }
    }

    #[test]
    fn repr_matches_python() {
        assert_eq!(py_repr("/bin/sh"), "'/bin/sh'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\\b\n"), "'a\\\\b\\n'");
    }

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(splitlines("a\nb\r\nc\rd"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines("a\n"), vec!["a"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("\n\n"), vec!["", ""]);
    }

    #[test]
    fn mkdtemp_creates_a_fresh_directory() {
        let base = tempfile::tempdir().unwrap();
        let first = mkdtemp(base.path(), "x-").unwrap();
        let second = mkdtemp(base.path(), "x-").unwrap();
        assert!(first.is_dir() && second.is_dir());
        assert_ne!(first, second);
        assert!(first.file_name().unwrap().to_str().unwrap().starts_with("x-"));
        assert!(first.is_absolute());
    }

    #[test]
    fn manifest_lookup_covers_directory_entries() {
        let entries: IndexMap<String, String> = [("_main/tools/convert", "/r/tools/convert"), ("x/y", "/r/x/y")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let runfiles = Runfiles::Manifest(entries);
        assert_eq!(runfiles.rlocation("x/y"), Some(PathBuf::from("/r/x/y")));
        assert_eq!(
            runfiles.rlocation("_main/tools/convert/instrument.m4"),
            Some(PathBuf::from("/r/tools/convert/instrument.m4"))
        );
        assert_eq!(runfiles.rlocation("missing/file"), None);
    }
}
